use crate::host::{HostEvent, SharedAppState};
use crate::sys::{required_str, SysResult};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, Instant};
use tao::event_loop::EventLoopProxy;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::Mutex;

const DEFAULT_TIMEOUT_MS: u64 = 30_000;
const MAX_TIMEOUT_MS: u64 = 120_000;
const MAX_OUTPUT_BYTES: usize = 2 * 1024 * 1024;
const MAX_STREAM_PROCS: usize = 16;

struct LiveProc {
    child: Child,
    stdin: Option<ChildStdin>,
}

static PROCS: OnceLock<Arc<Mutex<HashMap<String, LiveProc>>>> = OnceLock::new();
static NEXT_PROC_ID: AtomicU64 = AtomicU64::new(1);

fn proc_registry() -> &'static Arc<Mutex<HashMap<String, LiveProc>>> {
    PROCS.get_or_init(|| Arc::new(Mutex::new(HashMap::new())))
}

pub async fn handle(
    state: &Arc<RwLock<SharedAppState>>,
    proxy: &EventLoopProxy<HostEvent>,
    method: &str,
    params: &Value,
) -> SysResult {
    match method {
        "exec.run" => handle_run(state, params).await,
        "exec.which" => handle_which(state, params),
        "exec.spawn" => handle_spawn(state, proxy, params).await,
        "exec.write" => handle_write(params).await,
        "exec.closeStdin" => handle_close_stdin(params).await,
        "exec.kill" => handle_kill(params).await,
        _ => Err(("UNKNOWN_METHOD", format!("unknown exec method '{method}'"))),
    }
}

fn handle_which(state: &Arc<RwLock<SharedAppState>>, params: &Value) -> SysResult {
    let program = required_str(params, "program")?;
    {
        let guard = state
            .read()
            .map_err(|_| ("INTERNAL", "state lock poisoned".into()))?;
        guard
            .policy
            .check_exec(program)
            .map_err(|e| ("PERMISSION_DENIED", e.to_string()))?;
    }
    let resolved = resolve_bare_program(program);
    Ok(json!({
        "found": resolved.is_some(),
        "path": resolved.map(|p| p.to_string_lossy().into_owned()),
    }))
}

async fn handle_run(state: &Arc<RwLock<SharedAppState>>, params: &Value) -> SysResult {
    let program = required_str(params, "program")?.to_string();
    let args = parse_args(params);
    let timeout_ms = params
        .get("timeoutMs")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_TIMEOUT_MS)
        .clamp(100, MAX_TIMEOUT_MS);

    let cwd = check_exec_and_cwd(state, &program, params)?;
    let bin = resolve_bare_program(&program).unwrap_or_else(|| PathBuf::from(&program));
    let enriched_path = build_enriched_path(bin.parent());

    let started = Instant::now();
    let mut cmd = Command::new(&bin);
    cmd.args(&args)
        .current_dir(&cwd)
        .env("PATH", &enriched_path)
        .kill_on_drop(true);
    configure_no_window(&mut cmd);
    apply_extra_env(&mut cmd, params);

    let output = tokio::time::timeout(Duration::from_millis(timeout_ms), cmd.output())
        .await
        .map_err(|_| {
            (
                "TIMEOUT",
                format!("exec '{program}' timed out after {timeout_ms}ms"),
            )
        })?
        .map_err(|e| ("IO_ERROR", format!("failed to spawn '{program}': {e}")))?;

    let stdout_truncated = output.stdout.len() > MAX_OUTPUT_BYTES;
    let stderr_truncated = output.stderr.len() > MAX_OUTPUT_BYTES;
    let stdout =
        String::from_utf8_lossy(&output.stdout[..output.stdout.len().min(MAX_OUTPUT_BYTES)])
            .into_owned();
    let stderr =
        String::from_utf8_lossy(&output.stderr[..output.stderr.len().min(MAX_OUTPUT_BYTES)])
            .into_owned();

    Ok(json!({
        "code": output.status.code().unwrap_or(-1),
        "ok": output.status.success(),
        "stdout": stdout,
        "stderr": stderr,
        "binaryPath": bin.to_string_lossy(),
        "truncated": stdout_truncated || stderr_truncated,
        "durationMs": started.elapsed().as_millis(),
    }))
}

async fn handle_spawn(
    state: &Arc<RwLock<SharedAppState>>,
    proxy: &EventLoopProxy<HostEvent>,
    params: &Value,
) -> SysResult {
    let program = required_str(params, "program")?.to_string();
    let args = parse_args(params);
    let cwd = check_exec_and_cwd(state, &program, params)?;

    {
        let reg = proc_registry().lock().await;
        if reg.len() >= MAX_STREAM_PROCS {
            return Err((
                "LIMIT_EXCEEDED",
                format!("maximum concurrent spawned processes ({MAX_STREAM_PROCS}) reached"),
            ));
        }
    }

    let bin = resolve_bare_program(&program).unwrap_or_else(|| PathBuf::from(&program));
    let enriched_path = build_enriched_path(bin.parent());

    let mut cmd = Command::new(&bin);
    cmd.args(&args)
        .current_dir(&cwd)
        .env("PATH", &enriched_path)
        .env("NO_COLOR", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    configure_no_window(&mut cmd);
    apply_extra_env(&mut cmd, params);

    let mut child = cmd
        .spawn()
        .map_err(|e| ("IO_ERROR", format!("failed to spawn '{program}': {e}")))?;
    let pid = child.id();
    let stdin = child
        .stdin
        .take()
        .ok_or(("INTERNAL", "failed to attach stdin".into()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or(("INTERNAL", "failed to attach stdout".into()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or(("INTERNAL", "failed to attach stderr".into()))?;

    let id = format!("proc_{}", NEXT_PROC_ID.fetch_add(1, Ordering::Relaxed));
    {
        let mut reg = proc_registry().lock().await;
        reg.insert(
            id.clone(),
            LiveProc {
                child,
                stdin: Some(stdin),
            },
        );
    }

    // Strict byte-level LF reader for stdout (never splits on U+2028/U+2029 inside JSONL)
    let id_out = id.clone();
    let proxy_out = proxy.clone();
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
                    dispatch_proc_event(&proxy_out, &id_out, "stdout", Value::String(line), None);
                }
                Err(_) => break,
            }
        }
        // Reap exit status when stdout closes
        let exit_code = {
            let mut reg = proc_registry().lock().await;
            if let Some(mut entry) = reg.remove(&id_out) {
                drop(entry.stdin.take());
                match tokio::time::timeout(Duration::from_millis(1500), entry.child.wait()).await {
                    Ok(Ok(st)) => st.code(),
                    _ => {
                        let _ = entry.child.kill().await;
                        None
                    }
                }
            } else {
                None
            }
        };
        dispatch_proc_event(&proxy_out, &id_out, "exit", Value::Null, exit_code);
    });

    // Strict byte-level LF reader for stderr
    let id_err = id.clone();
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
                    dispatch_proc_event(&proxy_err, &id_err, "stderr", Value::String(line), None);
                }
                Err(_) => break,
            }
        }
    });

    Ok(json!({
        "id": id,
        "pid": pid,
        "binaryPath": bin.to_string_lossy(),
        "cwd": cwd.to_string_lossy(),
    }))
}

async fn handle_write(params: &Value) -> SysResult {
    let id = required_str(params, "id")?;
    let data = required_str(params, "data")?;
    let mut reg = proc_registry().lock().await;
    let entry = reg
        .get_mut(id)
        .ok_or(("NOT_FOUND", format!("process '{id}' is not running")))?;
    let stdin = entry
        .stdin
        .as_mut()
        .ok_or(("IO_ERROR", format!("stdin for '{id}' is already closed")))?;
    stdin
        .write_all(data.as_bytes())
        .await
        .map_err(|e| ("IO_ERROR", format!("stdin write failed: {e}")))?;
    stdin
        .flush()
        .await
        .map_err(|e| ("IO_ERROR", format!("stdin flush failed: {e}")))?;
    Ok(json!({ "ok": true, "bytes": data.len() }))
}

async fn handle_close_stdin(params: &Value) -> SysResult {
    let id = required_str(params, "id")?;
    let mut reg = proc_registry().lock().await;
    if let Some(entry) = reg.get_mut(id) {
        drop(entry.stdin.take());
    }
    Ok(json!({ "ok": true }))
}

async fn handle_kill(params: &Value) -> SysResult {
    let id = required_str(params, "id")?;
    let entry = {
        let mut reg = proc_registry().lock().await;
        reg.remove(id)
    };
    if let Some(mut proc) = entry {
        drop(proc.stdin.take());
        let waited = tokio::time::timeout(Duration::from_millis(450), proc.child.wait()).await;
        if waited.is_err() {
            let _ = proc.child.kill().await;
        }
        Ok(json!({ "ok": true, "killed": true }))
    } else {
        Ok(json!({ "ok": true, "killed": false }))
    }
}

pub fn kill_all_blocking() {
    if let Some(reg) = PROCS.get() {
        if let Ok(mut map) = reg.try_lock() {
            for (_, mut proc) in map.drain() {
                drop(proc.stdin.take());
                let _ = proc.child.start_kill();
            }
        }
    }
}

fn dispatch_proc_event(
    proxy: &EventLoopProxy<HostEvent>,
    id: &str,
    stream: &str,
    line: Value,
    code: Option<i32>,
) {
    let payload = json!({
        "id": id,
        "stream": stream,
        "line": line,
        "code": code,
    });
    let serialized = serde_json::to_string(&payload)
        .unwrap_or_else(|_| "null".into())
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    let script =
        format!("window.__pottoInternal && window.__pottoInternal.dispatchProc({serialized});");
    let _ = proxy.send_event(HostEvent::EvalScript {
        label: None,
        script,
    });
}

fn check_exec_and_cwd(
    state: &Arc<RwLock<SharedAppState>>,
    program: &str,
    params: &Value,
) -> Result<PathBuf, (&'static str, String)> {
    let guard = state
        .read()
        .map_err(|_| ("INTERNAL", "state lock poisoned".into()))?;
    guard
        .policy
        .check_exec(program)
        .map_err(|e| ("PERMISSION_DENIED", e.to_string()))?;

    if let Some(raw_cwd) = params.get("cwd").and_then(Value::as_str) {
        guard
            .policy
            .check_fs_read(Path::new(raw_cwd))
            .map_err(|e| ("PERMISSION_DENIED", e.to_string()))
    } else {
        Ok(guard.app_dir.clone())
    }
}

pub(crate) fn parse_args(params: &Value) -> Vec<String> {
    params
        .get("args")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|v| {
                    v.as_str()
                        .map(String::from)
                        .unwrap_or_else(|| v.to_string())
                })
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn configure_no_window(_cmd: &mut Command) {
    #[cfg(target_os = "windows")]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        _cmd.creation_flags(CREATE_NO_WINDOW);
    }
}

pub(crate) fn apply_extra_env(cmd: &mut Command, params: &Value) {
    if let Some(map) = params.get("env").and_then(Value::as_object) {
        for (k, v) in map {
            if let Some(val) = v.as_str() {
                // Never allow overriding dynamic linker hijacking vars
                let upper = k.to_ascii_uppercase();
                if upper.starts_with("DYLD_") || upper.starts_with("LD_") {
                    continue;
                }
                cmd.env(k, val);
            }
        }
    }
}

fn extra_bin_dirs() -> Vec<PathBuf> {
    let mut dirs_list = Vec::new();
    if let Some(path_var) = std::env::var_os("PATH") {
        dirs_list.extend(std::env::split_paths(&path_var));
    }
    if let Some(home) = dirs::home_dir() {
        // NVM node versions (newest first)
        let nvm_dir = home.join(".nvm/versions/node");
        if let Ok(rd) = std::fs::read_dir(&nvm_dir) {
            let mut versions: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path().join("bin"))
                .filter(|p| p.is_dir())
                .collect();
            versions.sort();
            versions.reverse();
            dirs_list.extend(versions);
        }
        for rel in [
            ".local/bin",
            ".volta/bin",
            ".fnm/current/bin",
            ".cargo/bin",
            ".npm-global/bin",
            ".pnpm",
            "Library/pnpm",
        ] {
            let p = home.join(rel);
            if p.is_dir() {
                dirs_list.push(p);
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            let p = PathBuf::from(appdata).join("npm");
            if p.is_dir() {
                dirs_list.push(p);
            }
        }
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            let base = PathBuf::from(local);
            for rel in ["pnpm", "Programs\\nodejs", "potto\\bin"] {
                let p = base.join(rel);
                if p.is_dir() {
                    dirs_list.push(p);
                }
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    for sys in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"] {
        let p = PathBuf::from(sys);
        if p.is_dir() {
            dirs_list.push(p);
        }
    }
    dirs_list
}

pub(crate) fn resolve_bare_program(program: &str) -> Option<PathBuf> {
    for dir in extra_bin_dirs() {
        #[cfg(target_os = "windows")]
        {
            let exts: Vec<String> = std::env::var("PATHEXT")
                .ok()
                .map(|v| {
                    v.split(';')
                        .filter(|s| !s.trim().is_empty())
                        .map(|s| s.trim().to_ascii_lowercase())
                        .collect()
                })
                .filter(|v: &Vec<String>| !v.is_empty())
                .unwrap_or_else(|| {
                    vec![".exe".into(), ".cmd".into(), ".bat".into(), ".com".into()]
                });
            for ext in &exts {
                let c = dir.join(format!("{program}{ext}"));
                if c.is_file() {
                    return Some(c);
                }
            }
        }
        let cand = dir.join(program);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

pub(crate) fn build_enriched_path(priority_dir: Option<&Path>) -> std::ffi::OsString {
    let mut seen = std::collections::HashSet::new();
    let mut all = Vec::new();
    if let Some(p) = priority_dir {
        let pb = p.to_path_buf();
        if seen.insert(pb.clone()) {
            all.push(pb);
        }
    }
    for d in extra_bin_dirs() {
        if seen.insert(d.clone()) {
            all.push(d);
        }
    }
    std::env::join_paths(all).unwrap_or_else(|_| std::env::var_os("PATH").unwrap_or_default())
}
