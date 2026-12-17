//! 最小结构化日志：`[本地时间+时区] LEVEL 消息`，写 stderr（交给 systemd/journald 收集）。
//!
//! 请求日志字段：`http method=... path=... status=... [biz=...] ms=... [error=...]`。
//! 级别按 HTTP/业务状态判定：5xx/连接失败 = ERROR，4xx/业务非 200 = WARN，其余 = INFO。

use std::cell::RefCell;
use std::io::Write;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Default)]
pub struct ResponseMeta {
    pub http_status: u16,
    pub biz_status: Option<i64>,
    pub error: Option<String>,
}

thread_local! {
    static META: RefCell<Option<ResponseMeta>> = RefCell::new(None);
}

pub fn reset() {
    META.with(|c| *c.borrow_mut() = None);
}

pub fn take_response() -> Option<ResponseMeta> {
    META.with(|c| c.borrow_mut().take())
}

/// 写一条带级别和时间的日志到 stderr。
pub fn write(level: &str, msg: &str) {
    let line = format!("[{}] {:<5} {}\n", timestamp(), level, msg);
    let stderr = std::io::stderr();
    let mut out = stderr.lock();
    let _ = out.write_all(line.as_bytes());
    let _ = out.flush();
}

pub fn info(msg: &str) {
    write("INFO", msg);
}

pub fn warn(msg: &str) {
    write("WARN", msg);
}

pub fn error(msg: &str) {
    write("ERROR", msg);
}

/// 从刚写出的响应里提取业务状态和错误原因；由 `http::write_response` 调用。
pub fn note_http(status: u16, body: &[u8]) {
    let (biz, reason) = inspect_response(status, body);
    META.with(|c| {
        let mut slot = c.borrow_mut();
        let m = slot.get_or_insert_with(ResponseMeta::default);
        m.http_status = status;
        if let Some(b) = biz {
            if b != 200 {
                m.biz_status = Some(b);
            }
        }
        if let Some(r) = reason {
            m.error = Some(r);
        } else if m.error.is_none() && status >= 400 {
            m.error = Some(default_reason(status).to_string());
        } else if m.error.is_none() {
            if let Some(b) = biz {
                if b != 200 {
                    m.error = Some(format!("业务状态 {b}"));
                }
            }
        }
    });
}

/// 输出一条请求日志。
pub fn access(
    method: &str,
    path: &str,
    elapsed_ms: f64,
    meta: Option<ResponseMeta>,
    io_err: Option<&str>,
) {
    let mut meta = meta.unwrap_or_default();
    if let Some(e) = io_err {
        match meta.error.take() {
            Some(prev) if !prev.is_empty() => meta.error = Some(format!("{prev}; {e}")),
            _ => meta.error = Some(e.to_string()),
        }
    }
    let http = meta.http_status;
    let biz = meta.biz_status;
    let failed_conn = io_err.is_some() && http == 0;
    let biz_bad = biz.map_or(false, |b| b != 200);
    let level = if http >= 500 || biz.map_or(false, |b| b >= 500) || failed_conn {
        "ERROR"
    } else if http >= 400 || biz_bad || io_err.is_some() {
        "WARN"
    } else {
        "INFO"
    };
    let mut msg = format!(
        "http method={} path={:?} status={} ms={:.2}",
        method, path, http, elapsed_ms
    );
    if let Some(b) = biz {
        if b != 200 {
            msg.push_str(&format!(" biz={b}"));
        }
    }
    if let Some(e) = meta.error.as_deref() {
        if !e.is_empty() {
            msg.push_str(&format!(" error={:?}", e));
        }
    }
    write(level, &msg);
}

fn default_reason(status: u16) -> &'static str {
    match status {
        400 => "bad request",
        401 => "unauthorized",
        404 => "not found",
        405 => "method not allowed",
        413 => "payload too large",
        500 => "internal server error",
        503 => "service unavailable",
        _ => "http error",
    }
}

/// 只解析小响应体（≤1KB）的 JSON；大响应体一定是正常返回，不增加解析开销。
fn inspect_response(status: u16, body: &[u8]) -> (Option<i64>, Option<String>) {
    let fallback = || {
        if status >= 400 {
            let text = String::from_utf8_lossy(body);
            let t = text.trim();
            if !t.is_empty() && t.len() <= 200 {
                return Some(t.to_string());
            }
        }
        None
    };
    if body.len() > 1024 || body.first() != Some(&b'{') {
        return (None, fallback());
    }
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) else {
        return (None, fallback());
    };
    let biz = v
        .get("status")
        .and_then(|x| x.as_i64())
        .or_else(|| v.get("code").and_then(|x| x.as_i64()));
    let msg = v
        .get("message")
        .and_then(|x| x.as_str())
        .or_else(|| v.get("msg").and_then(|x| x.as_str()))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let is_err = status >= 400 || biz.map_or(false, |b| b != 200);
    ((if is_err { biz } else { None }), if is_err { msg } else { None })
}

#[cfg(unix)]
fn timestamp() -> String {
    let now = SystemTime::now();
    let dur = now.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = dur.as_secs() as libc::time_t;
    let millis = dur.subsec_millis();
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let ok = unsafe { !libc::localtime_r(&secs, &mut tm).is_null() };
    if ok {
        let mut date = [0u8; 32];
        let mut zone = [0u8; 16];
        let n1 = unsafe {
            libc::strftime(
                date.as_mut_ptr() as *mut libc::c_char,
                date.len(),
                b"%Y-%m-%dT%H:%M:%S\0".as_ptr() as *const libc::c_char,
                &tm,
            )
        };
        let n2 = unsafe {
            libc::strftime(
                zone.as_mut_ptr() as *mut libc::c_char,
                zone.len(),
                b"%z\0".as_ptr() as *const libc::c_char,
                &tm,
            )
        };
        let d = if n1 > 0 {
            std::str::from_utf8(&date[..n1]).unwrap_or("")
        } else {
            ""
        };
        let z = if n2 > 0 {
            std::str::from_utf8(&zone[..n2]).unwrap_or("")
        } else {
            ""
        };
        if !d.is_empty() {
            return format!("{d}.{millis:03}{z}");
        }
    }
    format!("{}.{:03}Z", dur.as_secs(), millis)
}

#[cfg(not(unix))]
fn timestamp() -> String {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    format!("{}.{:03}Z", dur.as_secs(), dur.subsec_millis())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn business_error_from_envelope() {
        let (biz, reason) = inspect_response(
            200,
            r#"{"status":500,"message":"删除错误: 权限不足","data":null}"#.as_bytes(),
        );
        assert_eq!(biz, Some(500));
        assert_eq!(reason.as_deref(), Some("删除错误: 权限不足"));
    }

    #[test]
    fn success_message_is_not_error() {
        let (biz, reason) = inspect_response(
            200,
            r#"{"status":200,"message":"登录成功","data":"token"}"#.as_bytes(),
        );
        assert_eq!(biz, None);
        assert_eq!(reason, None);
    }

    #[test]
    fn http_error_from_code_msg() {
        let (biz, reason) = inspect_response(400, r#"{"code":400,"msg":"参数错误：invalid json"}"#.as_bytes());
        assert_eq!(biz, Some(400));
        assert_eq!(reason.as_deref(), Some("参数错误：invalid json"));
    }

    #[test]
    fn http_error_without_body_uses_default() {
        reset();
        note_http(401, b"");
        let m = take_response().unwrap();
        assert_eq!(m.http_status, 401);
        assert_eq!(m.error.as_deref(), Some("unauthorized"));
        assert!(take_response().is_none());
    }

    #[test]
    fn not_found_json_message() {
        reset();
        note_http(404, br#"{"message":"Page not found"}"#);
        let m = take_response().unwrap();
        assert_eq!(m.http_status, 404);
        assert_eq!(m.error.as_deref(), Some("Page not found"));
    }
}
