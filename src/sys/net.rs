use crate::host::{HostEvent, SharedAppState};
use crate::sys::{required_str, SysResult};
#[cfg(feature = "net-reqwest")]
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
#[cfg(feature = "net-reqwest")]
use reqwest::Method;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
#[cfg(feature = "net-reqwest")]
use std::time::Duration;
use tao::event_loop::EventLoopProxy;
use tokio::sync::{oneshot, Mutex};
use url::Url;

const DEFAULT_TIMEOUT_MS: u64 = 20_000;
const DEFAULT_STREAM_TIMEOUT_MS: u64 = 300_000;
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
const MAX_STREAM_BYTES: usize = 64 * 1024 * 1024;
const MAX_ACTIVE_STREAMS: usize = 32;

type StreamAbortMap = Arc<Mutex<HashMap<String, oneshot::Sender<()>>>>;

static STREAMS: OnceLock<StreamAbortMap> = OnceLock::new();
static NEXT_STREAM_ID: AtomicU64 = AtomicU64::new(1);

fn stream_registry() -> &'static StreamAbortMap {
    STREAMS.get_or_init(|| Arc::new(Mutex::new(HashMap::new())))
}

pub fn abort_all_blocking() {
    if let Some(reg) = STREAMS.get() {
        if let Ok(mut map) = reg.try_lock() {
            for (_, tx) in map.drain() {
                let _ = tx.send(());
            }
        }
    }
}

pub async fn handle(
    state: &Arc<RwLock<SharedAppState>>,
    proxy: &EventLoopProxy<HostEvent>,
    window_label: &str,
    method: &str,
    params: &Value,
) -> SysResult {
    match method {
        "net.fetch" => handle_fetch(state, params).await,
        "net.fetchStream" => handle_fetch_stream(state, proxy, window_label, params).await,
        "net.abortStream" => handle_abort_stream(params).await,
        "net.checkUpdate" => handle_check_update(state, params).await,
        _ => Err(("UNKNOWN_METHOD", format!("unknown net method '{method}'"))),
    }
}

async fn handle_abort_stream(params: &Value) -> SysResult {
    let id = required_str(params, "id")?;
    let tx = {
        let mut reg = stream_registry().lock().await;
        reg.remove(id)
    };
    let aborted = if let Some(sender) = tx {
        let _ = sender.send(());
        true
    } else {
        false
    };
    Ok(json!({ "ok": true, "aborted": aborted }))
}

async fn handle_check_update(state: &Arc<RwLock<SharedAppState>>, params: &Value) -> SysResult {
    let url = required_str(params, "url")?;
    let current_version = {
        let guard = state
            .read()
            .map_err(|_| ("INTERNAL", "state lock poisoned".into()))?;
        guard.manifest.version.clone()
    };
    let resp = handle_fetch(
        state,
        &json!({
            "url": url,
            "method": "GET",
            "timeoutMs": params.get("timeoutMs").and_then(Value::as_u64).unwrap_or(15_000),
            "headers": { "Accept": "application/json" }
        }),
    )
    .await?;
    if !resp.get("ok").and_then(Value::as_bool).unwrap_or(false) {
        let status = resp.get("status").and_then(Value::as_u64).unwrap_or(0);
        return Err((
            "NET_ERROR",
            format!("update manifest request failed with HTTP {status}"),
        ));
    }
    let body = resp.get("body").and_then(Value::as_str).unwrap_or("");
    let manifest: Value = serde_json::from_str(body).map_err(|e| {
        (
            "INVALID_RESPONSE",
            format!("update manifest is not valid JSON: {e}"),
        )
    })?;
    let latest_version = manifest
        .get("version")
        .and_then(Value::as_str)
        .ok_or((
            "INVALID_RESPONSE",
            "update manifest missing string 'version'".into(),
        ))?
        .trim()
        .to_string();

    let platform_key = current_platform_key();
    let plat_entry = manifest.get("platforms").and_then(|p| p.get(platform_key));
    let download_url = plat_entry
        .and_then(|p| p.get("url"))
        .and_then(Value::as_str)
        .or_else(|| manifest.get("url").and_then(Value::as_str))
        .map(String::from);
    let sha256 = plat_entry
        .and_then(|p| p.get("sha256"))
        .and_then(Value::as_str)
        .or_else(|| manifest.get("sha256").and_then(Value::as_str))
        .map(String::from);
    let notes = manifest
        .get("notes")
        .and_then(Value::as_str)
        .map(String::from);
    let pub_date = manifest
        .get("pub_date")
        .or_else(|| manifest.get("pubDate"))
        .and_then(Value::as_str)
        .map(String::from);
    let update_available = is_newer_semver(&latest_version, &current_version);

    Ok(json!({
        "updateAvailable": update_available,
        "currentVersion": current_version,
        "latestVersion": latest_version,
        "platform": platform_key,
        "url": download_url,
        "sha256": sha256,
        "notes": notes,
        "pubDate": pub_date,
    }))
}

fn current_platform_key() -> &'static str {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "macos-aarch64"
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        "macos-x86_64"
    } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        "windows-x86_64"
    } else if cfg!(all(target_os = "windows", target_arch = "aarch64")) {
        "windows-aarch64"
    } else {
        "unknown"
    }
}

pub fn is_newer_semver(candidate: &str, current: &str) -> bool {
    let parse = |raw: &str| -> (u64, u64, u64, String) {
        let trimmed = raw.trim().trim_start_matches(['v', 'V']);
        let (core, pre) = match trimmed.split_once('-') {
            Some((c, p)) => (c, p.to_string()),
            None => (trimmed, String::new()),
        };
        let core = core.split('+').next().unwrap_or(core);
        let mut parts = core.split('.');
        let maj = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        let min = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        let pat = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        (maj, min, pat, pre)
    };
    let (cmaj, cmin, cpat, cpre) = parse(candidate);
    let (bmaj, bmin, bpat, bpre) = parse(current);
    match (cmaj, cmin, cpat).cmp(&(bmaj, bmin, bpat)) {
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Less => false,
        std::cmp::Ordering::Equal => match (cpre.is_empty(), bpre.is_empty()) {
            (true, false) => true,  // stable > prerelease
            (false, true) => false, // prerelease < stable
            _ => cpre > bpre,
        },
    }
}

/// Decodes the longest valid UTF-8 prefix from `carry`, retaining at most 3 incomplete trailing bytes
/// for the next network packet so split multi-byte UTF-8 sequences (CJK/emoji) never corrupt.
fn drain_utf8_prefix(carry: &mut Vec<u8>) -> String {
    if carry.is_empty() {
        return String::new();
    }
    match std::str::from_utf8(carry) {
        Ok(s) => {
            let out = s.to_string();
            carry.clear();
            out
        }
        Err(err) => {
            let valid_up_to = err.valid_up_to();
            let mut out = String::new();
            if valid_up_to > 0 {
                out.push_str(std::str::from_utf8(&carry[..valid_up_to]).unwrap_or(""));
                carry.drain(..valid_up_to);
            }
            // If error_len is Some(n), it is an actually invalid byte sequence rather than
            // an incomplete multi-byte tail — replace those bytes so we never stall.
            if let Some(bad_len) = err.error_len() {
                out.push('\u{FFFD}');
                let drop_n = bad_len.min(carry.len());
                carry.drain(..drop_n);
                out.push_str(&drain_utf8_prefix(carry));
            }
            out
        }
    }
}

fn dispatch_net_stream_event(
    proxy: &EventLoopProxy<HostEvent>,
    window_label: &str,
    payload: Value,
) {
    let serialized = serde_json::to_string(&payload)
        .unwrap_or_else(|_| "null".into())
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    let script = format!(
        "window.__pottoInternal && window.__pottoInternal.dispatchNetStream({serialized});"
    );
    let _ = proxy.send_event(HostEvent::EvalScript {
        label: Some(window_label.to_string()),
        script,
    });
}

fn allocate_stream_id(params: &Value) -> String {
    params
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= 64)
        .map(String::from)
        .unwrap_or_else(|| format!("ns_{}", NEXT_STREAM_ID.fetch_add(1, Ordering::Relaxed)))
}

#[cfg(feature = "net-reqwest")]
fn build_reqwest_client_and_request(
    state: &Arc<RwLock<SharedAppState>>,
    params: &Value,
    default_timeout_ms: u64,
    max_timeout_ms: u64,
) -> Result<reqwest::RequestBuilder, (&'static str, String)> {
    let raw_url = required_str(params, "url")?;
    let parsed = Url::parse(raw_url)
        .map_err(|e| ("INVALID_PARAMS", format!("invalid URL '{raw_url}': {e}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err((
            "PERMISSION_DENIED",
            "only http/https schemes are allowed".into(),
        ));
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
        .unwrap_or(default_timeout_ms)
        .clamp(500, max_timeout_ms);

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
    Ok(req)
}

#[cfg(feature = "net-reqwest")]
async fn handle_fetch(state: &Arc<RwLock<SharedAppState>>, params: &Value) -> SysResult {
    let req = build_reqwest_client_and_request(state, params, DEFAULT_TIMEOUT_MS, 60_000)?;
    let mut resp = req.send().await.map_err(|e| ("NET_ERROR", e.to_string()))?;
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
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| ("NET_ERROR", e.to_string()))?
    {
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

#[cfg(feature = "net-reqwest")]
async fn handle_fetch_stream(
    state: &Arc<RwLock<SharedAppState>>,
    proxy: &EventLoopProxy<HostEvent>,
    window_label: &str,
    params: &Value,
) -> SysResult {
    {
        let reg = stream_registry().lock().await;
        if reg.len() >= MAX_ACTIVE_STREAMS {
            return Err((
                "LIMIT_EXCEEDED",
                format!("maximum concurrent HTTP streams ({MAX_ACTIVE_STREAMS}) reached"),
            ));
        }
    }

    let req = build_reqwest_client_and_request(state, params, DEFAULT_STREAM_TIMEOUT_MS, 600_000)?;
    let mut resp = req.send().await.map_err(|e| ("NET_ERROR", e.to_string()))?;
    let status = resp.status().as_u16();
    let ok = (200..300).contains(&status);
    let final_url = resp.url().to_string();
    let mut resp_headers = serde_json::Map::new();
    for (k, v) in resp.headers() {
        if let Ok(s) = v.to_str() {
            resp_headers.insert(k.to_string(), Value::String(s.to_string()));
        }
    }

    let id = allocate_stream_id(params);
    let (abort_tx, mut abort_rx) = oneshot::channel::<()>();
    {
        let mut reg = stream_registry().lock().await;
        reg.insert(id.clone(), abort_tx);
    }

    let stream_id = id.clone();
    let proxy_bg = proxy.clone();
    let label_bg = window_label.to_string();
    tokio::spawn(async move {
        let mut total_bytes = 0usize;
        let mut carry: Vec<u8> = Vec::new();
        loop {
            tokio::select! {
                _ = &mut abort_rx => {
                    dispatch_net_stream_event(
                        &proxy_bg,
                        &label_bg,
                        json!({ "id": stream_id, "type": "error", "code": "ABORTED", "message": "stream aborted" }),
                    );
                    break;
                }
                next = resp.chunk() => {
                    match next {
                        Ok(Some(chunk)) => {
                            total_bytes = total_bytes.saturating_add(chunk.len());
                            if total_bytes > MAX_STREAM_BYTES {
                                dispatch_net_stream_event(
                                    &proxy_bg,
                                    &label_bg,
                                    json!({ "id": stream_id, "type": "error", "code": "TOO_LARGE", "message": "stream exceeded 64MB limit" }),
                                );
                                break;
                            }
                            carry.extend_from_slice(&chunk);
                            let text = drain_utf8_prefix(&mut carry);
                            if !text.is_empty() {
                                dispatch_net_stream_event(
                                    &proxy_bg,
                                    &label_bg,
                                    json!({ "id": stream_id, "type": "chunk", "data": text }),
                                );
                            }
                        }
                        Ok(None) => {
                            if !carry.is_empty() {
                                let tail = String::from_utf8_lossy(&carry).into_owned();
                                if !tail.is_empty() {
                                    dispatch_net_stream_event(
                                        &proxy_bg,
                                        &label_bg,
                                        json!({ "id": stream_id, "type": "chunk", "data": tail }),
                                    );
                                }
                            }
                            dispatch_net_stream_event(
                                &proxy_bg,
                                &label_bg,
                                json!({ "id": stream_id, "type": "end", "totalBytes": total_bytes }),
                            );
                            break;
                        }
                        Err(e) => {
                            dispatch_net_stream_event(
                                &proxy_bg,
                                &label_bg,
                                json!({ "id": stream_id, "type": "error", "code": "NET_ERROR", "message": e.to_string() }),
                            );
                            break;
                        }
                    }
                }
            }
        }
        let mut reg = stream_registry().lock().await;
        reg.remove(&stream_id);
    });

    Ok(json!({
        "id": id,
        "status": status,
        "ok": ok,
        "url": final_url,
        "headers": resp_headers,
    }))
}

/// Zero-bloat standalone runtime HTTP bridge using system `curl` with manual redirect loop
/// so every hop is re-validated against `PermissionPolicy::check_net_host` (no rustls bloat).
#[cfg(not(feature = "net-reqwest"))]
async fn handle_fetch(state: &Arc<RwLock<SharedAppState>>, params: &Value) -> SysResult {
    let (mut current_url, policy, method_init, timeout_secs, header_args, body_init) =
        parse_curl_params(state, params, DEFAULT_TIMEOUT_MS, 60_000)?;

    let curl_bin = if cfg!(target_os = "macos") {
        "/usr/bin/curl"
    } else {
        "curl"
    };
    let mut method_now = method_init;
    let mut body_now = body_init;

    for hop in 0..=8 {
        validate_url_host(&current_url, &policy)?;
        let mut child = spawn_curl_request(
            curl_bin,
            &current_url,
            &method_now,
            timeout_secs,
            &header_args,
            body_now.clone(),
            false,
        )?;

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
            return Err((
                "NET_ERROR",
                if err.is_empty() {
                    "HTTP request failed".into()
                } else {
                    err
                },
            ));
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
async fn handle_fetch_stream(
    state: &Arc<RwLock<SharedAppState>>,
    proxy: &EventLoopProxy<HostEvent>,
    window_label: &str,
    params: &Value,
) -> SysResult {
    {
        let reg = stream_registry().lock().await;
        if reg.len() >= MAX_ACTIVE_STREAMS {
            return Err((
                "LIMIT_EXCEEDED",
                format!("maximum concurrent HTTP streams ({MAX_ACTIVE_STREAMS}) reached"),
            ));
        }
    }

    let (mut current_url, policy, method_init, timeout_secs, header_args, body_init) =
        parse_curl_params(state, params, DEFAULT_STREAM_TIMEOUT_MS, 600_000)?;
    let curl_bin = if cfg!(target_os = "macos") {
        "/usr/bin/curl"
    } else {
        "curl"
    };
    let mut method_now = method_init;
    let mut body_now = body_init;

    for hop in 0..=8 {
        validate_url_host(&current_url, &policy)?;
        let mut child = spawn_curl_request(
            curl_bin,
            &current_url,
            &method_now,
            timeout_secs,
            &header_args,
            body_now.clone(),
            true,
        )?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or(("INTERNAL", "curl missing stdout pipe".into()))?;
        let stderr_pipe = child.stderr.take();

        // Read incrementally until final HTTP response header block finishes (`\r\n\r\n`).
        use tokio::io::AsyncReadExt;
        let mut head_buf: Vec<u8> = Vec::with_capacity(2048);
        let mut tmp = [0u8; 4096];
        let parsed_head = loop {
            if let Some((status, headers, rest_offset)) = try_parse_http_head(&head_buf) {
                break Ok((status, headers, rest_offset));
            }
            if head_buf.len() > 64 * 1024 {
                let _ = child.kill().await;
                break Err(("NET_ERROR", "HTTP response headers exceeded 64KB".into()));
            }
            let n = stdout
                .read(&mut tmp)
                .await
                .map_err(|e| ("NET_ERROR", format!("curl header read error: {e}")))?;
            if n == 0 {
                let mut err_bytes = Vec::new();
                if let Some(mut se) = stderr_pipe {
                    let _ = se.read_to_end(&mut err_bytes).await;
                }
                let _ = child.wait().await;
                let msg = String::from_utf8_lossy(&err_bytes).trim().to_string();
                return Err((
                    "NET_ERROR",
                    if msg.is_empty() {
                        "HTTP stream closed before headers".into()
                    } else {
                        msg
                    },
                ));
            }
            head_buf.extend_from_slice(&tmp[..n]);
        }?;
        let (status, resp_headers, rest_offset) = parsed_head;
        let initial_body = head_buf[rest_offset..].to_vec();

        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            let _ = child.kill().await;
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

        let id = allocate_stream_id(params);
        let (abort_tx, mut abort_rx) = oneshot::channel::<()>();
        {
            let mut reg = stream_registry().lock().await;
            reg.insert(id.clone(), abort_tx);
        }

        let stream_id = id.clone();
        let proxy_bg = proxy.clone();
        let label_bg = window_label.to_string();
        tokio::spawn(async move {
            let mut total_bytes = initial_body.len();
            let mut carry = initial_body;
            let first_text = drain_utf8_prefix(&mut carry);
            if !first_text.is_empty() {
                dispatch_net_stream_event(
                    &proxy_bg,
                    &label_bg,
                    json!({ "id": stream_id, "type": "chunk", "data": first_text }),
                );
            }
            let mut buf = [0u8; 4096];
            loop {
                tokio::select! {
                    _ = &mut abort_rx => {
                        let _ = child.kill().await;
                        dispatch_net_stream_event(
                            &proxy_bg,
                            &label_bg,
                            json!({ "id": stream_id, "type": "error", "code": "ABORTED", "message": "stream aborted" }),
                        );
                        break;
                    }
                    read_res = stdout.read(&mut buf) => {
                        match read_res {
                            Ok(0) => {
                                if !carry.is_empty() {
                                    let tail = String::from_utf8_lossy(&carry).into_owned();
                                    if !tail.is_empty() {
                                        dispatch_net_stream_event(
                                            &proxy_bg,
                                            &label_bg,
                                            json!({ "id": stream_id, "type": "chunk", "data": tail }),
                                        );
                                    }
                                }
                                let _ = child.wait().await;
                                dispatch_net_stream_event(
                                    &proxy_bg,
                                    &label_bg,
                                    json!({ "id": stream_id, "type": "end", "totalBytes": total_bytes }),
                                );
                                break;
                            }
                            Ok(n) => {
                                total_bytes = total_bytes.saturating_add(n);
                                if total_bytes > MAX_STREAM_BYTES {
                                    let _ = child.kill().await;
                                    dispatch_net_stream_event(
                                        &proxy_bg,
                                        &label_bg,
                                        json!({ "id": stream_id, "type": "error", "code": "TOO_LARGE", "message": "stream exceeded 64MB limit" }),
                                    );
                                    break;
                                }
                                carry.extend_from_slice(&buf[..n]);
                                let text = drain_utf8_prefix(&mut carry);
                                if !text.is_empty() {
                                    dispatch_net_stream_event(
                                        &proxy_bg,
                                        &label_bg,
                                        json!({ "id": stream_id, "type": "chunk", "data": text }),
                                    );
                                }
                            }
                            Err(e) => {
                                let _ = child.kill().await;
                                dispatch_net_stream_event(
                                    &proxy_bg,
                                    &label_bg,
                                    json!({ "id": stream_id, "type": "error", "code": "NET_ERROR", "message": e.to_string() }),
                                );
                                break;
                            }
                        }
                    }
                }
            }
            let mut reg = stream_registry().lock().await;
            reg.remove(&stream_id);
        });

        return Ok(json!({
            "id": id,
            "status": status,
            "ok": (200..300).contains(&status),
            "url": current_url.to_string(),
            "headers": resp_headers,
        }));
    }
    Err(("NET_ERROR", "too many redirects".into()))
}

#[cfg(not(feature = "net-reqwest"))]
type ParsedCurlParams = (
    Url,
    crate::core::policy::PermissionPolicy,
    String,
    f64,
    Vec<String>,
    Option<String>,
);

#[cfg(not(feature = "net-reqwest"))]
fn parse_curl_params(
    state: &Arc<RwLock<SharedAppState>>,
    params: &Value,
    default_timeout_ms: u64,
    max_timeout_ms: u64,
) -> Result<ParsedCurlParams, (&'static str, String)> {
    let raw_url = required_str(params, "url")?;
    let current_url = Url::parse(raw_url)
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
        return Err((
            "INVALID_PARAMS",
            format!("invalid HTTP method '{http_method}'"),
        ));
    }

    let timeout_secs = (params
        .get("timeoutMs")
        .and_then(Value::as_u64)
        .unwrap_or(default_timeout_ms)
        .clamp(500, max_timeout_ms) as f64)
        / 1000.0;

    let mut header_args: Vec<String> = Vec::new();
    if let Some(obj) = params.get("headers").and_then(Value::as_object) {
        for (k, v) in obj {
            if let Some(val_str) = v.as_str() {
                if k.contains('\r')
                    || k.contains('\n')
                    || val_str.contains('\r')
                    || val_str.contains('\n')
                {
                    return Err(("INVALID_PARAMS", "header contains CRLF".into()));
                }
                header_args.push(format!("{k}: {val_str}"));
            }
        }
    }
    let req_body = params.get("body").and_then(Value::as_str).map(String::from);
    Ok((
        current_url,
        policy,
        http_method,
        timeout_secs,
        header_args,
        req_body,
    ))
}

#[cfg(not(feature = "net-reqwest"))]
fn validate_url_host(
    url: &Url,
    policy: &crate::core::policy::PermissionPolicy,
) -> Result<(), (&'static str, String)> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err((
            "PERMISSION_DENIED",
            "only http/https schemes are allowed".into(),
        ));
    }
    let host = url
        .host_str()
        .ok_or(("INVALID_PARAMS", "URL missing host".into()))?;
    policy
        .check_net_host(host)
        .map_err(|e| ("PERMISSION_DENIED", e.to_string()))
}

#[cfg(not(feature = "net-reqwest"))]
fn spawn_curl_request(
    curl_bin: &str,
    current_url: &Url,
    method_now: &str,
    timeout_secs: f64,
    header_args: &[String],
    body_now: Option<String>,
    no_buffer: bool,
) -> Result<tokio::process::Child, (&'static str, String)> {
    let mut cmd = tokio::process::Command::new(curl_bin);
    cmd.args(["--silent", "--show-error", "--include", "--max-redirs", "0"]);
    if no_buffer {
        cmd.arg("--no-buffer");
    } else {
        cmd.args(["--max-filesize", &MAX_BODY_BYTES.to_string()]);
    }
    cmd.args(["--max-time", &format!("{timeout_secs:.2}")])
        .args(["-X", method_now]);
    for h in header_args {
        cmd.args(["-H", h]);
    }
    if body_now.is_some() {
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

    if let Some(body_str) = body_now {
        if let Some(mut stdin) = child.stdin.take() {
            tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                let _ = stdin.write_all(body_str.as_bytes()).await;
                let _ = stdin.shutdown().await;
            });
        }
    }
    Ok(child)
}

#[cfg(not(feature = "net-reqwest"))]
type ParsedHttpResponse<'a> = (u16, serde_json::Map<String, Value>, &'a [u8]);

#[cfg(not(feature = "net-reqwest"))]
fn try_parse_http_head(raw: &[u8]) -> Option<(u16, serde_json::Map<String, Value>, usize)> {
    let mut offset = 0usize;
    loop {
        let slice = &raw[offset..];
        let sep = slice.windows(4).position(|w| w == b"\r\n\r\n")?;
        let head = String::from_utf8_lossy(&slice[..sep]);
        let next_offset = offset + sep + 4;
        let mut lines = head.lines();
        let status_line = lines.next().unwrap_or("");
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        if status == 100
            || status_line
                .to_ascii_uppercase()
                .contains("CONNECTION ESTABLISHED")
        {
            offset = next_offset;
            continue;
        }
        let mut headers = serde_json::Map::new();
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(
                    k.trim().to_ascii_lowercase(),
                    Value::String(v.trim().to_string()),
                );
            }
        }
        return Some((status, headers, next_offset));
    }
}

#[cfg(not(feature = "net-reqwest"))]
fn parse_http_response(raw: &[u8]) -> Result<ParsedHttpResponse<'_>, (&'static str, String)> {
    let (status, headers, rest_offset) =
        try_parse_http_head(raw).ok_or(("NET_ERROR", "malformed HTTP response".into()))?;
    Ok((status, headers, &raw[rest_offset..]))
}

#[cfg(test)]
mod net_unit_tests {
    use super::*;

    #[test]
    fn utf8_carry_handles_split_multibyte_cjk_chunks_cleanly() {
        let sample = "你好世界🚀";
        let bytes = sample.as_bytes();
        let mut carry = Vec::new();
        let mut assembled = String::new();
        // Feed 2 bytes at a time so every multi-byte char splits across packets
        for chunk in bytes.chunks(2) {
            carry.extend_from_slice(chunk);
            assembled.push_str(&drain_utf8_prefix(&mut carry));
        }
        assert!(carry.is_empty());
        assert_eq!(assembled, sample);
    }

    #[test]
    fn semver_comparison_handles_major_minor_patch_and_prerelease() {
        assert!(is_newer_semver("1.0.0", "0.9.9"));
        assert!(is_newer_semver("v0.8.1", "0.8.0"));
        assert!(is_newer_semver("1.0.0", "1.0.0-beta.1"));
        assert!(!is_newer_semver("1.0.0-beta.1", "1.0.0"));
        assert!(!is_newer_semver("0.8.0", "0.8.0"));
        assert!(!is_newer_semver("0.7.9", "0.8.0"));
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
