//! Native cross-platform pseudo-terminal (PTY) subsystem for `potto:sys`.
//!
//! - macOS / Unix: POSIX `posix_openpt` / `grantpt` / `unlockpt` / `ptsname` + `TIOCSCTTY` + `TIOCSWINSZ`.
//! - Windows: Win32 ConPTY (`CreatePseudoConsole` / `ResizePseudoConsole` / `ClosePseudoConsole`).
//! - Zero third-party PTY crate bloat; strict `[permissions].pty` sandboxing and guaranteed
//!   process cleanup on `pty.kill` and app shutdown (`kill_all_blocking`).

use crate::host::{HostEvent, SharedAppState};
use crate::sys::exec::{build_enriched_path, parse_args, resolve_bare_program};
use crate::sys::{required_str, SysResult};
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
    program: String,
    pid: Option<u32>,
    cols: u16,
    rows: u16,
    inner: PlatformPty,
}

static PTYS: OnceLock<Arc<Mutex<HashMap<String, LivePty>>>> = OnceLock::new();
static NEXT_PTY_ID: AtomicU64 = AtomicU64::new(1);

fn pty_registry() -> &'static Arc<Mutex<HashMap<String, LivePty>>> {
    PTYS.get_or_init(|| Arc::new(Mutex::new(HashMap::new())))
}

pub async fn handle(
    state: &Arc<RwLock<SharedAppState>>,
    proxy: &EventLoopProxy<HostEvent>,
    method: &str,
    params: &Value,
) -> SysResult {
    let st = state.clone();
    let px = proxy.clone();
    let m = method.to_string();
    let p = params.clone();
    tokio::task::spawn_blocking(move || handle_blocking(&st, &px, &m, &p))
        .await
        .map_err(|e| ("INTERNAL", format!("pty task failed: {e}")))?
}

fn handle_blocking(
    state: &Arc<RwLock<SharedAppState>>,
    proxy: &EventLoopProxy<HostEvent>,
    method: &str,
    params: &Value,
) -> SysResult {
    match method {
        "pty.spawn" => handle_spawn(state, proxy, params),
        "pty.write" => handle_write(params),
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

    {
        let reg = pty_registry()
            .lock()
            .map_err(|_| ("INTERNAL", "pty registry poisoned".into()))?;
        if reg.len() >= MAX_ACTIVE_PTYS {
            return Err((
                "LIMIT_EXCEEDED",
                format!("maximum concurrent PTY sessions ({MAX_ACTIVE_PTYS}) reached"),
            ));
        }
    }

    let bin = resolve_bare_program(&program).unwrap_or_else(|| PathBuf::from(&program));
    let id = format!("pty_{}", NEXT_PTY_ID.fetch_add(1, Ordering::Relaxed));

    let (platform_pty, pid) = spawn_platform_pty(
        &id,
        &bin,
        &args,
        &cwd,
        cols,
        rows,
        &extra_env,
        proxy.clone(),
    )?;

    {
        let mut reg = pty_registry()
            .lock()
            .map_err(|_| ("INTERNAL", "pty registry poisoned".into()))?;
        reg.insert(
            id.clone(),
            LivePty {
                program: program.clone(),
                pid,
                cols,
                rows,
                inner: platform_pty,
            },
        );
    }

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

fn handle_write(params: &Value) -> SysResult {
    let id = required_str(params, "id")?;
    let data = required_str(params, "data")?;
    let mut reg = pty_registry()
        .lock()
        .map_err(|_| ("INTERNAL", "pty registry poisoned".into()))?;
    let entry = reg
        .get_mut(id)
        .ok_or(("NOT_FOUND", format!("pty '{id}' is not running")))?;
    let bytes = entry.inner.write_bytes(data.as_bytes())?;
    Ok(json!({ "ok": true, "bytes": bytes }))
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
    let mut reg = pty_registry()
        .lock()
        .map_err(|_| ("INTERNAL", "pty registry poisoned".into()))?;
    let entry = reg
        .get_mut(id)
        .ok_or(("NOT_FOUND", format!("pty '{id}' is not running")))?;
    entry.inner.resize(cols, rows)?;
    entry.cols = cols;
    entry.rows = rows;
    Ok(json!({ "ok": true, "cols": cols, "rows": rows }))
}

fn handle_kill(params: &Value) -> SysResult {
    let id = required_str(params, "id")?;
    let removed = {
        let mut reg = pty_registry()
            .lock()
            .map_err(|_| ("INTERNAL", "pty registry poisoned".into()))?;
        reg.remove(id)
    };
    if let Some(mut entry) = removed {
        entry.inner.kill();
        Ok(json!({ "ok": true, "killed": true }))
    } else {
        Ok(json!({ "ok": true, "killed": false }))
    }
}

fn handle_list() -> SysResult {
    let reg = pty_registry()
        .lock()
        .map_err(|_| ("INTERNAL", "pty registry poisoned".into()))?;
    let mut items: Vec<Value> = reg
        .iter()
        .map(|(id, p)| {
            json!({
                "id": id,
                "pid": p.pid,
                "program": p.program,
                "cols": p.cols,
                "rows": p.rows,
            })
        })
        .collect();
    items.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    Ok(Value::Array(items))
}

pub fn kill_all_blocking() {
    if let Some(reg) = PTYS.get() {
        if let Ok(mut map) = reg.lock() {
            for (_, mut entry) in map.drain() {
                entry.inner.kill();
            }
        }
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
/// PTY read boundaries so CJK/emoji characters never corrupt into U+FFFD.
struct Utf8StreamDecoder {
    pending: Vec<u8>,
}

impl Utf8StreamDecoder {
    fn new() -> Self {
        Self {
            pending: Vec::with_capacity(8),
        }
    }

    fn push(&mut self, chunk: &[u8]) -> String {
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

    fn flush(&mut self) -> String {
        if self.pending.is_empty() {
            return String::new();
        }
        let s = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending.clear();
        s
    }
}

// ============================================================================
// Unix / macOS POSIX PTY implementation
// ============================================================================

#[cfg(unix)]
struct PlatformPty {
    master_fd: libc::c_int,
    child_pid: libc::pid_t,
    killed: bool,
}

#[cfg(unix)]
impl PlatformPty {
    fn write_bytes(&mut self, bytes: &[u8]) -> Result<usize, (&'static str, String)> {
        if self.killed || self.master_fd < 0 {
            return Err(("IO_ERROR", "pty master is closed".into()));
        }
        let mut written = 0usize;
        while written < bytes.len() {
            let n = unsafe {
                libc::write(
                    self.master_fd,
                    bytes[written..].as_ptr() as *const libc::c_void,
                    bytes.len() - written,
                )
            };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(("IO_ERROR", format!("pty write failed: {err}")));
            }
            if n == 0 {
                break;
            }
            written += n as usize;
        }
        Ok(written)
    }

    fn resize(&mut self, cols: u16, rows: u16) -> Result<(), (&'static str, String)> {
        if self.killed || self.master_fd < 0 {
            return Err(("IO_ERROR", "pty master is closed".into()));
        }
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let rc = unsafe { libc::ioctl(self.master_fd, libc::TIOCSWINSZ, &ws) };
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

    fn kill(&mut self) {
        if self.killed {
            return;
        }
        self.killed = true;
        if self.child_pid > 0 {
            unsafe {
                // Send SIGHUP to the entire PTY session process group first, then SIGKILL fallback.
                let _ = libc::kill(-self.child_pid, libc::SIGHUP);
                let _ = libc::kill(self.child_pid, libc::SIGHUP);
            }
            // Brief non-blocking wait check, then escalate to SIGKILL.
            for _ in 0..8 {
                let mut status: libc::c_int = 0;
                let r = unsafe { libc::waitpid(self.child_pid, &mut status, libc::WNOHANG) };
                if r != 0 {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
            unsafe {
                let _ = libc::kill(-self.child_pid, libc::SIGKILL);
                let _ = libc::kill(self.child_pid, libc::SIGKILL);
            }
        }
        if self.master_fd >= 0 {
            unsafe {
                libc::close(self.master_fd);
            }
            self.master_fd = -1;
        }
    }
}

#[cfg(unix)]
impl Drop for PlatformPty {
    fn drop(&mut self) {
        if self.master_fd >= 0 {
            unsafe {
                libc::close(self.master_fd);
            }
            self.master_fd = -1;
        }
    }
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn spawn_platform_pty(
    id: &str,
    bin: &Path,
    args: &[String],
    cwd: &Path,
    cols: u16,
    rows: u16,
    extra_env: &[(String, String)],
    proxy: EventLoopProxy<HostEvent>,
) -> Result<(PlatformPty, Option<u32>), (&'static str, String)> {
    use std::ffi::CStr;
    use std::os::fd::FromRawFd;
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

    // Duplicate master fd for the dedicated reader thread so write/resize/kill never contend on close.
    let reader_fd = unsafe { libc::dup(master_fd) };
    if reader_fd < 0 {
        let err = std::io::Error::last_os_error();
        for fd in [slave_in, slave_out, slave_err, slave_fd, master_fd] {
            unsafe { libc::close(fd) };
        }
        return Err(("IO_ERROR", format!("dup master pty failed: {err}")));
    }
    unsafe {
        let flags = libc::fcntl(reader_fd, libc::F_GETFD);
        if flags >= 0 {
            libc::fcntl(reader_fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
        }
    }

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
    let mut child = match child_res {
        Ok(c) => c,
        Err(e) => {
            unsafe {
                libc::close(reader_fd);
                libc::close(master_fd);
            }
            return Err((
                "IO_ERROR",
                format!("failed to spawn pty '{}': {e}", bin.display()),
            ));
        }
    };

    let pid = child.id();
    let child_pid = pid as libc::pid_t;
    let id_owned = id.to_string();

    std::thread::spawn(move || {
        let mut decoder = Utf8StreamDecoder::new();
        let mut buf = [0u8; 8192];
        loop {
            let n =
                unsafe { libc::read(reader_fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if n > 0 {
                let text = decoder.push(&buf[..n as usize]);
                if !text.is_empty() {
                    dispatch_pty_data(&proxy, &id_owned, &text);
                }
            } else if n == 0 {
                break;
            } else {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                // EIO on macOS/Linux signals slave side closed (normal child exit).
                break;
            }
        }
        let tail = decoder.flush();
        if !tail.is_empty() {
            dispatch_pty_data(&proxy, &id_owned, &tail);
        }
        unsafe {
            libc::close(reader_fd);
        }

        let exit_code = child.wait().ok().and_then(|s| s.code());
        if let Ok(mut reg) = pty_registry().lock() {
            reg.remove(&id_owned);
        }
        dispatch_pty_exit(&proxy, &id_owned, exit_code);
    });

    Ok((
        PlatformPty {
            master_fd,
            child_pid,
            killed: false,
        },
        Some(pid),
    ))
}

// ============================================================================
// Windows ConPTY implementation (`CreatePseudoConsole`)
// ============================================================================

#[cfg(target_os = "windows")]
struct PlatformPty {
    hpc: usize,         // HPCON raw handle
    in_write: usize,    // HANDLE raw pointer
    proc_handle: usize, // HANDLE raw pointer
    killed: bool,
}

#[cfg(target_os = "windows")]
impl PlatformPty {
    fn write_bytes(&mut self, bytes: &[u8]) -> Result<usize, (&'static str, String)> {
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::Storage::FileSystem::WriteFile;

        if self.killed || self.in_write == 0 {
            return Err(("IO_ERROR", "pty input pipe is closed".into()));
        }
        let mut written = 0u32;
        unsafe {
            WriteFile(
                HANDLE(self.in_write as *mut core::ffi::c_void),
                Some(bytes),
                Some(&mut written),
                None,
            )
            .map_err(|e| ("IO_ERROR", format!("ConPTY WriteFile failed: {e}")))?;
        }
        Ok(written as usize)
    }

    fn resize(&mut self, cols: u16, rows: u16) -> Result<(), (&'static str, String)> {
        use windows::Win32::System::Console::{ResizePseudoConsole, COORD, HPCON};

        if self.killed || self.hpc == 0 {
            return Err(("IO_ERROR", "pty console is closed".into()));
        }
        let size = COORD {
            X: cols as i16,
            Y: rows as i16,
        };
        unsafe {
            ResizePseudoConsole(HPCON(self.hpc as isize), size)
                .map_err(|e| ("IO_ERROR", format!("ResizePseudoConsole failed: {e}")))?;
        }
        Ok(())
    }

    fn kill(&mut self) {
        use windows::Win32::Foundation::{CloseHandle, HANDLE};
        use windows::Win32::System::Console::{ClosePseudoConsole, HPCON};
        use windows::Win32::System::Threading::TerminateProcess;

        if self.killed {
            return;
        }
        self.killed = true;
        unsafe {
            if self.proc_handle != 0 {
                let _ = TerminateProcess(HANDLE(self.proc_handle as *mut core::ffi::c_void), 1);
            }
            if self.hpc != 0 {
                ClosePseudoConsole(HPCON(self.hpc as isize));
                self.hpc = 0;
            }
            if self.in_write != 0 {
                let _ = CloseHandle(HANDLE(self.in_write as *mut core::ffi::c_void));
                self.in_write = 0;
            }
        }
    }
}

#[cfg(target_os = "windows")]
impl Drop for PlatformPty {
    fn drop(&mut self) {
        self.kill();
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
#[allow(clippy::too_many_arguments)]
fn spawn_platform_pty(
    id: &str,
    bin: &Path,
    args: &[String],
    cwd: &Path,
    cols: u16,
    rows: u16,
    extra_env: &[(String, String)],
    proxy: EventLoopProxy<HostEvent>,
) -> Result<(PlatformPty, Option<u32>), (&'static str, String)> {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Storage::FileSystem::ReadFile;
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

    let out_read_raw = pty_out_read.0 as usize;
    let proc_handle_raw = pi.hProcess.0 as usize;
    let id_owned = id.to_string();

    std::thread::spawn(move || {
        let mut decoder = Utf8StreamDecoder::new();
        let mut buf = [0u8; 8192];
        let h_read = HANDLE(out_read_raw as *mut core::ffi::c_void);
        loop {
            let mut nread = 0u32;
            let ok = unsafe { ReadFile(h_read, Some(&mut buf), Some(&mut nread), None) };
            if ok.is_err() || nread == 0 {
                break;
            }
            let text = decoder.push(&buf[..nread as usize]);
            if !text.is_empty() {
                dispatch_pty_data(&proxy, &id_owned, &text);
            }
        }
        let tail = decoder.flush();
        if !tail.is_empty() {
            dispatch_pty_data(&proxy, &id_owned, &tail);
        }
        unsafe {
            let _ = CloseHandle(h_read);
        }

        let h_proc = HANDLE(proc_handle_raw as *mut core::ffi::c_void);
        unsafe {
            WaitForSingleObject(h_proc, INFINITE);
        }
        let mut code_u32 = 0u32;
        let exit_code = unsafe {
            if GetExitCodeProcess(h_proc, &mut code_u32).is_ok() {
                Some(code_u32 as i32)
            } else {
                None
            }
        };
        if let Ok(mut reg) = pty_registry().lock() {
            reg.remove(&id_owned);
        }
        unsafe {
            let _ = CloseHandle(h_proc);
        }
        dispatch_pty_exit(&proxy, &id_owned, exit_code);
    });

    Ok((
        PlatformPty {
            hpc: hpc.0 as usize,
            in_write: pty_in_write.0 as usize,
            proc_handle: proc_handle_raw,
            killed: false,
        },
        Some(pid),
    ))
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
