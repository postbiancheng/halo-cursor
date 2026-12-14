//! Cursor API helpers: headers, JSON Connect unary, token expiry.

use super::config;
use agent2api_wasm_sdk::{self as sdk, http, json, Error, Result, Value};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use sha2::{Digest, Sha256};

pub const API: &str = "https://api2.cursor.sh";
pub const WEBSITE: &str = "https://cursor.com";
const DAY_MS: i64 = 86_400_000;
const OAUTH_HORIZON_MS: i64 = 90 * DAY_MS;
const API_KEY_HORIZON_MS: i64 = DAY_MS;
const OAUTH_FALLBACK_TTL_MS: i64 = 60 * DAY_MS;
const API_KEY_FALLBACK_TTL_MS: i64 = 30 * DAY_MS;

pub fn random_bytes(len: usize) -> Result<Vec<u8>> {
    let raw = sdk::host("random.bytes", json!({ "length": len }))?;
    let encoded = raw
        .as_str()
        .ok_or_else(|| Error::http(502, "随机数宿主接口返回无效"))?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| Error::http(502, "随机数解码失败"))?;
    if bytes.len() != len {
        return Err(Error::http(502, "随机数宿主接口返回长度无效"));
    }
    Ok(bytes)
}

pub fn format_uuid(bytes: &[u8]) -> String {
    let h = hex::encode(bytes);
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

pub fn uuid_v4() -> Result<String> {
    let mut bytes = random_bytes(16)?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(format_uuid(&bytes))
}

pub fn base64url(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn sha256_b64url(input: &[u8]) -> String {
    base64url(&Sha256::digest(input))
}

/// An unverified expiry hint only schedules local expiry. An upstream 401
/// takes precedence even if the token claims to be valid for longer.
fn jwt_exp_hint_ms(token: &str, horizon_ms: i64) -> Option<i64> {
    let payload = token.split('.').nth(1)?;
    let decoded = URL_SAFE_NO_PAD.decode(payload).ok()?;
    let claims: Value = serde_json::from_slice(&decoded).ok()?;
    let exp = claims["exp"].as_i64()?;
    let now = sdk::now();
    let expires = exp.saturating_mul(1000);
    Some(expires.min(now.saturating_add(horizon_ms)))
}

// Browser credentials require manual login, so the daily API-key renewal
// schedule would unnecessarily interrupt long-lived sessions.
pub fn oauth_expiry_ms(access: &str) -> i64 {
    jwt_exp_hint_ms(access, OAUTH_HORIZON_MS)
        .unwrap_or_else(|| sdk::now().saturating_add(OAUTH_FALLBACK_TTL_MS))
}

pub fn headers(token: Option<&str>) -> Result<Value> {
    let version = config::client_version()?;
    let mut map = json!({
        "Content-Type": "application/json",
        "Connect-Protocol-Version": "1",
        "x-cursor-client-version": version,
        "x-cursor-client-type": "cli",
        "x-ghost-mode": "true",
        "Accept": "application/json",
    });
    if let Some(tok) = token.filter(|t| !t.is_empty()) {
        map["Authorization"] = json!(format!("Bearer {tok}"));
    }
    if let Some(team) = config::team_id()? {
        map["x-cursor-team-id"] = json!(team);
    }
    Ok(map)
}

pub fn unary(path: &str, token: &str, body: Value) -> Result<Value> {
    unary_timeout(path, token, body, 15_000)
}

pub fn unary_timeout(path: &str, token: &str, body: Value, timeout_ms: u64) -> Result<Value> {
    let url = format!("{API}/{path}");
    let response =
        http::open_timeout("POST", &url, headers(Some(token))?, Some(&body), timeout_ms)?;
    let status = response.status;
    if !(200..300).contains(&status) {
        let text = String::from_utf8_lossy(&response.bytes(1 << 20)?).into_owned();
        return Err(Error::http(
            status,
            format!(
                "Cursor {path} 失败：{}",
                text.chars().take(240).collect::<String>()
            ),
        ));
    }
    response.json()
}

pub(crate) const EMPTY_READ_INITIAL_MS: u64 = 50;
const EMPTY_READ_MAX_MS: u64 = 1_000;

pub(crate) fn back_off_empty_read(delay: &mut u64) -> Result<()> {
    sdk::sleep(*delay)?;
    *delay = (*delay * 2).min(EMPTY_READ_MAX_MS);
    Ok(())
}

pub(crate) fn read_response_bytes(
    mut response: http::Response,
    limit: usize,
    deadline: i64,
) -> Result<Vec<u8>> {
    let mut output = Vec::new();
    let mut delay = EMPTY_READ_INITIAL_MS;
    while let Some(chunk) = response.read()? {
        if chunk.is_empty() {
            let remaining = deadline.saturating_sub(sdk::now());
            if remaining <= 0 {
                return Err(Error::http(504, "等待 Cursor HTTP 响应正文超时"));
            }
            delay = delay.min(remaining as u64);
            back_off_empty_read(&mut delay)?;
        } else {
            if output.len().saturating_add(chunk.len()) > limit {
                return Err(Error::new("上游回应超过大小限制"));
            }
            output.extend_from_slice(&chunk);
            delay = EMPTY_READ_INITIAL_MS;
        }
    }
    Ok(output)
}

pub fn get_me(token: &str) -> Result<Value> {
    unary("aiserver.v1.DashboardService/GetMe", token, json!({}))
}

pub fn get_plan(token: &str) -> Option<Value> {
    unary("aiserver.v1.DashboardService/GetPlanInfo", token, json!({})).ok()
}

/// Soft-fail unary: None on transport/HTTP/parse errors (usage extras).
pub fn unary_optional(path: &str, token: &str, body: Value) -> Option<Value> {
    unary(path, token, body).ok()
}

fn encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'!'
            | b'~'
            | b'*'
            | b'\''
            | b'('
            | b')' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// WorkOS dashboard user id from a CLI JWT (`sub` last `|` segment).
pub fn session_user_id(token: &str) -> Option<String> {
    let payload = token.split('.').nth(1)?;
    let decoded = URL_SAFE_NO_PAD.decode(payload).ok()?;
    let claims: Value = serde_json::from_slice(&decoded).ok()?;
    let sub = claims.get("sub")?.as_str()?;
    let user = sub.split('|').rfind(|s| !s.is_empty())?;
    if user.is_empty()
        || !user
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return None;
    }
    Some(user.to_string())
}

/// Grok Bot / Sand allowance (website dashboard cookie session). Soft-fail.
pub fn sand_usage_status(token: &str) -> Option<Value> {
    let user = session_user_id(token)?;
    let cookie = format!(
        "WorkosCursorSessionToken={}",
        encode_uri_component(&format!("{user}::{token}"))
    );
    let url = format!("{WEBSITE}/api/dashboard/get-sand-usage-status");
    let response = http::open_timeout(
        "POST",
        &url,
        json!({
            "Content-Type": "application/json",
            "Accept": "application/json",
            "Origin": WEBSITE,
            "Cookie": cookie,
        }),
        Some(&json!({})),
        5_000,
    )
    .ok()?;
    if !(200..300).contains(&response.status) {
        return None;
    }
    response.json().ok()
}

pub fn exchange_api_key(api_key: &str) -> Result<(String, i64)> {
    let url = format!("{API}/auth/exchange_user_api_key");
    let version = config::client_version()?;
    let response = http::open_timeout(
        "POST",
        &url,
        json!({
            "Content-Type": "application/json",
            "Authorization": format!("Bearer {api_key}"),
            "x-cursor-client-version": version,
            "x-cursor-client-type": "cli",
            "Accept": "application/json",
        }),
        Some(&json!({})),
        15_000,
    )?;
    if !(200..300).contains(&response.status) {
        return Err(Error::http(
            if response.status >= 500 {
                502
            } else {
                response.status
            },
            "Cursor 未接受此 API Key",
        ));
    }
    let body = response.json()?;
    let access = body["accessToken"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::http(401, "Cursor 未返回 access token"))?
        .to_string();
    let expires = jwt_exp_hint_ms(&access, API_KEY_HORIZON_MS)
        .unwrap_or_else(|| sdk::now().saturating_add(API_KEY_FALLBACK_TTL_MS));
    Ok((access, expires))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jwt(claims: Value) -> String {
        let header = base64url(br#"{"alg":"HS256","typ":"JWT"}"#);
        let payload = base64url(serde_json::to_string(&claims).unwrap().as_bytes());
        format!("{header}.{payload}.signature")
    }

    #[test]
    fn long_lived_browser_tokens_keep_their_expiry_while_api_keys_renew_daily() {
        let now = sdk::now();
        let exp = (now + 50 * DAY_MS) / 1000;
        let token = jwt(json!({"exp": exp}));
        assert_eq!(oauth_expiry_ms(&token), exp * 1000);
        assert_eq!(
            jwt_exp_hint_ms(&token, API_KEY_HORIZON_MS),
            Some(now + DAY_MS)
        );
    }

    #[test]
    fn browser_expiry_is_bounded_even_if_exp_overflows_milliseconds() {
        let token = jwt(json!({"exp": i64::MAX}));
        assert_eq!(oauth_expiry_ms(&token), sdk::now() + 90 * DAY_MS);
    }

    #[test]
    fn an_already_expired_claim_is_not_pushed_into_the_future() {
        for exp in [-1, 0, 3600] {
            let token = jwt(json!({"exp": exp}));
            assert_eq!(oauth_expiry_ms(&token), exp * 1000);
            assert_eq!(
                jwt_exp_hint_ms(&token, API_KEY_HORIZON_MS),
                Some(exp * 1000)
            );
        }
    }

    #[test]
    fn a_token_without_a_usable_payload_yields_no_hint() {
        for token in ["not-a-jwt", "a.b.c", &jwt(json!({"sub": "user"}))] {
            assert_eq!(jwt_exp_hint_ms(token, API_KEY_HORIZON_MS), None);
            assert_eq!(oauth_expiry_ms(token), sdk::now() + 60 * DAY_MS);
        }
    }
}
