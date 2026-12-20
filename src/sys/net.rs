use crate::host::SharedAppState;
use crate::sys::{required_str, SysResult};
#[cfg(feature = "net-reqwest")]
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
#[cfg(feature = "net-reqwest")]
use reqwest::Method;
use serde_json::{json, Value};
use std::sync::{Arc, RwLock};
#[cfg(feature = "net-reqwest")]
use std::time::Duration;
use url::Url;

const DEFAULT_TIMEOUT_MS: u64 = 20_000;
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

#[cfg(feature = "net-reqwest")]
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

    let mut resp = req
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
    if let Some(cl) = resp.content_length() {
        if cl as usize > MAX_BODY_BYTES {
            return Err(("TOO_LARGE", "response body exceeds 8MB limit".into()));
        }
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| ("NET_ERROR", e.to_string()))? {
        if bytes.len().saturating_add(chunk.len()) > MAX_BODY_BYTES {
            return Err(("TOO_LARGE", "response body exceeds 8MB limit".into()));
        }
        bytes.extend_from_slice(&chunk);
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

/// Zero-bloat standalone runtime HTTP bridge using system `curl` with manual redirect loop
/// so every hop is re-validated against `PermissionPolicy::check_net_host` (no rustls bloat).
#[cfg(not(feature = "net-reqwest"))]
pub async fn handle(state: &Arc<RwLock<SharedAppState>>, method: &str, params: &Value) -> SysResult {
    if method != "net.fetch" {
        return Err(("UNKNOWN_METHOD", format!("unknown net method '{method}'")));
    }
    let raw_url = required_str(params, "url")?;
    let mut current_url = Url::parse(raw_url)
        .map_err(|e| ("INVALID_PARAMS", format!("invalid URL '{raw_url}': {e}")))?;

    let policy = {
        let guard = state
            .read()
            .map_err(|_| ("INTERNAL", "state lock poisoned".into()))?;
        guard.policy.clone()
    };

    let http_method = params
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("GET")
        .to_ascii_uppercase();
    if !http_method.chars().all(|c| c.is_ascii_uppercase()) || http_method.is_empty() {
        return Err(("INVALID_PARAMS", format!("invalid HTTP method '{http_method}'")));
    }

    let timeout_secs = (params
        .get("timeoutMs")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_TIMEOUT_MS)
        .clamp(500, 60_000) as f64)
        / 1000.0;

    let mut header_args: Vec<String> = Vec::new();
    if let Some(obj) = params.get("headers").and_then(Value::as_object) {
        for (k, v) in obj {
            if let Some(val_str) = v.as_str() {
                if k.contains('\r') || k.contains('\n') || val_str.contains('\r') || val_str.contains('\n') {
                    return Err(("INVALID_PARAMS", "header contains CRLF".into()));
                }
                header_args.push(format!("{k}: {val_str}"));
            }
        }
    }
    let req_body = params.get("body").and_then(Value::as_str).map(String::from);

    let curl_bin = if cfg!(target_os = "macos") { "/usr/bin/curl" } else { "curl" };
    let mut method_now = http_method;
    let mut body_now = req_body;

    for hop in 0..=8 {
        if !matches!(current_url.scheme(), "http" | "https") {
            return Err(("PERMISSION_DENIED", "only http/https schemes are allowed".into()));
        }
        let host = current_url
            .host_str()
            .ok_or(("INVALID_PARAMS", "URL missing host".into()))?;
        policy
            .check_net_host(host)
            .map_err(|e| ("PERMISSION_DENIED", e.to_string()))?;

        let mut cmd = tokio::process::Command::new(curl_bin);
        cmd.args([
            "--silent",
            "--show-error",
            "--include",
            "--max-redirs",
            "0",
            "--max-filesize",
            &MAX_BODY_BYTES.to_string(),
        ])
        .args(["--max-time", &format!("{timeout_secs:.2}")])
        .args(["-X", &method_now]);
        for h in &header_args {
            cmd.args(["-H", h]);
        }
        if body_now.is_some() {
            // Pass request body via stdin pipe rather than argv (avoids ps leaks and E2BIG limits).
            cmd.args(["--data-binary", "@-"]);
            cmd.stdin(std::process::Stdio::piped());
        } else {
            cmd.stdin(std::process::Stdio::null());
        }
        cmd.stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        #[cfg(target_os = "windows")]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        cmd.arg("--").arg(current_url.as_str());

        let mut child = cmd
            .spawn()
            .map_err(|e| ("NET_ERROR", format!("failed to run system curl: {e}")))?;

        if let Some(body_str) = body_now.clone() {
            if let Some(mut stdin) = child.stdin.take() {
                // Write stdin concurrently so large uploads never deadlock with early server responses.
                tokio::spawn(async move {
                    use tokio::io::AsyncWriteExt;
                    let _ = stdin.write_all(body_str.as_bytes()).await;
                    let _ = stdin.shutdown().await;
                });
            }
        }

        // Stream stdout with a hard cap (8MB body + 64KB header headroom) to prevent OOM.
        let mut stdout_buf = Vec::new();
        let max_capture = MAX_BODY_BYTES + 64 * 1024;
        if let Some(mut stdout) = child.stdout.take() {
            use tokio::io::AsyncReadExt;
            let mut chunk = [0u8; 8192];
            loop {
                let n = stdout
                    .read(&mut chunk)
                    .await
                    .map_err(|e| ("NET_ERROR", format!("curl read error: {e}")))?;
                if n == 0 {
                    break;
                }
                if stdout_buf.len().saturating_add(n) > max_capture {
                    let _ = child.kill().await;
                    return Err(("TOO_LARGE", "response body exceeds 8MB limit".into()));
                }
                stdout_buf.extend_from_slice(&chunk[..n]);
            }
        }
        let mut stderr_buf = Vec::new();
        if let Some(mut stderr) = child.stderr.take() {
            use tokio::io::AsyncReadExt;
            let _ = stderr.read_to_end(&mut stderr_buf).await;
        }
        let exit_status = child
            .wait()
            .await
            .map_err(|e| ("NET_ERROR", format!("curl wait error: {e}")))?;
        if !exit_status.success() {
            let err = String::from_utf8_lossy(&stderr_buf).trim().to_string();
            return Err(("NET_ERROR", if err.is_empty() { "HTTP request failed".into() } else { err }));
        }

        let (status, resp_headers, body_bytes) = parse_http_response(&stdout_buf)?;
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            if hop == 8 {
                return Err(("NET_ERROR", "too many redirects".into()));
            }
            if let Some(loc) = resp_headers.get("location").and_then(Value::as_str) {
                current_url = current_url
                    .join(loc)
                    .map_err(|e| ("NET_ERROR", format!("invalid redirect '{loc}': {e}")))?;
                if matches!(status, 301..=303) {
                    method_now = "GET".into();
                    body_now = None;
                }
                continue;
            }
        }
        if body_bytes.len() > MAX_BODY_BYTES {
            return Err(("TOO_LARGE", "response body exceeds 8MB limit".into()));
        }
        return Ok(json!({
            "status": status,
            "ok": (200..300).contains(&status),
            "url": current_url.to_string(),
            "headers": resp_headers,
            "body": String::from_utf8_lossy(body_bytes),
        }));
    }
    Err(("NET_ERROR", "too many redirects".into()))
}

#[cfg(not(feature = "net-reqwest"))]
type ParsedHttpResponse<'a> = (u16, serde_json::Map<String, Value>, &'a [u8]);

#[cfg(not(feature = "net-reqwest"))]
fn parse_http_response(raw: &[u8]) -> Result<ParsedHttpResponse<'_>, (&'static str, String)> {
    let mut slice = raw;
    loop {
        let sep = slice
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or(("NET_ERROR", "malformed HTTP response".into()))?;
        let head = String::from_utf8_lossy(&slice[..sep]);
        let rest = &slice[sep + 4..];
        let mut lines = head.lines();
        let status_line = lines.next().unwrap_or("");
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        if status == 100 || status_line.to_ascii_uppercase().contains("CONNECTION ESTABLISHED") {
            slice = rest;
            continue;
        }
        let mut headers = serde_json::Map::new();
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), Value::String(v.trim().to_string()));
            }
        }
        return Ok((status, headers, rest));
    }
}

#[cfg(all(test, not(feature = "net-reqwest")))]
mod standalone_net_tests {
    use super::*;

    #[test]
    fn parses_http_response_and_skips_100_continue() {
        let raw = b"HTTP/1.1 100 Continue\r\n\r\nHTTP/2 200 \r\nContent-Type: application/json\r\nX-Test: ok\r\n\r\n{\"hi\":1}";
        let (status, headers, body) = parse_http_response(raw).unwrap();
        assert_eq!(status, 200);
        assert_eq!(headers["content-type"], "application/json");
        assert_eq!(headers["x-test"], "ok");
        assert_eq!(body, b"{\"hi\":1}");
    }
}
