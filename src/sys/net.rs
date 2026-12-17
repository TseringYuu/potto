use crate::host::SharedAppState;
use crate::sys::{required_str, SysResult};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::Method;
use serde_json::{json, Value};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use url::Url;

const DEFAULT_TIMEOUT_MS: u64 = 20_000;
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

pub async fn handle(state: &Arc<RwLock<SharedAppState>>, method: &str, params: &Value) -> SysResult {
    if method != "net.fetch" {
        return Err(("UNKNOWN_METHOD", format!("unknown net method '{method}'")));
    }

    let raw_url = required_str(params, "url")?;
    let parsed = Url::parse(raw_url)
        .map_err(|e| ("INVALID_PARAMS", format!("invalid URL '{raw_url}': {e}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(("PERMISSION_DENIED", "only http/https schemes are allowed".into()));
    }
    let host = parsed
        .host_str()
        .ok_or(("INVALID_PARAMS", "URL missing host".into()))?;

    let policy_snapshot = {
        let guard = state
            .read()
            .map_err(|_| ("INTERNAL", "state lock poisoned".into()))?;
        guard
            .policy
            .check_net_host(host)
            .map_err(|e| ("PERMISSION_DENIED", e.to_string()))?;
        guard.policy.clone()
    };

    let http_method = params
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("GET")
        .parse::<Method>()
        .map_err(|e| ("INVALID_PARAMS", format!("invalid HTTP method: {e}")))?;

    let mut headers = HeaderMap::new();
    if let Some(obj) = params.get("headers").and_then(Value::as_object) {
        for (k, v) in obj {
            if let Some(val_str) = v.as_str() {
                let name = HeaderName::from_bytes(k.as_bytes())
                    .map_err(|e| ("INVALID_PARAMS", format!("bad header name '{k}': {e}")))?;
                let val = HeaderValue::from_str(val_str)
                    .map_err(|e| ("INVALID_PARAMS", format!("bad header value for '{k}': {e}")))?;
                headers.insert(name, val);
            }
        }
    }

    let timeout_ms = params
        .get("timeoutMs")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_TIMEOUT_MS)
        .clamp(500, 60_000);

    // Re-verify every redirect target host against PermissionPolicy (defeats open-redirect SSRF).
    let redirect_policy = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= 8 {
            return attempt.error("too many redirects");
        }
        let host_opt = attempt.url().host_str().map(str::to_string);
        match host_opt {
            Some(ref h) if policy_snapshot.check_net_host(h).is_ok() => attempt.follow(),
            Some(h) => attempt.error(format!("redirect to disallowed host '{h}'")),
            None => attempt.error("redirect URL missing host"),
        }
    });

    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(timeout_ms))
        .redirect(redirect_policy)
        .build()
        .map_err(|e| ("NET_ERROR", e.to_string()))?;

    let mut req = client.request(http_method, parsed).headers(headers);
    if let Some(body) = params.get("body").and_then(Value::as_str) {
        req = req.body(body.to_string());
    }

    let resp = req
        .send()
        .await
        .map_err(|e| ("NET_ERROR", e.to_string()))?;
    let status = resp.status().as_u16();
    let final_url = resp.url().to_string();
    let mut resp_headers = serde_json::Map::new();
    for (k, v) in resp.headers() {
        if let Ok(s) = v.to_str() {
            resp_headers.insert(k.to_string(), Value::String(s.to_string()));
        }
    }
    let bytes = resp.bytes().await.map_err(|e| ("NET_ERROR", e.to_string()))?;
    if bytes.len() > MAX_BODY_BYTES {
        return Err(("TOO_LARGE", "response body exceeds 8MB limit".into()));
    }
    let body = String::from_utf8_lossy(&bytes).into_owned();

    Ok(json!({
        "status": status,
        "ok": (200..300).contains(&status),
        "url": final_url,
        "headers": resp_headers,
        "body": body,
    }))
}
