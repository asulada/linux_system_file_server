//! JWT（HS256）签发与校验，与 Go 侧 `auth/jwt_util.go` 完全互通。
//!
//! claims 与 Go 相同：`{"user_id":1,"iss":"swagger.vip","exp":<iat+24h>,"iat":<now>}`，
//! 密钥取配置里的 `jwtSecret`。请求头是 `token`（不是 `Authorization`）。

use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use base64::Engine as _;
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::time::{SystemTime, UNIX_EPOCH};

type HmacSha256 = Hmac<Sha256>;

pub const ISSUER: &str = "swagger.vip";
pub const TTL_SECS: u64 = 24 * 3600;

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn mac(secret: &[u8], input: &[u8]) -> Vec<u8> {
    let mut h = HmacSha256::new_from_slice(secret).expect("HMAC 接受任意长度密钥");
    h.update(input);
    h.finalize().into_bytes().to_vec()
}

/// 签发 token（user_id 固定为 1，与 Go 的 `GenerateToken(1)` 一致）。
pub fn sign(user_id: i64, secret: &[u8]) -> String {
    sign_ttl(user_id, secret, TTL_SECS)
}

pub fn sign_ttl(user_id: i64, secret: &[u8], ttl_secs: u64) -> String {
    let iat = now_secs();
    let header = r#"{"alg":"HS256","typ":"JWT"}"#;
    let payload = format!(
        r#"{{"user_id":{user_id},"iss":"{ISSUER}","exp":{},"iat":{iat}}}"#,
        iat + ttl_secs
    );
    let signing_input = format!("{}.{}", B64.encode(header), B64.encode(payload));
    let sig = mac(secret, signing_input.as_bytes());
    format!("{signing_input}.{}", B64.encode(sig))
}

/// 校验 token，返回 `user_id`。签名错误、格式错误、已过期都返回 `Err`。
pub fn verify(token: &str, secret: &[u8]) -> Result<i64, ()> {
    let mut it = token.split('.');
    let (h, p, s) = match (it.next(), it.next(), it.next(), it.next()) {
        (Some(h), Some(p), Some(s), None) => (h, p, s),
        _ => return Err(()),
    };
    let signing_input = format!("{h}.{p}");
    let expect = mac(secret, signing_input.as_bytes());
    let got = B64.decode(s).map_err(|_| ())?;
    // 长度不同直接失败；相同则按字节比较（伪造难度已由 HMAC 保证）
    if got.len() != expect.len() || got != expect {
        return Err(());
    }
    let body = B64.decode(p).map_err(|_| ())?;
    let v: serde_json::Value = serde_json::from_slice(&body).map_err(|_| ())?;
    let exp = v.get("exp").and_then(|x| x.as_u64()).unwrap_or(0);
    if exp != 0 && exp < now_secs() {
        return Err(());
    }
    v.get("user_id").and_then(|x| x.as_i64()).ok_or(())
}
