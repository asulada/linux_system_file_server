//! 最小 HTTP/1.1 服务端：请求解析 + 响应写出。
//!
//! 只用 std。Gin 的默认行为要复刻的两点是：
//! - 响应恒为 `HTTP/1.1 200`（业务状态在 body 的 `status` 字段里），只有鉴权失败是裸 401；
//! - 允许 keep-alive，一个连接上串行处理多个请求。

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpStream;

use super::log;

/// 请求体上限（Go 侧 Gin 默认 32MB，这里给 8MB 够用，超了直接 413）。
const MAX_BODY: usize = 8 * 1024 * 1024;

pub struct Request {
    pub method: String,
    /// 已去掉 query 的路径，例如 `/filess/search`
    pub path: String,
    pub query: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// 解析 JSON body；空 body 返回 `Value::Null`。
    pub fn json(&self) -> Option<serde_json::Value> {
        if self.body.is_empty() {
            return Some(serde_json::Value::Null);
        }
        serde_json::from_slice(&self.body).ok()
    }

    pub fn wants_keep_alive(&self) -> bool {
        match self.header("connection") {
            Some(v) if v.eq_ignore_ascii_case("close") => false,
            _ => true,
        }
    }
}

/// 读一个请求；连接正常关闭时返回 `Ok(None)`。
pub fn read_request(
    reader: &mut BufReader<TcpStream>,
    max_body: usize,
) -> io::Result<Option<Request>> {
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    let mut parts = line.trim_end().split(' ');
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("/").to_string();
    if method.is_empty() {
        return Ok(None);
    }

    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (target, String::new()),
    };

    let mut headers = Vec::new();
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h)? == 0 {
            return Ok(None);
        }
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }

    let mut req = Request {
        method,
        path,
        query,
        headers,
        body: Vec::new(),
    };

    let len: usize = req
        .header("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    if len > max_body {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "body too large"));
    }
    if len > 0 {
        let mut buf = vec![0u8; len];
        reader.read_exact(&mut buf)?;
        req.body = buf;
    }
    Ok(Some(req))
}

pub fn status_text(code: u16) -> &'static str {
    match code {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "OK",
    }
}

/// 写一个响应。`keep_alive` 决定是否带 `Connection: keep-alive`。
pub fn write_response(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
    keep_alive: bool,
) -> io::Result<()> {
    log::note_http(status, body);
    let mut head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n",
        status_text(status),
        body.len()
    );
    head.push_str(if keep_alive {
        "Connection: keep-alive\r\n"
    } else {
        "Connection: close\r\n"
    });
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

/// 裸 401（对齐 `main/main.go:137 BasicAuthMiddleware` 的 `AbortWithStatus`）。
pub fn write_unauthorized(stream: &mut TcpStream, keep_alive: bool) -> io::Result<()> {
    write_response(stream, 401, "text/plain", b"", keep_alive)
}
