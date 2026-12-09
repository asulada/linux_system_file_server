//! HTTP 处理器：`login` 与 `search`（阶段 1）。
//!
//! 契约细节全部来自 Go 侧，逐条对应：
//! - 成功/业务错误都是 HTTP 200，业务状态在 body 的 `status`（`main/api_util.go`）；
//! - `/filess/login` 用 `OkResponse(context, http.StatusOK, "登录成功", token)`；
//! - `/filess/search` 用 `SendResponse(c, http.StatusOK, "", result)`，**message 是空串**，
//!   data 是 `{results, offset, total}`（`main/main.go:216`）；
//! - JSON 绑定失败返回 `{"code":400,"msg":"参数错误：…"}`（`main/main.go:199`）。

use serde_json::{json, Map, Value};

use super::auth;
use super::index::Service;

/// 统一封套：`{status, message, data?}`。
pub fn envelope(status: i64, message: &str, data: Option<Value>) -> Value {
    let mut m = Map::new();
    m.insert("status".into(), json!(status));
    m.insert("message".into(), json!(message));
    if let Some(d) = data {
        m.insert("data".into(), d);
    }
    Value::Object(m)
}

pub fn ok(message: &str, data: Option<Value>) -> Value {
    envelope(200, message, data)
}

/// 业务错误：`ErrRes` 用 `status: 199`（`main/api_util.go:39`）。
pub fn err(message: &str) -> Value {
    envelope(199, message, None)
}

pub fn bad_request(msg: &str) -> Value {
    json!({"code": 400, "msg": format!("参数错误：{msg}")})
}

/// `/filess/login`：body `{name, pwd}`。
pub fn login(body: &Value, account: &str, password: &str, secret: &[u8]) -> Value {
    let name = body.get("name").and_then(|v| v.as_str());
    let pwd = body.get("pwd").and_then(|v| v.as_str()).unwrap_or("");
    match name {
        None => envelope(400, "无效的用户名", None),
        Some(n) if n == account && pwd == password => {
            let token = auth::sign(1, secret);
            envelope(200, "登录成功", Some(Value::String(token)))
        }
        Some(_) => envelope(401, "用户名或者密码错误", None),
    }
}

/// `/filess/search`：body `{key[], sortBy, sortOrder, offset, limit, fileType}`。
pub fn search(svc: &Service, body: &Value) -> Value {
    let keys: Vec<String> = match body.get("key") {
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.to_string()))
            .collect(),
        Some(Value::String(s)) => vec![s.clone()],
        _ => Vec::new(),
    };
    let g = |k: &str, d: i64| -> i64 { body.get(k).and_then(|v| v.as_i64()).unwrap_or(d) };
    let sort_by = g("sortBy", 0).clamp(0, 2) as u8;
    let sort_order = g("sortOrder", 0).clamp(0, 1) as u8;
    let file_type = g("fileType", 0).clamp(0, 2) as u8;
    let offset = g("offset", 0).max(0) as usize;
    let limit = g("limit", 0).max(0) as usize;

    let page = svc.search(&keys, sort_by, sort_order, file_type, offset, limit);

    let e = match svc.engine.read() {
        Ok(e) => e,
        Err(p) => p.into_inner(),
    };
    let mut results = Vec::with_capacity(page.ids.len());
    for &id in &page.ids {
        if id == 0 {
            continue;
        }
        let i = id as usize;
        results.push(json!({
            "id": id,
            "name": e.name_of(id),
            "size": e.store.size[i],
            "path": Service::path_of(&e, id),
            "modTime": e.store.mtime[i],
            "isDir": e.store.is_dir[i],
            // 阶段 1 没有 invalid 标记（Go 的 Invalid 由删除审计维护，阶段 3 才有）
            "invalid": false,
        }));
    }
    drop(e);

    // Go 的怪癖：本页为空时 `offset = 真实总数, total = 0`（`main/file_search.go:52`）；
    // 本页非空时 `offset` 是**下一页起点**（`offset + len(ids)`），不是请求里的 offset
    let (out_offset, out_total) = if page.ids.is_empty() {
        (page.total, 0)
    } else {
        (offset + page.ids.len(), page.total)
    };

    ok(
        "",
        Some(json!({
            "results": results,
            "offset": out_offset,
            "total": out_total,
        })),
    )
}
