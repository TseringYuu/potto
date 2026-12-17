use crate::core::html_inject::{inject_runtime_head, synthesize_js_entry_html};
use crate::core::manifest::AppManifest;
use crate::core::transpiler;
use crate::host::protocol::{BRIDGE_JS, SYS_JS};
use crate::pack::{dir_size_bytes, sanitize_filename, PackOptions};
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::time::Instant;

const IGNORED_DIRS: &[&str] = &[".potto", ".git", "target", "dist", "node_modules"];

pub fn pack_web(app_dir: &Path, manifest: &AppManifest, opts: &PackOptions) -> Result<Value> {
    let started = Instant::now();
    let folder = sanitize_filename(&manifest.name)
        .replace(' ', "-")
        .to_ascii_lowercase();
    let out_dir = opts.out_dir.join(format!("{folder}-web"));
    if out_dir.exists() {
        fs::remove_dir_all(&out_dir)?;
    }
    fs::create_dir_all(out_dir.join("__potto__"))?;

    let mut exported = 0usize;
    let mut ts_rewrites: Vec<(String, String)> = Vec::new();
    export_dir_filtered(app_dir, app_dir, &out_dir, &mut exported, &mut ts_rewrites)?;

    fs::write(out_dir.join("__potto__/bridge.js"), BRIDGE_JS)?;
    fs::write(out_dir.join("__potto__/sys.js"), SYS_JS)?;

    let entry_norm = manifest.entry.trim_start_matches("./").trim_start_matches('/');
    let web_entry = rewrite_ts_ext(entry_norm);
    let index_html = if manifest.is_js_entry() {
        synthesize_js_entry_html(&manifest.name, &web_entry, ".")
    } else {
        let raw = fs::read_to_string(app_dir.join(entry_norm))?;
        inject_runtime_head(&rewrite_specifiers(&raw, &ts_rewrites), ".")
    };
    let rel_html = index_html
        .replace("src=\"/__potto__/bridge.js\"", "src=\"./__potto__/bridge.js\"")
        .replace(&format!("src=\"/{web_entry}\""), &format!("src=\"./{web_entry}\""));
    fs::write(out_dir.join("index.html"), rel_html)?;

    // Rewrite relative `.ts`/`.tsx`/`.mts` module specifiers inside exported JS files for standard static hosts.
    if !ts_rewrites.is_empty() {
        rewrite_exported_js(&out_dir, &ts_rewrites)?;
    }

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
        "files_exported": exported + 2,
        "ts_transpiled": ts_rewrites.len(),
        "warnings": warnings,
    }))
}

fn export_dir_filtered(
    root: &Path,
    dir: &Path,
    out_root: &Path,
    count: &mut usize,
    ts_rewrites: &mut Vec<(String, String)>,
) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if path.is_dir() {
            if IGNORED_DIRS.contains(&name_str.as_ref()) {
                continue;
            }
            export_dir_filtered(root, &path, out_root, count, ts_rewrites)?;
        } else if path.is_file() {
            if name_str == ".DS_Store" || name_str == "app.toml" {
                continue;
            }
            let rel = path.strip_prefix(root)?;
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            if transpiler::is_ts_path(&path) {
                let raw = fs::read_to_string(&path)?;
                let js = transpiler::transpile_source(rel, &raw).map_err(|diags| {
                    let msg = diags
                        .iter()
                        .map(|d| format!("{}:{}:{}: {}", d.file, d.line, d.col, d.message))
                        .collect::<Vec<_>>()
                        .join("; ");
                    anyhow!("TypeScript syntax error while exporting web: {msg}")
                })?;
                let out_rel = rewrite_ts_ext(&rel_str);
                let dst = out_root.join(&out_rel);
                if let Some(parent) = dst.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(&dst, js)?;
                ts_rewrites.push((rel_str, out_rel));
            } else {
                let dst = out_root.join(rel);
                if let Some(parent) = dst.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::copy(&path, &dst)?;
            }
            *count += 1;
        }
    }
    Ok(())
}

fn rewrite_ts_ext(path: &str) -> String {
    for suffix in [".tsx", ".mts", ".ts"] {
        if let Some(stem) = path.strip_suffix(suffix) {
            return format!("{stem}.js");
        }
    }
    path.to_string()
}

fn rewrite_specifiers(text: &str, rewrites: &[(String, String)]) -> String {
    let mut out = text.to_string();
    for (old, new) in rewrites {
        out = out.replace(old, new);
        if let (Some(o_base), Some(n_base)) = (old.rsplit('/').next(), new.rsplit('/').next()) {
            out = out.replace(&format!("./{o_base}"), &format!("./{n_base}"));
            out = out.replace(&format!("/{o_base}"), &format!("/{n_base}"));
        }
    }
    out
}

fn rewrite_exported_js(dir: &Path, rewrites: &[(String, String)]) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            if entry.file_name() == "__potto__" {
                continue;
            }
            rewrite_exported_js(&path, rewrites)?;
        } else if path.extension().and_then(|e| e.to_str()) == Some("js") {
            let raw = fs::read_to_string(&path)?;
            let updated = rewrite_specifiers(&raw, rewrites);
            if updated != raw {
                fs::write(&path, updated)?;
            }
        }
    }
    Ok(())
}
