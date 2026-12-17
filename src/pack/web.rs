use crate::core::html_inject::{inject_runtime_head, synthesize_js_entry_html};
use crate::core::manifest::AppManifest;
use crate::host::protocol::{BRIDGE_JS, SYS_JS};
use crate::pack::{dir_size_bytes, sanitize_filename, PackOptions};
use anyhow::Result;
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::time::Instant;

const IGNORED_DIRS: &[&str] = &[".potto", ".git", "target", "dist", "node_modules"];

pub fn pack_web(app_dir: &Path, manifest: &AppManifest, opts: &PackOptions) -> Result<Value> {
    let started = Instant::now();
    let folder = sanitize_filename(&manifest.name).replace(' ', "-").to_ascii_lowercase();
    let out_dir = opts.out_dir.join(format!("{folder}-web"));
    if out_dir.exists() {
        fs::remove_dir_all(&out_dir)?;
    }
    fs::create_dir_all(out_dir.join("__potto__"))?;

    let mut copied = 0usize;
    copy_dir_filtered(app_dir, app_dir, &out_dir, &mut copied)?;

    fs::write(out_dir.join("__potto__/bridge.js"), BRIDGE_JS)?;
    fs::write(out_dir.join("__potto__/sys.js"), SYS_JS)?;

    // Ensure root index.html has importmap pointing to relative ./__potto__/sys.js
    let entry_norm = manifest.entry.trim_start_matches("./").trim_start_matches('/');
    let index_html = if manifest.is_js_entry() {
        synthesize_js_entry_html(&manifest.name, entry_norm, ".")
    } else {
        let raw = fs::read_to_string(app_dir.join(entry_norm))?;
        inject_runtime_head(&raw, ".")
    };
    // Make bridge/sys script URLs relative so static hosting works under any subpath.
    let rel_html = index_html
        .replace("\"./__potto__/sys.js\"", "\"./__potto__/sys.js\"")
        .replace("\"./__potto__/bridge.js\"", "\"./__potto__/bridge.js\"")
        .replace("\" /__potto__/bridge.js\"", "\"./__potto__/bridge.js\"")
        .replace("src=\"/__potto__/bridge.js\"", "src=\"./__potto__/bridge.js\"");
    fs::write(out_dir.join("index.html"), rel_html)?;

    let mut warnings = Vec::new();
    if !manifest.permissions.exec.is_empty() {
        warnings.push("app.toml declares [permissions].exec which is unavailable in static web");
    }
    if manifest.permissions.db {
        warnings.push("app.toml declares [permissions].db which is unavailable in static web");
    }
    if !manifest.permissions.fs_write.is_empty() {
        warnings.push("app.toml declares [permissions].fs_write which is unavailable in static web");
    }

    Ok(json!({
        "ok": true,
        "target": "web",
        "output": out_dir.to_string_lossy(),
        "duration_ms": started.elapsed().as_millis(),
        "total_bytes": dir_size_bytes(&out_dir),
        "files_exported": copied + 2,
        "warnings": warnings,
    }))
}

fn copy_dir_filtered(root: &Path, dir: &Path, out_root: &Path, count: &mut usize) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if path.is_dir() {
            if IGNORED_DIRS.contains(&name_str.as_ref()) {
                continue;
            }
            copy_dir_filtered(root, &path, out_root, count)?;
        } else if path.is_file() {
            if name_str == ".DS_Store" || name_str == "app.toml" {
                continue;
            }
            let rel = path.strip_prefix(root)?;
            let dst = out_root.join(rel);
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(&path, &dst)?;
            *count += 1;
        }
    }
    Ok(())
}
