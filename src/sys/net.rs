//! HTTP for `potto:sys` → `net`.
//!
//! `potto dev` sends requests with reqwest and packaged apps with the system's curl. Everything a
//! page can observe is decided here, once, so an app behaves the same after packaging: what a
//! request looks like, which hosts and redirects are allowed, size limits and streaming. A transport
//! only performs a single exchange.

#[cfg(not(feature = "net-reqwest"))]
mod system_proxy;
#[cfg(not(feature = "net-reqwest"))]
#[path = "net/via_curl.rs"]
mod transport;
#[cfg(feature = "net-reqwest")]
#[path = "net/via_reqwest.rs"]
mod transport;

use crate::core::policy::PermissionPolicy;
use crate::host::{HostEvent, SharedAppState};
use crate::sys::page::PageOwner;
use crate::sys::pty::Utf8StreamDecoder;
use crate::sys::{lock, required_str, SysError, SysResult};
use base64::Engine as _;
use http::header::{self, HeaderMap, HeaderName, HeaderValue};
use http::Method;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};
use tao::event_loop::EventLoopProxy;
use tokio::sync::oneshot;
use url::{Host, Url};

const DEFAULT_TIMEOUT_MS: u64 = 20_000;
const DEFAULT_STREAM_TIMEOUT_MS: u64 = 300_000;
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
const MAX_STREAM_BYTES: usize = 64 * 1024 * 1024;
const MAX_ACTIVE_STREAMS: usize = 32;
const MAX_REDIRECTS: usize = 8;
const USER_AGENT: &str = concat!("potto/", env!("CARGO_PKG_VERSION"));

/// The answer to one exchange. `body` is already decompressed, and `headers` describe it that way.
struct Response {
    status: u16,
    headers: HeaderMap,
    body: transport::Body,
}

impl Response {
    fn is_ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    fn header(&self, name: HeaderName) -> Option<String> {
        let value = self.headers.get(name)?;
        Some(String::from_utf8_lossy(value.as_bytes()).into_owned())
    }

    fn headers_json(&self) -> Value {
        self.headers
            .iter()
            .map(|(name, value)| {
                let text = String::from_utf8_lossy(value.as_bytes()).into_owned();
                (name.to_string(), Value::String(text))
            })
            .collect::<serde_json::Map<_, _>>()
            .into()
    }
}

/// A request in the form both transports send it.
#[derive(Debug, Clone)]
struct FetchRequest {
    url: Url,
    method: Method,
    headers: HeaderMap,
    body: Option<Vec<u8>>,
    timeout: Duration,
}

impl FetchRequest {
    fn parse(params: &Value, default_ms: u64, max_ms: u64) -> Result<Self, SysError> {
        let raw_url = required_str(params, "url")?;
        let url = Url::parse(raw_url)
            .map_err(|e| ("INVALID_PARAMS", format!("invalid URL '{raw_url}': {e}")))?;

        let raw_method = params
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("GET")
            .to_ascii_uppercase();
        let method = Method::from_bytes(raw_method.as_bytes()).map_err(|_| {
            (
                "INVALID_PARAMS",
                format!("invalid HTTP method '{raw_method}'"),
            )
        })?;

        let mut headers = HeaderMap::new();
        for (key, value) in params
            .get("headers")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            let Some(text) = value.as_str() else { continue };
            let name = HeaderName::from_bytes(key.as_bytes())
                .map_err(|e| ("INVALID_PARAMS", format!("bad header name '{key}': {e}")))?;
            let value = HeaderValue::from_bytes(text.as_bytes()).map_err(|e| {
                (
                    "INVALID_PARAMS",
                    format!("bad header value for '{key}': {e}"),
                )
            })?;
            headers.insert(name, value);
        }
        // Up to the transport: it knows the body's length and hands back decompressed text.
        for name in [
            header::CONTENT_LENGTH,
            header::TRANSFER_ENCODING,
            header::ACCEPT_ENCODING,
        ] {
            headers.remove(name);
        }
        headers
            .entry(header::USER_AGENT)
            .or_insert(HeaderValue::from_static(USER_AGENT));

        let mut body = params
            .get("body")
            .and_then(Value::as_str)
            .map(|text| text.as_bytes().to_vec());
        if method == Method::HEAD {
            body = None;
        } else if [Method::POST, Method::PUT, Method::PATCH].contains(&method) {
            // Announces `Content-Length: 0`; without it some servers answer 411.
            body.get_or_insert_default();
        }

        let timeout_ms = params
            .get("timeoutMs")
            .and_then(Value::as_u64)
            .unwrap_or(default_ms)
            .clamp(500, max_ms);

        let mut req = Self {
            url,
            method,
            headers,
            body,
            timeout: Duration::from_millis(timeout_ms),
        };
        req.take_credentials();
        Ok(req)
    }

    /// Turns `https://user:secret@host/` into an `Authorization` header, so the secret neither shows
    /// up in the reported URL nor follows a redirect to another host.
    fn take_credentials(&mut self) {
        if self.url.username().is_empty() && self.url.password().is_none() {
            return;
        }
        let decode = |part: &str| {
            percent_encoding::percent_decode_str(part)
                .decode_utf8_lossy()
                .into_owned()
        };
        let user = decode(self.url.username());
        let password = decode(self.url.password().unwrap_or_default());
        let _ = self.url.set_username("");
        let _ = self.url.set_password(None);

        let pair = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
        if let Ok(basic) = HeaderValue::from_str(&format!("Basic {pair}")) {
            self.headers.entry(header::AUTHORIZATION).or_insert(basic);
        }
    }

    fn check_allowed(&self, policy: &PermissionPolicy) -> Result<(), SysError> {
        if !matches!(self.url.scheme(), "http" | "https") {
            return Err((
                "PERMISSION_DENIED",
                "only http/https schemes are allowed".into(),
            ));
        }
        let host = self
            .url
            .host_str()
            .ok_or(("INVALID_PARAMS", "URL missing host".into()))?;
        policy
            .check_net_host(host)
            .map_err(|e| ("PERMISSION_DENIED", e.to_string()))
    }

    /// Moves on to a redirect target the way browsers do: secrets stay with the host they were meant
    /// for, and everything except 307 and 308 continues as a plain GET.
    fn follow(&mut self, status: u16, target: Url) {
        let same_host = target.host_str() == self.url.host_str()
            && target.port_or_known_default() == self.url.port_or_known_default();
        if !same_host {
            for name in [
                header::AUTHORIZATION,
                header::COOKIE,
                header::HOST,
                header::PROXY_AUTHORIZATION,
                header::WWW_AUTHENTICATE,
                HeaderName::from_static("cookie2"),
            ] {
                self.headers.remove(name);
            }
        }
        if matches!(status, 301..=303) {
            self.body = None;
            self.headers.remove(header::CONTENT_TYPE);
            self.headers.remove(header::CONTENT_ENCODING);
            if self.method != Method::HEAD {
                self.method = Method::GET;
            }
        }
        self.url = target;
        self.take_credentials();
    }

    /// Local servers are never reached through a proxy, as in a browser.
    fn is_loopback(&self) -> bool {
        match self.url.host() {
            Some(Host::Domain(name)) => name == "localhost" || name.ends_with(".localhost"),
            Some(Host::Ipv4(ip)) => ip.is_loopback(),
            Some(Host::Ipv6(ip)) => ip.is_loopback(),
            None => false,
        }
    }
}

fn redirect_target(from: &Url, resp: &Response) -> Result<Option<Url>, SysError> {
    if !matches!(resp.status, 301 | 302 | 303 | 307 | 308) {
        return Ok(None);
    }
    let Some(location) = resp.header(header::LOCATION) else {
        return Ok(None);
    };
    from.join(&location)
        .map(Some)
        .map_err(|e| ("NET_ERROR", format!("invalid redirect '{location}': {e}")))
}

/// Sends the request and follows redirects. Every hop is checked against the allowlist (an open
/// redirect must not reach other hosts) and all of them share one timeout.
async fn open(
    policy: &PermissionPolicy,
    mut req: FetchRequest,
) -> Result<(FetchRequest, Response), SysError> {
    let started = Instant::now();
    for _ in 0..=MAX_REDIRECTS {
        req.check_allowed(policy)?;
        let left = req.timeout.saturating_sub(started.elapsed());
        if left.is_zero() {
            let ms = req.timeout.as_millis();
            return Err(("NET_ERROR", format!("request timed out after {ms}ms")));
        }
        let resp = transport::send(&req, left).await?;
        let Some(target) = redirect_target(&req.url, &resp)? else {
            return Ok((req, resp));
        };
        req.follow(resp.status, target);
    }
    Err(("NET_ERROR", "too many redirects".into()))
}

pub async fn handle(
    state: &Arc<RwLock<SharedAppState>>,
    proxy: &EventLoopProxy<HostEvent>,
    owner: &PageOwner,
    method: &str,
    params: &Value,
) -> SysResult {
    match method {
        "net.fetch" => handle_fetch(state, params).await,
        "net.fetchStream" => handle_fetch_stream(state, proxy, owner, params).await,
        "net.abortStream" => handle_abort_stream(params),
        "net.checkUpdate" => handle_check_update(state, params).await,
        _ => Err(("UNKNOWN_METHOD", format!("unknown net method '{method}'"))),
    }
}

fn policy_snapshot(state: &Arc<RwLock<SharedAppState>>) -> Result<PermissionPolicy, SysError> {
    let guard = state
        .read()
        .map_err(|_| ("INTERNAL", "state lock poisoned".into()))?;
    Ok(guard.policy.clone())
}

async fn handle_fetch(state: &Arc<RwLock<SharedAppState>>, params: &Value) -> SysResult {
    let policy = policy_snapshot(state)?;
    fetch(
        &policy,
        FetchRequest::parse(params, DEFAULT_TIMEOUT_MS, 60_000)?,
    )
    .await
}

async fn fetch(policy: &PermissionPolicy, req: FetchRequest) -> SysResult {
    let (req, mut resp) = open(policy, req).await?;
    let too_large = || ("TOO_LARGE", "response body exceeds 8MB limit".to_string());

    // The answer to HEAD announces a length too, but no body follows.
    let announced = resp
        .header(header::CONTENT_LENGTH)
        .and_then(|len| len.parse::<usize>().ok());
    if req.method != Method::HEAD && announced.is_some_and(|len| len > MAX_BODY_BYTES) {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = resp.body.chunk().await? {
        if bytes.len().saturating_add(chunk.len()) > MAX_BODY_BYTES {
            return Err(too_large());
        }
        bytes.extend_from_slice(&chunk);
    }

    Ok(json!({
        "status": resp.status,
        "ok": resp.is_ok(),
        "url": req.url.as_str(),
        "headers": resp.headers_json(),
        "body": String::from_utf8_lossy(&bytes),
    }))
}

struct LiveStream {
    serial: u64,
    owner: PageOwner,
    /// Dropping this ends the stream.
    _abort: oneshot::Sender<()>,
}

static STREAMS: OnceLock<Mutex<HashMap<String, LiveStream>>> = OnceLock::new();
static NEXT_STREAM: AtomicU64 = AtomicU64::new(1);

fn stream_registry() -> &'static Mutex<HashMap<String, LiveStream>> {
    STREAMS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// A stream's place in the registry, held for as long as it runs.
struct StreamSlot {
    id: String,
    serial: u64,
}

impl StreamSlot {
    /// Taken before the request goes out, so the page can already abort while it is connecting.
    fn reserve(
        owner: &PageOwner,
        wanted_id: Option<&str>,
    ) -> Result<(Self, oneshot::Receiver<()>), SysError> {
        let serial = NEXT_STREAM.fetch_add(1, Ordering::Relaxed);
        let id = match wanted_id {
            Some(id) if !id.is_empty() && id.len() <= 64 => id.to_string(),
            _ => format!("ns_{serial}"),
        };
        let mut reg = lock(stream_registry());
        if !owner.is_live() {
            return Err(("CANCELLED", "the page that asked for this is gone".into()));
        }
        if reg.len() >= MAX_ACTIVE_STREAMS {
            return Err((
                "LIMIT_EXCEEDED",
                format!("maximum concurrent HTTP streams ({MAX_ACTIVE_STREAMS}) reached"),
            ));
        }
        if reg.contains_key(&id) {
            return Err((
                "INVALID_PARAMS",
                format!("HTTP stream '{id}' is already running"),
            ));
        }
        let (abort, aborted) = oneshot::channel();
        reg.insert(
            id.clone(),
            LiveStream {
                serial,
                owner: owner.clone(),
                _abort: abort,
            },
        );
        Ok((Self { id, serial }, aborted))
    }
}

impl Drop for StreamSlot {
    fn drop(&mut self) {
        let mut reg = lock(stream_registry());
        if reg.get(&self.id).is_some_and(|s| s.serial == self.serial) {
            reg.remove(&self.id);
        }
    }
}

async fn handle_fetch_stream(
    state: &Arc<RwLock<SharedAppState>>,
    proxy: &EventLoopProxy<HostEvent>,
    owner: &PageOwner,
    params: &Value,
) -> SysResult {
    let policy = policy_snapshot(state)?;
    let proxy = proxy.clone();
    let label = owner.label().to_string();
    start_stream(&policy, params, owner, move |event| {
        dispatch_net_stream_event(&proxy, &label, &event);
    })
    .await
}

async fn start_stream(
    policy: &PermissionPolicy,
    params: &Value,
    owner: &PageOwner,
    emit: impl Fn(Value) + Send + Sync + 'static,
) -> SysResult {
    let req = FetchRequest::parse(params, DEFAULT_STREAM_TIMEOUT_MS, 600_000)?;
    let wanted_id = params.get("id").and_then(Value::as_str);
    let (slot, mut aborted) = StreamSlot::reserve(owner, wanted_id)?;
    let (req, resp) = tokio::select! {
        biased;
        _ = &mut aborted => return Err(("ABORTED", "stream aborted".into())),
        opened = open(policy, req) => opened?,
    };
    let reply = json!({
        "id": slot.id,
        "status": resp.status,
        "ok": resp.is_ok(),
        "url": req.url.as_str(),
        "headers": resp.headers_json(),
    });
    tokio::spawn(relay_stream(slot, resp.body, aborted, emit));
    Ok(reply)
}

/// Forwards the body as text until it ends, breaks off or is aborted. Exactly one `end` or `error`
/// event follows the chunks.
async fn relay_stream(
    slot: StreamSlot,
    mut body: transport::Body,
    mut aborted: oneshot::Receiver<()>,
    emit: impl Fn(Value),
) {
    let mut total = 0usize;
    let mut decoder = Utf8StreamDecoder::new();
    let emit_text = |text: String| {
        if !text.is_empty() {
            emit(json!({ "id": slot.id, "type": "chunk", "data": text }));
        }
    };
    let outcome: Result<(), SysError> = loop {
        let next = tokio::select! {
            biased;
            _ = &mut aborted => break Err(("ABORTED", "stream aborted".into())),
            next = body.chunk() => next,
        };
        match next {
            Ok(Some(chunk)) => {
                total = total.saturating_add(chunk.len());
                if total > MAX_STREAM_BYTES {
                    break Err(("TOO_LARGE", "stream exceeded 64MB limit".into()));
                }
                emit_text(decoder.push(&chunk));
            }
            Ok(None) => {
                emit_text(decoder.flush());
                break Ok(());
            }
            Err(e) => break Err(e),
        }
    };
    emit(match outcome {
        Ok(()) => json!({ "id": slot.id, "type": "end", "totalBytes": total }),
        Err((code, message)) => {
            json!({ "id": slot.id, "type": "error", "code": code, "message": message })
        }
    });
}

fn handle_abort_stream(params: &Value) -> SysResult {
    let id = required_str(params, "id")?;
    let aborted = lock(stream_registry()).remove(id).is_some();
    Ok(json!({ "ok": true, "aborted": aborted }))
}

/// Ends every stream whose page was reloaded, navigated away or closed.
pub fn release_retired() {
    if let Some(reg) = STREAMS.get() {
        lock(reg).retain(|_, stream| stream.owner.is_live());
    }
}

pub fn abort_all_blocking() {
    if let Some(reg) = STREAMS.get() {
        lock(reg).clear();
    }
    transport::shut_down();
}

fn dispatch_net_stream_event(
    proxy: &EventLoopProxy<HostEvent>,
    window_label: &str,
    payload: &Value,
) {
    let serialized = serde_json::to_string(payload)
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

#[cfg(test)]
#[path = "net/tests.rs"]
mod tests;
