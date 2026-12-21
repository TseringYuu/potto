use crate::core::manifest::AppManifest;
use crate::core::pak::{append_pak_trailer, pack_directory_with_warnings};
use crate::pack::{resolve_runtime_bin, sanitize_bundle_name, PackOptions};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::time::Instant;

pub fn pack_windows(app_dir: &Path, manifest: &AppManifest, opts: &PackOptions) -> Result<Value> {
    let started = Instant::now();
    let (stub_path, runtime_flavor) = resolve_windows_stub(opts.runtime_bin.as_ref())?;
    if !stub_path.is_file() {
        bail!("Windows runtime stub not found at {}", stub_path.display());
    }

    let stub_bytes = fs::read(&stub_path)?;
    let (pak_bytes, pak_sha256, file_count, warnings) = pack_directory_with_warnings(app_dir)?;
    let combined = append_pak_trailer(&stub_bytes, &pak_bytes);

    let exe_name = format!("{}.exe", sanitize_bundle_name(&manifest.name));
    let out_path = opts.out_dir.join(exe_name);
    fs::write(&out_path, &combined)?;

    Ok(json!({
        "ok": true,
        "target": "windows",
        "output": out_path.to_string_lossy(),
        "duration_ms": started.elapsed().as_millis(),
        "exe_bytes": combined.len(),
        "runtime_flavor": runtime_flavor,
        "runtime_bytes": stub_bytes.len(),
        "pak_bytes": pak_bytes.len(),
        "pak_sha256": pak_sha256,
        "files_packed": file_count,
        "note": "PE overlay app.pak attached; run signtool/Authenticode after pack for public distribution",
        "warnings": warnings,
    }))
}

fn resolve_windows_stub(explicit: Option<&std::path::PathBuf>) -> Result<(std::path::PathBuf, &'static str)> {
    if let Some(p) = explicit {
        return Ok((p.clone(), "custom"));
    }
    if let Ok(env_p) = std::env::var("POTTO_WINDOWS_RUNTIME") {
        let p = std::path::PathBuf::from(env_p);
        if p.is_file() {
            return Ok((p, "env-windows-runtime"));
        }
    }
    if let Ok(cur) = std::env::current_exe() {
        if let Some(dir) = cur.parent() {
            let sibling = dir.join("potto-runtime.exe");
            if sibling.is_file() {
                return Ok((sibling, "potto-runtime"));
            }
        }
    }
    let cached = dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("potto")
        .join("runtimes")
        .join("potto-runtime-windows-x64.exe");
    if cached.is_file() {
        return Ok((cached, "cached-windows-runtime"));
    }
    if cfg!(target_os = "windows") {
        return resolve_runtime_bin(None, "potto-runtime.exe")
            .context("failed to locate current potto.exe");
    }
    bail!(
        "Windows runtime stub not found. Provide --runtime <path/to/potto-runtime.exe>, \
         set POTTO_WINDOWS_RUNTIME, or place it at {}",
        cached.display()
    )
}
