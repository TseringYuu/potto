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

    #[cfg(feature = "dev-cli")]
    let mocked: Option<Option<std::path::PathBuf>> = state
        .read()
        .ok()
        .and_then(|g| g.mock_dialogs.lock().ok().and_then(|mut q| q.pop_front()));
    #[cfg(not(feature = "dev-cli"))]
    let mocked: Option<Option<std::path::PathBuf>> = None;

    match method {
        "dialog.openFile" => {
            let multiple = params
                .get("multiple")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let picked_list: Vec<std::path::PathBuf> = match mocked {
                Some(Some(p)) => vec![p],
                Some(None) => vec![],
                None if multiple => {
                    apply_dialog_filters(rfd::FileDialog::new().set_title(title), params)
                        .pick_files()
                        .unwrap_or_default()
                }
                None => apply_dialog_filters(rfd::FileDialog::new().set_title(title), params)
                    .pick_file()
                    .into_iter()
                    .collect(),
            };
            if !picked_list.is_empty() {
                if let Ok(mut guard) = state.write() {
                    for p in &picked_list {
                        guard.policy.grant_dialog_read(p);
                    }
                }
            }
            let strs: Vec<String> = picked_list
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
            let first = strs.first().cloned();
            Ok(json!({
                "path": first,
                "paths": strs,
            }))
        }
        "dialog.openDir" => {
            let picked = match mocked {
                Some(m) => m,
                None => rfd::FileDialog::new().set_title(title).pick_folder(),
            };
            if let Some(ref p) = picked {
                if let Ok(mut guard) = state.write() {
                    guard.policy.grant_dialog_read(p);
                    guard.policy.grant_dialog_write_dir(p);
                }
            }
            Ok(json!({
                "path": picked.map(|p| p.to_string_lossy().into_owned())
            }))
        }
        "dialog.saveFile" => {
            let picked = match mocked {
                Some(m) => m,
                None => {
                    let mut dlg =
                        apply_dialog_filters(rfd::FileDialog::new().set_title(title), params);
                    if let Some(name) = params.get("defaultName").and_then(Value::as_str) {
                        dlg = dlg.set_file_name(name);
                    }
                    dlg.save_file()
                }
            };
            if let Some(ref p) = picked {
                if let Ok(mut guard) = state.write() {
                    guard.policy.grant_dialog_write(p);
                }
            }
            Ok(json!({
                "path": picked.map(|p| p.to_string_lossy().into_owned())
            }))
        }
        _ => Err((
            "UNKNOWN_METHOD",
            format!("unknown dialog method '{method}'"),
        )),
    }
}

fn apply_dialog_filters(mut dlg: rfd::FileDialog, params: &Value) -> rfd::FileDialog {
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
    dlg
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
            let mut cb =
                arboard::Clipboard::new().map_err(|e| ("CLIPBOARD_ERROR", e.to_string()))?;
            let text = match cb.get_text() {
                Ok(t) => t,
                Err(arboard::Error::ContentNotAvailable) => String::new(),
                Err(e) => return Err(("CLIPBOARD_ERROR", e.to_string())),
            };
            Ok(Value::String(text))
        }
        "clipboard.writeText" => {
            guard
                .policy
                .check_clipboard_write()
                .map_err(|e| ("PERMISSION_DENIED", e.to_string()))?;
            let text = required_str(params, "text")?;
            let mut cb =
                arboard::Clipboard::new().map_err(|e| ("CLIPBOARD_ERROR", e.to_string()))?;
            cb.set_text(text.to_string())
                .map_err(|e| ("CLIPBOARD_ERROR", e.to_string()))?;
            Ok(json!({ "ok": true, "bytes": text.len() }))
        }
        _ => Err((
            "UNKNOWN_METHOD",
            format!("unknown clipboard method '{method}'"),
        )),
    }
}
