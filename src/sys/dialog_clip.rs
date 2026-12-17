use crate::host::SharedAppState;
use crate::sys::{required_str, SysResult};
use serde_json::{json, Value};
use std::sync::{Arc, RwLock};

pub fn handle_dialog(
    state: &Arc<RwLock<SharedAppState>>,
    method: &str,
    params: &Value,
) -> SysResult {
    let title = params
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("Select");

    match method {
        "dialog.openFile" => {
            let mut dlg = rfd::FileDialog::new().set_title(title);
            if let Some(filters) = params.get("filters").and_then(Value::as_array) {
                for f in filters {
                    if let (Some(name), Some(exts)) = (
                        f.get("name").and_then(Value::as_str),
                        f.get("extensions").and_then(Value::as_array),
                    ) {
                        let list: Vec<&str> = exts.iter().filter_map(Value::as_str).collect();
                        if !list.is_empty() {
                            dlg = dlg.add_filter(name, &list);
                        }
                    }
                }
            }
            let picked = dlg.pick_file();
            if let Some(ref p) = picked {
                if let Ok(mut guard) = state.write() {
                    guard.policy.grant_dialog_read(p);
                }
            }
            Ok(json!({
                "path": picked.map(|p| p.to_string_lossy().into_owned())
            }))
        }
        "dialog.openDir" => {
            let picked = rfd::FileDialog::new().set_title(title).pick_folder();
            if let Some(ref p) = picked {
                if let Ok(mut guard) = state.write() {
                    guard.policy.grant_dialog_read(p);
                }
            }
            Ok(json!({
                "path": picked.map(|p| p.to_string_lossy().into_owned())
            }))
        }
        "dialog.saveFile" => {
            let mut dlg = rfd::FileDialog::new().set_title(title);
            if let Some(name) = params.get("defaultName").and_then(Value::as_str) {
                dlg = dlg.set_file_name(name);
            }
            let picked = dlg.save_file();
            if let Some(ref p) = picked {
                if let Ok(mut guard) = state.write() {
                    guard.policy.grant_dialog_write(p);
                }
            }
            Ok(json!({
                "path": picked.map(|p| p.to_string_lossy().into_owned())
            }))
        }
        _ => Err(("UNKNOWN_METHOD", format!("unknown dialog method '{method}'"))),
    }
}

pub fn handle_clipboard(
    state: &Arc<RwLock<SharedAppState>>,
    method: &str,
    params: &Value,
) -> SysResult {
    let guard = state
        .read()
        .map_err(|_| ("INTERNAL", "state lock poisoned".into()))?;
    match method {
        "clipboard.readText" => {
            guard
                .policy
                .check_clipboard_read()
                .map_err(|e| ("PERMISSION_DENIED", e.to_string()))?;
            let mut cb = arboard::Clipboard::new()
                .map_err(|e| ("CLIPBOARD_ERROR", e.to_string()))?;
            let text = cb
                .get_text()
                .map_err(|e| ("CLIPBOARD_ERROR", e.to_string()))?;
            Ok(Value::String(text))
        }
        "clipboard.writeText" => {
            guard
                .policy
                .check_clipboard_write()
                .map_err(|e| ("PERMISSION_DENIED", e.to_string()))?;
            let text = required_str(params, "text")?;
            let mut cb = arboard::Clipboard::new()
                .map_err(|e| ("CLIPBOARD_ERROR", e.to_string()))?;
            cb.set_text(text.to_string())
                .map_err(|e| ("CLIPBOARD_ERROR", e.to_string()))?;
            Ok(json!({ "ok": true, "bytes": text.len() }))
        }
        _ => Err(("UNKNOWN_METHOD", format!("unknown clipboard method '{method}'"))),
    }
}
