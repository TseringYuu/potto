mod child;
pub mod db;
pub mod dialog_clip;
pub mod events;
pub mod exec;
pub mod fs;
mod input_queue;
pub mod net;
pub mod notify;
pub mod page;
pub mod pty;
pub mod sidecar;
mod trash;
pub mod watch;

use crate::core::policy::PolicyError;
use crate::host::{HostEvent, SharedAppState};
use page::PageOwner;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use tao::event_loop::EventLoopProxy;

/// An error code the page can match on, and a message for people.
pub type SysError = (&'static str, String);
pub type SysResult = Result<Value, SysError>;

pub(crate) fn denied(error: PolicyError) -> SysError {
    ("PERMISSION_DENIED", error.to_string())
}

/// Locks even after another thread panicked while holding it: the registries guarded this way stay
/// consistent between statements, and shutdown must be able to reach every child process.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Releases what the page in window `label` started, because the page was replaced or closed.
pub fn release_page(label: &str) {
    page::retire(label);
    exec::release_retired();
    pty::release_retired();
    watch::release_retired();
    net::release_retired();
}

/// Ends every process, terminal, watcher and stream before the app quits.
pub fn shut_down() {
    page::shut_down();
    exec::kill_all_blocking();
    pty::kill_all_blocking();
    sidecar::stop_all_blocking();
    watch::stop_all_blocking();
    net::abort_all_blocking();
}

/// Must be called on the main thread, in the order the page sent its messages: that is what ties a
/// call to the page load that made it.
pub fn dispatch_sys_rpc(
    rt: &tokio::runtime::Runtime,
    state: Arc<RwLock<SharedAppState>>,
    proxy: EventLoopProxy<HostEvent>,
    window_label: String,
    id: String,
    method: String,
    params: Value,
) {
    // Dialog calls on macOS may require main thread or dedicated thread; handle fast sync/async safely.
    if method.starts_with("dialog.") {
        let outcome = dialog_clip::handle_dialog(&state, &method, &params);
        send_rpc_reply(&proxy, &window_label, &id, outcome);
        return;
    }

    let owner = PageOwner::current(&window_label);
    rt.spawn(async move {
        let outcome = execute_async(&state, &proxy, &owner, &method, &params).await;
        send_rpc_reply(&proxy, &window_label, &id, outcome);
    });
}

async fn execute_async(
    state: &Arc<RwLock<SharedAppState>>,
    proxy: &EventLoopProxy<HostEvent>,
    owner: &PageOwner,
    method: &str,
    params: &Value,
) -> SysResult {
    let window_label = owner.label();
    let target_label = params
        .get("label")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(window_label)
        .to_string();

    match method {
        "fs.watch" | "fs.unwatch" => {
            let st = state.clone();
            let px = proxy.clone();
            let own = owner.clone();
            let meth = method.to_string();
            let p = params.clone();
            tokio::task::spawn_blocking(move || watch::handle(&st, &px, &own, &meth, &p))
                .await
                .map_err(|e| ("INTERNAL", format!("watch task failed: {e}")))?
        }
        m if m.starts_with("fs.") => {
            let st = state.clone();
            let meth = m.to_string();
            let p = params.clone();
            tokio::task::spawn_blocking(move || fs::handle(&st, &meth, &p))
                .await
                .map_err(|e| ("INTERNAL", format!("blocking task failed: {e}")))?
        }
        m if m.starts_with("pty.") => pty::handle(state, proxy, owner, m, params).await,
        m if m.starts_with("sidecar.") => sidecar::handle(state, proxy, m, params).await,
        m if m.starts_with("db.") => {
            let st = state.clone();
            let meth = m.to_string();
            let p = params.clone();
            tokio::task::spawn_blocking(move || db::handle(&st, &meth, &p))
                .await
                .map_err(|e| ("INTERNAL", format!("blocking task failed: {e}")))?
        }
        m if m.starts_with("exec.") => exec::handle(state, proxy, owner, m, params).await,
        m if m.starts_with("net.") => net::handle(state, proxy, owner, m, params).await,
        m if m.starts_with("notify.") => notify::handle(state, m, params).await,
        m if m.starts_with("clipboard.") => {
            let st = state.clone();
            let meth = m.to_string();
            let p = params.clone();
            tokio::task::spawn_blocking(move || dialog_clip::handle_clipboard(&st, &meth, &p))
                .await
                .map_err(|e| ("INTERNAL", format!("blocking task failed: {e}")))?
        }
        m if m.starts_with("events.") => events::handle(state, m, params),
        "app.paths" => {
            let guard = state
                .read()
                .map_err(|_| ("INTERNAL", "state lock poisoned".into()))?;
            let data_dir = guard.policy.app_data_dir().to_path_buf();
            if guard.policy.app_data_allowed() {
                let _ = std::fs::create_dir_all(&data_dir);
            }
            let cache_dir = dirs::cache_dir()
                .unwrap_or_else(std::env::temp_dir)
                .join("potto")
                .join(&guard.manifest.id);
            let visible = guard.policy.check_paths_visible().is_ok();
            let shown = |dir: &Path| visible.then(|| dir.to_string_lossy().into_owned());
            Ok(json!({
                "appId": guard.manifest.id,
                "name": guard.manifest.name,
                "version": guard.manifest.version,
                "dataDir": shown(&data_dir),
                "cacheDir": shown(&cache_dir),
                "appDir": shown(&guard.app_dir),
            }))
        }
        "app.checkUpdate" => net::handle(state, proxy, owner, "net.checkUpdate", params).await,
        "win.open" => {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let _ = proxy.send_event(HostEvent::OpenWindow {
                options: params.clone(),
                reply: tx,
            });
            match tokio::time::timeout(std::time::Duration::from_secs(3), rx).await {
                Ok(Ok(Ok(info))) => Ok(info),
                Ok(Ok(Err(msg))) => Err(("WINDOW_ERROR", msg)),
                _ => Err(("TIMEOUT", "timed out opening child window".into())),
            }
        }
        "win.list" => {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let _ = proxy.send_event(HostEvent::ListWindows { reply: tx });
            let list = tokio::time::timeout(std::time::Duration::from_millis(500), rx)
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default();
            Ok(json!(list))
        }
        "win.focus" => {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let _ = proxy.send_event(HostEvent::FocusWindow {
                label: target_label,
                reply: tx,
            });
            let focused = tokio::time::timeout(std::time::Duration::from_millis(500), rx)
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or(false);
            Ok(json!({ "ok": focused, "focused": focused }))
        }
        "win.emit" => {
            let target = params
                .get("target")
                .or_else(|| params.get("label"))
                .and_then(Value::as_str)
                .unwrap_or("*")
                .to_string();
            let event = required_str(params, "event")?.to_string();
            let payload = params.get("payload").cloned().unwrap_or(Value::Null);
            let _ = proxy.send_event(HostEvent::EmitWindowMessage {
                from: window_label.to_string(),
                target,
                event,
                payload,
            });
            Ok(json!({ "ok": true }))
        }
        "win.setTitle" => {
            let title = required_str(params, "title")?.to_string();
            let _ = proxy.send_event(HostEvent::SetTitle {
                label: target_label,
                title,
            });
            Ok(json!({ "ok": true }))
        }
        "win.resize" => {
            let width = params
                .get("width")
                .and_then(Value::as_u64)
                .ok_or(("INVALID_PARAMS", "missing numeric width".into()))?
                as u32;
            let height = params
                .get("height")
                .and_then(Value::as_u64)
                .ok_or(("INVALID_PARAMS", "missing numeric height".into()))?
                as u32;
            let _ = proxy.send_event(HostEvent::Resize {
                label: target_label,
                width,
                height,
            });
            Ok(json!({ "ok": true }))
        }
        "win.setZoom" => {
            let scale = params
                .get("scale")
                .and_then(Value::as_f64)
                .ok_or(("INVALID_PARAMS", "missing numeric scale".into()))?;
            let _ = proxy.send_event(HostEvent::SetZoom {
                label: target_label,
                scale,
            });
            Ok(json!({ "ok": true }))
        }
        "win.setCloseGuard" => {
            let enabled = params
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let _ = proxy.send_event(HostEvent::SetCloseGuard {
                label: target_label,
                enabled,
            });
            Ok(json!({ "ok": true, "enabled": enabled }))
        }
        "win.startDragging" => {
            let _ = proxy.send_event(HostEvent::StartDragging {
                label: target_label,
            });
            Ok(json!({ "ok": true }))
        }
        "win.toggleMaximize" => {
            let _ = proxy.send_event(HostEvent::ToggleMaximize {
                label: target_label,
            });
            Ok(json!({ "ok": true }))
        }
        "win.close" => {
            let _ = proxy.send_event(HostEvent::CloseWindow {
                label: target_label,
            });
            Ok(json!({ "ok": true }))
        }
        "win.isFullscreen" => {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let _ = proxy.send_event(HostEvent::QueryFullscreen {
                label: target_label,
                reply: tx,
            });
            let fs = tokio::time::timeout(std::time::Duration::from_millis(500), rx)
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or(false);
            Ok(Value::Bool(fs))
        }
        "menu.set" => {
            let menus = params
                .get("menus")
                .and_then(Value::as_array)
                .cloned()
                .ok_or(("INVALID_PARAMS", "missing array param 'menus'".into()))?;
            let (tx, rx) = tokio::sync::oneshot::channel();
            let _ = proxy.send_event(HostEvent::SetCustomMenu { menus, reply: tx });
            let applied = tokio::time::timeout(std::time::Duration::from_millis(800), rx)
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or(false);
            Ok(json!({ "ok": applied, "applied": applied }))
        }
        "tray.set" => {
            let title = params
                .get("title")
                .and_then(Value::as_str)
                .map(String::from);
            let tooltip = params
                .get("tooltip")
                .and_then(Value::as_str)
                .map(String::from);
            let items = params.get("items").and_then(Value::as_array).cloned();
            let icon_bytes =
                load_tray_icon_bytes(state, params.get("icon").and_then(Value::as_str));
            let (tx, rx) = tokio::sync::oneshot::channel();
            let _ = proxy.send_event(HostEvent::SetTray {
                title,
                tooltip,
                icon_bytes,
                items,
                reply: tx,
            });
            let applied = tokio::time::timeout(std::time::Duration::from_millis(800), rx)
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or(false);
            Ok(json!({ "ok": applied, "applied": applied }))
        }
        "tray.remove" => {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let _ = proxy.send_event(HostEvent::RemoveTray { reply: tx });
            let removed = tokio::time::timeout(std::time::Duration::from_millis(800), rx)
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or(false);
            Ok(json!({ "ok": true, "removed": removed }))
        }
        "shortcut.register" => {
            state
                .read()
                .map_err(|_| ("INTERNAL", "state lock poisoned".into()))?
                .policy
                .check_shortcut()
                .map_err(denied)?;
            let accelerator = required_str(params, "accelerator")?.to_string();
            let (tx, rx) = tokio::sync::oneshot::channel();
            let _ = proxy.send_event(HostEvent::RegisterShortcut {
                accelerator: accelerator.clone(),
                reply: tx,
            });
            match tokio::time::timeout(std::time::Duration::from_millis(800), rx).await {
                Ok(Ok(Ok(()))) => Ok(json!({ "ok": true, "accelerator": accelerator })),
                Ok(Ok(Err(msg))) => Err(("SHORTCUT_ERROR", msg)),
                _ => Err(("TIMEOUT", "timed out registering global shortcut".into())),
            }
        }
        "shortcut.unregister" => {
            let accelerator = required_str(params, "accelerator")?.to_string();
            let (tx, rx) = tokio::sync::oneshot::channel();
            let _ = proxy.send_event(HostEvent::UnregisterShortcut {
                accelerator: accelerator.clone(),
                reply: tx,
            });
            let removed = tokio::time::timeout(std::time::Duration::from_millis(800), rx)
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or(false);
            Ok(json!({ "ok": true, "removed": removed }))
        }
        "shortcut.list" => {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let _ = proxy.send_event(HostEvent::ListShortcuts { reply: tx });
            let list = tokio::time::timeout(std::time::Duration::from_millis(800), rx)
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default();
            Ok(json!(list))
        }
        _ => Err((
            "UNKNOWN_METHOD",
            format!("unknown potto:sys method '{method}'"),
        )),
    }
}

fn load_tray_icon_bytes(
    state: &Arc<RwLock<SharedAppState>>,
    icon_rel: Option<&str>,
) -> Option<Vec<u8>> {
    let rel = icon_rel?.trim();
    if rel.is_empty() {
        return None;
    }
    let clean = rel.trim_start_matches("./").trim_start_matches('/');
    let p = Path::new(clean);
    if p.is_absolute()
        || p.components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return None;
    }
    let guard = state.read().ok()?;
    if let Some(ref pak) = guard.pak {
        return pak.get(clean).map(|b| b.to_vec());
    }
    std::fs::read(guard.app_dir.join(clean)).ok()
}

pub fn required_str<'a>(params: &'a Value, key: &str) -> Result<&'a str, (&'static str, String)> {
    params
        .get(key)
        .and_then(Value::as_str)
        .ok_or(("INVALID_PARAMS", format!("missing string param '{key}'")))
}

fn send_rpc_reply(
    proxy: &EventLoopProxy<HostEvent>,
    window_label: &str,
    id: &str,
    outcome: SysResult,
) {
    let (ok, payload) = match outcome {
        Ok(val) => (true, val),
        Err((code, msg)) => (false, json!({ "code": code, "message": msg })),
    };
    let id_json = serde_json::to_string(id).unwrap_or_else(|_| "\"\"".into());
    let payload_json = serde_json::to_string(&payload).unwrap_or_else(|_| "null".into());
    let script = format!(
        "window.__pottoInternal && window.__pottoInternal.resolveRpc({id_json}, {ok}, {payload_json});"
    );
    let _ = proxy.send_event(HostEvent::EvalScript {
        label: Some(window_label.to_string()),
        script,
    });
}
