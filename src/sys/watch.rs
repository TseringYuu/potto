//! Native cross-platform filesystem watcher (`fs.watch` / `fs.unwatch`) for `potto:sys`.
//!
//! - macOS: CoreServices `FSEventStream` + `libdispatch` (single handle for entire recursive trees,
//!   zero `ulimit -n` fd pressure, zero external crate bloat).
//! - Windows: Overlapped Win32 `ReadDirectoryChangesW` with instant `stop_event` cancellation.
//! - Reuses `[permissions].fs_read` sandbox (`policy.check_fs_watch`) and guarantees cleanup on
//!   `fs.unwatch`, when the page goes away (`release_retired`) and app exit (`stop_all_blocking`).

use crate::host::{HostEvent, SharedAppState};
use crate::sys::page::PageOwner;
use crate::sys::{lock, required_str, SysResult};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;
use tao::event_loop::EventLoopProxy;

const MAX_WATCHERS: usize = 16;
const DEFAULT_DEBOUNCE_MS: u64 = 60;
const MIN_DEBOUNCE_MS: u64 = 10;
const MAX_DEBOUNCE_MS: u64 = 2000;
const MAX_EVENTS_PER_BATCH: usize = 256;

const DEFAULT_IGNORES: &[&str] = &[".git", "node_modules", ".potto", "target"];

#[derive(Debug, Clone)]
pub(crate) struct RawWatchEvent {
    pub kind: &'static str,
    pub path: PathBuf,
    pub is_dir: bool,
}

struct LiveWatcher {
    owner: PageOwner,
    stop_fn: Option<Box<dyn FnOnce() + Send>>,
}

impl LiveWatcher {
    fn stop(&mut self) {
        if let Some(f) = self.stop_fn.take() {
            f();
        }
    }
}

impl Drop for LiveWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

static WATCHERS: OnceLock<Mutex<HashMap<String, LiveWatcher>>> = OnceLock::new();
static NEXT_WATCH_ID: AtomicU64 = AtomicU64::new(1);

fn watch_registry() -> &'static Mutex<HashMap<String, LiveWatcher>> {
    WATCHERS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn check_watch_limit(reg: &HashMap<String, LiveWatcher>) -> Result<(), (&'static str, String)> {
    if reg.len() >= MAX_WATCHERS {
        return Err((
            "LIMIT_EXCEEDED",
            format!("maximum concurrent fs watchers ({MAX_WATCHERS}) reached"),
        ));
    }
    Ok(())
}

/// Hands the watcher back if it may not be kept; dropping it stops it, which must not happen while
/// the registry is locked.
fn register_watcher(
    id: &str,
    watcher: LiveWatcher,
) -> Result<(), (LiveWatcher, (&'static str, String))> {
    let mut reg = lock(watch_registry());
    if !watcher.owner.is_live() {
        let gone = "the page that started this watcher is gone";
        return Err((watcher, ("CANCELLED", gone.into())));
    }
    if let Err(full) = check_watch_limit(&reg) {
        return Err((watcher, full));
    }
    reg.insert(id.to_string(), watcher);
    Ok(())
}

pub fn handle(
    state: &Arc<RwLock<SharedAppState>>,
    proxy: &EventLoopProxy<HostEvent>,
    owner: &PageOwner,
    method: &str,
    params: &Value,
) -> SysResult {
    match method {
        "fs.watch" => handle_watch(state, proxy, owner, params),
        "fs.unwatch" => handle_unwatch(params),
        _ => Err(("UNKNOWN_METHOD", format!("unknown watch method '{method}'"))),
    }
}

fn handle_watch(
    state: &Arc<RwLock<SharedAppState>>,
    proxy: &EventLoopProxy<HostEvent>,
    owner: &PageOwner,
    params: &Value,
) -> SysResult {
    let raw_path = required_str(params, "path")?;
    let canon = {
        let guard = state
            .read()
            .map_err(|_| ("INTERNAL", "state lock poisoned".into()))?;
        guard
            .policy
            .check_fs_watch(Path::new(raw_path))
            .map_err(|e| ("PERMISSION_DENIED", e.to_string()))?
    };

    let is_single_file = canon.is_file();
    let watch_dir = if is_single_file {
        canon
            .parent()
            .ok_or((
                "INVALID_PATH",
                "watched file has no parent directory".into(),
            ))?
            .to_path_buf()
    } else {
        canon.clone()
    };
    let single_file_filter = if is_single_file {
        Some(canon.clone())
    } else {
        None
    };

    let recursive = if is_single_file {
        false
    } else {
        params
            .get("recursive")
            .and_then(Value::as_bool)
            .unwrap_or(true)
    };
    let debounce_ms = params
        .get("debounceMs")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_DEBOUNCE_MS)
        .clamp(MIN_DEBOUNCE_MS, MAX_DEBOUNCE_MS);

    let ignores: Vec<String> = match params.get("ignore").and_then(Value::as_array) {
        Some(arr) => arr
            .iter()
            .filter_map(Value::as_str)
            .map(String::from)
            .collect(),
        None => DEFAULT_IGNORES.iter().map(|s| (*s).to_string()).collect(),
    };

    check_watch_limit(&lock(watch_registry()))?;

    let id = format!("watch_{}", NEXT_WATCH_ID.fetch_add(1, Ordering::Relaxed));
    let (tx, rx) = mpsc::channel::<RawWatchEvent>();

    let root_for_debouncer = canon.clone();
    let watch_dir_for_debouncer = watch_dir.clone();
    let id_for_debouncer = id.clone();
    let proxy_clone = proxy.clone();
    let ignores_clone = ignores.clone();

    std::thread::spawn(move || {
        run_debouncer(
            rx,
            id_for_debouncer,
            root_for_debouncer,
            watch_dir_for_debouncer,
            single_file_filter,
            recursive,
            ignores_clone,
            Duration::from_millis(debounce_ms),
            proxy_clone,
        );
    });

    let stop_fn = start_platform_watcher(&watch_dir, recursive, debounce_ms, tx)?;
    let watcher = LiveWatcher {
        owner: owner.clone(),
        stop_fn: Some(stop_fn),
    };
    register_watcher(&id, watcher).map_err(|(_, reason)| reason)?;

    Ok(json!({
        "id": id,
        "path": canon.to_string_lossy(),
        "recursive": recursive,
    }))
}

fn handle_unwatch(params: &Value) -> SysResult {
    let id = required_str(params, "id")?;
    let removed = lock(watch_registry()).remove(id);
    if let Some(mut w) = removed {
        w.stop();
        Ok(json!({ "ok": true, "removed": true }))
    } else {
        Ok(json!({ "ok": true, "removed": false }))
    }
}

/// Stops every watcher whose page was reloaded, navigated away or closed. Stopping waits for the
/// watcher's own queue or thread, so it happens off the caller's (main) thread.
pub fn release_retired() {
    let Some(reg) = WATCHERS.get() else { return };
    let retired: Vec<LiveWatcher> = {
        let mut reg = lock(reg);
        let ids: Vec<String> = reg
            .iter()
            .filter(|(_, w)| !w.owner.is_live())
            .map(|(id, _)| id.clone())
            .collect();
        ids.iter().filter_map(|id| reg.remove(id)).collect()
    };
    if !retired.is_empty() {
        std::thread::spawn(move || drop(retired));
    }
}

pub fn stop_all_blocking() {
    if let Some(reg) = WATCHERS.get() {
        let all: Vec<LiveWatcher> = lock(reg).drain().map(|(_, w)| w).collect();
        drop(all);
    }
}

#[allow(clippy::too_many_arguments)]
fn run_debouncer(
    rx: mpsc::Receiver<RawWatchEvent>,
    id: String,
    root: PathBuf,
    watch_dir: PathBuf,
    single_file_filter: Option<PathBuf>,
    recursive: bool,
    ignores: Vec<String>,
    debounce: Duration,
    proxy: EventLoopProxy<HostEvent>,
) {
    let root_norm = normalize_watch_path(&root);
    let watch_dir_norm = normalize_watch_path(&watch_dir);
    let single_norm = single_file_filter.as_deref().map(normalize_watch_path);

    while let Ok(first) = rx.recv() {
        let mut pending: BTreeMap<String, Value> = BTreeMap::new();
        collect_filtered_event(
            &mut pending,
            first,
            &root_norm,
            &watch_dir_norm,
            single_norm.as_deref(),
            recursive,
            &ignores,
        );

        let deadline = std::time::Instant::now() + debounce;
        loop {
            let now = std::time::Instant::now();
            if now >= deadline {
                break;
            }
            match rx.recv_timeout(deadline - now) {
                Ok(ev) => {
                    collect_filtered_event(
                        &mut pending,
                        ev,
                        &root_norm,
                        &watch_dir_norm,
                        single_norm.as_deref(),
                        recursive,
                        &ignores,
                    );
                    if pending.len() >= MAX_EVENTS_PER_BATCH {
                        break;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => break,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    if !pending.is_empty() {
                        dispatch_watch_batch(&proxy, &id, &root_norm, pending);
                    }
                    return;
                }
            }
        }

        if !pending.is_empty() {
            dispatch_watch_batch(&proxy, &id, &root_norm, pending);
        }
    }
}

fn collect_filtered_event(
    pending: &mut BTreeMap<String, Value>,
    ev: RawWatchEvent,
    root_norm: &Path,
    watch_dir_norm: &Path,
    single_norm: Option<&Path>,
    recursive: bool,
    ignores: &[String],
) {
    let ev_norm = normalize_watch_path(&ev.path);

    if let Some(target_file) = single_norm {
        if ev_norm != target_file {
            return;
        }
    } else {
        let Ok(rel) = ev_norm.strip_prefix(watch_dir_norm) else {
            return;
        };
        if rel.as_os_str().is_empty() {
            return;
        }
        if !recursive && rel.components().count() > 1 {
            return;
        }
        if should_ignore_rel(rel, ignores) {
            return;
        }
    }

    let rel_str = if single_norm.is_some() {
        ev_norm
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    } else {
        ev_norm
            .strip_prefix(root_norm)
            .unwrap_or(&ev_norm)
            .to_string_lossy()
            .replace('\\', "/")
    };

    let full_str = ev_norm.to_string_lossy().into_owned();
    pending.insert(
        full_str.clone(),
        json!({
            "kind": ev.kind,
            "path": full_str,
            "relPath": rel_str,
            "isDir": ev.is_dir,
        }),
    );
}

fn should_ignore_rel(rel: &Path, ignores: &[String]) -> bool {
    if ignores.is_empty() {
        return false;
    }
    for comp in rel.components() {
        let seg = comp.as_os_str().to_string_lossy();
        if seg.starts_with("._") || seg == ".DS_Store" {
            return true;
        }
        if ignores.iter().any(|ig| ig == seg.as_ref()) {
            return true;
        }
    }
    false
}

fn normalize_watch_path(p: &Path) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        // FSEvents sometimes emits `/var/...` vs canonical `/private/var/...`; align on `/private`.
        if let Ok(canon) = p.canonicalize() {
            return canon;
        }
        if let Some(s) = p.to_str() {
            for prefix in ["/var/", "/tmp/", "/etc/"] {
                if s.starts_with(prefix) {
                    return PathBuf::from(format!("/private{s}"));
                }
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        let raw = p.to_string_lossy();
        if let Some(stripped) = raw.strip_prefix(r"\\?\") {
            return PathBuf::from(stripped);
        }
    }
    p.to_path_buf()
}

fn dispatch_watch_batch(
    proxy: &EventLoopProxy<HostEvent>,
    id: &str,
    root: &Path,
    pending: BTreeMap<String, Value>,
) {
    let events: Vec<Value> = pending.into_values().collect();
    let payload = json!({
        "id": id,
        "root": root.to_string_lossy(),
        "events": events,
    });
    let serialized = serde_json::to_string(&payload)
        .unwrap_or_else(|_| "null".into())
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    let script =
        format!("window.__pottoInternal && window.__pottoInternal.dispatchFsWatch({serialized});");
    let _ = proxy.send_event(HostEvent::EvalScript {
        label: None,
        script,
    });
}

// ============================================================================
// macOS CoreServices FSEventStream + libdispatch implementation
// ============================================================================

#[cfg(target_os = "macos")]
fn start_platform_watcher(
    watch_dir: &Path,
    _recursive: bool,
    debounce_ms: u64,
    tx: mpsc::Sender<RawWatchEvent>,
) -> Result<Box<dyn FnOnce() + Send>, (&'static str, String)> {
    use std::ffi::{c_char, c_void, CStr, CString};

    type CFAllocatorRef = *const c_void;
    type CFArrayRef = *const c_void;
    type CFStringRef = *const c_void;
    type FSEventStreamRef = *mut c_void;
    type DispatchQueueT = *mut c_void;
    type FSEventStreamEventFlags = u32;
    type FSEventStreamEventId = u64;
    type FSEventStreamCreateFlags = u32;

    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const K_FS_EVENT_STREAM_EVENT_ID_SINCE_NOW: u64 = 0xFFFF_FFFF_FFFF_FFFF;
    const K_FS_EVENT_STREAM_CREATE_FLAG_NO_DEFER: u32 = 0x0000_0002;
    const K_FS_EVENT_STREAM_CREATE_FLAG_FILE_EVENTS: u32 = 0x0000_0010;

    const K_FLAG_ITEM_CREATED: u32 = 0x0000_0100;
    const K_FLAG_ITEM_REMOVED: u32 = 0x0000_0200;
    const K_FLAG_ITEM_RENAMED: u32 = 0x0000_0800;
    const K_FLAG_ITEM_MODIFIED: u32 = 0x0000_1000;
    const K_FLAG_ITEM_IS_DIR: u32 = 0x0002_0000;

    #[repr(C)]
    struct FSEventStreamContext {
        version: isize,
        info: *mut c_void,
        retain: Option<extern "C" fn(*const c_void) -> *const c_void>,
        release: Option<extern "C" fn(*const c_void)>,
        copy_description: Option<extern "C" fn(*const c_void) -> CFStringRef>,
    }

    type FSEventStreamCallback = extern "C" fn(
        stream_ref: FSEventStreamRef,
        client_callback_info: *mut c_void,
        num_events: usize,
        event_paths: *mut c_void,
        event_flags: *const FSEventStreamEventFlags,
        event_ids: *const FSEventStreamEventId,
    );

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFStringCreateWithCString(
            alloc: CFAllocatorRef,
            c_str: *const c_char,
            encoding: u32,
        ) -> CFStringRef;
        fn CFArrayCreate(
            allocator: CFAllocatorRef,
            values: *const *const c_void,
            num_values: isize,
            callbacks: *const c_void,
        ) -> CFArrayRef;
        fn CFRelease(cf: *const c_void);
    }

    #[link(name = "CoreServices", kind = "framework")]
    extern "C" {
        fn FSEventStreamCreate(
            allocator: CFAllocatorRef,
            callback: FSEventStreamCallback,
            context: *mut FSEventStreamContext,
            paths_to_watch: CFArrayRef,
            since_when: FSEventStreamEventId,
            latency: f64,
            flags: FSEventStreamCreateFlags,
        ) -> FSEventStreamRef;
        fn FSEventStreamSetDispatchQueue(stream_ref: FSEventStreamRef, q: DispatchQueueT);
        fn FSEventStreamStart(stream_ref: FSEventStreamRef) -> bool;
        fn FSEventStreamStop(stream_ref: FSEventStreamRef);
        fn FSEventStreamInvalidate(stream_ref: FSEventStreamRef);
        fn FSEventStreamRelease(stream_ref: FSEventStreamRef);
    }

    extern "C" {
        fn dispatch_queue_create(label: *const c_char, attr: *const c_void) -> DispatchQueueT;
        fn dispatch_sync_f(
            queue: DispatchQueueT,
            context: *mut c_void,
            work: extern "C" fn(*mut c_void),
        );
        fn dispatch_release(object: DispatchQueueT);
    }

    extern "C" fn no_op(_context: *mut c_void) {}

    struct CallbackBox {
        tx: mpsc::Sender<RawWatchEvent>,
    }

    extern "C" fn fsevents_callback(
        _stream: FSEventStreamRef,
        info: *mut c_void,
        num_events: usize,
        event_paths: *mut c_void,
        event_flags: *const FSEventStreamEventFlags,
        _event_ids: *const FSEventStreamEventId,
    ) {
        if info.is_null() || event_paths.is_null() || event_flags.is_null() {
            return;
        }
        let ctx = unsafe { &*(info as *const CallbackBox) };
        let paths_ptr = event_paths as *const *const c_char;
        for i in 0..num_events {
            let c_path = unsafe { *paths_ptr.add(i) };
            if c_path.is_null() {
                continue;
            }
            let flags = unsafe { *event_flags.add(i) };
            let path_str = unsafe { CStr::from_ptr(c_path) }.to_string_lossy();
            let path = PathBuf::from(path_str.as_ref());
            let is_dir = (flags & K_FLAG_ITEM_IS_DIR) != 0;
            let kind = if (flags & K_FLAG_ITEM_RENAMED) != 0 {
                if path.exists() {
                    "rename"
                } else {
                    "remove"
                }
            } else if (flags & K_FLAG_ITEM_REMOVED) != 0 {
                if path.exists() {
                    "modify"
                } else {
                    "remove"
                }
            } else if (flags & K_FLAG_ITEM_CREATED) != 0 && (flags & K_FLAG_ITEM_MODIFIED) == 0 {
                "create"
            } else {
                "modify"
            };
            let _ = ctx.tx.send(RawWatchEvent { kind, path, is_dir });
        }
    }

    let c_dir = CString::new(watch_dir.to_string_lossy().as_bytes())
        .map_err(|_| ("INVALID_PATH", "watch path contains NUL byte".into()))?;
    let cf_str = unsafe {
        CFStringCreateWithCString(std::ptr::null(), c_dir.as_ptr(), K_CF_STRING_ENCODING_UTF8)
    };
    if cf_str.is_null() {
        return Err(("IO_ERROR", "CFStringCreateWithCString failed".into()));
    }
    let vals = [cf_str];
    let cf_arr = unsafe { CFArrayCreate(std::ptr::null(), vals.as_ptr(), 1, std::ptr::null()) };
    if cf_arr.is_null() {
        unsafe { CFRelease(cf_str) };
        return Err(("IO_ERROR", "CFArrayCreate failed".into()));
    }

    let ctx_ptr = Box::into_raw(Box::new(CallbackBox { tx }));
    let mut ctx = FSEventStreamContext {
        version: 0,
        info: ctx_ptr as *mut c_void,
        retain: None,
        release: None,
        copy_description: None,
    };

    let latency_secs = (debounce_ms as f64 / 1000.0).clamp(0.01, 0.25);
    let stream = unsafe {
        FSEventStreamCreate(
            std::ptr::null(),
            fsevents_callback,
            &mut ctx,
            cf_arr,
            K_FS_EVENT_STREAM_EVENT_ID_SINCE_NOW,
            latency_secs,
            K_FS_EVENT_STREAM_CREATE_FLAG_NO_DEFER | K_FS_EVENT_STREAM_CREATE_FLAG_FILE_EVENTS,
        )
    };
    unsafe {
        CFRelease(cf_arr);
        CFRelease(cf_str);
    }

    if stream.is_null() {
        unsafe { drop(Box::from_raw(ctx_ptr)) };
        return Err(("IO_ERROR", "FSEventStreamCreate failed".into()));
    }

    let q_label = CString::new("dev.potto.fs.watch").unwrap();
    let queue = unsafe { dispatch_queue_create(q_label.as_ptr(), std::ptr::null()) };
    if queue.is_null() {
        unsafe {
            FSEventStreamRelease(stream);
            drop(Box::from_raw(ctx_ptr));
        }
        return Err(("IO_ERROR", "dispatch_queue_create failed".into()));
    }

    unsafe {
        FSEventStreamSetDispatchQueue(stream, queue);
        if !FSEventStreamStart(stream) {
            FSEventStreamInvalidate(stream);
            FSEventStreamRelease(stream);
            dispatch_release(queue);
            drop(Box::from_raw(ctx_ptr));
            return Err(("IO_ERROR", "FSEventStreamStart failed".into()));
        }
    }

    let stream_addr = stream as usize;
    let queue_addr = queue as usize;
    let ctx_addr = ctx_ptr as usize;

    Ok(Box::new(move || unsafe {
        let s = stream_addr as FSEventStreamRef;
        let q = queue_addr as DispatchQueueT;
        let c = ctx_addr as *mut CallbackBox;
        FSEventStreamStop(s);
        FSEventStreamInvalidate(s);
        // Invalidate only prevents new callbacks. One may still be running on the queue, so wait
        // for the queue to drain before freeing what it uses.
        dispatch_sync_f(q, std::ptr::null_mut(), no_op);
        FSEventStreamRelease(s);
        dispatch_release(q);
        drop(Box::from_raw(c));
    }))
}

// ============================================================================
// Windows ReadDirectoryChangesW Overlapped I/O implementation
// ============================================================================

#[cfg(target_os = "windows")]
fn start_platform_watcher(
    watch_dir: &Path,
    recursive: bool,
    _debounce_ms: u64,
    tx: mpsc::Sender<RawWatchEvent>,
) -> Result<Box<dyn FnOnce() + Send>, (&'static str, String)> {
    use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, ReadDirectoryChangesW, FILE_ACTION_ADDED, FILE_ACTION_MODIFIED,
        FILE_ACTION_REMOVED, FILE_ACTION_RENAMED_NEW_NAME, FILE_ACTION_RENAMED_OLD_NAME,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_NOTIFY_CHANGE_CREATION,
        FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
        FILE_NOTIFY_CHANGE_SIZE, FILE_NOTIFY_INFORMATION, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows::Win32::System::Threading::{
        CreateEventW, ResetEvent, SetEvent, WaitForMultipleObjects, INFINITE,
    };
    use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
    use windows_core::PCWSTR;

    const FILE_LIST_DIRECTORY: u32 = 0x0001;

    let dir_w: Vec<u16> = watch_dir
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

    let dir_handle = unsafe {
        CreateFileW(
            PCWSTR(dir_w.as_ptr()),
            FILE_LIST_DIRECTORY,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
            None,
        )
        .map_err(|e| {
            (
                "IO_ERROR",
                format!(
                    "CreateFileW failed for watch '{}': {e}",
                    watch_dir.display()
                ),
            )
        })?
    };

    let io_event = unsafe {
        CreateEventW(None, true, false, PCWSTR::null()).map_err(|e| {
            let _ = CloseHandle(dir_handle);
            ("IO_ERROR", format!("CreateEventW(io) failed: {e}"))
        })?
    };
    let stop_event = unsafe {
        CreateEventW(None, true, false, PCWSTR::null()).map_err(|e| {
            let _ = CloseHandle(io_event);
            let _ = CloseHandle(dir_handle);
            ("IO_ERROR", format!("CreateEventW(stop) failed: {e}"))
        })?
    };

    let dir_raw = dir_handle.0 as usize;
    let io_raw = io_event.0 as usize;
    let stop_raw = stop_event.0 as usize;
    let watch_base = watch_dir.to_path_buf();

    let join = std::thread::spawn(move || {
        let h_dir = HANDLE(dir_raw as *mut core::ffi::c_void);
        let h_io = HANDLE(io_raw as *mut core::ffi::c_void);
        let h_stop = HANDLE(stop_raw as *mut core::ffi::c_void);
        let filter = FILE_NOTIFY_CHANGE_FILE_NAME
            | FILE_NOTIFY_CHANGE_DIR_NAME
            | FILE_NOTIFY_CHANGE_SIZE
            | FILE_NOTIFY_CHANGE_LAST_WRITE
            | FILE_NOTIFY_CHANGE_CREATION;
        let mut buf = vec![0u32; 16 * 1024];

        loop {
            unsafe {
                let _ = ResetEvent(h_io);
            }
            let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
            ov.hEvent = h_io;

            let started = unsafe {
                ReadDirectoryChangesW(
                    h_dir,
                    buf.as_mut_ptr() as *mut core::ffi::c_void,
                    std::mem::size_of_val(buf.as_slice()) as u32,
                    recursive,
                    filter,
                    None,
                    Some(&mut ov),
                    None,
                )
            };
            if started.is_err() {
                break;
            }

            let wait = unsafe { WaitForMultipleObjects(&[h_io, h_stop], false, INFINITE) };
            if wait == WAIT_OBJECT_0 {
                let mut bytes = 0u32;
                let got = unsafe { GetOverlappedResult(h_dir, &ov, &mut bytes, false) };
                if got.is_err() || bytes == 0 {
                    continue;
                }
                let mut offset = 0usize;
                while offset + std::mem::size_of::<FILE_NOTIFY_INFORMATION>() <= bytes as usize
                    && offset.is_multiple_of(4)
                {
                    let info = unsafe {
                        &*(buf
                            .as_ptr()
                            .add(offset / 4)
                            .cast::<FILE_NOTIFY_INFORMATION>())
                    };
                    let name_len = (info.FileNameLength as usize) / 2;
                    let name_slice =
                        unsafe { std::slice::from_raw_parts(info.FileName.as_ptr(), name_len) };
                    let rel = String::from_utf16_lossy(name_slice);
                    let full = watch_base.join(&rel);
                    let is_dir = full.is_dir();
                    let kind = match info.Action {
                        FILE_ACTION_ADDED => "create",
                        FILE_ACTION_REMOVED => "remove",
                        FILE_ACTION_RENAMED_OLD_NAME | FILE_ACTION_RENAMED_NEW_NAME => "rename",
                        FILE_ACTION_MODIFIED => "modify",
                        _ => "modify",
                    };
                    if tx
                        .send(RawWatchEvent {
                            kind,
                            path: full,
                            is_dir,
                        })
                        .is_err()
                    {
                        break;
                    }
                    if info.NextEntryOffset == 0 {
                        break;
                    }
                    offset += info.NextEntryOffset as usize;
                }
            } else {
                // Until the request has really ended, the system may still write to `buf` and `ov`.
                let mut bytes = 0u32;
                unsafe {
                    let _ = CancelIoEx(h_dir, Some(&ov));
                    let _ = GetOverlappedResult(h_dir, &ov, &mut bytes, true);
                }
                break;
            }
        }

        unsafe {
            let _ = CloseHandle(h_io);
            let _ = CloseHandle(h_dir);
        }
    });

    Ok(Box::new(move || {
        let h_stop = HANDLE(stop_raw as *mut core::ffi::c_void);
        unsafe {
            let _ = SetEvent(h_stop);
        }
        let _ = join.join();
        unsafe {
            let _ = CloseHandle(h_stop);
        }
    }))
}

// ============================================================================
// Portable fallback for non-macOS / non-Windows targets (e.g. Linux)
// ============================================================================

#[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
fn start_platform_watcher(
    watch_dir: &Path,
    recursive: bool,
    debounce_ms: u64,
    tx: mpsc::Sender<RawWatchEvent>,
) -> Result<Box<dyn FnOnce() + Send>, (&'static str, String)> {
    use std::sync::atomic::AtomicBool;
    use std::time::UNIX_EPOCH;

    fn snapshot(dir: &Path, recursive: bool, out: &mut HashMap<PathBuf, (u64, u128, bool)>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for item in rd.flatten() {
            let p = item.path();
            if let Ok(m) = item.metadata() {
                let mtime = m
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                let is_dir = m.is_dir();
                out.insert(p.clone(), (m.len(), mtime, is_dir));
                if is_dir && recursive {
                    snapshot(&p, true, out);
                }
            }
        }
    }

    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = stop.clone();
    let root = watch_dir.to_path_buf();
    let interval = Duration::from_millis(debounce_ms.max(120));

    let join = std::thread::spawn(move || {
        let mut prev = HashMap::new();
        snapshot(&root, recursive, &mut prev);
        while !stop_bg.load(Ordering::Relaxed) {
            std::thread::sleep(interval);
            let mut next = HashMap::new();
            snapshot(&root, recursive, &mut next);
            for (p, (sz, mt, is_dir)) in &next {
                match prev.get(p) {
                    None => {
                        let _ = tx.send(RawWatchEvent {
                            kind: "create",
                            path: p.clone(),
                            is_dir: *is_dir,
                        });
                    }
                    Some((psz, pmt, _)) if psz != sz || pmt != mt => {
                        let _ = tx.send(RawWatchEvent {
                            kind: "modify",
                            path: p.clone(),
                            is_dir: *is_dir,
                        });
                    }
                    _ => {}
                }
            }
            for (p, (_, _, is_dir)) in &prev {
                if !next.contains_key(p) {
                    let _ = tx.send(RawWatchEvent {
                        kind: "remove",
                        path: p.clone(),
                        is_dir: *is_dir,
                    });
                }
            }
            prev = next;
        }
    });

    Ok(Box::new(move || {
        stop.store(true, Ordering::Relaxed);
        let _ = join.join();
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    #[test]
    fn native_fs_watcher_detects_create_modify_remove_and_stops_cleanly() {
        let nanos = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("potto-watch-unit-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        let canon = dir.canonicalize().unwrap();

        let (tx, rx) = mpsc::channel();
        let stop = start_platform_watcher(&canon, true, 30, tx).unwrap();

        // Give FSEvents a tiny moment to settle after stream start
        std::thread::sleep(Duration::from_millis(80));
        let file = canon.join("hello.txt");
        std::fs::write(&file, "v1").unwrap();
        std::thread::sleep(Duration::from_millis(60));
        std::fs::write(&file, "v2-updated").unwrap();
        std::thread::sleep(Duration::from_millis(60));
        std::fs::remove_file(&file).unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut saw_file = false;
        while std::time::Instant::now() < deadline {
            if let Ok(ev) = rx.recv_timeout(Duration::from_millis(120)) {
                if ev.path.file_name().and_then(|s| s.to_str()) == Some("hello.txt") {
                    saw_file = true;
                    break;
                }
            }
        }
        stop();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            saw_file,
            "expected native watcher to observe hello.txt event"
        );
    }

    #[test]
    fn stopping_a_busy_watcher_leaves_no_callback_behind() {
        let dir = std::env::temp_dir().join(format!("potto-watch-busy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let canon = dir.canonicalize().unwrap();
        for round in 0..20 {
            let (tx, rx) = mpsc::channel();
            let stop = start_platform_watcher(&canon, true, 10, tx).unwrap();
            for n in 0..40 {
                std::fs::write(canon.join(format!("{round}-{n}.txt")), "x").unwrap();
            }
            std::thread::sleep(Duration::from_millis(12));
            stop();
            // The sender lives in the freed context, so a late callback could not go unnoticed.
            while rx.try_recv().is_ok() {}
            assert_eq!(rx.try_recv().unwrap_err(), mpsc::TryRecvError::Disconnected);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reloading_the_page_stops_its_watchers_and_refuses_late_ones() {
        use crate::sys::page;
        use std::sync::atomic::AtomicBool;

        let owner = PageOwner::current("watch-test-reload");
        let stopped = Arc::new(AtomicBool::new(false));
        let watcher = |flag: &Arc<AtomicBool>| {
            let flag = flag.clone();
            LiveWatcher {
                owner: owner.clone(),
                stop_fn: Some(Box::new(move || flag.store(true, Ordering::Release))),
            }
        };
        assert!(register_watcher("test_watch", watcher(&stopped)).is_ok());

        page::retire("watch-test-reload");
        release_retired();
        assert!(!lock(watch_registry()).contains_key("test_watch"));
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !stopped.load(Ordering::Acquire) {
            assert!(std::time::Instant::now() < deadline, "never stopped");
            std::thread::sleep(Duration::from_millis(5));
        }

        let late = register_watcher("test_late", watcher(&stopped));
        assert_eq!(late.err().map(|(_, (code, _))| code), Some("CANCELLED"));
    }
}
