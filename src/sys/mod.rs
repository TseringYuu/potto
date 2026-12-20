pub mod db;
pub mod dialog_clip;
pub mod events;
pub mod exec;
pub mod fs;
pub mod net;

use crate::host::{HostEvent, SharedAppState};
use serde_json::{json, Value};
use std::sync::{Arc, RwLock};
use tao::event_loop::EventLoopProxy;

pub type SysResult = Result<Value, (&'static str, String)>;

pub fn dispatch_sys_rpc(
    rt: &tokio::runtime::Runtime,
    state: Arc<RwLock<SharedAppState>>,
    proxy: EventLoopProxy<HostEvent>,
    id: String,
    method: String,
    params: Value,
) {
    // Dialog calls on macOS may require main thread or dedicated thread; handle fast sync/async safely.
    if method.starts_with("dialog.") {
        let outcome = dialog_clip::handle_dialog(&state, &method, &params);
        send_rpc_reply(&proxy, &id, outcome);
        return;
    }

    rt.spawn(async move {
        let outcome = execute_async(&state, &proxy, &method, &params).await;
        send_rpc_reply(&proxy, &id, outcome);
    });
}

async fn execute_async(
    state: &Arc<RwLock<SharedAppState>>,
    proxy: &EventLoopProxy<HostEvent>,
    method: &str,
    params: &Value,
) -> SysResult {
    match method {
        m if m.starts_with("fs.") => {
            let st = state.clone();
            let meth = m.to_string();
            let p = params.clone();
            tokio::task::spawn_blocking(move || fs::handle(&st, &meth, &p))
                .await
                .map_err(|e| ("INTERNAL", format!("blocking task failed: {e}")))?
        }
        m if m.starts_with("db.") => {
            let st = state.clone();
            let meth = m.to_string();
            let p = params.clone();
            tokio::task::spawn_blocking(move || db::handle(&st, &meth, &p))
                .await
                .map_err(|e| ("INTERNAL", format!("blocking task failed: {e}")))?
        }
        m if m.starts_with("exec.") => exec::handle(state, proxy, m, params).await,
        m if m.starts_with("net.") => net::handle(state, m, params).await,
        m if m.starts_with("clipboard.") => {
            let st = state.clone();
            let meth = m.to_string();
            let p = params.clone();
            tokio::task::spawn_blocking(move || dialog_clip::handle_clipboard(&st, &meth, &p))
                .await
                .map_err(|e| ("INTERNAL", format!("blocking task failed: {e}")))?
        }
        m if m.starts_with("events.") => events::handle(state, m, params),
        "win.setTitle" => {
            let title = required_str(params, "title")?.to_string();
            let _ = proxy.send_event(HostEvent::SetTitle { title });
            Ok(json!({ "ok": true }))
        }
        "win.resize" => {
            let width = params
                .get("width")
                .and_then(Value::as_u64)
                .ok_or(("INVALID_PARAMS", "missing numeric width".into()))? as u32;
            let height = params
                .get("height")
                .and_then(Value::as_u64)
                .ok_or(("INVALID_PARAMS", "missing numeric height".into()))? as u32;
            let _ = proxy.send_event(HostEvent::Resize { width, height });
            Ok(json!({ "ok": true }))
        }
        "win.setZoom" => {
            let scale = params
                .get("scale")
                .and_then(Value::as_f64)
                .ok_or(("INVALID_PARAMS", "missing numeric scale".into()))?;
            let _ = proxy.send_event(HostEvent::SetZoom { scale });
            Ok(json!({ "ok": true }))
        }
        "win.setCloseGuard" => {
            let enabled = params
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let _ = proxy.send_event(HostEvent::SetCloseGuard { enabled });
            Ok(json!({ "ok": true, "enabled": enabled }))
        }
        "win.startDragging" => {
            let _ = proxy.send_event(HostEvent::StartDragging);
            Ok(json!({ "ok": true }))
        }
        "win.toggleMaximize" => {
            let _ = proxy.send_event(HostEvent::ToggleMaximize);
            Ok(json!({ "ok": true }))
        }
        "win.close" => {
            let _ = proxy.send_event(HostEvent::CloseWindow);
            Ok(json!({ "ok": true }))
        }
        "win.isFullscreen" => {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let _ = proxy.send_event(HostEvent::QueryFullscreen { reply: tx });
            let fs = tokio::time::timeout(std::time::Duration::from_millis(500), rx)
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or(false);
            Ok(Value::Bool(fs))
        }
        _ => Err(("UNKNOWN_METHOD", format!("unknown potto:sys method '{method}'"))),
    }
}

pub fn required_str<'a>(params: &'a Value, key: &str) -> Result<&'a str, (&'static str, String)> {
    params
        .get(key)
        .and_then(Value::as_str)
        .ok_or(("INVALID_PARAMS", format!("missing string param '{key}'")))
}

fn send_rpc_reply(proxy: &EventLoopProxy<HostEvent>, id: &str, outcome: SysResult) {
    let (ok, payload) = match outcome {
        Ok(val) => (true, val),
        Err((code, msg)) => (false, json!({ "code": code, "message": msg })),
    };
    let id_json = serde_json::to_string(id).unwrap_or_else(|_| "\"\"".into());
    let payload_json = serde_json::to_string(&payload).unwrap_or_else(|_| "null".into());
    let script = format!(
        "window.__pottoInternal && window.__pottoInternal.resolveRpc({id_json}, {ok}, {payload_json});"
    );
    let _ = proxy.send_event(HostEvent::EvalScript { script });
}
