//! Bundled sidecar process manager (`potto:sys` → `sidecar`) for zero-compile custom native backends.
//!
//! Supports three native protocols declared under `[sidecars.<name>]` in `app.toml`:
//! - `jsonl` (default): structured stdio JSON-RPC (`sidecar.call(name, method, params)`) + unsolicited push events.
//! - `http`: ephemeral loopback `127.0.0.1:<port>` + per-launch auth token + zero-CORS `sidecar.fetch(name, path)`.
//! - `raw`: line-streaming stdio (`sidecar.send` / `sidecar.onMessage`).
//!
//! Works identically in `potto dev`/`verify` (resolving relative paths inside `app_dir`) and in
//! standalone packaged apps (`Contents/MacOS/sidecars/<name>` on macOS, `sidecars/<name>.exe` on Windows),
//! with `on-failure` exponential backoff auto-restart and guaranteed cleanup on app exit (`stop_all_blocking`).

use crate::core::manifest::{SidecarConfig, SidecarProtocol, SidecarRestartPolicy};
use crate::host::{HostEvent, SharedAppState};
use crate::sys::exec::{build_enriched_path, configure_no_window, parse_args};
use crate::sys::{required_str, SysResult};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;
use tao::event_loop::EventLoopProxy;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{oneshot, watch, Mutex};

const MAX_ACTIVE_SIDECARS: usize = 8;
const MAX_AUTO_RESTARTS: u32 = 5;
const DEFAULT_CALL_TIMEOUT_MS: u64 = 30_000;
const MAX_CALL_TIMEOUT_MS: u64 = 120_000;
const DEFAULT_HTTP_READY_MS: u64 = 10_000;
const MAX_HTTP_BODY_BYTES: usize = 8 * 1024 * 1024;

type PendingCalls = Arc<Mutex<HashMap<String, oneshot::Sender<Result<Value, (String, String)>>>>>;

#[derive(Debug, Clone, PartialEq, Eq)]
enum ReadyState {
    Starting,
    Ready,
    Failed(String),
}

struct LiveSidecar {
    instance_id: u64,
    name: String,
    protocol: SidecarProtocol,
    pid: Option<u32>,
    port: Option<u16>,
    token: Option<String>,
    bin_path: PathBuf,
    child: Child,
    stdin: Option<ChildStdin>,
    pending_calls: PendingCalls,
    ready_tx: watch::Sender<ReadyState>,
    ready_rx: watch::Receiver<ReadyState>,
    explicitly_stopped: bool,
    restart_count: u32,
    extra_args: Vec<String>,
    extra_env: Vec<(String, String)>,
    cwd_override: Option<String>,
}

static SIDECARS: OnceLock<Arc<Mutex<HashMap<String, LiveSidecar>>>> = OnceLock::new();
static SPAWN_GATE: OnceLock<Mutex<()>> = OnceLock::new();
static NEXT_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_CALL_ID: AtomicU64 = AtomicU64::new(1);
static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);

fn sidecar_registry() -> &'static Arc<Mutex<HashMap<String, LiveSidecar>>> {
    SIDECARS.get_or_init(|| Arc::new(Mutex::new(HashMap::new())))
}

fn spawn_gate() -> &'static Mutex<()> {
    SPAWN_GATE.get_or_init(|| Mutex::new(()))
}

async fn wait_for_ready_state(
    rx: &mut watch::Receiver<ReadyState>,
) -> Result<(), (&'static str, String)> {
    loop {
        match rx.borrow().clone() {
            ReadyState::Ready => return Ok(()),
            ReadyState::Failed(msg) => return Err(("SIDECAR_EXITED", msg)),
            ReadyState::Starting => {}
        }
        if rx.changed().await.is_err() {
            return Err((
                "SIDECAR_EXITED",
                "sidecar stopped before becoming ready".into(),
            ));
        }
    }
}

/// Returns true if `url` targets the `http://127.0.0.1:<port>` origin of a currently active
/// managed HTTP sidecar (used to permit `win.open` / child navigation without opening arbitrary URLs).
pub fn is_active_http_sidecar_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://127.0.0.1:") else {
        return false;
    };
    let port_str: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    let Ok(port) = port_str.parse::<u16>() else {
        return false;
    };
    let after = &rest[port_str.len()..];
    if !after.is_empty() && !after.starts_with('/') && !after.starts_with('?') {
        return false;
    }
    if let Some(reg) = SIDECARS.get() {
        if let Ok(map) = reg.try_lock() {
            return map
                .values()
                .any(|sc| sc.protocol == SidecarProtocol::Http && sc.port == Some(port));
        }
    }
    false
}

/// Resets shutdown flag on fresh host startup and spawns any `auto_start = true` sidecars.
pub fn boot_auto_start(
    rt: &tokio::runtime::Runtime,
    state: Arc<RwLock<SharedAppState>>,
    proxy: EventLoopProxy<HostEvent>,
) {
    SHUTTING_DOWN.store(false, Ordering::SeqCst);
    let names: Vec<String> = state
        .read()
        .ok()
        .map(|g| {
            g.manifest
                .sidecars
                .iter()
                .filter(|(_, cfg)| cfg.auto_start)
                .map(|(k, _)| k.clone())
                .collect()
        })
        .unwrap_or_default();

    for name in names {
        let st = state.clone();
        let px = proxy.clone();
        rt.spawn(async move {
            if let Err((code, msg)) =
                start_sidecar_internal(&st, &px, &name, Vec::new(), Vec::new(), None, 0).await
            {
                dispatch_sidecar_event(
                    &px,
                    &json!({
                        "name": name,
                        "type": "error",
                        "code": code,
                        "message": msg,
                    }),
                );
            }
        });
    }
}

pub async fn handle(
    state: &Arc<RwLock<SharedAppState>>,
    proxy: &EventLoopProxy<HostEvent>,
    method: &str,
    params: &Value,
) -> SysResult {
    match method {
        "sidecar.start" => handle_start(state, proxy, params).await,
        "sidecar.stop" => handle_stop(params).await,
        "sidecar.status" => handle_status(state, params).await,
        "sidecar.list" => handle_list(state).await,
        "sidecar.call" => handle_call(state, proxy, params).await,
        "sidecar.send" => handle_send(state, proxy, params).await,
        "sidecar.fetch" => handle_fetch(state, proxy, params).await,
        _ => Err((
            "UNKNOWN_METHOD",
            format!("unknown sidecar method '{method}'"),
        )),
    }
}

async fn handle_start(
    state: &Arc<RwLock<SharedAppState>>,
    proxy: &EventLoopProxy<HostEvent>,
    params: &Value,
) -> SysResult {
    SHUTTING_DOWN.store(false, Ordering::SeqCst);
    let name = required_str(params, "name")?.to_string();
    let extra_args = parse_args(params);
    let extra_env = collect_safe_env(params);
    let cwd_override = params.get("cwd").and_then(Value::as_str).map(String::from);
    start_sidecar_internal(state, proxy, &name, extra_args, extra_env, cwd_override, 0).await
}

async fn handle_stop(params: &Value) -> SysResult {
    let name = required_str(params, "name")?;
    let entry = {
        let mut reg = sidecar_registry().lock().await;
        if let Some(mut sc) = reg.remove(name) {
            sc.explicitly_stopped = true;
            Some(sc)
        } else {
            None
        }
    };
    if let Some(mut sc) = entry {
        let _ = sc
            .ready_tx
            .send(ReadyState::Failed("sidecar stopped".into()));
        fail_all_pending(&sc.pending_calls, "SIDECAR_STOPPED", "sidecar stopped").await;
        drop(sc.stdin.take());
        let waited = tokio::time::timeout(Duration::from_millis(500), sc.child.wait()).await;
        if waited.is_err() {
            let _ = sc.child.kill().await;
        }
        Ok(json!({ "ok": true, "stopped": true, "name": name }))
    } else {
        Ok(json!({ "ok": true, "stopped": false, "name": name }))
    }
}

async fn handle_status(state: &Arc<RwLock<SharedAppState>>, params: &Value) -> SysResult {
    let name = required_str(params, "name")?;
    let cfg = lookup_sidecar_config(state, name)?;
    let reg = sidecar_registry().lock().await;
    if let Some(sc) = reg.get(name) {
        let is_ready = matches!(*sc.ready_rx.borrow(), ReadyState::Ready);
        Ok(json!({
            "name": name,
            "running": true,
            "ready": is_ready,
            "pid": sc.pid,
            "protocol": protocol_str(sc.protocol),
            "port": sc.port,
            "url": sc.port.map(|p| format!("http://127.0.0.1:{p}")),
            "restarts": sc.restart_count,
            "binaryPath": sc.bin_path.to_string_lossy(),
        }))
    } else {
        Ok(json!({
            "name": name,
            "running": false,
            "ready": false,
            "pid": Value::Null,
            "protocol": protocol_str(cfg.protocol),
            "port": Value::Null,
            "url": Value::Null,
            "restarts": 0,
        }))
    }
}

async fn handle_list(state: &Arc<RwLock<SharedAppState>>) -> SysResult {
    let declared: Vec<(String, SidecarProtocol)> = {
        let guard = state
            .read()
            .map_err(|_| ("INTERNAL", "state lock poisoned".into()))?;
        guard
            .manifest
            .sidecars
            .iter()
            .map(|(k, v)| (k.clone(), v.protocol))
            .collect()
    };
    let reg = sidecar_registry().lock().await;
    let items: Vec<Value> = declared
        .into_iter()
        .map(|(name, proto)| {
            if let Some(sc) = reg.get(&name) {
                let is_ready = matches!(*sc.ready_rx.borrow(), ReadyState::Ready);
                json!({
                    "name": name,
                    "running": true,
                    "ready": is_ready,
                    "pid": sc.pid,
                    "protocol": protocol_str(sc.protocol),
                    "port": sc.port,
                    "url": sc.port.map(|p| format!("http://127.0.0.1:{p}")),
                    "restarts": sc.restart_count,
                })
            } else {
                json!({
                    "name": name,
                    "running": false,
                    "ready": false,
                    "pid": Value::Null,
                    "protocol": protocol_str(proto),
                    "port": Value::Null,
                    "url": Value::Null,
                    "restarts": 0,
                })
            }
        })
        .collect();
    Ok(Value::Array(items))
}

async fn handle_call(
    state: &Arc<RwLock<SharedAppState>>,
    proxy: &EventLoopProxy<HostEvent>,
    params: &Value,
) -> SysResult {
    let name = required_str(params, "name")?.to_string();
    let rpc_method = required_str(params, "method")?.to_string();
    let rpc_params = params.get("params").cloned().unwrap_or(Value::Null);
    let timeout_ms = params
        .get("timeoutMs")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_CALL_TIMEOUT_MS)
        .clamp(100, MAX_CALL_TIMEOUT_MS);

    let cfg = lookup_sidecar_config(state, &name)?;
    if cfg.protocol != SidecarProtocol::Jsonl {
        return Err((
            "INVALID_PROTOCOL",
            format!(
                "sidecar '{name}' uses protocol '{}'; sidecar.call() requires protocol = \"jsonl\"",
                protocol_str(cfg.protocol)
            ),
        ));
    }

    ensure_running(state, proxy, &name).await?;

    let call_id = format!("sc_{}", NEXT_CALL_ID.fetch_add(1, Ordering::Relaxed));
    let (tx, rx) = oneshot::channel();
    let payload_line = format!(
        "{}\n",
        serde_json::to_string(&json!({
            "id": call_id,
            "method": rpc_method,
            "params": rpc_params,
        }))
        .unwrap_or_else(|_| "{}".into())
    );

    let pending_ref = {
        let mut reg = sidecar_registry().lock().await;
        let sc = reg
            .get_mut(&name)
            .ok_or(("NOT_FOUND", format!("sidecar '{name}' is not running")))?;
        let pending = sc.pending_calls.clone();
        {
            let mut map = pending.lock().await;
            map.insert(call_id.clone(), tx);
        }
        let stdin = sc
            .stdin
            .as_mut()
            .ok_or(("IO_ERROR", format!("sidecar '{name}' stdin is closed")))?;
        if let Err(e) = stdin.write_all(payload_line.as_bytes()).await {
            pending.lock().await.remove(&call_id);
            return Err(("IO_ERROR", format!("sidecar '{name}' write failed: {e}")));
        }
        if let Err(e) = stdin.flush().await {
            pending.lock().await.remove(&call_id);
            return Err(("IO_ERROR", format!("sidecar '{name}' flush failed: {e}")));
        }
        pending
    };

    match tokio::time::timeout(Duration::from_millis(timeout_ms), rx).await {
        Ok(Ok(Ok(result))) => Ok(result),
        Ok(Ok(Err((code, msg)))) => Err((leak_or_map_code(&code), msg)),
        Ok(Err(_)) => Err((
            "SIDECAR_EXITED",
            format!("sidecar '{name}' exited before replying to '{rpc_method}'"),
        )),
        Err(_) => {
            pending_ref.lock().await.remove(&call_id);
            Err((
                "TIMEOUT",
                format!("sidecar '{name}' call '{rpc_method}' timed out after {timeout_ms}ms"),
            ))
        }
    }
}

async fn handle_send(
    state: &Arc<RwLock<SharedAppState>>,
    proxy: &EventLoopProxy<HostEvent>,
    params: &Value,
) -> SysResult {
    let name = required_str(params, "name")?.to_string();
    let _cfg = lookup_sidecar_config(state, &name)?;
    ensure_running(state, proxy, &name).await?;

    let raw_data = match params.get("data") {
        Some(Value::String(s)) => s.clone(),
        Some(other) => format!("{}\n", serde_json::to_string(other).unwrap_or_default()),
        None => return Err(("INVALID_PARAMS", "missing param 'data'".into())),
    };

    let mut reg = sidecar_registry().lock().await;
    let sc = reg
        .get_mut(&name)
        .ok_or(("NOT_FOUND", format!("sidecar '{name}' is not running")))?;
    let stdin = sc
        .stdin
        .as_mut()
        .ok_or(("IO_ERROR", format!("sidecar '{name}' stdin is closed")))?;
    stdin
        .write_all(raw_data.as_bytes())
        .await
        .map_err(|e| ("IO_ERROR", format!("sidecar '{name}' write failed: {e}")))?;
    stdin
        .flush()
        .await
        .map_err(|e| ("IO_ERROR", format!("sidecar '{name}' flush failed: {e}")))?;
    Ok(json!({ "ok": true, "bytes": raw_data.len() }))
}

async fn handle_fetch(
    state: &Arc<RwLock<SharedAppState>>,
    proxy: &EventLoopProxy<HostEvent>,
    params: &Value,
) -> SysResult {
    let name = required_str(params, "name")?.to_string();
    let path_raw = params.get("path").and_then(Value::as_str).unwrap_or("/");
    let req_path = if path_raw.starts_with('/') {
        path_raw.to_string()
    } else {
        format!("/{path_raw}")
    };
    let http_method = params
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("GET")
        .to_ascii_uppercase();
    let timeout_ms = params
        .get("timeoutMs")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_CALL_TIMEOUT_MS)
        .clamp(100, MAX_CALL_TIMEOUT_MS);

    let cfg = lookup_sidecar_config(state, &name)?;
    if cfg.protocol != SidecarProtocol::Http {
        return Err((
            "INVALID_PROTOCOL",
            format!(
                "sidecar '{name}' uses protocol '{}'; sidecar.fetch() requires protocol = \"http\"",
                protocol_str(cfg.protocol)
            ),
        ));
    }

    ensure_running(state, proxy, &name).await?;

    let (port, token) = {
        let reg = sidecar_registry().lock().await;
        let sc = reg
            .get(&name)
            .ok_or(("NOT_FOUND", format!("sidecar '{name}' is not running")))?;
        let p = sc
            .port
            .ok_or(("INTERNAL", format!("sidecar '{name}' has no bound port")))?;
        (p, sc.token.clone().unwrap_or_default())
    };

    let mut headers: Vec<(String, String)> = Vec::new();
    let mut has_content_type = false;
    if let Some(hdrs) = params.get("headers").and_then(Value::as_object) {
        for (k, v) in hdrs {
            if let Some(vs) = v.as_str() {
                if k.eq_ignore_ascii_case("content-type") {
                    has_content_type = true;
                }
                if !k.contains('\r')
                    && !k.contains('\n')
                    && !vs.contains('\r')
                    && !vs.contains('\n')
                {
                    headers.push((k.clone(), vs.to_string()));
                }
            }
        }
    }

    let body_bytes: Vec<u8> = match params.get("body") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::String(s)) => s.as_bytes().to_vec(),
        Some(other) => {
            if !has_content_type {
                headers.push(("Content-Type".into(), "application/json".into()));
            }
            serde_json::to_vec(other).unwrap_or_default()
        }
    };
    if !token.is_empty() {
        headers.push(("X-Potto-Sidecar-Token".into(), token));
    }

    loopback_http_request(
        port,
        &http_method,
        &req_path,
        &headers,
        &body_bytes,
        timeout_ms,
    )
    .await
}

async fn ensure_running(
    state: &Arc<RwLock<SharedAppState>>,
    proxy: &EventLoopProxy<HostEvent>,
    name: &str,
) -> Result<(), (&'static str, String)> {
    start_sidecar_internal(state, proxy, name, Vec::new(), Vec::new(), None, 0)
        .await
        .map(|_| ())
}

#[allow(clippy::too_many_arguments)]
fn start_sidecar_internal<'a>(
    state: &'a Arc<RwLock<SharedAppState>>,
    proxy: &'a EventLoopProxy<HostEvent>,
    name: &'a str,
    extra_args: Vec<String>,
    extra_env: Vec<(String, String)>,
    cwd_override: Option<String>,
    restart_count: u32,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = SysResult> + Send + 'a>> {
    Box::pin(async move {
        let cfg = lookup_sidecar_config(state, name)?;

        // Serialize check + spawn + insert so concurrent callers (e.g. `auto_start = true` racing
        // with frontend `sidecar.start()`) never double-spawn AND wait until HTTP readiness completes.
        let gate = spawn_gate().lock().await;
        let existing_rx = {
            let reg = sidecar_registry().lock().await;
            if let Some(sc) = reg.get(name) {
                Some(sc.ready_rx.clone())
            } else {
                if reg.len() >= MAX_ACTIVE_SIDECARS {
                    return Err((
                        "LIMIT_EXCEEDED",
                        format!("maximum concurrent sidecars ({MAX_ACTIVE_SIDECARS}) reached"),
                    ));
                }
                None
            }
        };
        if let Some(mut rx) = existing_rx {
            drop(gate);
            wait_for_ready_state(&mut rx).await?;
            let reg = sidecar_registry().lock().await;
            let sc = reg.get(name).ok_or((
                "SIDECAR_EXITED",
                format!("sidecar '{name}' exited during startup"),
            ))?;
            return Ok(json!({
                "name": name,
                "pid": sc.pid,
                "protocol": protocol_str(sc.protocol),
                "port": sc.port,
                "url": sc.port.map(|p| format!("http://127.0.0.1:{p}")),
                "token": sc.token,
                "alreadyRunning": true,
                "ready": true,
                "binaryPath": sc.bin_path.to_string_lossy(),
            }));
        }

        let (bin_path, cwd, app_id, data_dir) =
            resolve_sidecar_launch(state, name, &cfg, cwd_override.as_deref())?;

        let (port, token) = if cfg.protocol == SidecarProtocol::Http {
            let listener = std::net::TcpListener::bind("127.0.0.1:0")
                .map_err(|e| ("IO_ERROR", format!("failed to allocate loopback port: {e}")))?;
            let p = listener
                .local_addr()
                .map_err(|e| ("IO_ERROR", format!("failed to read loopback port: {e}")))?
                .port();
            drop(listener);
            (Some(p), Some(uuid::Uuid::new_v4().simple().to_string()))
        } else {
            (None, None)
        };

        let mut args = cfg.args.clone();
        args.extend(extra_args.iter().cloned());

        let enriched_path = build_enriched_path(bin_path.parent());
        let mut cmd = Command::new(&bin_path);
        cmd.args(&args)
            .current_dir(&cwd)
            .env("PATH", &enriched_path)
            .env("NO_COLOR", "1")
            .env("POTTO_SIDECAR_NAME", name)
            .env("POTTO_SIDECAR_PROTOCOL", protocol_str(cfg.protocol))
            .env("POTTO_APP_ID", &app_id)
            .env("POTTO_DATA_DIR", &data_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        configure_no_window(&mut cmd);

        if let Some(p) = port {
            cmd.env("PORT", p.to_string())
                .env("POTTO_SIDECAR_PORT", p.to_string())
                .env("POTTO_SIDECAR_HOST", "127.0.0.1");
        }
        if let Some(ref tok) = token {
            cmd.env("POTTO_SIDECAR_TOKEN", tok);
        }
        for (k, v) in &cfg.env {
            let upper = k.to_ascii_uppercase();
            if !upper.starts_with("DYLD_") && !upper.starts_with("LD_") {
                cmd.env(k, v);
            }
        }
        for (k, v) in &extra_env {
            cmd.env(k, v);
        }

        let mut child = cmd.spawn().map_err(|e| {
            (
                "IO_ERROR",
                format!(
                    "failed to spawn sidecar '{name}' at '{}': {e}",
                    bin_path.display()
                ),
            )
        })?;
        let pid = child.id();
        let stdin = child.stdin.take();
        let stdout = child
            .stdout
            .take()
            .ok_or(("INTERNAL", "failed to capture sidecar stdout".into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or(("INTERNAL", "failed to capture sidecar stderr".into()))?;

        let instance_id = NEXT_INSTANCE_ID.fetch_add(1, Ordering::Relaxed);
        let pending_calls: PendingCalls = Arc::new(Mutex::new(HashMap::new()));
        let initial_ready = if cfg.protocol == SidecarProtocol::Http {
            ReadyState::Starting
        } else {
            ReadyState::Ready
        };
        let (ready_tx, ready_rx) = watch::channel(initial_ready);

        {
            let mut reg = sidecar_registry().lock().await;
            reg.insert(
                name.to_string(),
                LiveSidecar {
                    instance_id,
                    name: name.to_string(),
                    protocol: cfg.protocol,
                    pid,
                    port,
                    token: token.clone(),
                    bin_path: bin_path.clone(),
                    child,
                    stdin,
                    pending_calls: pending_calls.clone(),
                    ready_tx: ready_tx.clone(),
                    ready_rx,
                    explicitly_stopped: false,
                    restart_count,
                    extra_args,
                    extra_env,
                    cwd_override,
                },
            );
        }
        drop(gate);

        // Stdout reader + exit monitor / on-failure auto-restart loop.
        let name_out = name.to_string();
        let proto_out = cfg.protocol;
        let restart_policy = cfg.restart;
        let state_out = state.clone();
        let proxy_out = proxy.clone();
        let pending_out = pending_calls.clone();
        let ready_tx_out = ready_tx.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let mut buf: Vec<u8> = Vec::with_capacity(4096);
            loop {
                buf.clear();
                match reader.read_until(b'\n', &mut buf).await {
                    Ok(0) => break,
                    Ok(_) => {
                        while matches!(buf.last(), Some(b'\n' | b'\r')) {
                            buf.pop();
                        }
                        let line = String::from_utf8_lossy(&buf).into_owned();
                        if proto_out == SidecarProtocol::Jsonl {
                            if let Ok(parsed) = serde_json::from_str::<Value>(&line) {
                                if let Some(reply_id) = parsed.get("id").and_then(Value::as_str) {
                                    let waiter = {
                                        let mut map = pending_out.lock().await;
                                        map.remove(reply_id)
                                    };
                                    if let Some(tx) = waiter {
                                        if let Some(err_val) =
                                            parsed.get("error").filter(|v| !v.is_null())
                                        {
                                            let code = err_val
                                                .get("code")
                                                .and_then(Value::as_str)
                                                .unwrap_or("SIDECAR_ERROR")
                                                .to_string();
                                            let msg = err_val
                                                .get("message")
                                                .and_then(Value::as_str)
                                                .map(String::from)
                                                .unwrap_or_else(|| err_val.to_string());
                                            let _ = tx.send(Err((code, msg)));
                                        } else {
                                            let res = parsed
                                                .get("result")
                                                .cloned()
                                                .unwrap_or(Value::Null);
                                            let _ = tx.send(Ok(res));
                                        }
                                        continue;
                                    }
                                }
                                dispatch_sidecar_event(
                                    &proxy_out,
                                    &json!({
                                        "name": name_out,
                                        "type": "message",
                                        "stream": "stdout",
                                        "data": parsed,
                                    }),
                                );
                                continue;
                            }
                        }
                        dispatch_sidecar_event(
                            &proxy_out,
                            &json!({
                                "name": name_out,
                                "type": "message",
                                "stream": "stdout",
                                "data": line,
                            }),
                        );
                    }
                    Err(_) => break,
                }
            }

            // Process stdout closed — reap exit status if this instance is still registered.
            let removed = {
                let mut reg = sidecar_registry().lock().await;
                if reg
                    .get(&name_out)
                    .is_some_and(|sc| sc.instance_id == instance_id)
                {
                    reg.remove(&name_out)
                } else {
                    None
                }
            };

            let mut exit_code: Option<i32> = None;
            let mut should_restart = false;
            let mut next_attempt = 0u32;
            let mut saved_args = Vec::new();
            let mut saved_env = Vec::new();
            let mut saved_cwd = None;

            if let Some(mut sc) = removed {
                drop(sc.stdin.take());
                exit_code = match tokio::time::timeout(Duration::from_millis(1500), sc.child.wait())
                    .await
                {
                    Ok(Ok(st)) => st.code(),
                    _ => {
                        let _ = sc.child.kill().await;
                        None
                    }
                };
                let _ = ready_tx_out.send(ReadyState::Failed(format!(
                    "sidecar '{}' exited ({:?})",
                    sc.name, exit_code
                )));
                fail_all_pending(
                    &sc.pending_calls,
                    "SIDECAR_EXITED",
                    &format!("sidecar '{}' exited ({:?})", sc.name, exit_code),
                )
                .await;

                let failed_exit = exit_code != Some(0);
                if !sc.explicitly_stopped
                    && !SHUTTING_DOWN.load(Ordering::SeqCst)
                    && restart_policy == SidecarRestartPolicy::OnFailure
                    && failed_exit
                    && sc.restart_count < MAX_AUTO_RESTARTS
                {
                    should_restart = true;
                    next_attempt = sc.restart_count + 1;
                    saved_args = sc.extra_args;
                    saved_env = sc.extra_env;
                    saved_cwd = sc.cwd_override;
                }
            } else {
                let _ = ready_tx_out.send(ReadyState::Failed("sidecar stopped".into()));
                fail_all_pending(&pending_out, "SIDECAR_EXITED", "sidecar stopped").await;
            }

            dispatch_sidecar_event(
                &proxy_out,
                &json!({
                    "name": name_out,
                    "type": "exit",
                    "code": exit_code,
                    "restarting": should_restart,
                }),
            );

            if should_restart {
                let backoff_ms = (200u64 << (next_attempt.saturating_sub(1).min(4))).min(5000);
                tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                if !SHUTTING_DOWN.load(Ordering::SeqCst) {
                    let _ = start_sidecar_internal(
                        &state_out,
                        &proxy_out,
                        &name_out,
                        saved_args,
                        saved_env,
                        saved_cwd,
                        next_attempt,
                    )
                    .await;
                }
            }
        });

        // Stderr reader
        let name_err = name.to_string();
        let proxy_err = proxy.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stderr);
            let mut buf: Vec<u8> = Vec::with_capacity(1024);
            loop {
                buf.clear();
                match reader.read_until(b'\n', &mut buf).await {
                    Ok(0) => break,
                    Ok(_) => {
                        while matches!(buf.last(), Some(b'\n' | b'\r')) {
                            buf.pop();
                        }
                        let line = String::from_utf8_lossy(&buf).into_owned();
                        dispatch_sidecar_event(
                            &proxy_err,
                            &json!({
                                "name": name_err,
                                "type": "stderr",
                                "stream": "stderr",
                                "data": line,
                            }),
                        );
                    }
                    Err(_) => break,
                }
            }
        });

        // For `http` protocol sidecars, wait for the loopback server to accept connections/health check
        // BEFORE transitioning ReadyState::Ready so concurrent `sidecar.start()` callers never race.
        if let Some(bound_port) = port {
            let ready_ms = cfg
                .ready_timeout_ms
                .unwrap_or(DEFAULT_HTTP_READY_MS)
                .clamp(200, 60_000);
            if let Err((code, msg)) = wait_for_http_ready(
                name,
                instance_id,
                bound_port,
                cfg.health_path.as_deref(),
                token.as_deref(),
                Duration::from_millis(ready_ms),
            )
            .await
            {
                let _ = ready_tx.send(ReadyState::Failed(msg.clone()));
                // Clean up failed HTTP sidecar immediately.
                let _ = handle_stop(&json!({ "name": name })).await;
                return Err((code, msg));
            }
            let _ = ready_tx.send(ReadyState::Ready);
        }

        Ok(json!({
            "name": name,
            "pid": pid,
            "protocol": protocol_str(cfg.protocol),
            "port": port,
            "url": port.map(|p| format!("http://127.0.0.1:{p}")),
            "token": token,
            "alreadyRunning": false,
            "ready": true,
            "binaryPath": bin_path.to_string_lossy(),
        }))
    })
}

async fn wait_for_http_ready(
    name: &str,
    instance_id: u64,
    port: u16,
    health_path: Option<&str>,
    token: Option<&str>,
    timeout: Duration,
) -> Result<(), (&'static str, String)> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        // Abort early if process already died.
        {
            let reg = sidecar_registry().lock().await;
            if reg.get(name).is_none_or(|sc| sc.instance_id != instance_id) {
                return Err((
                    "SIDECAR_EXITED",
                    format!("HTTP sidecar '{name}' exited before listening on 127.0.0.1:{port}"),
                ));
            }
        }

        if let Some(hp) = health_path {
            let mut hdrs = Vec::new();
            if let Some(tok) = token {
                hdrs.push(("X-Potto-Sidecar-Token".into(), tok.to_string()));
            }
            if let Ok(resp) = loopback_http_request(port, "GET", hp, &hdrs, &[], 500).await {
                if resp["status"].as_u64().unwrap_or(500) < 500 {
                    return Ok(());
                }
            }
        } else if TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
            return Ok(());
        }

        if tokio::time::Instant::now() >= deadline {
            return Err((
                "TIMEOUT",
                format!(
                    "HTTP sidecar '{name}' did not become ready on 127.0.0.1:{port} within {}ms",
                    timeout.as_millis()
                ),
            ));
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

/// Zero-dependency HTTP/1.1 loopback client (works identically in `--no-default-features`
/// standalone `potto-runtime` on macOS & Windows and never routes `127.0.0.1` through proxies).
pub(crate) async fn loopback_http_request(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(String, String)],
    body: &[u8],
    timeout_ms: u64,
) -> SysResult {
    let dur = Duration::from_millis(timeout_ms);
    let fut = async {
        let mut stream = TcpStream::connect(("127.0.0.1", port))
            .await
            .map_err(|e| ("NET_ERROR", format!("connect 127.0.0.1:{port} failed: {e}")))?;

        let mut req = String::with_capacity(256);
        req.push_str(&format!("{method} {path} HTTP/1.1\r\n"));
        req.push_str(&format!("Host: 127.0.0.1:{port}\r\n"));
        req.push_str("Connection: close\r\n");
        if !body.is_empty() || matches!(method, "POST" | "PUT" | "PATCH") {
            req.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        for (k, v) in headers {
            if k.eq_ignore_ascii_case("host")
                || k.eq_ignore_ascii_case("connection")
                || k.eq_ignore_ascii_case("content-length")
            {
                continue;
            }
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        req.push_str("\r\n");

        let mut wire = Vec::with_capacity(req.len() + body.len());
        wire.extend_from_slice(req.as_bytes());
        wire.extend_from_slice(body);
        stream
            .write_all(&wire)
            .await
            .map_err(|e| ("NET_ERROR", format!("HTTP write failed: {e}")))?;
        stream
            .flush()
            .await
            .map_err(|e| ("NET_ERROR", format!("HTTP flush failed: {e}")))?;

        let mut raw = Vec::with_capacity(4096);
        let mut tmp = [0u8; 8192];
        loop {
            match stream.read(&mut tmp).await {
                Ok(0) => break,
                Ok(n) => {
                    if raw.len() + n > MAX_HTTP_BODY_BYTES + 65_536 {
                        return Err((
                            "TOO_LARGE",
                            "sidecar HTTP response exceeded 8MB limit".into(),
                        ));
                    }
                    raw.extend_from_slice(&tmp[..n]);
                }
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset && !raw.is_empty() => {
                    break;
                }
                Err(e) => return Err(("NET_ERROR", format!("HTTP read failed: {e}"))),
            }
        }

        parse_http_response(&raw)
    };

    tokio::time::timeout(dur, fut).await.map_err(|_| {
        (
            "TIMEOUT",
            format!("sidecar HTTP request timed out after {timeout_ms}ms"),
        )
    })?
}

fn parse_http_response(raw: &[u8]) -> SysResult {
    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or(("NET_ERROR", "malformed HTTP response from sidecar".into()))?;
    let head_str = String::from_utf8_lossy(&raw[..sep]);
    let mut lines = head_str.split("\r\n");
    let status_line = lines
        .next()
        .ok_or(("NET_ERROR", "empty HTTP status line from sidecar".into()))?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or((
            "NET_ERROR",
            format!("invalid HTTP status line: {status_line}"),
        ))?;

    let mut hdr_map = serde_json::Map::new();
    let mut is_chunked = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if key == "transfer-encoding" && val.to_ascii_lowercase().contains("chunked") {
                is_chunked = true;
            }
            hdr_map.insert(key, Value::String(val));
        }
    }

    let body_raw = &raw[sep + 4..];
    let body_bytes = if is_chunked {
        decode_chunked_body(body_raw)
    } else {
        body_raw.to_vec()
    };
    let text = String::from_utf8_lossy(&body_bytes).into_owned();
    let parsed_json = serde_json::from_str::<Value>(&text).unwrap_or(Value::Null);

    Ok(json!({
        "status": status,
        "ok": (200..300).contains(&status),
        "headers": Value::Object(hdr_map),
        "text": text,
        "json": parsed_json,
    }))
}

fn decode_chunked_body(mut input: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while !input.is_empty() {
        let Some(crlf) = input.windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let size_str = std::str::from_utf8(&input[..crlf])
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let Ok(size) = usize::from_str_radix(size_str, 16) else {
            break;
        };
        input = &input[crlf + 2..];
        if size == 0 {
            break;
        }
        let take = size.min(input.len());
        out.extend_from_slice(&input[..take]);
        input = &input[take..];
        if input.starts_with(b"\r\n") {
            input = &input[2..];
        }
    }
    out
}

fn lookup_sidecar_config(
    state: &Arc<RwLock<SharedAppState>>,
    name: &str,
) -> Result<SidecarConfig, (&'static str, String)> {
    let guard = state
        .read()
        .map_err(|_| ("INTERNAL", "state lock poisoned".into()))?;
    guard.manifest.sidecars.get(name).cloned().ok_or((
        "PERMISSION_DENIED",
        format!("sidecar '{name}' is not declared under [sidecars.{name}] in app.toml"),
    ))
}

fn resolve_sidecar_launch(
    state: &Arc<RwLock<SharedAppState>>,
    name: &str,
    cfg: &SidecarConfig,
    cwd_override: Option<&str>,
) -> Result<(PathBuf, PathBuf, String, String), (&'static str, String)> {
    let guard = state
        .read()
        .map_err(|_| ("INTERNAL", "state lock poisoned".into()))?;

    let bin_path = if guard.pak.is_some() {
        // Standalone packaged app: resolve bundled sidecar next to the host binary (single-file)
        // or inside the bundled sidecar runtime directory (`bundle_dir`).
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .ok_or(("INTERNAL", "could not locate runtime executable dir".into()))?;
        if let Some(bdir) = cfg.normalized_bundle_dir() {
            let host_rel = cfg.resolve_rel_path_for_host().ok_or((
                "SIDECAR_NOT_FOUND",
                format!("sidecar '{name}' has no binary path configured for this platform"),
            ))?;
            let norm_rel = host_rel
                .replace('\\', "/")
                .trim_start_matches("./")
                .trim_start_matches('/')
                .to_string();
            let rel_inside = norm_rel
                .strip_prefix(&format!("{bdir}/"))
                .unwrap_or(&norm_rel);
            let mut candidates: Vec<PathBuf> = Vec::new();
            if let Some(contents_dir) = exe_dir.parent() {
                candidates.push(
                    contents_dir
                        .join("Resources")
                        .join("sidecars")
                        .join(name)
                        .join(rel_inside),
                );
            }
            candidates.push(exe_dir.join("sidecars").join(name).join(rel_inside));
            candidates
                .into_iter()
                .find(|p| p.is_file())
                .ok_or_else(|| {
                    (
                        "SIDECAR_NOT_FOUND",
                        format!(
                            "bundled directory sidecar '{name}' entry '{rel_inside}' not found"
                        ),
                    )
                })?
        } else {
            let sidecars_dir = exe_dir.join("sidecars");
            #[cfg(target_os = "windows")]
            let candidates = [
                sidecars_dir.join(format!("{name}.exe")),
                sidecars_dir.join(name),
            ];
            #[cfg(not(target_os = "windows"))]
            let candidates = [sidecars_dir.join(name)];

            candidates
                .into_iter()
                .find(|p| p.is_file())
                .ok_or_else(|| {
                    (
                        "SIDECAR_NOT_FOUND",
                        format!(
                            "bundled sidecar '{name}' not found under {}",
                            sidecars_dir.display()
                        ),
                    )
                })?
        }
    } else {
        // Dev / verify mode: resolve relative path strictly inside app_dir.
        let rel = cfg.resolve_rel_path_for_host().ok_or((
            "SIDECAR_NOT_FOUND",
            format!("sidecar '{name}' has no binary path configured for this platform"),
        ))?;
        let candidate = guard.app_dir.join(rel);
        let canon = candidate.canonicalize().map_err(|e| {
            (
                "SIDECAR_NOT_FOUND",
                format!(
                    "sidecar '{name}' binary '{}' not found: {e}",
                    candidate.display()
                ),
            )
        })?;
        let app_root = guard
            .app_dir
            .canonicalize()
            .unwrap_or_else(|_| guard.app_dir.clone());
        if !canon.starts_with(&app_root) {
            return Err((
                "PERMISSION_DENIED",
                format!("sidecar '{name}' path escapes app directory"),
            ));
        }
        canon
    };

    let raw_cwd = cwd_override.or(cfg.cwd.as_deref());
    let cwd = if let Some(c) = raw_cwd {
        if c == "$DATA" && guard.policy.app_data_allowed() {
            let d = guard.policy.app_data_dir().to_path_buf();
            let _ = std::fs::create_dir_all(&d);
            d
        } else {
            guard
                .policy
                .check_fs_read(Path::new(c))
                .map_err(|e| ("PERMISSION_DENIED", e.to_string()))?
        }
    } else if guard.policy.app_data_allowed() {
        let d = guard.policy.app_data_dir().to_path_buf();
        let _ = std::fs::create_dir_all(&d);
        d
    } else if guard.app_dir.is_dir() {
        guard.app_dir.clone()
    } else {
        std::env::temp_dir()
    };

    let data_dir = guard.policy.app_data_dir().to_string_lossy().into_owned();
    Ok((bin_path, cwd, guard.manifest.id.clone(), data_dir))
}

fn collect_safe_env(params: &Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Some(map) = params.get("env").and_then(Value::as_object) {
        for (k, v) in map {
            if let Some(val) = v.as_str() {
                let upper = k.to_ascii_uppercase();
                if upper.starts_with("DYLD_") || upper.starts_with("LD_") {
                    continue;
                }
                out.push((k.clone(), val.to_string()));
            }
        }
    }
    out
}

fn protocol_str(p: SidecarProtocol) -> &'static str {
    match p {
        SidecarProtocol::Jsonl => "jsonl",
        SidecarProtocol::Http => "http",
        SidecarProtocol::Raw => "raw",
    }
}

fn leak_or_map_code(code: &str) -> &'static str {
    match code {
        "PERMISSION_DENIED" => "PERMISSION_DENIED",
        "NOT_FOUND" => "NOT_FOUND",
        "INVALID_PARAMS" => "INVALID_PARAMS",
        "TIMEOUT" => "TIMEOUT",
        "SIDECAR_EXITED" => "SIDECAR_EXITED",
        "SIDECAR_STOPPED" => "SIDECAR_STOPPED",
        _ => "SIDECAR_ERROR",
    }
}

async fn fail_all_pending(pending: &PendingCalls, code: &str, msg: &str) {
    let mut map = pending.lock().await;
    for (_, tx) in map.drain() {
        let _ = tx.send(Err((code.to_string(), msg.to_string())));
    }
}

fn dispatch_sidecar_event(proxy: &EventLoopProxy<HostEvent>, payload: &Value) {
    let serialized = serde_json::to_string(payload)
        .unwrap_or_else(|_| "null".into())
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    let script =
        format!("window.__pottoInternal && window.__pottoInternal.dispatchSidecar({serialized});");
    let _ = proxy.send_event(HostEvent::EvalScript {
        label: None,
        script,
    });
}

pub fn stop_all_blocking() {
    SHUTTING_DOWN.store(true, Ordering::SeqCst);
    if let Some(reg) = SIDECARS.get() {
        if let Ok(mut map) = reg.try_lock() {
            for (_, mut sc) in map.drain() {
                sc.explicitly_stopped = true;
                drop(sc.stdin.take());
                let _ = sc.child.start_kill();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_and_chunked_loopback_http_responses() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 17\r\n\r\n{\"answer\": 42   }";
        let parsed = parse_http_response(raw).unwrap();
        assert_eq!(parsed["status"], 200);
        assert_eq!(parsed["ok"], true);
        assert_eq!(parsed["json"]["answer"], 42);

        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n7\r\n{\"ok\": \r\n5\r\ntrue}\r\n0\r\n\r\n";
        let parsed2 = parse_http_response(chunked).unwrap();
        assert_eq!(parsed2["status"], 200);
        assert_eq!(parsed2["json"]["ok"], true);
    }

    #[tokio::test]
    async fn loopback_http_request_roundtrip_works_without_reqwest() {
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let n = sock.read(&mut buf).await.unwrap();
            let req_text = String::from_utf8_lossy(&buf[..n]);
            assert!(req_text.contains("POST /echo HTTP/1.1"));
            assert!(req_text.contains("X-Potto-Sidecar-Token: secret123"));
            let body = r#"{"pong":true}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            let _ = sock.shutdown().await;
        });

        let res = loopback_http_request(
            port,
            "POST",
            "/echo",
            &[
                ("Content-Type".into(), "application/json".into()),
                ("X-Potto-Sidecar-Token".into(), "secret123".into()),
            ],
            br#"{"ping":1}"#,
            3000,
        )
        .await
        .unwrap();
        server.await.unwrap();
        assert_eq!(res["status"], 200);
        assert_eq!(res["json"]["pong"], true);
    }
}
