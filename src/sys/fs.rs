use crate::host::SharedAppState;
use crate::sys::{required_str, SysResult};
use base64::Engine;
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::sync::{Arc, RwLock};
use std::time::UNIX_EPOCH;

const MAX_INLINE_BYTES: usize = 8 * 1024 * 1024;

pub fn handle(state: &Arc<RwLock<SharedAppState>>, method: &str, params: &Value) -> SysResult {
    let guard = state
        .read()
        .map_err(|_| ("INTERNAL", "state lock poisoned".into()))?;
    match method {
        "fs.readText" => {
            let path = required_str(params, "path")?;
            let canon = guard
                .policy
                .check_fs_read(Path::new(path))
                .map_err(|e| ("PERMISSION_DENIED", e.to_string()))?;
            let text = fs::read_to_string(&canon).map_err(|e| ("IO_ERROR", e.to_string()))?;
            Ok(Value::String(text))
        }
        "fs.readBytes" => {
            let path = required_str(params, "path")?;
            let canon = guard
                .policy
                .check_fs_read(Path::new(path))
                .map_err(|e| ("PERMISSION_DENIED", e.to_string()))?;
            let meta = fs::metadata(&canon).map_err(|e| ("IO_ERROR", e.to_string()))?;
            if meta.len() as usize > MAX_INLINE_BYTES {
                return Err((
                    "TOO_LARGE",
                    "file exceeds 8MB inline IPC limit; use fs.url() for zero-copy streaming"
                        .into(),
                ));
            }
            let bytes = fs::read(&canon).map_err(|e| ("IO_ERROR", e.to_string()))?;
            let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
            Ok(json!({ "base64": b64, "bytes": bytes.len() }))
        }
        "fs.writeText" => {
            let path = required_str(params, "path")?;
            let content = required_str(params, "content")?;
            let target = guard
                .policy
                .check_fs_write(Path::new(path))
                .map_err(|e| ("PERMISSION_DENIED", e.to_string()))?;
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).map_err(|e| ("IO_ERROR", e.to_string()))?;
            }
            fs::write(&target, content).map_err(|e| ("IO_ERROR", e.to_string()))?;
            Ok(json!({ "bytes": content.len(), "path": target.to_string_lossy() }))
        }
        "fs.writeBytes" => {
            let path = required_str(params, "path")?;
            let b64 = required_str(params, "base64")?;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .map_err(|e| ("INVALID_PARAMS", format!("invalid base64: {e}")))?;
            let target = guard
                .policy
                .check_fs_write(Path::new(path))
                .map_err(|e| ("PERMISSION_DENIED", e.to_string()))?;
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).map_err(|e| ("IO_ERROR", e.to_string()))?;
            }
            fs::write(&target, &bytes).map_err(|e| ("IO_ERROR", e.to_string()))?;
            Ok(json!({ "bytes": bytes.len(), "path": target.to_string_lossy() }))
        }
        "fs.homeDir" => {
            let home = dirs::home_dir()
                .ok_or(("IO_ERROR", "could not determine home directory".into()))?;
            Ok(Value::String(home.to_string_lossy().into_owned()))
        }
        "fs.dataDir" => {
            let dir = guard.policy.app_data_dir().to_path_buf();
            if guard.policy.app_data_allowed() {
                fs::create_dir_all(&dir).map_err(|e| ("IO_ERROR", e.to_string()))?;
            }
            Ok(Value::String(dir.to_string_lossy().into_owned()))
        }
        "fs.exists" => {
            let path = required_str(params, "path")?;
            let allowed = guard
                .policy
                .check_fs_read_path_allowed(Path::new(path))
                .map_err(|e| ("PERMISSION_DENIED", e.to_string()))?;
            Ok(json!({
                "exists": allowed.exists(),
                "is_dir": allowed.is_dir(),
                "is_file": allowed.is_file(),
                "path": allowed.to_string_lossy(),
            }))
        }
        "fs.rename" => {
            let from = required_str(params, "from")?;
            let to = required_str(params, "to")?;
            let src = guard
                .policy
                .check_fs_write(Path::new(from))
                .map_err(|e| ("PERMISSION_DENIED", e.to_string()))?;
            let dst = guard
                .policy
                .check_fs_write(Path::new(to))
                .map_err(|e| ("PERMISSION_DENIED", e.to_string()))?;
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent).map_err(|e| ("IO_ERROR", e.to_string()))?;
            }
            fs::rename(&src, &dst).map_err(|e| ("IO_ERROR", e.to_string()))?;
            Ok(json!({ "ok": true, "path": dst.to_string_lossy() }))
        }
        "fs.list" => {
            let path = params.get("path").and_then(Value::as_str).unwrap_or(".");
            let canon = guard
                .policy
                .check_fs_read(Path::new(path))
                .map_err(|e| ("PERMISSION_DENIED", e.to_string()))?;
            let mut entries = Vec::new();
            for item in fs::read_dir(&canon).map_err(|e| ("IO_ERROR", e.to_string()))? {
                let item = item.map_err(|e| ("IO_ERROR", e.to_string()))?;
                let meta = match item.metadata() {
                    Ok(m) => m,
                    Err(_) => continue,
                };
                let mtime_ms = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                entries.push(json!({
                    "name": item.file_name().to_string_lossy(),
                    "path": item.path().to_string_lossy(),
                    "is_dir": meta.is_dir(),
                    "size": meta.len(),
                    "mtime_ms": mtime_ms,
                }));
            }
            entries.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
            Ok(Value::Array(entries))
        }
        "fs.glob" => {
            let pattern = required_str(params, "pattern")?;
            let full_pat = if Path::new(pattern).is_absolute() {
                pattern.to_string()
            } else {
                guard.app_dir.join(pattern).to_string_lossy().into_owned()
            };
            let paths = glob::glob(&full_pat)
                .map_err(|e| ("INVALID_PARAMS", format!("invalid glob pattern: {e}")))?;
            let mut out = Vec::new();
            for item in paths.flatten() {
                if let Ok(canon) = guard.policy.check_fs_read(&item) {
                    out.push(Value::String(canon.to_string_lossy().into_owned()));
                }
                if out.len() >= 2000 {
                    break;
                }
            }
            out.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
            Ok(Value::Array(out))
        }
        "fs.stat" => {
            let path = required_str(params, "path")?;
            let canon = guard
                .policy
                .check_fs_read(Path::new(path))
                .map_err(|e| ("PERMISSION_DENIED", e.to_string()))?;
            let meta = fs::metadata(&canon).map_err(|e| ("IO_ERROR", e.to_string()))?;
            let mtime_ms = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            Ok(json!({
                "path": canon.to_string_lossy(),
                "is_dir": meta.is_dir(),
                "is_file": meta.is_file(),
                "size": meta.len(),
                "mtime_ms": mtime_ms,
            }))
        }
        "fs.mkdir" => {
            let path = required_str(params, "path")?;
            let target = guard
                .policy
                .check_fs_write(Path::new(path))
                .map_err(|e| ("PERMISSION_DENIED", e.to_string()))?;
            fs::create_dir_all(&target).map_err(|e| ("IO_ERROR", e.to_string()))?;
            Ok(json!({ "ok": true, "path": target.to_string_lossy() }))
        }
        "fs.trash" => {
            let path = required_str(params, "path")?;
            let target = guard
                .policy
                .check_fs_write(Path::new(path))
                .map_err(|e| ("PERMISSION_DENIED", e.to_string()))?;
            if !target.exists() {
                return Err((
                    "NOT_FOUND",
                    format!("path does not exist: {}", target.display()),
                ));
            }
            let trashed = move_to_os_trash(&target).map_err(|e| ("IO_ERROR", e))?;
            Ok(json!({ "ok": true, "trashed": trashed, "path": target.to_string_lossy() }))
        }
        "fs.remove" => {
            let path = required_str(params, "path")?;
            let target = guard
                .policy
                .check_fs_write(Path::new(path))
                .map_err(|e| ("PERMISSION_DENIED", e.to_string()))?;
            if target.is_dir() {
                fs::remove_dir_all(&target).map_err(|e| ("IO_ERROR", e.to_string()))?;
            } else if target.exists() {
                fs::remove_file(&target).map_err(|e| ("IO_ERROR", e.to_string()))?;
            }
            Ok(json!({ "ok": true }))
        }
        "fs.url" => {
            let path = required_str(params, "path")?;
            let canon = guard
                .policy
                .check_fs_read(Path::new(path))
                .map_err(|e| ("PERMISSION_DENIED", e.to_string()))?;
            Ok(Value::String(encode_scoped_fs_url(
                &guard.session_token,
                &canon,
            )))
        }
        _ => Err(("UNKNOWN_METHOD", format!("unknown fs method '{method}'"))),
    }
}

/// Encodes a canonical local path into a `/__fs__/<token>/...` URL consistently across macOS and Windows.
pub fn encode_scoped_fs_url(session_token: &str, canon: &Path) -> String {
    let raw = canon.to_string_lossy();
    let no_verbatim = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    let normalized = no_verbatim.replace('\\', "/");
    let stripped = normalized.trim_start_matches('/');
    let encoded: String = stripped
        .split('/')
        .map(|seg| utf8_percent_encode(seg, NON_ALPHANUMERIC).to_string())
        .collect::<Vec<_>>()
        .join("/");
    format!("/__fs__/{session_token}/{encoded}")
}

fn move_to_os_trash(path: &Path) -> Result<bool, String> {
    #[cfg(target_os = "macos")]
    {
        use objc2_foundation::{NSFileManager, NSString, NSURL};
        let path_str = path.to_string_lossy();
        let ns_path = NSString::from_str(&path_str);
        let url = NSURL::fileURLWithPath(&ns_path);
        let fm = NSFileManager::defaultManager();
        if fm.trashItemAtURL_resultingItemURL_error(&url, None).is_ok() {
            return Ok(true);
        }
    }
    if path.is_dir() {
        fs::remove_dir_all(path).map_err(|e| e.to_string())?;
    } else {
        fs::remove_file(path).map_err(|e| e.to_string())?;
    }
    Ok(false)
}

#[cfg(test)]
mod fs_url_tests {
    use super::*;

    #[test]
    fn encodes_unix_and_windows_verbatim_paths_cleanly() {
        let unix = encode_scoped_fs_url("tok", Path::new("/Users/a b/report.csv"));
        assert_eq!(unix, "/__fs__/tok/Users/a%20b/report%2Ecsv");

        let win = encode_scoped_fs_url("tok", Path::new(r"\\?\C:\Users\Alice\out.png"));
        assert_eq!(win, "/__fs__/tok/C%3A/Users/Alice/out%2Epng");
    }
}
