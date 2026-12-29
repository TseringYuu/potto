use crate::host::{HostEvent, SharedAppState};
use crate::sys::child::{for_each_line, ManagedChild};
use crate::sys::page::PageOwner;
use crate::sys::{lock, required_str, SysResult};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};
use tao::event_loop::EventLoopProxy;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

const DEFAULT_TIMEOUT_MS: u64 = 30_000;
const MAX_TIMEOUT_MS: u64 = 120_000;
const MAX_OUTPUT_BYTES: usize = 2 * 1024 * 1024;
const MAX_STREAM_PROCS: usize = 16;
/// How long a process may take to leave on its own after its stdin closed.
const KILL_GRACE: Duration = Duration::from_millis(450);
/// How long to wait for the exit status once stdout closed.
const EXIT_GRACE: Duration = Duration::from_millis(1500);

struct LiveProc {
    owner: PageOwner,
    child: ManagedChild,
    /// Stopped on purpose, so the page gets no exit code.
    killed: AtomicBool,
}

impl LiveProc {
    fn new(owner: &PageOwner, child: ManagedChild) -> Arc<Self> {
        Arc::new(Self {
            owner: owner.clone(),
            child,
            killed: AtomicBool::new(false),
        })
    }

    /// `exec.run` has no input and does not count towards `MAX_STREAM_PROCS`.
    fn is_streaming(&self) -> bool {
        self.child.stdin().is_some()
    }

    fn kill_now(&self) {
        self.killed.store(true, Ordering::Release);
        self.child.kill_now();
    }
}

/// Held only to look up, add or drop a handle. Never across a write or a wait: one stuck process
/// must not freeze `exec.*` for the others or make shutdown skip them.
static PROCS: OnceLock<Mutex<HashMap<String, Arc<LiveProc>>>> = OnceLock::new();
static NEXT_PROC_ID: AtomicU64 = AtomicU64::new(1);

fn proc_registry() -> &'static Mutex<HashMap<String, Arc<LiveProc>>> {
    PROCS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn find_proc(id: &str) -> Option<Arc<LiveProc>> {
    lock(proc_registry())
        .get(id)
        .filter(|p| p.is_streaming())
        .cloned()
}

fn check_stream_limit(reg: &HashMap<String, Arc<LiveProc>>) -> Result<(), (&'static str, String)> {
    if reg.values().filter(|p| p.is_streaming()).count() >= MAX_STREAM_PROCS {
        return Err((
            "LIMIT_EXCEEDED",
            format!("maximum concurrent spawned processes ({MAX_STREAM_PROCS}) reached"),
        ));
    }
    Ok(())
}

/// Dropping the rejected `LiveProc` kills its child (`kill_on_drop`).
fn register_proc(id: &str, proc: Arc<LiveProc>) -> Result<(), (&'static str, String)> {
    let mut reg = lock(proc_registry());
    if !proc.owner.is_live() {
        return Err((
            "CANCELLED",
            "the page that started this process is gone".into(),
        ));
    }
    if proc.is_streaming() {
        check_stream_limit(&reg)?;
    }
    reg.insert(id.to_string(), proc);
    Ok(())
}

pub async fn handle(
    state: &Arc<RwLock<SharedAppState>>,
    proxy: &EventLoopProxy<HostEvent>,
    owner: &PageOwner,
    method: &str,
    params: &Value,
) -> SysResult {
    match method {
        "exec.run" => handle_run(state, owner, params).await,
        "exec.which" => handle_which(state, params),
        "exec.spawn" => handle_spawn(state, proxy, owner, params).await,
        "exec.write" => handle_write(params).await,
        "exec.closeStdin" => handle_close_stdin(params),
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

/// Reads `source` to the end but keeps at most `cap` bytes, so a chatty program can neither exhaust
/// memory nor stall on a full pipe.
async fn read_capped<R>(mut source: R, cap: usize) -> std::io::Result<(Vec<u8>, bool)>
where
    R: AsyncRead + Unpin,
{
    let mut kept = Vec::new();
    let mut truncated = false;
    let mut chunk = vec![0u8; 16 * 1024];
    loop {
        let n = source.read(&mut chunk).await?;
        if n == 0 {
            return Ok((kept, truncated));
        }
        let room = cap - kept.len();
        truncated |= n > room;
        kept.extend_from_slice(&chunk[..n.min(room)]);
    }
}

async fn handle_run(
    state: &Arc<RwLock<SharedAppState>>,
    owner: &PageOwner,
    params: &Value,
) -> SysResult {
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
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    configure_no_window(&mut cmd);
    apply_extra_env(&mut cmd, params);

    let mut child = cmd
        .spawn()
        .map_err(|e| ("IO_ERROR", format!("failed to spawn '{program}': {e}")))?;
    let stdout = child
        .stdout
        .take()
        .ok_or(("INTERNAL", "failed to attach stdout".into()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or(("INTERNAL", "failed to attach stderr".into()))?;

    // Registered so a reload or quit reaps it like any other process.
    let id = format!("run_{}", NEXT_PROC_ID.fetch_add(1, Ordering::Relaxed));
    let proc = LiveProc::new(owner, ManagedChild::new(child));
    register_proc(&id, proc.clone())?;

    let budget = Duration::from_millis(timeout_ms);
    let finished = tokio::time::timeout(budget, async {
        let (out, err) = tokio::try_join!(
            read_capped(stdout, MAX_OUTPUT_BYTES),
            read_capped(stderr, MAX_OUTPUT_BYTES),
        )?;
        let status = proc.child.wait_exit(budget).await;
        std::io::Result::Ok((out, err, status))
    })
    .await;
    if !matches!(finished, Ok(Ok((_, _, Some(_))))) {
        proc.kill_now();
    }
    lock(proc_registry()).remove(&id);

    let ((stdout, stdout_truncated), (stderr, stderr_truncated), status) = match finished {
        Ok(Ok((out, err, Some(status)))) => (out, err, status),
        Ok(Err(e)) => {
            return Err(("IO_ERROR", format!("reading from '{program}' failed: {e}")));
        }
        Ok(Ok((_, _, None))) | Err(_) => {
            return Err((
                "TIMEOUT",
                format!("exec '{program}' timed out after {timeout_ms}ms"),
            ));
        }
    };

    Ok(json!({
        "code": status.code().unwrap_or(-1),
        "ok": status.success(),
        "stdout": String::from_utf8_lossy(&stdout),
        "stderr": String::from_utf8_lossy(&stderr),
        "binaryPath": bin.to_string_lossy(),
        "truncated": stdout_truncated || stderr_truncated,
        "durationMs": started.elapsed().as_millis(),
    }))
}

async fn handle_spawn(
    state: &Arc<RwLock<SharedAppState>>,
    proxy: &EventLoopProxy<HostEvent>,
    owner: &PageOwner,
    params: &Value,
) -> SysResult {
    let program = required_str(params, "program")?.to_string();
    let args = parse_args(params);
    let cwd = check_exec_and_cwd(state, &program, params)?;
    check_stream_limit(&lock(proc_registry()))?;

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
    let stdout = child
        .stdout
        .take()
        .ok_or(("INTERNAL", "failed to attach stdout".into()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or(("INTERNAL", "failed to attach stderr".into()))?;

    let id = format!("proc_{}", NEXT_PROC_ID.fetch_add(1, Ordering::Relaxed));
    let proc = LiveProc::new(owner, ManagedChild::new(child));
    register_proc(&id, proc.clone())?;

    let id_out = id.clone();
    let proxy_out = proxy.clone();
    tokio::spawn(async move {
        for_each_line(stdout, |line| {
            dispatch_proc_event(&proxy_out, &id_out, "stdout", Value::String(line), None);
        })
        .await;
        // The handle stays registered until the process is gone so a quit still finds it.
        let status = proc.child.stop(EXIT_GRACE).await;
        lock(proc_registry()).remove(&id_out);
        let exit_code = if proc.killed.load(Ordering::Acquire) {
            None
        } else {
            status.and_then(|s| s.code())
        };
        dispatch_proc_event(&proxy_out, &id_out, "exit", Value::Null, exit_code);
    });

    let id_err = id.clone();
    let proxy_err = proxy.clone();
    tokio::spawn(for_each_line(stderr, move |line| {
        dispatch_proc_event(&proxy_err, &id_err, "stderr", Value::String(line), None);
    }));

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
    let not_running = || ("NOT_FOUND", format!("process '{id}' is not running"));
    let written = find_proc(id)
        .as_ref()
        .and_then(|proc| proc.child.stdin())
        .ok_or_else(not_running)?
        .push(data.as_bytes().to_vec())
        .map_err(|e| ("IO_ERROR", format!("cannot write to '{id}': {e}")))?;
    written
        .finish()
        .await
        .map_err(|e| ("IO_ERROR", format!("stdin write to '{id}' failed: {e}")))?;
    Ok(json!({ "ok": true, "bytes": data.len() }))
}

fn handle_close_stdin(params: &Value) -> SysResult {
    let id = required_str(params, "id")?;
    if let Some(proc) = find_proc(id) {
        proc.child.close_stdin();
    }
    Ok(json!({ "ok": true }))
}

async fn handle_kill(params: &Value) -> SysResult {
    let id = required_str(params, "id")?;
    let Some(proc) = find_proc(id) else {
        return Ok(json!({ "ok": true, "killed": false }));
    };
    proc.killed.store(true, Ordering::Release);
    proc.child.stop(KILL_GRACE).await;
    lock(proc_registry()).remove(id);
    Ok(json!({ "ok": true, "killed": true }))
}

/// Kills every process whose page was reloaded, navigated away or closed.
pub fn release_retired() {
    let Some(reg) = PROCS.get() else { return };
    lock(reg).retain(|_, proc| {
        let keep = proc.owner.is_live();
        if !keep {
            proc.kill_now();
        }
        keep
    });
}

pub fn kill_all_blocking() {
    if let Some(reg) = PROCS.get() {
        for (_, proc) in lock(reg).drain() {
            proc.kill_now();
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::sys::page;

    fn spawn_live(program: &str, args: &[&str], owner: &PageOwner) -> Arc<LiveProc> {
        let child = Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        LiveProc::new(owner, ManagedChild::new(child))
    }

    #[tokio::test]
    async fn output_beyond_the_cap_is_drained_but_not_kept() {
        let source = tokio::io::repeat(b'z').take(5 * 1024 * 1024);
        let (kept, truncated) = read_capped(source, 1024 * 1024).await.unwrap();
        assert_eq!(kept.len(), 1024 * 1024);
        assert!(truncated);

        let (kept, truncated) = read_capped(&b"exact"[..], 5).await.unwrap();
        assert_eq!(kept, b"exact");
        assert!(!truncated, "filling the cap exactly loses nothing");
    }

    #[tokio::test]
    async fn a_blocked_write_cannot_hold_up_kill_or_other_processes() {
        let owner = PageOwner::current("exec-test-blocked");
        let stuck = spawn_live("sleep", &["30"], &owner);
        register_proc("test_stuck", stuck.clone()).unwrap();
        let stdin = stuck.child.stdin().unwrap();
        let blocked = stdin.push(vec![b'x'; 300 * 1024]).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        let started = Instant::now();
        let other = spawn_live("cat", &[], &owner);
        register_proc("test_other", other).unwrap();
        handle_write(&json!({ "id": "test_other", "data": "hi" }))
            .await
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));

        let reply = handle_kill(&json!({ "id": "test_stuck" })).await.unwrap();
        assert_eq!(reply["killed"], true);
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(blocked.finish().await.is_err());
        assert!(stuck.child.wait_exit(Duration::ZERO).await.is_some());
        handle_kill(&json!({ "id": "test_other" })).await.unwrap();
    }

    #[tokio::test]
    async fn reloading_the_page_reaps_its_processes_and_refuses_late_ones() {
        let owner = PageOwner::current("exec-test-reload");
        let proc = spawn_live("sleep", &["30"], &owner);
        register_proc("test_reload", proc.clone()).unwrap();

        page::retire("exec-test-reload");
        release_retired();
        assert!(find_proc("test_reload").is_none());
        assert!(proc.child.wait_exit(Duration::from_secs(2)).await.is_some());

        let late = spawn_live("sleep", &["30"], &owner);
        let (code, _) = register_proc("test_late", late).unwrap_err();
        assert_eq!(code, "CANCELLED");
    }
}
