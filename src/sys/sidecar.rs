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
use crate::sys::child::{for_each_line, ManagedChild};
use crate::sys::exec::{build_enriched_path, configure_no_window, parse_args};
use crate::sys::{lock, required_str, SysResult};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;
use tao::event_loop::EventLoopProxy;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::process::Command;
use tokio::sync::{oneshot, watch};

const MAX_ACTIVE_SIDECARS: usize = 8;
const MAX_AUTO_RESTARTS: u32 = 5;
const DEFAULT_CALL_TIMEOUT_MS: u64 = 30_000;
const MAX_CALL_TIMEOUT_MS: u64 = 120_000;
const DEFAULT_HTTP_READY_MS: u64 = 10_000;
const MAX_HTTP_BODY_BYTES: usize = 8 * 1024 * 1024;
/// How long a sidecar may take to leave on its own after `sidecar.stop` closed its stdin.
const STOP_GRACE: Duration = Duration::from_millis(500);
/// How long to wait for the exit status once its stdout closed.
const EXIT_GRACE: Duration = Duration::from_millis(1500);

type CallReply = Result<Value, (String, String)>;

#[derive(Debug, Clone, PartialEq, Eq)]
enum ReadyState {
    Starting,
    Ready,
    Failed(String),
}

/// What `sidecar.start` asked for on top of `app.toml`. An automatic restart reuses it.
#[derive(Debug, Clone, Default)]
struct LaunchOptions {
    args: Vec<String>,
    env: Vec<(String, String)>,
    cwd: Option<String>,
}

/// An automatic restart: the instance that crashed, and which attempt this is.
#[derive(Debug, Clone, Copy)]
struct Restart {
    of: u64,
    attempt: u32,
}

struct LiveSidecar {
    instance_id: u64,
    protocol: SidecarProtocol,
    pid: Option<u32>,
    port: Option<u16>,
    token: Option<String>,
    bin_path: PathBuf,
    process: ManagedChild,
    pending_calls: Mutex<HashMap<String, oneshot::Sender<CallReply>>>,
    ready: watch::Sender<ReadyState>,
    restart_count: u32,
    options: LaunchOptions,
}

impl LiveSidecar {
    fn is_ready(&self) -> bool {
        *self.ready.borrow() == ReadyState::Ready
    }

    fn url(&self) -> Option<String> {
        self.port.map(|p| format!("http://127.0.0.1:{p}"))
    }

    async fn wait_ready(&self) -> Result<(), (&'static str, String)> {
        let mut updates = self.ready.subscribe();
        let settled = updates
            .wait_for(|state| *state != ReadyState::Starting)
            .await
            .map(|state| state.clone());
        match settled {
            Ok(ReadyState::Ready) => Ok(()),
            Ok(ReadyState::Failed(msg)) => Err(("SIDECAR_EXITED", msg)),
            _ => Err((
                "SIDECAR_EXITED",
                "sidecar stopped before becoming ready".into(),
            )),
        }
    }

    /// Refuses further input and answers everyone still waiting on this instance. Input closes
    /// first: a call that got in before that is in `pending_calls` by now, so none is missed.
    fn fail(&self, code: &str, msg: &str) {
        self.process.close_stdin();
        self.ready.send_replace(ReadyState::Failed(msg.to_string()));
        for (_, waiting) in lock(&self.pending_calls).drain() {
            let _ = waiting.send(Err((code.to_string(), msg.to_string())));
        }
    }

    fn started_reply(&self, name: &str, already_running: bool) -> Value {
        json!({
            "name": name,
            "pid": self.pid,
            "protocol": protocol_str(self.protocol),
            "port": self.port,
            "url": self.url(),
            "token": self.token,
            "alreadyRunning": already_running,
            "ready": true,
            "binaryPath": self.bin_path.to_string_lossy(),
        })
    }
}

#[derive(Default)]
struct Registry {
    live: HashMap<String, Arc<LiveSidecar>>,
    /// Stopped or crashed instances not yet seen exiting, by instance id, so a quit still ends
    /// them.
    leaving: HashMap<u64, Arc<LiveSidecar>>,
    /// The crashed instance each sidecar is about to be restarted for. Removing the entry cancels
    /// that restart.
    restarting: HashMap<String, u64>,
}

impl Registry {
    /// Takes `name` out of service, but only if it is still `instance` when one is given.
    fn retire(&mut self, name: &str, instance: Option<u64>) -> Option<Arc<LiveSidecar>> {
        let current = self.live.get(name)?.instance_id;
        if instance.is_some_and(|wanted| wanted != current) {
            return None;
        }
        let sc = self.live.remove(name)?;
        self.leaving.insert(current, sc.clone());
        Some(sc)
    }

    fn may_restart(&self, name: &str, restart: Option<Restart>) -> bool {
        restart.is_none_or(|r| self.restarting.get(name) == Some(&r.of))
    }
}

/// Held only to look up or move an entry, never across a write or a wait.
static SIDECARS: OnceLock<Mutex<Registry>> = OnceLock::new();
static SPAWN_GATE: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
static NEXT_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_CALL_ID: AtomicU64 = AtomicU64::new(1);
static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);

fn sidecar_registry() -> &'static Mutex<Registry> {
    SIDECARS.get_or_init(Mutex::default)
}

fn spawn_gate() -> &'static tokio::sync::Mutex<()> {
    SPAWN_GATE.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// The port of an `http://127.0.0.1:<port>` URL, or `None` for any other address.
pub fn loopback_http_port(url: &str) -> Option<u16> {
    let rest = url.strip_prefix("http://127.0.0.1:")?;
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    let (port, after) = rest.split_at(digits);
    if !after.is_empty() && !after.starts_with(['/', '?', '#']) {
        return None;
    }
    port.parse().ok()
}

/// Returns true if `url` targets the `http://127.0.0.1:<port>` origin of a currently active
/// managed HTTP sidecar (used to permit `win.open` and calls from a full-screen sidecar page
/// without trusting arbitrary URLs).
pub fn is_active_http_sidecar_url(url: &str) -> bool {
    let Some(port) = loopback_http_port(url) else {
        return false;
    };
    SIDECARS.get().is_some_and(|reg| {
        lock(reg)
            .live
            .values()
            .any(|sc| sc.protocol == SidecarProtocol::Http && sc.port == Some(port))
    })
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
            if let Err((code, msg)) = ensure_running(&st, &px, &name).await {
                dispatch_start_error(&px, &name, code, &msg);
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
        "sidecar.stop" => handle_stop(proxy, params).await,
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
    let name = required_str(params, "name")?.to_string();
    let options = LaunchOptions {
        args: parse_args(params),
        env: collect_safe_env(params),
        cwd: params.get("cwd").and_then(Value::as_str).map(String::from),
    };
    let (sc, already_running) = start_instance(state, proxy, &name, options, None).await?;
    Ok(sc.started_reply(&name, already_running))
}

async fn handle_stop(proxy: &EventLoopProxy<HostEvent>, params: &Value) -> SysResult {
    let name = required_str(params, "name")?;
    let (running, restart_cancelled) = {
        let mut reg = lock(sidecar_registry());
        let cancelled = reg.restarting.remove(name).is_some();
        (reg.retire(name, None), cancelled)
    };
    if let Some(sc) = &running {
        stop_retired(sc).await;
    } else if restart_cancelled {
        // The page was told `restarting: true`; this one is not coming back after all.
        dispatch_exit(proxy, name, None, false);
    }
    let stopped = running.is_some() || restart_cancelled;
    Ok(json!({ "ok": true, "stopped": stopped, "name": name }))
}

/// Ends an instance that was already taken out of service with `Registry::retire`.
async fn stop_retired(sc: &LiveSidecar) {
    sc.fail("SIDECAR_STOPPED", "sidecar stopped");
    sc.process.stop(STOP_GRACE).await;
    lock(sidecar_registry()).leaving.remove(&sc.instance_id);
}

async fn handle_status(state: &Arc<RwLock<SharedAppState>>, params: &Value) -> SysResult {
    let name = required_str(params, "name")?;
    let cfg = lookup_sidecar_config(state, name)?;
    let reg = lock(sidecar_registry());
    if let Some(sc) = reg.live.get(name) {
        Ok(json!({
            "name": name,
            "running": true,
            "ready": sc.is_ready(),
            "pid": sc.pid,
            "protocol": protocol_str(sc.protocol),
            "port": sc.port,
            "url": sc.url(),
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
    let reg = lock(sidecar_registry());
    let items: Vec<Value> = declared
        .into_iter()
        .map(|(name, proto)| {
            if let Some(sc) = reg.live.get(&name) {
                json!({
                    "name": name,
                    "running": true,
                    "ready": sc.is_ready(),
                    "pid": sc.pid,
                    "protocol": protocol_str(sc.protocol),
                    "port": sc.port,
                    "url": sc.url(),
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

    let sc = ensure_running(state, proxy, &name).await?;

    let call_id = format!("sc_{}", NEXT_CALL_ID.fetch_add(1, Ordering::Relaxed));
    let payload_line = format!(
        "{}\n",
        serde_json::to_string(&json!({
            "id": call_id,
            "method": rpc_method,
            "params": rpc_params,
        }))
        .unwrap_or_else(|_| "{}".into())
    );

    let budget = Duration::from_millis(timeout_ms);
    let reply = tokio::time::timeout(budget, exchange(&sc, &call_id, payload_line)).await;
    lock(&sc.pending_calls).remove(&call_id);
    match reply {
        Ok(Ok(Some(Ok(result)))) => Ok(result),
        Ok(Ok(Some(Err((code, msg))))) => Err((leak_or_map_code(&code), msg)),
        Ok(Ok(None)) => Err((
            "SIDECAR_EXITED",
            format!("sidecar '{name}' exited before replying to '{rpc_method}'"),
        )),
        Ok(Err(e)) => Err(("IO_ERROR", format!("sidecar '{name}' write failed: {e}"))),
        Err(_) => Err((
            "TIMEOUT",
            format!("sidecar '{name}' call '{rpc_method}' timed out after {timeout_ms}ms"),
        )),
    }
}

/// Sends one JSONL request and waits for its reply (`None` if the sidecar went away). Giving up
/// early never cuts the line short: the queue still delivers it whole, so the next call is not
/// glued to half a message.
async fn exchange(
    sc: &LiveSidecar,
    call_id: &str,
    line: String,
) -> Result<Option<CallReply>, String> {
    let (tx, mut reply) = oneshot::channel();
    lock(&sc.pending_calls).insert(call_id.to_string(), tx);
    let written = sc
        .process
        .stdin()
        .ok_or("its input is already closed")?
        .push(line.into_bytes())?;
    tokio::select! {
        biased;
        answered = &mut reply => return Ok(answered.ok()),
        sent = written.finish() => sent?,
    }
    Ok(reply.await.ok())
}

async fn handle_send(
    state: &Arc<RwLock<SharedAppState>>,
    proxy: &EventLoopProxy<HostEvent>,
    params: &Value,
) -> SysResult {
    let name = required_str(params, "name")?.to_string();
    let _cfg = lookup_sidecar_config(state, &name)?;
    let sc = ensure_running(state, proxy, &name).await?;

    let raw_data = match params.get("data") {
        Some(Value::String(s)) => s.clone(),
        Some(other) => format!("{}\n", serde_json::to_string(other).unwrap_or_default()),
        None => return Err(("INVALID_PARAMS", "missing param 'data'".into())),
    };
    let bytes = raw_data.len();
    let failed = |e: String| ("IO_ERROR", format!("sidecar '{name}' write failed: {e}"));
    let written = sc
        .process
        .stdin()
        .ok_or_else(|| failed("its input is already closed".into()))?
        .push(raw_data.into_bytes())
        .map_err(failed)?;
    written.finish().await.map_err(failed)?;
    Ok(json!({ "ok": true, "bytes": bytes }))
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

    let sc = ensure_running(state, proxy, &name).await?;
    let port = sc
        .port
        .ok_or(("INTERNAL", format!("sidecar '{name}' has no bound port")))?;
    let token = sc.token.clone().unwrap_or_default();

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
) -> Result<Arc<LiveSidecar>, (&'static str, String)> {
    start_instance(state, proxy, name, LaunchOptions::default(), None)
        .await
        .map(|(sc, _)| sc)
}

type StartOutcome = Result<(Arc<LiveSidecar>, bool), (&'static str, String)>;

/// Returns the running instance of `name`, starting it if needed, once it is ready. The flag tells
/// whether it was already running.
fn start_instance<'a>(
    state: &'a Arc<RwLock<SharedAppState>>,
    proxy: &'a EventLoopProxy<HostEvent>,
    name: &'a str,
    options: LaunchOptions,
    restart: Option<Restart>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = StartOutcome> + Send + 'a>> {
    Box::pin(async move {
        let cfg = lookup_sidecar_config(state, name)?;

        // Serialize check + spawn + insert so concurrent callers (e.g. `auto_start = true` racing
        // with frontend `sidecar.start()`) never double-spawn AND wait until HTTP readiness completes.
        let gate = spawn_gate().lock().await;
        let existing = {
            let reg = lock(sidecar_registry());
            if !reg.may_restart(name, restart) {
                return Err(restart_cancelled(name));
            }
            let existing = reg.live.get(name).cloned();
            if existing.is_none() && reg.live.len() >= MAX_ACTIVE_SIDECARS {
                return Err((
                    "LIMIT_EXCEEDED",
                    format!("maximum concurrent sidecars ({MAX_ACTIVE_SIDECARS}) reached"),
                ));
            }
            existing
        };
        if let Some(sc) = existing {
            drop(gate);
            sc.wait_ready().await?;
            return Ok((sc, true));
        }

        let (bin_path, cwd, app_id, data_dir) =
            resolve_sidecar_launch(state, name, &cfg, options.cwd.as_deref())?;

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
        args.extend(options.args.iter().cloned());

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
        for (k, v) in &options.env {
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
        let stdout = child
            .stdout
            .take()
            .ok_or(("INTERNAL", "failed to capture sidecar stdout".into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or(("INTERNAL", "failed to capture sidecar stderr".into()))?;

        let sc = Arc::new(LiveSidecar {
            instance_id: NEXT_INSTANCE_ID.fetch_add(1, Ordering::Relaxed),
            protocol: cfg.protocol,
            pid,
            port,
            token: token.clone(),
            bin_path,
            process: ManagedChild::new(child),
            pending_calls: Mutex::default(),
            ready: watch::Sender::new(if port.is_some() {
                ReadyState::Starting
            } else {
                ReadyState::Ready
            }),
            restart_count: restart.map_or(0, |r| r.attempt),
            options,
        });
        {
            let mut reg = lock(sidecar_registry());
            // Returning drops the only handle, which kills the process just spawned.
            if SHUTTING_DOWN.load(Ordering::SeqCst) {
                return Err(("CANCELLED", "the app is quitting".into()));
            }
            if !reg.may_restart(name, restart) {
                return Err(restart_cancelled(name));
            }
            reg.restarting.remove(name);
            reg.live.insert(name.to_string(), sc.clone());
        }
        drop(gate);

        tokio::spawn(supervise(
            state.clone(),
            proxy.clone(),
            name.to_string(),
            cfg.restart,
            sc.clone(),
            stdout,
        ));

        let name_err = name.to_string();
        let proxy_err = proxy.clone();
        tokio::spawn(for_each_line(stderr, move |line| {
            dispatch_sidecar_event(
                &proxy_err,
                &json!({
                    "name": name_err,
                    "type": "stderr",
                    "stream": "stderr",
                    "data": line,
                }),
            );
        }));

        // For `http` protocol sidecars, wait for the loopback server to accept connections/health check
        // BEFORE transitioning ReadyState::Ready so concurrent `sidecar.start()` callers never race.
        if let Some(bound_port) = port {
            let ready_ms = cfg
                .ready_timeout_ms
                .unwrap_or(DEFAULT_HTTP_READY_MS)
                .clamp(200, 60_000);
            if let Err((code, msg)) = wait_for_http_ready(
                name,
                sc.instance_id,
                bound_port,
                cfg.health_path.as_deref(),
                token.as_deref(),
                Duration::from_millis(ready_ms),
            )
            .await
            {
                // Only this instance: if it crashed, its automatic restart may already be underway.
                let hung = lock(sidecar_registry()).retire(name, Some(sc.instance_id));
                if let Some(sc) = hung {
                    sc.ready.send_replace(ReadyState::Failed(msg.clone()));
                    stop_retired(&sc).await;
                }
                return Err((code, msg));
            }
            // Not if it was stopped in the meantime.
            sc.ready.send_if_modified(|state| {
                let starting = *state == ReadyState::Starting;
                if starting {
                    *state = ReadyState::Ready;
                }
                starting
            });
            sc.wait_ready().await?;
        }

        Ok((sc, false))
    })
}

fn restart_cancelled(name: &str) -> (&'static str, String) {
    (
        "SIDECAR_STOPPED",
        format!("the restart of sidecar '{name}' was cancelled"),
    )
}

/// Relays stdout until the process ends, then reports the exit and restarts it if it crashed.
async fn supervise(
    state: Arc<RwLock<SharedAppState>>,
    proxy: EventLoopProxy<HostEvent>,
    name: String,
    policy: SidecarRestartPolicy,
    sc: Arc<LiveSidecar>,
    stdout: tokio::process::ChildStdout,
) {
    for_each_line(stdout, |line| handle_stdout_line(&proxy, &name, &sc, line)).await;

    // `None` if it was stopped on purpose. A restart is announced before the exit status is known,
    // so a `sidecar.stop` arriving in between still finds something to cancel.
    let crashed = {
        let mut reg = lock(sidecar_registry());
        let crashed = reg.retire(&name, Some(sc.instance_id));
        if crashed.is_some()
            && policy == SidecarRestartPolicy::OnFailure
            && sc.restart_count < MAX_AUTO_RESTARTS
            && !SHUTTING_DOWN.load(Ordering::SeqCst)
        {
            reg.restarting.insert(name.clone(), sc.instance_id);
        }
        crashed
    };
    if crashed.is_none() {
        dispatch_exit(&proxy, &name, None, false);
        return;
    }

    let status = sc.process.stop(EXIT_GRACE).await;
    let exit_code = status.and_then(|s| s.code());
    let restarting = {
        let mut reg = lock(sidecar_registry());
        reg.leaving.remove(&sc.instance_id);
        let announced = reg.restarting.get(&name) == Some(&sc.instance_id);
        if announced && exit_code == Some(0) {
            reg.restarting.remove(&name);
        }
        announced && exit_code != Some(0)
    };
    sc.fail(
        "SIDECAR_EXITED",
        &format!("sidecar '{name}' exited ({exit_code:?})"),
    );
    dispatch_exit(&proxy, &name, exit_code, restarting);
    if !restarting {
        return;
    }

    let restart = Restart {
        of: sc.instance_id,
        attempt: sc.restart_count + 1,
    };
    let backoff_ms = (200u64 << (restart.attempt.saturating_sub(1).min(4))).min(5000);
    tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
    let options = sc.options.clone();
    if let Err((code, msg)) = start_instance(&state, &proxy, &name, options, Some(restart)).await {
        // The entry is gone if the restart was cancelled, or if the new instance came up far enough
        // to report on itself. Otherwise nobody else tells the page that it is not coming back.
        let gave_up = {
            let mut reg = lock(sidecar_registry());
            let ours = reg.may_restart(&name, Some(restart));
            if ours {
                reg.restarting.remove(&name);
            }
            ours
        };
        if gave_up {
            dispatch_start_error(&proxy, &name, code, &msg);
        }
    }
}

fn handle_stdout_line(
    proxy: &EventLoopProxy<HostEvent>,
    name: &str,
    sc: &LiveSidecar,
    line: String,
) {
    let mut data = Value::String(line);
    if sc.protocol == SidecarProtocol::Jsonl {
        if let Some(parsed) = data
            .as_str()
            .and_then(|l| serde_json::from_str::<Value>(l).ok())
        {
            let waiting = parsed
                .get("id")
                .and_then(Value::as_str)
                .and_then(|id| lock(&sc.pending_calls).remove(id));
            if let Some(tx) = waiting {
                let _ = tx.send(parse_call_reply(&parsed));
                return;
            }
            data = parsed;
        }
    }
    dispatch_sidecar_event(
        proxy,
        &json!({
            "name": name,
            "type": "message",
            "stream": "stdout",
            "data": data,
        }),
    );
}

fn parse_call_reply(reply: &Value) -> CallReply {
    let Some(err) = reply.get("error").filter(|v| !v.is_null()) else {
        return Ok(reply.get("result").cloned().unwrap_or(Value::Null));
    };
    let code = err.get("code").and_then(Value::as_str);
    let msg = err.get("message").and_then(Value::as_str);
    Err((
        code.unwrap_or("SIDECAR_ERROR").to_string(),
        msg.map_or_else(|| err.to_string(), String::from),
    ))
}

fn dispatch_exit(
    proxy: &EventLoopProxy<HostEvent>,
    name: &str,
    code: Option<i32>,
    restarting: bool,
) {
    dispatch_sidecar_event(
        proxy,
        &json!({
            "name": name,
            "type": "exit",
            "code": code,
            "restarting": restarting,
        }),
    );
}

fn dispatch_start_error(proxy: &EventLoopProxy<HostEvent>, name: &str, code: &str, msg: &str) {
    dispatch_sidecar_event(
        proxy,
        &json!({
            "name": name,
            "type": "error",
            "code": code,
            "message": msg,
        }),
    );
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
        let current = lock(sidecar_registry())
            .live
            .get(name)
            .map(|sc| sc.instance_id);
        if current != Some(instance_id) {
            return Err((
                "SIDECAR_EXITED",
                format!("HTTP sidecar '{name}' exited before listening on 127.0.0.1:{port}"),
            ));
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
    let Some(reg) = SIDECARS.get() else { return };
    let mut reg = lock(reg);
    reg.restarting.clear();
    for (_, sc) in reg.live.drain() {
        sc.process.kill_now();
    }
    for (_, sc) in reg.leaving.drain() {
        sc.process.kill_now();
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

    /// A sidecar that waits for input.
    #[cfg(unix)]
    fn idle_sidecar(instance_id: u64) -> Arc<LiveSidecar> {
        let child = Command::new("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        Arc::new(LiveSidecar {
            instance_id,
            protocol: SidecarProtocol::Http,
            pid: child.id(),
            port: None,
            token: None,
            bin_path: "cat".into(),
            process: ManagedChild::new(child),
            pending_calls: Mutex::default(),
            ready: watch::Sender::new(ReadyState::Starting),
            restart_count: 0,
            options: LaunchOptions::default(),
        })
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_registry_tells_instances_of_a_sidecar_apart() {
        let mut registry = Registry::default();
        registry.live.insert("db".into(), idle_sidecar(2));
        // The first instance hung and is reported late, when the second one is running already.
        assert!(registry.retire("db", Some(1)).is_none());
        assert!(registry.retire("other", None).is_none());
        let retired = registry.retire("db", Some(2)).unwrap();
        assert_eq!(retired.instance_id, 2);
        assert!(registry.live.is_empty());
        assert!(
            registry.leaving.contains_key(&2),
            "quitting has to end it as long as it runs"
        );

        let restart = |of| Some(Restart { of, attempt: 1 });
        assert!(!registry.may_restart("db", restart(2)));
        registry.restarting.insert("db".into(), 2);
        assert!(registry.may_restart("db", restart(2)));
        assert!(!registry.may_restart("db", restart(1)));
        // `sidecar.stop` while the restart is due. Starting it by hand is still possible.
        registry.restarting.remove("db");
        assert!(!registry.may_restart("db", restart(2)));
        assert!(registry.may_restart("db", None));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stopping_a_sidecar_answers_everyone_who_waits_for_it() {
        let sc = idle_sidecar(u64::MAX);
        let (sender, call) = oneshot::channel();
        lock(&sc.pending_calls).insert("1".into(), sender);
        let waiting = tokio::spawn({
            let sc = sc.clone();
            async move { sc.wait_ready().await }
        });
        tokio::task::yield_now().await;
        stop_retired(&sc).await;
        assert_eq!(call.await.unwrap().unwrap_err().0, "SIDECAR_STOPPED");
        assert_eq!(waiting.await.unwrap().unwrap_err().0, "SIDECAR_EXITED");
        let stdin = sc.process.stdin().unwrap();
        assert!(stdin.push(b"late".to_vec()).is_err());
        let pid = sc.pid.unwrap() as i32;
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1, "still running");
    }
}
