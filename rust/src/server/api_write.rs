//! 写路径处理器：`create` / `delete` / `deleteInvalid` / `exportInvalid` / `history`
//! （对应 Go 的 `main/main.go:241-345` 与 `main/file_history.go:433 QueryHistory`）。
//!
//! 契约要点（逐条对齐，**HTTP 状态码与 body 里的 `status` 不一定一致**）：
//! - `create`：body `{names: []}`，逐个清洗后注入 `ParentID=0、Invalid=true、Size=0`
//!   的虚拟节点，回 `成功保存 N 个无效名称`；`names` 为空走 `SendResponse(400)`，
//!   **HTTP 400**；`names` 类型不对走 `OkResponse(400)`，**HTTP 200 + status 400**。
//! - `delete`：body `{path}`，`stat` 失败回 `OkResponse(500,"获取文件信息出错")`，
//!   删除失败回 `OkResponse(500,"删除错误")`，两者都是 **HTTP 200 + status 500**；
//!   成功 `SendResponse(200,"删除成功")`。
//! - `deleteInvalid`：body `{id}`，不存在 → `SendResponse(404,"节点不存在")`（HTTP 404）；
//!   不是无效节点 → `SendResponse(400,"该节点不是无效节点")`（HTTP 400）。
//! - `exportInvalid`：附件 `invalid_nodes_YYYYMMDD_HHMMSS.json`，内容 `{count,names}`。
//! - `history`：字段与 `HistoryRes` 一一对应，时间文本按本地时区。

use std::io::Write;

use serde_json::json;

use super::api::{envelope, ok};
use super::history;
use super::index::Service;
use super::tree::QueryError;

type Reply = (u16, serde_json::Value);

/// 清洗名字：只去**首尾**的非字母/数字字符（对齐 Go 的
/// `^[^\p{L}\p{N}]+|[^\p{L}\p{N}]+$`，中间的符号保留）。
fn clean_name(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    let start = chars.iter().position(|c| c.is_alphanumeric());
    let end = chars.iter().rposition(|c| c.is_alphanumeric());
    match (start, end) {
        (Some(s), Some(e)) => chars[s..=e].iter().collect(),
        _ => String::new(),
    }
}

fn as_name_list(v: Option<&serde_json::Value>) -> Result<Vec<String>, String> {
    match v {
        Some(serde_json::Value::Array(a)) => {
            let mut out = Vec::with_capacity(a.len());
            for item in a {
                match item {
                    serde_json::Value::String(s) => out.push(s.clone()),
                    serde_json::Value::Number(n) => out.push(n.to_string()),
                    _ => return Err("名称列表元素必须是字符串".to_string()),
                }
            }
            Ok(out)
        }
        Some(serde_json::Value::String(s)) => Ok(vec![s.clone()]),
        None | Some(serde_json::Value::Null) => Ok(Vec::new()),
        _ => Err("名称列表格式错误".to_string()),
    }
}

/// 注入一个无效名字节点，返回**对外 stable id**。
pub fn register_invalid(svc: &Service, name: &str) -> u64 {
    let sid = {
        let mut e = match svc.engine.write() {
            Ok(e) => e,
            Err(p) => p.into_inner(),
        };
        let id = e.insert(name, 0, 0, history::now_secs(), false);
        e.public_id(id)
    };
    {
        let mut inv = match svc.invalid.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        inv.insert(sid);
    }
    svc.cache.invalidate_by_new_file(name);
    sid
}

pub fn create(svc: &Service, body: &serde_json::Value) -> Reply {
    let names = match as_name_list(body.get("names")) {
        Ok(n) => n,
        // Go: OkResponse(400, "参数错误："+err) → HTTP 200 + status 400
        Err(m) => return (200, envelope(400, &format!("参数错误：{m}"), None)),
    };
    if names.is_empty() {
        // Go: SendResponse(400, "名称列表不能为空") → HTTP 400
        return (400, envelope(400, "名称列表不能为空", None));
    }
    let mut saved = 0;
    for raw in &names {
        let cleaned = clean_name(raw);
        if cleaned.is_empty() {
            continue;
        }
        register_invalid(svc, &cleaned);
        saved += 1;
    }
    (200, envelope(200, &format!("成功保存 {saved} 个无效名称"), None))
}

/// 物理删除 + **同步**对账父目录（Go 靠 inotify 异步删索引；这里做成确定性的，
/// 删完立刻 `list`/`history` 就能看到，reason 记 `deleted`）。
pub fn delete(svc: &Service, body: &serde_json::Value) -> Reply {
    let path = match body.get("path").and_then(|v| v.as_str()) {
        Some(p) if !p.is_empty() => p.to_string(),
        _ => return (200, envelope(500, "获取文件信息出错", None)),
    };
    let md = match std::fs::metadata(&path) {
        Ok(m) => m,
        Err(_) => return (200, envelope(500, "获取文件信息出错", None)),
    };
    let res = if md.is_dir() {
        std::fs::remove_dir_all(&path)
    } else {
        std::fs::remove_file(&path)
    };
    if let Err(e) = res {
        return (200, envelope(500, &format!("删除错误: {e}"), None));
    }

    let parent = match path.rfind('/') {
        Some(0) => "/".to_string(),
        Some(i) => path[..i].to_string(),
        None => ".".to_string(),
    };
    let _ = parent;
    // 直接把这一条从索引里摘掉（O(1)）：不再对账整个父目录——4000 条的 readdir+stat
    // 要 80–110ms，是大目录下删除慢的唯一原因。之后到达的 IN_DELETE 会发现节点已删，空转一次。
    svc.event_remove(&path, "deleted");
    // 单条 HTTP 删除没有 inotify 批量兜底（watch 关掉时更是一条事件都没有），
    // 这里立刻把 WAL 缓冲落一次，别等攒满 32KB
    svc.flush_wal();
    // 墓碑回收交给后台线程（写空窗 + 冷却），这里只记一次「有人写过」
    svc.touch_write();
    (200, envelope(200, "删除成功", None))
}

pub fn delete_invalid(svc: &Service, body: &serde_json::Value) -> Reply {
    // 前端传的是对外 stable id（u64，目录带高位），先换成内部下标
    let sid = match body.get("id").and_then(|v| v.as_u64()) {
        Some(v) => v,
        _ => return (200, envelope(199, "无效的 ID 类型", None)),
    };
    let idx = {
        let e = match svc.engine.read() {
            Ok(e) => e,
            Err(p) => p.into_inner(),
        };
        e.index_of(sid)
    };
    {
        let mut inv = match svc.invalid.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if !inv.contains(&sid) {
            drop(inv);
            return if idx.is_some() {
                (400, envelope(400, "该节点不是无效节点", None))
            } else {
                (404, envelope(404, "节点不存在", None))
            };
        }
        inv.remove(&sid);
    }
    if let Some(id) = idx {
        {
            let mut e = match svc.engine.write() {
                Ok(e) => e,
                Err(p) => p.into_inner(),
            };
            e.remove(id);
        }
        svc.cache.invalidate_ids(&[id]);
    }
    svc.flush_wal();
    svc.touch_write();
    (200, envelope(200, "删除成功", None))
}

/// `exportInvalid`：返回（文件名, JSON 字节）。
pub fn export_invalid(svc: &Service) -> (String, Vec<u8>) {
    let inv = match svc.invalid.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    let e = match svc.engine.read() {
        Ok(e) => e,
        Err(p) => p.into_inner(),
    };
    let mut names: Vec<String> = Vec::with_capacity(inv.len());
    for &sid in inv.iter() {
        if let Some(id) = e.index_of(sid) {
            names.push(e.name_of(id).to_string());
        }
    }
    names.sort();
    let body = json!({ "count": names.len(), "names": names });
    let bytes = serde_json::to_vec_pretty(&body).unwrap_or_else(|_| b"{}".to_vec());
    (format!("invalid_nodes_{}.json", filename_ts()), bytes)
}

/// `20261209_175320`（Go 的 `20060102_150405`）。
fn filename_ts() -> String {
    let text = history::format_unix_text(history::now_secs()); // "YYYY-MM-DD HH:MM:SS"
    let b = text.as_bytes();
    if b.len() < 19 {
        return "0".to_string();
    }
    format!(
        "{}{}{}_{}{}{}",
        &text[0..4],
        &text[5..7],
        &text[8..10],
        &text[11..13],
        &text[14..16],
        &text[17..19]
    )
}

pub fn history_query(svc: &Service, body: &serde_json::Value) -> Result<serde_json::Value, QueryError> {
    let h = match svc.history() {
        Some(h) => h,
        None => {
            return Err(QueryError {
                status: 503,
                msg: "删除历史功能未启用（historyEnabled=false 或 historyPath 为空）".into(),
            })
        }
    };
    let data = h.query(body, svc.retention_days)?;
    Ok(ok("查询成功", Some(data)))
}

/// 附件响应（`exportInvalid` 用）。
pub fn write_attachment<W: Write>(w: &mut W, filename: &str, bytes: &[u8]) -> std::io::Result<()> {
    write!(
        w,
        "HTTP/1.1 200 OK\r\n\
         Content-Description: File Transfer\r\n\
         Content-Transfer-Encoding: binary\r\n\
         Content-Disposition: attachment; filename={filename}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: keep-alive\r\n\r\n",
        bytes.len()
    )?;
    w.write_all(bytes)?;
    w.flush()
}
