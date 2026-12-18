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
use super::tree::{self, QueryError};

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
pub fn login(body: &Value, account: &str, password: &str, secret: &[u8], ttl_secs: u64) -> Value {
    let name = body.get("name").and_then(|v| v.as_str());
    let pwd = body.get("pwd").and_then(|v| v.as_str()).unwrap_or("");
    match name {
        None => envelope(400, "无效的用户名", None),
        Some(n) if n == account && pwd == password => {
            let token = auth::sign_ttl(1, secret, ttl_secs);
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

    // 空关键词：Go 侧倒排查不到任何 gram，返回 0 条（`main/file_index_csr.go:481` 查空即空）。
    // 这里必须显式短路——引擎的 `candidates_into` 对空条件返回的是**全部节点**，
    // 那是给基准/内部用的语义，不能漏到接口上。
    if keys.is_empty() {
        return ok("", Some(json!({ "results": [], "offset": 0, "total": 0 })));
    }

    let page = svc.search(&keys, sort_by, sort_order, file_type, offset, limit);

    let e = match svc.engine.read() {
        Ok(e) => e,
        Err(p) => p.into_inner(),
    };
    let inv = svc.invalid_snapshot();
    let mut results = Vec::with_capacity(page.ids.len());
    for &id in &page.ids {
        if id == 0 {
            continue;
        }
        let i = id as usize;
        let sid = e.public_id(id);
        results.push(json!({
            "id": sid,
            "name": e.name_of(id),
            "size": e.store.size[i],
            "path": Service::path_of(&e, id),
            "modTime": e.store.mtime[i],
            "isDir": e.store.is_dir[i],
            "invalid": inv.contains(&sid),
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

// ---------------------------------------------------------------- 阶段 2

fn g<'a>(body: &'a Value, k: &str) -> Option<&'a Value> {
    body.get(k).filter(|v| !v.is_null())
}

fn gi(body: &Value, k: &str, d: i64) -> i64 {
    body.get(k).and_then(|v| v.as_i64()).unwrap_or(d)
}

fn gb(body: &Value, k: &str) -> Option<bool> {
    body.get(k).and_then(|v| v.as_bool())
}

fn lock<'a>(svc: &'a Service) -> std::sync::RwLockReadGuard<'a, crate::engine::Engine> {
    match svc.engine.read() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    }
}

/// `/filess/list`：`main/file_tree.go` 的 `ListDir`。
pub fn list(svc: &Service, body: &Value) -> Result<Value, QueryError> {
    let path = body.get("path").and_then(|v| v.as_str()).unwrap_or("");
    let e = lock(svc);
    let out = tree::list_dir(
        &e,
        path,
        gb(body, "recursive"),
        gb(body, "onlyDirs").unwrap_or(false),
        gb(body, "onlyFiles").unwrap_or(false),
        gi(body, "sortBy", 0),
        gi(body, "sortOrder", 0),
        gi(body, "offset", 0),
        gi(body, "limit", 0),
        &svc.list_limits,
    )?;
    let mut items = Vec::with_capacity(out.items.len());
    let inv = svc.invalid_snapshot();
    for it in &out.items {
        items.push(json!({
            "id": it.id,
            "name": it.name,
            "path": it.path,
            "size": it.size,
            "modTime": it.mtime,
            "modTimeText": tree::format_unix_text(it.mtime),
            "isDir": it.is_dir,
            "invalid": inv.contains(&it.id),
        }));
    }
    Ok(ok(
        "",
        Some(json!({
            "path": out.path,
            "isDir": out.is_dir,
            "recursive": out.recursive,
            "count": out.count,
            "offset": out.offset,
            "limit": out.limit,
            "returned": out.items.len(),
            "hasMore": out.offset + out.items.len() < out.count,
            "truncated": out.truncated,
            "scanned": out.scanned,
            "elapsedMs": out.elapsed_ms,
            "items": items,
        })),
    ))
}

/// `/filess/digest`：`main/file_tree.go` 的 `DigestDir`。
pub fn digest(svc: &Service, body: &Value) -> Result<Value, QueryError> {
    let path = body.get("path").and_then(|v| v.as_str()).unwrap_or("");
    let e = lock(svc);
    let out = tree::digest_dir(&e, path, gb(body, "recursive"), gb(body, "includeDirs"))?;
    Ok(ok(
        "",
        Some(json!({
            "path": out.path,
            "hash": out.hash,
            "structHash": out.struct_hash,
            "recursive": out.recursive,
            "includeDirs": out.include_dirs,
            "count": out.count,
            "fileCount": out.file_count,
            "dirCount": out.dir_count,
            "totalSize": out.total_size,
            "latestModTime": out.latest_mod_time,
            "latestText": if out.latest_mod_time > 0 {
                tree::format_unix_text(out.latest_mod_time)
            } else {
                String::new()
            },
            "scanned": out.scanned,
            "elapsedMs": out.elapsed_ms,
        })),
    ))
}

/// `/filess/changed`：`main/file_change.go` 的 `QueryChange`。
pub fn changed(svc: &Service, body: &Value) -> Result<Value, QueryError> {
    let path = body.get("path").and_then(|v| v.as_str()).unwrap_or("");
    let e = lock(svc);
    let out = tree::query_change(
        &e,
        path,
        g(body, "start"),
        g(body, "end"),
        gb(body, "recursive"),
        gb(body, "includeDirs").unwrap_or(false),
        gi(body, "limit", 0),
        gi(body, "beforeModTime", 0),
        body.get("beforeId").and_then(|v| v.as_u64()).unwrap_or(0),
        &svc.change_limits,
    )?;
    let mut files = Vec::with_capacity(out.files.len());
    for (id, name, p, size, mt, is_dir) in &out.files {
        files.push(json!({
            "id": id,
            "name": name,
            "path": p,
            "size": size,
            "modTime": mt,
            "modTimeText": tree::format_unix_text(*mt),
            "isDir": is_dir,
        }));
    }
    Ok(ok(
        "",
        Some(json!({
            "path": out.path,
            "start": out.start,
            "startSet": out.start_set,
            "startText": if out.start_set { tree::format_unix_text(out.start) } else { String::new() },
            "end": out.end,
            "endSet": out.end_set,
            "endText": tree::format_unix_text(out.end),
            "changed": out.changed,
            "count": out.count,
            "returned": files.len(),
            "truncated": out.truncated,
            "hasMore": out.has_more,
            "nextModTime": out.next_mod_time,
            "nextId": out.next_id,
            "latestModTime": out.latest_mod_time,
            "latestText": if out.latest_mod_time > 0 {
                tree::format_unix_text(out.latest_mod_time)
            } else {
                String::new()
            },
            "scanned": out.scanned,
            "elapsedMs": out.elapsed_ms,
            "files": files,
        })),
    ))
}

/// `/filess/stats`：运维指标（索引规模 / 缓存规模 / WAL 落盘耗时）。
///
/// 只读、幂等、无副作用；`message` 与 `search` 一样是空串（封套形状跟其他接口一致）。
fn if_avg(total: u64, n: u64) -> f64 {
    if n == 0 {
        0.0
    } else {
        (((total as f64 / n as f64) / 1e6) * 1000.0).round() / 1000.0
    }
}

pub fn stats(svc: &Service) -> Value {
    let s = svc.stats();
    let avg_ms = if s.wal_count == 0 {
        0.0
    } else {
        (s.wal_ns as f64 / s.wal_count as f64) / 1e6
    };
    envelope(
        200,
        "",
        Some(json!({
            "nodes": s.nodes,
            "grams": s.grams,
            "invalid": s.invalid,
            "cache": { "entries": s.cache_entries, "bytes": s.cache_bytes },
            "wal": {
                "flushes": s.wal_count,
                "avgMs": (avg_ms * 1000.0).round() / 1000.0,
                "maxMs": ((s.wal_max_ns as f64 / 1e6) * 1000.0).round() / 1000.0,
                "totalMs": ((s.wal_ns as f64 / 1e6) * 1000.0).round() / 1000.0,
                "pending": s.wal_pending,
            },
            "historyPending": s.history_pending,
            // HTTP 层自测：等空闲线程 vs 真正处理（判断端到端 70ms 是排队还是干活）
            "http": {
                "count": s.http_count,
                "queueAvgMs": if_avg(s.http_queue_ns, s.http_count),
                "queueMaxMs": ((s.http_queue_max_ns as f64 / 1e6) * 1000.0).round() / 1000.0,
                "handleAvgMs": if_avg(s.http_handle_ns, s.http_count),
                "handleMaxMs": ((s.http_handle_max_ns as f64 / 1e6) * 1000.0).round() / 1000.0,
            },
            // 对账（reconcile）频次与耗时：churn 档查询被堵是否来自它长持写锁
            "rc": {
                "count": s.rc_count,
                "totalMs": ((s.rc_ns as f64 / 1e6) * 1000.0).round() / 1000.0,
                "maxMs": ((s.rc_max_ns as f64 / 1e6) * 1000.0).round() / 1000.0,
            },
            // 查询侧拆解：churn 档 p50 到底花在等读锁、取候选还是排序
            "q": {
                "count": s.q_count,
                "avgCand": if_avg(s.q_cand, s.q_count),
                "waitMs": ((s.q_wait_ns as f64 / 1e6) * 1000.0).round() / 1000.0,
                "candMs": ((s.q_cand_ns as f64 / 1e6) * 1000.0).round() / 1000.0,
                "sortMs": ((s.q_sort_ns as f64 / 1e6) * 1000.0).round() / 1000.0,
                "avgMs": if_avg(s.q_wait_ns + s.q_cand_ns + s.q_sort_ns, s.q_count),
                "totalAvgMs": if_avg(s.q_total_ns, s.q_count),
            },
            // 事件路径拆解：等锁 / stat / 锁内干活各占多少（回答 churn 期 p50 花在哪）
            "ev": {
                "count": s.ev_count,
                "waitMs": ((s.ev_wait_ns as f64 / 1e6) * 1000.0).round() / 1000.0,
                "statMs": ((s.ev_stat_ns as f64 / 1e6) * 1000.0).round() / 1000.0,
                "workMs": ((s.ev_work_ns as f64 / 1e6) * 1000.0).round() / 1000.0,
                "maxWorkMs": ((s.ev_max_ns as f64 / 1e6) * 1000.0).round() / 1000.0,
                "resolveMs": ((s.ev_resolve_ns as f64 / 1e6) * 1000.0).round() / 1000.0,
                "touchMs": ((s.touch_ns as f64 / 1e6) * 1000.0).round() / 1000.0,
                "ancMs": ((s.anc_ns as f64 / 1e6) * 1000.0).round() / 1000.0,
                "tailMs": ((s.tail_ns as f64 / 1e6) * 1000.0).round() / 1000.0,
                "recMs": ((s.rec_ns as f64 / 1e6) * 1000.0).round() / 1000.0,
                "rmvMs": ((s.rmv_ns as f64 / 1e6) * 1000.0).round() / 1000.0,
                "pushMs": ((s.push_ns as f64 / 1e6) * 1000.0).round() / 1000.0,
                "gramMs": ((s.gram_ns as f64 / 1e6) * 1000.0).round() / 1000.0,
                "avgTotalMs": if s.ev_count == 0 {
                    0.0
                } else {
                    ((((s.ev_wait_ns + s.ev_stat_ns + s.ev_work_ns) as f64 / s.ev_count as f64) / 1e6)
                        * 1000.0)
                        .round()
                        / 1000.0
                },
            },
        })),
    )
}
