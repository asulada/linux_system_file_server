//! 服务层 `sfsd`：配置、路由、连接处理、静态文件。
//!
//! 路由与鉴权对齐 Go 的 `main/main.go:490-540`：
//! - `POST /filess/login` 免 token；
//! - 其余 `/filess/*` 要求头 `token` 且 HS256 验签通过，失败是**裸 401**；
//! - `/static/*` 与 `/` 免 token。
//!
//! 阶段 1 只挂 `login` / `search` / `static` / `/`，其余路由返回 404（阶段 2、3 补）。

pub mod api;
pub mod auth;
pub mod cache;
pub mod http;
pub mod index;
pub mod tree;
pub mod watch;

use std::io::BufReader;
use std::net::{TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;

use index::Service;

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Config {
    #[serde(default)]
    pub roots: Vec<String>,
    #[serde(default, rename = "excludeSuffix")]
    pub exclude_suffix: Vec<String>,
    #[serde(default)]
    pub account: String,
    #[serde(default)]
    pub password: String,
    #[serde(default, rename = "jwtSecret")]
    pub jwt_secret: String,
    #[serde(default, rename = "innerAddr")]
    pub inner_addr: String,
    #[serde(default, rename = "historyEnabled")]
    pub history_enabled: bool,
    /// sfsd 自己的监听地址（go.yaml 里没有这一项，默认 0.0.0.0:19102）
    #[serde(default = "default_listen")]
    pub listen: String,
    /// 静态文件目录，默认 `main/static`
    #[serde(default = "default_static")]
    pub static_dir: String,
    #[serde(default = "default_threads")]
    pub threads: usize,
    /// 关键词严格模式：true 时复刻 Go 的「整词单 gram」语义（大写/含符号/超 10 字 → 0 结果），
    /// false 时用「小写 + 子串」的宽松语义（命中更多）。
    #[serde(default = "default_strict")]
    pub strict_keywords: bool,
    /// 是否开 inotify 增量监听（默认开；只读场景或文件系统不支持时可关）
    #[serde(default = "default_true")]
    pub watch: bool,
    /// 事件合并窗口（毫秒），默认 500
    #[serde(default = "default_debounce")]
    pub watch_debounce_ms: u64,
}

fn default_true() -> bool {
    true
}
fn default_debounce() -> u64 {
    500
}

fn default_strict() -> bool {
    true
}

fn default_listen() -> String {
    "0.0.0.0:19102".to_string()
}
fn default_static() -> String {
    "main/static".to_string()
}
fn default_threads() -> usize {
    8
}

impl Default for Config {
    fn default() -> Self {
        Self {
            roots: Vec::new(),
            exclude_suffix: Vec::new(),
            account: String::new(),
            password: String::new(),
            jwt_secret: String::new(),
            inner_addr: String::new(),
            history_enabled: false,
            listen: default_listen(),
            static_dir: default_static(),
            threads: default_threads(),
            strict_keywords: default_strict(),
            watch: default_true(),
            watch_debounce_ms: default_debounce(),
        }
    }
}

impl Config {
    pub fn load(path: &str) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("读配置 {path} 失败: {e}"))?;
        serde_yaml::from_str(&text).map_err(|e| format!("解析配置 {path} 失败: {e}"))
    }
}

pub struct App {
    pub cfg: Config,
    pub svc: Arc<Service>,
}

/// 起服务：建索引 → 监听 → 固定数量工作线程。
pub fn serve(cfg: Config) -> std::io::Result<()> {
    let t0 = std::time::Instant::now();
    let mut svc = Service::build(
        &cfg.roots,
        &cfg.exclude_suffix,
        Duration::from_secs(300), // 对齐 Go 的 CacheTTL = 5min
    )?;
    svc.strict = cfg.strict_keywords;
    let svc = Arc::new(svc);
    eprintln!(
        "[sfsd] 索引就绪：{} 节点、{} 个根目录、耗时 {:.2}s、约 {}MB",
        svc.node_count(),
        svc.roots.len(),
        t0.elapsed().as_secs_f64(),
        svc.mem_mb()
    );

    let listener = TcpListener::bind(&cfg.listen)?;
    eprintln!("[sfsd] 监听 {}", cfg.listen);

    if cfg.watch {
        let debounce = Duration::from_millis(cfg.watch_debounce_ms.max(50));
        if let Err(e) = watch::spawn(Arc::clone(&svc), debounce) {
            eprintln!("[sfsd] inotify 启动失败（改为只读索引，不做增量）：{e}");
        }
    }

    let app = Arc::new(App { cfg, svc });
    let (tx, rx) = mpsc::channel::<TcpStream>();
    let rx = Arc::new(std::sync::Mutex::new(rx));
    for _ in 0..app.cfg.threads.max(1) {
        let app = Arc::clone(&app);
        let rx = Arc::clone(&rx);
        thread::spawn(move || loop {
            let stream = {
                let guard = match rx.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                match guard.recv() {
                    Ok(s) => s,
                    Err(_) => return,
                }
            };
            if let Err(e) = handle_conn(&app, stream) {
                eprintln!("[sfsd] 连接结束: {e}");
            }
        });
    }

    for stream in listener.incoming() {
        match stream {
            Ok(s) => {
                let _ = s.set_nodelay(true);
                if send(&tx, s).is_err() {
                    break;
                }
            }
            Err(e) => eprintln!("[sfsd] accept 失败: {e}"),
        }
    }
    Ok(())
}

fn send(tx: &Sender<TcpStream>, s: TcpStream) -> Result<(), mpsc::SendError<TcpStream>> {
    tx.send(s)
}

fn handle_conn(app: &App, stream: TcpStream) -> std::io::Result<()> {
    let mut w = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    loop {
        let req = match http::read_request(&mut reader)? {
            Some(r) => r,
            None => return Ok(()),
        };
        let keep = req.wants_keep_alive();
        route(app, &req, &mut w, keep)?;
        if !keep {
            return Ok(());
        }
    }
}

fn route(app: &App, req: &http::Request, w: &mut TcpStream, keep: bool) -> std::io::Result<()> {
    let path = req.path.as_str();
    let method = req.method.as_str();

    // 1) login：免 token
    if method == "POST" && path == "/filess/login" {
        let body = match req.json() {
            Some(v) => v,
            None => {
                return http::write_response(w, 400, "application/json",
                    api::bad_request("invalid json").to_string().as_bytes(), keep)
            }
        };
        let out = api::login(
            &body,
            &app.cfg.account,
            &app.cfg.password,
            app.cfg.jwt_secret.as_bytes(),
        );
        return write_json(w, &out, keep);
    }

    // 2) search：要 token
    if method == "POST" && path == "/filess/search" {
        if !authorized(app, req) {
            return http::write_unauthorized(w, keep);
        }
        let body = match req.json() {
            Some(v) => v,
            None => {
                return http::write_response(w, 400, "application/json",
                    api::bad_request("invalid json").to_string().as_bytes(), keep)
            }
        };
        let out = api::search(&app.svc, &body);
        return write_json(w, &out, keep);
    }

    // 3) 目录查询：list / digest / changed（阶段 2）
    for (route_path, handler) in [
        ("/filess/list", api::list as fn(&Service, &Value) -> Result<Value, tree::QueryError>),
        ("/filess/digest", api::digest),
        ("/filess/changed", api::changed),
    ] {
        if method == "POST" && path == route_path {
            if !authorized(app, req) {
                return http::write_unauthorized(w, keep);
            }
            let body = match req.json() {
                Some(v) => v,
                None => return write_bad_request(w, keep),
            };
            return match handler(&app.svc, &body) {
                Ok(v) => write_json(w, &v, keep),
                Err(e) => write_json_status(w, e.status, &api::envelope(e.status as i64, &e.msg, None), keep),
            };
        }
    }

    // 4) 静态文件
    if method == "GET" && path.starts_with("/static/") {
        return serve_static(app, &path["/static/".len()..], w, keep);
    }

    // 5) 首页：Go 返回 `static/index-go.html`（`main/main.go:509`）
    if method == "GET" && (path == "/" || path == "/index.html") {
        let dir = Path::new(&app.cfg.static_dir);
        let rel = if dir.join("index-go.html").is_file() {
            "index-go.html"
        } else {
            "index.html"
        };
        return serve_static(app, rel, w, keep);
    }

    // 5) 其他路由统一 404，Go 的形状是 `{"message":"Page not found"}`（`main/main.go:521`）
    let body = r#"{"message":"Page not found"}"#;
    http::write_response(w, 404, "application/json; charset=utf-8", body.as_bytes(), keep)
}

fn authorized(app: &App, req: &http::Request) -> bool {
    match req.header("token") {
        Some(t) => auth::verify(t, app.cfg.jwt_secret.as_bytes()).is_ok(),
        None => false,
    }
}

fn write_json(w: &mut TcpStream, v: &serde_json::Value, keep: bool) -> std::io::Result<()> {
    let body = serde_json::to_vec(v).unwrap_or_else(|_| b"{}".to_vec());
    http::write_response(w, 200, "application/json; charset=utf-8", &body, keep)
}

fn write_json_status(
    w: &mut TcpStream,
    status: u16,
    v: &serde_json::Value,
    keep: bool,
) -> std::io::Result<()> {
    let body = serde_json::to_vec(v).unwrap_or_else(|_| b"{}".to_vec());
    http::write_response(w, status, "application/json; charset=utf-8", &body, keep)
}

fn write_bad_request(w: &mut TcpStream, keep: bool) -> std::io::Result<()> {
    http::write_response(
        w,
        400,
        "application/json",
        api::bad_request("invalid json").to_string().as_bytes(),
        keep,
    )
}

/// 静态文件：拒绝 `..`，只允许配置目录下的普通文件。
fn serve_static(app: &App, rel: &str, w: &mut TcpStream, keep: bool) -> std::io::Result<()> {
    let rel = rel.split('?').next().unwrap_or("");
    let mut p: PathBuf = PathBuf::from(&app.cfg.static_dir);
    for c in Path::new(rel).components() {
        match c {
            Component::Normal(s) => p.push(s),
            _ => {
                return http::write_response(w, 400, "text/plain", b"bad path", keep);
            }
        }
    }
    match std::fs::read(&p) {
        Ok(bytes) => {
            let ct = mime_of(&p);
            http::write_response(w, 200, ct, &bytes, keep)
        }
        Err(_) => http::write_response(w, 404, "text/plain", b"not found", keep),
    }
}

fn mime_of(p: &Path) -> &'static str {
    match p.extension().and_then(|e| e.to_str()) {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "application/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json; charset=utf-8",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("svg") => "image/svg+xml",
        Some("ico") => "image/x-icon",
        _ => "application/octet-stream",
    }
}
