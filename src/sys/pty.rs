//! Native cross-platform pseudo-terminal (PTY) subsystem for `potto:sys`.
//!
//! - macOS / Unix: POSIX `posix_openpt` / `grantpt` / `unlockpt` / `ptsname` + `TIOCSCTTY` + `TIOCSWINSZ`.
//! - Windows: Win32 ConPTY (`CreatePseudoConsole` / `ResizePseudoConsole` / `ClosePseudoConsole`).
//! - Zero third-party PTY crate bloat; strict `[permissions].pty` sandboxing and guaranteed
//!   process cleanup on `pty.kill` and app shutdown (`kill_all_blocking`).

use crate::host::{HostEvent, SharedAppState};
use crate::sys::exec::{build_enriched_path, parse_args, resolve_bare_program};
use crate::sys::input_queue::InputQueue;
use crate::sys::page::PageOwner;
use crate::sys::{lock, required_str, SysResult};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use tao::event_loop::EventLoopProxy;

const MAX_ACTIVE_PTYS: usize = 8;
const DEFAULT_COLS: u16 = 80;
const DEFAULT_ROWS: u16 = 24;
const MIN_COLS: u16 = 10;
const MAX_COLS: u16 = 500;
const MIN_ROWS: u16 = 4;
const MAX_ROWS: u16 = 200;

struct LivePty {
    owner: PageOwner,
    program: String,
    pid: Option<u32>,
    size: Mutex<(u16, u16)>,
    input: InputQueue,
    inner: PlatformPty,
}

impl LivePty {
    fn kill(&self) {
        self.input.abort();
        self.inner.kill();
    }
}

/// Held only to look up, add or drop a handle, never across a write or a kill: a terminal whose
/// foreground program is not reading must not freeze the others or make shutdown wait.
static PTYS: OnceLock<Mutex<HashMap<String, Arc<LivePty>>>> = OnceLock::new();
static NEXT_PTY_ID: AtomicU64 = AtomicU64::new(1);

fn pty_registry() -> &'static Mutex<HashMap<String, Arc<LivePty>>> {
    PTYS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn find_pty(id: &str) -> Result<Arc<LivePty>, (&'static str, String)> {
    lock(pty_registry())
        .get(id)
        .cloned()
        .ok_or(("NOT_FOUND", format!("pty '{id}' is not running")))
}

/// Terminals of a replaced page stay registered for the moment it takes them to hang up, but the
/// new page may already open its own.
fn check_pty_limit(reg: &HashMap<String, Arc<LivePty>>) -> Result<(), (&'static str, String)> {
    if reg.values().filter(|p| p.owner.is_live()).count() >= MAX_ACTIVE_PTYS {
        return Err((
            "LIMIT_EXCEEDED",
            format!("maximum concurrent PTY sessions ({MAX_ACTIVE_PTYS}) reached"),
        ));
    }
    Ok(())
}

fn register_pty(id: &str, pty: &Arc<LivePty>) -> Result<(), (&'static str, String)> {
    let mut reg = lock(pty_registry());
    if !pty.owner.is_live() {
        return Err((
            "CANCELLED",
            "the page that opened this terminal is gone".into(),
        ));
    }
    check_pty_limit(&reg)?;
    reg.insert(id.to_string(), pty.clone());
    Ok(())
}

pub async fn handle(
    state: &Arc<RwLock<SharedAppState>>,
    proxy: &EventLoopProxy<HostEvent>,
    owner: &PageOwner,
    method: &str,
    params: &Value,
) -> SysResult {
    if method == "pty.write" {
        return handle_write(params).await;
    }
    let st = state.clone();
    let px = proxy.clone();
    let own = owner.clone();
    let m = method.to_string();
    let p = params.clone();
    tokio::task::spawn_blocking(move || handle_blocking(&st, &px, &own, &m, &p))
        .await
        .map_err(|e| ("INTERNAL", format!("pty task failed: {e}")))?
}

fn handle_blocking(
    state: &Arc<RwLock<SharedAppState>>,
    proxy: &EventLoopProxy<HostEvent>,
    owner: &PageOwner,
    method: &str,
    params: &Value,
) -> SysResult {
    match method {
        "pty.spawn" => handle_spawn(state, proxy, owner, params),
        "pty.resize" => handle_resize(params),
        "pty.kill" => handle_kill(params),
        "pty.list" => handle_list(),
        _ => Err(("UNKNOWN_METHOD", format!("unknown pty method '{method}'"))),
    }
}

fn resolve_pty_request(
    state: &Arc<RwLock<SharedAppState>>,
    params: &Value,
) -> Result<(String, PathBuf), (&'static str, String)> {
    let guard = state
        .read()
        .map_err(|_| ("INTERNAL", "state lock poisoned".into()))?;
    let explicit_program = params
        .get("program")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    guard
        .policy
        .check_pty(explicit_program)
        .map_err(|e| ("PERMISSION_DENIED", e.to_string()))?;

    let program = match explicit_program {
        Some(p) => p.to_string(),
        None => guard.policy.pty_default_program().ok_or((
            "PERMISSION_DENIED",
            "pty permission is disabled in app.toml".into(),
        ))?,
    };

    let cwd = if let Some(raw_cwd) = params.get("cwd").and_then(Value::as_str) {
        guard
            .policy
            .check_fs_read(Path::new(raw_cwd))
            .map_err(|e| ("PERMISSION_DENIED", e.to_string()))?
    } else if guard.app_dir.is_dir() {
        guard.app_dir.clone()
    } else if guard.policy.app_data_allowed() {
        let d = guard.policy.app_data_dir().to_path_buf();
        let _ = std::fs::create_dir_all(&d);
        d
    } else {
        std::env::current_dir().unwrap_or_else(|_| std::env::temp_dir())
    };
    Ok((program, cwd))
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

fn handle_spawn(
    state: &Arc<RwLock<SharedAppState>>,
    proxy: &EventLoopProxy<HostEvent>,
    owner: &PageOwner,
    params: &Value,
) -> SysResult {
    let (program, cwd) = resolve_pty_request(state, params)?;
    let args = parse_args(params);
    let cols = params
        .get("cols")
        .and_then(Value::as_u64)
        .map(|n| n.clamp(MIN_COLS as u64, MAX_COLS as u64) as u16)
        .unwrap_or(DEFAULT_COLS);
    let rows = params
        .get("rows")
        .and_then(Value::as_u64)
        .map(|n| n.clamp(MIN_ROWS as u64, MAX_ROWS as u64) as u16)
        .unwrap_or(DEFAULT_ROWS);
    let extra_env = collect_safe_env(params);
    check_pty_limit(&lock(pty_registry()))?;

    let bin = resolve_bare_program(&program).unwrap_or_else(|| PathBuf::from(&program));
    let id = format!("pty_{}", NEXT_PTY_ID.fetch_add(1, Ordering::Relaxed));

    let spawned = spawn_platform_pty(&bin, &args, &cwd, cols, rows, &extra_env)?;
    let pid = spawned.pid;
    let pty = Arc::new(LivePty {
        owner: owner.clone(),
        program: program.clone(),
        pid,
        size: Mutex::new((cols, rows)),
        input: InputQueue::feed_blocking(spawned.input),
        inner: spawned.pty,
    });
    let registered = register_pty(&id, &pty);
    // Also for a terminal that was refused: Windows may only close it once its output is read, and
    // the reader reaps the child.
    start_reader(spawned.output, &id, proxy);
    if registered.is_err() {
        pty.kill();
    }
    registered?;

    Ok(json!({
        "id": id,
        "pid": pid,
        "program": program,
        "binaryPath": bin.to_string_lossy(),
        "cols": cols,
        "rows": rows,
        "cwd": cwd.to_string_lossy(),
    }))
}

async fn handle_write(params: &Value) -> SysResult {
    let id = required_str(params, "id")?;
    let data = required_str(params, "data")?;
    let written = find_pty(id)?
        .input
        .push(data.as_bytes().to_vec())
        .map_err(|e| ("IO_ERROR", format!("cannot write to pty '{id}': {e}")))?;
    written
        .finish()
        .await
        .map_err(|e| ("IO_ERROR", format!("pty write to '{id}' failed: {e}")))?;
    Ok(json!({ "ok": true, "bytes": data.len() }))
}

fn handle_resize(params: &Value) -> SysResult {
    let id = required_str(params, "id")?;
    let cols = params
        .get("cols")
        .and_then(Value::as_u64)
        .ok_or(("INVALID_PARAMS", "missing numeric param 'cols'".into()))?
        .clamp(MIN_COLS as u64, MAX_COLS as u64) as u16;
    let rows = params
        .get("rows")
        .and_then(Value::as_u64)
        .ok_or(("INVALID_PARAMS", "missing numeric param 'rows'".into()))?
        .clamp(MIN_ROWS as u64, MAX_ROWS as u64) as u16;
    let pty = find_pty(id)?;
    pty.inner.resize(cols, rows)?;
    *lock(&pty.size) = (cols, rows);
    Ok(json!({ "ok": true, "cols": cols, "rows": rows }))
}

fn handle_kill(params: &Value) -> SysResult {
    let id = required_str(params, "id")?;
    let Ok(pty) = find_pty(id) else {
        return Ok(json!({ "ok": true, "killed": false }));
    };
    pty.kill();
    lock(pty_registry()).remove(id);
    Ok(json!({ "ok": true, "killed": true }))
}

fn handle_list() -> SysResult {
    let mut items: Vec<Value> = lock(pty_registry())
        .iter()
        .filter(|(_, p)| p.owner.is_live())
        .map(|(id, p)| {
            let (cols, rows) = *lock(&p.size);
            json!({
                "id": id,
                "pid": p.pid,
                "program": p.program,
                "cols": cols,
                "rows": rows,
            })
        })
        .collect();
    items.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    Ok(Value::Array(items))
}

/// Hangs up every terminal whose page was reloaded, navigated away or closed. Runs on its own
/// thread because a shell gets a moment to save its state.
pub fn release_retired() {
    let Some(reg) = PTYS.get() else { return };
    let retired: Vec<(String, Arc<LivePty>)> = lock(reg)
        .iter()
        .filter(|(_, pty)| !pty.owner.is_live())
        .map(|(id, pty)| (id.clone(), pty.clone()))
        .collect();
    if retired.is_empty() {
        return;
    }
    std::thread::spawn(move || {
        for (id, pty) in retired {
            pty.kill();
            lock(pty_registry()).remove(&id);
        }
    });
}

pub fn kill_all_blocking() {
    let Some(reg) = PTYS.get() else { return };
    let all: Vec<Arc<LivePty>> = lock(reg).drain().map(|(_, pty)| pty).collect();
    for pty in all {
        pty.kill();
    }
}

fn dispatch_pty_data(proxy: &EventLoopProxy<HostEvent>, id: &str, data: &str) {
    let payload = json!({
        "id": id,
        "type": "data",
        "data": data,
    });
    send_pty_event(proxy, &payload);
}

fn dispatch_pty_exit(proxy: &EventLoopProxy<HostEvent>, id: &str, code: Option<i32>) {
    let payload = json!({
        "id": id,
        "type": "exit",
        "code": code,
    });
    send_pty_event(proxy, &payload);
}

fn send_pty_event(proxy: &EventLoopProxy<HostEvent>, payload: &Value) {
    let serialized = serde_json::to_string(payload)
        .unwrap_or_else(|_| "null".into())
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    let script =
        format!("window.__pottoInternal && window.__pottoInternal.dispatchPty({serialized});");
    let _ = proxy.send_event(HostEvent::EvalScript {
        label: None,
        script,
    });
}

/// Incremental UTF-8 decoder that carries trailing incomplete multibyte sequences across
/// read boundaries (terminal output, HTTP chunks) so CJK/emoji never corrupt into U+FFFD.
pub(crate) struct Utf8StreamDecoder {
    pending: Vec<u8>,
}

impl Utf8StreamDecoder {
    pub(crate) fn new() -> Self {
        Self {
            pending: Vec::with_capacity(8),
        }
    }

    pub(crate) fn push(&mut self, chunk: &[u8]) -> String {
        let mut combined;
        let slice = if self.pending.is_empty() {
            chunk
        } else {
            combined = Vec::with_capacity(self.pending.len() + chunk.len());
            combined.extend_from_slice(&self.pending);
            combined.extend_from_slice(chunk);
            self.pending.clear();
            &combined
        };

        let mut out = String::new();
        let mut rest = slice;
        while !rest.is_empty() {
            match std::str::from_utf8(rest) {
                Ok(valid) => {
                    out.push_str(valid);
                    break;
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0 {
                        out.push_str(std::str::from_utf8(&rest[..valid_up_to]).unwrap_or_default());
                    }
                    if let Some(error_len) = err.error_len() {
                        out.push('\u{FFFD}');
                        rest = &rest[valid_up_to + error_len..];
                    } else {
                        self.pending.extend_from_slice(&rest[valid_up_to..]);
                        break;
                    }
                }
            }
        }
        out
    }

    pub(crate) fn flush(&mut self) -> String {
        if self.pending.is_empty() {
            return String::new();
        }
        let s = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending.clear();
        s
    }
}

/// A freshly opened terminal, split so each side can be used without locking the others.
struct SpawnedPty {
    pty: PlatformPty,
    pid: Option<u32>,
    input: std::fs::File,
    output: PtyOutput,
}

struct PtyOutput {
    pipe: std::fs::File,
    /// Reaps the child; called once the terminal has closed.
    exit_code: Box<dyn FnOnce() -> Option<i32> + Send>,
}

/// Streams terminal output to the page until the terminal closes, then reports the exit.
fn start_reader(output: PtyOutput, id: &str, proxy: &EventLoopProxy<HostEvent>) {
    let id = id.to_string();
    let proxy = proxy.clone();
    std::thread::spawn(move || {
        pump_output(output.pipe, |text| dispatch_pty_data(&proxy, &id, text));
        let code = (output.exit_code)();
        lock(pty_registry()).remove(&id);
        dispatch_pty_exit(&proxy, &id, code);
    });
}

fn pump_output(mut pipe: impl std::io::Read, mut emit: impl FnMut(&str)) {
    let mut decoder = Utf8StreamDecoder::new();
    let mut buf = [0u8; 8192];
    loop {
        match pipe.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let text = decoder.push(&buf[..n]);
                if !text.is_empty() {
                    emit(&text);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            // EIO on macOS/Linux signals that the slave side closed (normal child exit).
            Err(_) => break,
        }
    }
    let tail = decoder.flush();
    if !tail.is_empty() {
        emit(&tail);
    }
}

// ============================================================================
// Unix / macOS POSIX PTY implementation
// ============================================================================

#[cfg(unix)]
struct PlatformPty {
    /// Taken by the first `kill`, which makes later ones no-ops.
    master: Mutex<Option<std::os::fd::OwnedFd>>,
    child_pid: libc::pid_t,
    /// Set by the reader thread, the only place that reaps the child.
    reaped: Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(unix)]
impl PlatformPty {
    fn resize(&self, cols: u16, rows: u16) -> Result<(), (&'static str, String)> {
        use std::os::fd::AsRawFd;

        let master = lock(&self.master);
        let Some(fd) = master.as_ref() else {
            return Err(("IO_ERROR", "pty master is closed".into()));
        };
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let rc = unsafe { libc::ioctl(fd.as_raw_fd(), libc::TIOCSWINSZ, &ws) };
        if rc != 0 {
            return Err((
                "IO_ERROR",
                format!(
                    "pty resize ioctl failed: {}",
                    std::io::Error::last_os_error()
                ),
            ));
        }
        Ok(())
    }

    /// SIGHUP to the whole session, a moment for the shell to save its state, then SIGKILL.
    fn kill(&self) {
        let Some(master) = lock(&self.master).take() else {
            return;
        };
        let signal_session = |signal| {
            if !self.reaped.load(Ordering::Acquire) {
                unsafe {
                    libc::kill(-self.child_pid, signal);
                    libc::kill(self.child_pid, signal);
                }
            }
        };
        signal_session(libc::SIGHUP);
        for _ in 0..8 {
            if self.reaped.load(Ordering::Acquire) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        signal_session(libc::SIGKILL);
        drop(master);
    }
}

#[cfg(unix)]
fn spawn_platform_pty(
    bin: &Path,
    args: &[String],
    cwd: &Path,
    cols: u16,
    rows: u16,
    extra_env: &[(String, String)],
) -> Result<SpawnedPty, (&'static str, String)> {
    use std::ffi::CStr;
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    let master_fd = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY) };
    if master_fd < 0 {
        return Err((
            "IO_ERROR",
            format!("posix_openpt failed: {}", std::io::Error::last_os_error()),
        ));
    }

    // Set CLOEXEC on master so child processes never inherit it.
    unsafe {
        let flags = libc::fcntl(master_fd, libc::F_GETFD);
        if flags >= 0 {
            libc::fcntl(master_fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
        }
    }

    if unsafe { libc::grantpt(master_fd) } != 0 || unsafe { libc::unlockpt(master_fd) } != 0 {
        let err = std::io::Error::last_os_error();
        unsafe { libc::close(master_fd) };
        return Err(("IO_ERROR", format!("grantpt/unlockpt failed: {err}")));
    }

    let slave_name_ptr = unsafe { libc::ptsname(master_fd) };
    if slave_name_ptr.is_null() {
        let err = std::io::Error::last_os_error();
        unsafe { libc::close(master_fd) };
        return Err(("IO_ERROR", format!("ptsname failed: {err}")));
    }
    let slave_name = unsafe { CStr::from_ptr(slave_name_ptr) }.to_owned();

    let slave_fd = unsafe { libc::open(slave_name.as_ptr(), libc::O_RDWR | libc::O_NOCTTY) };
    if slave_fd < 0 {
        let err = std::io::Error::last_os_error();
        unsafe { libc::close(master_fd) };
        return Err(("IO_ERROR", format!("open slave pty failed: {err}")));
    }

    // Apply initial window dimensions before spawning child.
    let ws = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    unsafe {
        libc::ioctl(master_fd, libc::TIOCSWINSZ, &ws);
    }

    let slave_in = unsafe { libc::dup(slave_fd) };
    let slave_out = unsafe { libc::dup(slave_fd) };
    let slave_err = unsafe { libc::dup(slave_fd) };
    if slave_in < 0 || slave_out < 0 || slave_err < 0 {
        let err = std::io::Error::last_os_error();
        for fd in [slave_in, slave_out, slave_err, slave_fd, master_fd] {
            if fd >= 0 {
                unsafe { libc::close(fd) };
            }
        }
        return Err(("IO_ERROR", format!("dup slave pty failed: {err}")));
    }

    // Separate descriptors (close-on-exec, like the original) for the reader and writer threads, so
    // neither resize nor kill ever contends with a blocked read or write.
    let master = unsafe { OwnedFd::from_raw_fd(master_fd) };
    let (output_fd, input_fd) = match (master.try_clone(), master.try_clone()) {
        (Ok(output), Ok(input)) => (output, input),
        (Err(err), _) | (_, Err(err)) => {
            for fd in [slave_in, slave_out, slave_err, slave_fd] {
                unsafe { libc::close(fd) };
            }
            return Err(("IO_ERROR", format!("dup master pty failed: {err}")));
        }
    };

    let enriched_path = build_enriched_path(bin.parent());
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .current_dir(cwd)
        .env("PATH", &enriched_path)
        .env("TERM", "xterm-256color")
        .env("COLORTERM", "truecolor")
        .env("COLUMNS", cols.to_string())
        .env("LINES", rows.to_string())
        .stdin(unsafe { Stdio::from_raw_fd(slave_in) })
        .stdout(unsafe { Stdio::from_raw_fd(slave_out) })
        .stderr(unsafe { Stdio::from_raw_fd(slave_err) });
    for (k, v) in extra_env {
        cmd.env(k, v);
    }

    // Only async-signal-safe syscalls inside pre_exec: detach session and acquire controlling tty.
    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let child_res = cmd.spawn();
    // Parent must always close its handle to the slave fd so EOF propagates when child exits.
    unsafe {
        libc::close(slave_fd);
    }
    let mut child = child_res.map_err(|e| {
        (
            "IO_ERROR",
            format!("failed to spawn pty '{}': {e}", bin.display()),
        )
    })?;

    let pid = child.id();
    let reaped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let reaped_flag = reaped.clone();
    Ok(SpawnedPty {
        pty: PlatformPty {
            master: Mutex::new(Some(master)),
            child_pid: pid as libc::pid_t,
            reaped,
        },
        pid: Some(pid),
        input: input_fd.into(),
        output: PtyOutput {
            pipe: output_fd.into(),
            exit_code: Box::new(move || {
                let status = child.wait();
                reaped_flag.store(true, Ordering::Release);
                status.ok().and_then(|s| s.code())
            }),
        },
    })
}

// ============================================================================
// Windows ConPTY implementation (`CreatePseudoConsole`)
// ============================================================================

#[cfg(target_os = "windows")]
struct PlatformPty {
    console: Arc<PseudoConsole>,
    process: Arc<std::os::windows::io::OwnedHandle>,
}

/// Owns the raw `HPCON`. conhost keeps the output pipe open until this is closed, so closing it is
/// what lets the reader thread finish. Both the exit waiter and `kill` may ask; only one closes.
#[cfg(target_os = "windows")]
struct PseudoConsole(Mutex<Option<isize>>);

#[cfg(target_os = "windows")]
impl PseudoConsole {
    fn close(&self) {
        use windows::Win32::System::Console::{ClosePseudoConsole, HPCON};

        let taken = lock(&self.0).take();
        if let Some(raw) = taken {
            unsafe { ClosePseudoConsole(HPCON(raw)) };
        }
    }
}

#[cfg(target_os = "windows")]
fn raw_handle(handle: &std::os::windows::io::OwnedHandle) -> windows::Win32::Foundation::HANDLE {
    use std::os::windows::io::AsRawHandle;
    windows::Win32::Foundation::HANDLE(handle.as_raw_handle())
}

#[cfg(target_os = "windows")]
impl PlatformPty {
    fn resize(&self, cols: u16, rows: u16) -> Result<(), (&'static str, String)> {
        use windows::Win32::System::Console::{ResizePseudoConsole, COORD, HPCON};

        let console = lock(&self.console.0);
        let Some(raw) = *console else {
            return Err(("IO_ERROR", "pty console is closed".into()));
        };
        let size = COORD {
            X: cols as i16,
            Y: rows as i16,
        };
        unsafe {
            ResizePseudoConsole(HPCON(raw), size)
                .map_err(|e| ("IO_ERROR", format!("ResizePseudoConsole failed: {e}")))?;
        }
        Ok(())
    }

    fn kill(&self) {
        use windows::Win32::System::Threading::TerminateProcess;

        unsafe {
            let _ = TerminateProcess(raw_handle(&self.process), 1);
        }
        self.console.close();
    }
}

#[cfg(target_os = "windows")]
fn quote_win_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.chars().any(|c| c == ' ' || c == '\t' || c == '"') {
        return arg.to_string();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                for _ in 0..backslashes * 2 + 1 {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            }
            _ => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(ch);
            }
        }
    }
    for _ in 0..backslashes * 2 {
        out.push('\\');
    }
    out.push('"');
    out
}

#[cfg(target_os = "windows")]
fn build_win_env_block(
    priority_dir: Option<&Path>,
    cols: u16,
    rows: u16,
    extra_env: &[(String, String)],
) -> Vec<u16> {
    let mut merged: std::collections::BTreeMap<String, (String, String)> =
        std::collections::BTreeMap::new();
    for (k, v) in std::env::vars() {
        merged.insert(k.to_ascii_uppercase(), (k, v));
    }
    let path_str = build_enriched_path(priority_dir)
        .to_string_lossy()
        .into_owned();
    merged.insert("PATH".into(), ("PATH".into(), path_str));
    merged.insert("TERM".into(), ("TERM".into(), "xterm-256color".into()));
    merged.insert("COLORTERM".into(), ("COLORTERM".into(), "truecolor".into()));
    merged.insert("COLUMNS".into(), ("COLUMNS".into(), cols.to_string()));
    merged.insert("LINES".into(), ("LINES".into(), rows.to_string()));
    for (k, v) in extra_env {
        merged.insert(k.to_ascii_uppercase(), (k.clone(), v.clone()));
    }
    let mut block: Vec<u16> = Vec::new();
    for (_, (k, v)) in merged {
        block.extend(format!("{k}={v}").encode_utf16());
        block.push(0);
    }
    block.push(0);
    block
}

#[cfg(target_os = "windows")]
fn spawn_platform_pty(
    bin: &Path,
    args: &[String],
    cwd: &Path,
    cols: u16,
    rows: u16,
    extra_env: &[(String, String)],
) -> Result<SpawnedPty, (&'static str, String)> {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::Console::{ClosePseudoConsole, CreatePseudoConsole, COORD};
    use windows::Win32::System::Pipes::CreatePipe;
    use windows::Win32::System::Threading::{
        CreateProcessW, DeleteProcThreadAttributeList, GetExitCodeProcess,
        InitializeProcThreadAttributeList, UpdateProcThreadAttribute, WaitForSingleObject,
        CREATE_UNICODE_ENVIRONMENT, EXTENDED_STARTUPINFO_PRESENT, INFINITE,
        LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
        STARTF_USESTDHANDLES, STARTUPINFOEXW,
    };
    use windows_core::{PCWSTR, PWSTR};

    let mut pty_in_read = HANDLE::default();
    let mut pty_in_write = HANDLE::default();
    let mut pty_out_read = HANDLE::default();
    let mut pty_out_write = HANDLE::default();

    unsafe {
        CreatePipe(&mut pty_in_read, &mut pty_in_write, None, 0)
            .map_err(|e| ("IO_ERROR", format!("CreatePipe(in) failed: {e}")))?;
        if let Err(e) = CreatePipe(&mut pty_out_read, &mut pty_out_write, None, 0) {
            let _ = CloseHandle(pty_in_read);
            let _ = CloseHandle(pty_in_write);
            return Err(("IO_ERROR", format!("CreatePipe(out) failed: {e}")));
        }
    }

    let size = COORD {
        X: cols as i16,
        Y: rows as i16,
    };
    let hpc = match unsafe { CreatePseudoConsole(size, pty_in_read, pty_out_write, 0) } {
        Ok(h) => h,
        Err(e) => {
            unsafe {
                let _ = CloseHandle(pty_in_read);
                let _ = CloseHandle(pty_in_write);
                let _ = CloseHandle(pty_out_read);
                let _ = CloseHandle(pty_out_write);
            }
            return Err(("IO_ERROR", format!("CreatePseudoConsole failed: {e}")));
        }
    };

    let mut attr_size: usize = 0;
    let _ = unsafe { InitializeProcThreadAttributeList(None, 1, None, &mut attr_size) };
    let mut attr_buf = vec![0u8; attr_size.max(64)];
    let attr_list = LPPROC_THREAD_ATTRIBUTE_LIST(attr_buf.as_mut_ptr() as *mut core::ffi::c_void);
    if let Err(e) =
        unsafe { InitializeProcThreadAttributeList(Some(attr_list), 1, None, &mut attr_size) }
    {
        unsafe {
            ClosePseudoConsole(hpc);
            let _ = CloseHandle(pty_in_read);
            let _ = CloseHandle(pty_out_write);
            let _ = CloseHandle(pty_in_write);
            let _ = CloseHandle(pty_out_read);
        }
        return Err((
            "IO_ERROR",
            format!("InitializeProcThreadAttributeList failed: {e}"),
        ));
    }

    if let Err(e) = unsafe {
        UpdateProcThreadAttribute(
            attr_list,
            0,
            PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
            Some(hpc.0 as *const core::ffi::c_void),
            std::mem::size_of::<windows::Win32::System::Console::HPCON>(),
            None,
            None,
        )
    } {
        unsafe {
            DeleteProcThreadAttributeList(attr_list);
            ClosePseudoConsole(hpc);
            let _ = CloseHandle(pty_in_read);
            let _ = CloseHandle(pty_out_write);
            let _ = CloseHandle(pty_in_write);
            let _ = CloseHandle(pty_out_read);
        }
        return Err((
            "IO_ERROR",
            format!("UpdateProcThreadAttribute(PSEUDOCONSOLE) failed: {e}"),
        ));
    }

    let mut si: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
    // Set STARTF_USESTDHANDLES with NULL std handles so Windows binds the child's stdio to
    // the PseudoConsole instead of inheriting redirected/NUL stdio handles from a headless parent.
    si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    si.lpAttributeList = attr_list;

    let mut cmdline = quote_win_arg(&bin.to_string_lossy());
    for a in args {
        cmdline.push(' ');
        cmdline.push_str(&quote_win_arg(a));
    }
    let mut cmdline_w: Vec<u16> = cmdline.encode_utf16().chain(std::iter::once(0)).collect();
    let cwd_lossy = cwd.to_string_lossy();
    let cwd_clean = cwd_lossy.strip_prefix(r"\\?\").unwrap_or(&cwd_lossy);
    let cwd_w: Vec<u16> = cwd_clean.encode_utf16().chain(std::iter::once(0)).collect();
    let env_block = build_win_env_block(bin.parent(), cols, rows, extra_env);

    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    let create_res = unsafe {
        CreateProcessW(
            PCWSTR::null(),
            Some(PWSTR(cmdline_w.as_mut_ptr())),
            None,
            None,
            false,
            EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
            Some(env_block.as_ptr() as *const core::ffi::c_void),
            PCWSTR(cwd_w.as_ptr()),
            &si.StartupInfo,
            &mut pi,
        )
    };
    unsafe {
        DeleteProcThreadAttributeList(attr_list);
        // Close child-facing ends after CreateProcessW so output EOF propagates cleanly on exit.
        let _ = CloseHandle(pty_in_read);
        let _ = CloseHandle(pty_out_write);
    }

    if let Err(e) = create_res {
        unsafe {
            ClosePseudoConsole(hpc);
            let _ = CloseHandle(pty_in_write);
            let _ = CloseHandle(pty_out_read);
        }
        return Err((
            "IO_ERROR",
            format!("CreateProcessW(ConPTY) failed for '{}': {e}", bin.display()),
        ));
    }

    let pid = pi.dwProcessId;
    unsafe {
        let _ = CloseHandle(pi.hThread);
    }

    let process = Arc::new(unsafe { OwnedHandle::from_raw_handle(pi.hProcess.0) });
    let console = Arc::new(PseudoConsole(Mutex::new(Some(hpc.0))));

    // A shell that exits on its own does not close the pseudoconsole; without this the reader
    // would wait forever and the page would never hear about the exit.
    let waited = process.clone();
    let finished = console.clone();
    std::thread::spawn(move || {
        unsafe { WaitForSingleObject(raw_handle(&waited), INFINITE) };
        finished.close();
    });

    let reaped = process.clone();
    Ok(SpawnedPty {
        pty: PlatformPty { console, process },
        pid: Some(pid),
        input: unsafe { std::fs::File::from_raw_handle(pty_in_write.0) },
        output: PtyOutput {
            pipe: unsafe { std::fs::File::from_raw_handle(pty_out_read.0) },
            exit_code: Box::new(move || {
                let mut code = 0u32;
                unsafe {
                    WaitForSingleObject(raw_handle(&reaped), INFINITE);
                    GetExitCodeProcess(raw_handle(&reaped), &mut code).ok()?;
                }
                Some(code as i32)
            }),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_stream_decoder_preserves_split_multibyte_chars() {
        let mut dec = Utf8StreamDecoder::new();
        let bytes = "你好🚀potto".as_bytes();
        // Split right inside 3-byte Chinese char and 4-byte emoji
        let a = dec.push(&bytes[..2]);
        let b = dec.push(&bytes[2..8]);
        let c = dec.push(&bytes[8..]);
        assert_eq!(format!("{a}{b}{c}"), "你好🚀potto");
        assert!(dec.flush().is_empty());
    }

    /// Opens a terminal the way `pty.spawn` does, minus the page that would receive the output.
    #[cfg(unix)]
    fn open_test_pty(program: &str, args: &[&str]) -> (Arc<LivePty>, PtyOutput) {
        let args: Vec<String> = args.iter().map(|a| (*a).to_string()).collect();
        let spawned =
            spawn_platform_pty(Path::new(program), &args, Path::new("/"), 80, 24, &[]).unwrap();
        let pty = Arc::new(LivePty {
            owner: PageOwner::current("pty-test"),
            program: program.to_string(),
            pid: spawned.pid,
            size: Mutex::new((80, 24)),
            input: InputQueue::feed_blocking(spawned.input),
            inner: spawned.pty,
        });
        (pty, spawned.output)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_foreground_program_that_never_reads_cannot_block_kill_or_other_terminals() {
        use std::time::{Duration, Instant};

        let (stuck, stuck_out) = open_test_pty("/bin/sleep", &["30"]);
        let reaper = std::thread::spawn(move || {
            pump_output(stuck_out.pipe, |_| {});
            (stuck_out.exit_code)()
        });
        // Complete lines queue up for the program; the terminal takes about 1 KB of them.
        let blocked = stuck.input.push(b"echo hi\n".repeat(12 * 1024)).unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;

        let (other, other_out) = open_test_pty("/bin/cat", &[]);
        let echoed = std::thread::spawn(move || {
            let mut text = String::new();
            pump_output(other_out.pipe, |chunk| text.push_str(chunk));
            (other_out.exit_code)();
            text
        });
        let sent = other.input.push(b"hello\n\x04".to_vec()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), sent.finish())
            .await
            .expect("a second terminal must not wait for the stuck one")
            .unwrap();
        assert!(echoed.join().unwrap().contains("hello"));

        let started = Instant::now();
        stuck.kill();
        assert!(started.elapsed() < Duration::from_secs(1));
        tokio::time::timeout(Duration::from_secs(2), blocked.finish())
            .await
            .expect("killing the terminal releases the pending write")
            .unwrap_err();
        assert_eq!(reaper.join().unwrap(), None, "killed by a signal");
        assert!(stuck.inner.resize(100, 40).is_err());
        stuck.kill();
    }

    #[cfg(unix)]
    #[test]
    fn unix_posix_pty_open_resize_and_echo_works() {
        use std::ffi::CStr;
        let master = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY) };
        assert!(master >= 0);
        assert_eq!(unsafe { libc::grantpt(master) }, 0);
        assert_eq!(unsafe { libc::unlockpt(master) }, 0);
        let slave_name = unsafe { CStr::from_ptr(libc::ptsname(master)) };
        let slave = unsafe { libc::open(slave_name.as_ptr(), libc::O_RDWR | libc::O_NOCTTY) };
        assert!(slave >= 0);

        let ws = libc::winsize {
            ws_row: 30,
            ws_col: 120,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        assert_eq!(unsafe { libc::ioctl(master, libc::TIOCSWINSZ, &ws) }, 0);
        let mut got: libc::winsize = unsafe { std::mem::zeroed() };
        assert_eq!(
            unsafe { libc::ioctl(master, libc::TIOCGWINSZ, &mut got) },
            0
        );
        assert_eq!((got.ws_col, got.ws_row), (120, 30));

        // Write from slave -> read on master verifies real kernel PTY data path
        let msg = b"potto-pty-ok\n";
        let nw = unsafe { libc::write(slave, msg.as_ptr() as *const libc::c_void, msg.len()) };
        assert_eq!(nw as usize, msg.len());
        let mut buf = [0u8; 64];
        let nr = unsafe { libc::read(master, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        assert!(nr > 0);
        assert!(String::from_utf8_lossy(&buf[..nr as usize]).contains("potto-pty-ok"));

        unsafe {
            libc::close(slave);
            libc::close(master);
        }
    }
}
