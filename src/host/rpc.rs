use crate::host::{HostEvent, SharedAppState};
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::sync::{Arc, RwLock};
use tao::event_loop::EventLoopProxy;

pub fn handle_sys_rpc(
    state: &Arc<RwLock<SharedAppState>>,
    proxy: &EventLoopProxy<HostEvent>,
    id: &str,
    method: &str,
    params: &Value,
) {
    let outcome = dispatch_method(state, proxy, method, params);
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

fn dispatch_method(
    state: &Arc<RwLock<SharedAppState>>,
    proxy: &EventLoopProxy<HostEvent>,
    method: &str,
    params: &Value,
) -> Result<Value, (&'static str, String)> {
    match method {
        "fs.readText" => {
            let path = required_str(params, "path")?;
            let guard = state.read().map_err(|_| ("INTERNAL", "state lock poisoned".into()))?;
            let canon = guard
                .policy
                .check_fs_read(Path::new(path))
                .map_err(|e| ("PERMISSION_DENIED", e.to_string()))?;
            let text = fs::read_to_string(&canon).map_err(|e| ("IO_ERROR", e.to_string()))?;
            Ok(Value::String(text))
        }
        "fs.writeText" => {
            let path = required_str(params, "path")?;
            let content = required_str(params, "content")?;
            let guard = state.read().map_err(|_| ("INTERNAL", "state lock poisoned".into()))?;
            let target = guard
                .policy
                .check_fs_write(Path::new(path))
                .map_err(|e| ("PERMISSION_DENIED", e.to_string()))?;
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).map_err(|e| ("IO_ERROR", e.to_string()))?;
            }
            fs::write(&target, content).map_err(|e| ("IO_ERROR", e.to_string()))?;
            Ok(json!({ "bytes": content.len() }))
        }
        "fs.list" => {
            let path = params.get("path").and_then(Value::as_str).unwrap_or(".");
            let guard = state.read().map_err(|_| ("INTERNAL", "state lock poisoned".into()))?;
            let canon = guard
                .policy
                .check_fs_read(Path::new(path))
                .map_err(|e| ("PERMISSION_DENIED", e.to_string()))?;
            let mut entries = Vec::new();
            for item in fs::read_dir(&canon).map_err(|e| ("IO_ERROR", e.to_string()))? {
                let item = item.map_err(|e| ("IO_ERROR", e.to_string()))?;
                let meta = item.metadata().map_err(|e| ("IO_ERROR", e.to_string()))?;
                entries.push(json!({
                    "name": item.file_name().to_string_lossy(),
                    "is_dir": meta.is_dir(),
                    "size": meta.len(),
                }));
            }
            entries.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
            Ok(Value::Array(entries))
        }
        "fs.stat" => {
            let path = required_str(params, "path")?;
            let guard = state.read().map_err(|_| ("INTERNAL", "state lock poisoned".into()))?;
            let canon = guard
                .policy
                .check_fs_read(Path::new(path))
                .map_err(|e| ("PERMISSION_DENIED", e.to_string()))?;
            let meta = fs::metadata(&canon).map_err(|e| ("IO_ERROR", e.to_string()))?;
            Ok(json!({
                "path": canon.to_string_lossy(),
                "is_dir": meta.is_dir(),
                "is_file": meta.is_file(),
                "size": meta.len(),
            }))
        }
        "fs.url" => {
            let path = required_str(params, "path")?;
            let guard = state.read().map_err(|_| ("INTERNAL", "state lock poisoned".into()))?;
            let canon = guard
                .policy
                .check_fs_read(Path::new(path))
                .map_err(|e| ("PERMISSION_DENIED", e.to_string()))?;
            let clean = canon.to_string_lossy();
            let stripped = clean.trim_start_matches('/');
            let encoded: String = stripped
                .split('/')
                .map(|seg| utf8_percent_encode(seg, NON_ALPHANUMERIC).to_string())
                .collect::<Vec<_>>()
                .join("/");
            Ok(Value::String(format!("/__fs__/{}/{}", guard.session_token, encoded)))
        }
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
        _ => Err((
            "NOT_IMPLEMENTED",
            format!("potto:sys method '{method}' is scheduled for M2"),
        )),
    }
}

fn required_str<'a>(params: &'a Value, key: &str) -> Result<&'a str, (&'static str, String)> {
    params
        .get(key)
        .and_then(Value::as_str)
        .ok_or(("INVALID_PARAMS", format!("missing string param '{key}'")))
}
