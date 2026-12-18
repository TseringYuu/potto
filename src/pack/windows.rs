use crate::core::manifest::AppManifest;
use crate::core::pak::{append_pak_trailer, pack_directory};
use crate::pack::{resolve_runtime_bin, sanitize_bundle_name, PackOptions};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::time::Instant;

pub fn pack_windows(app_dir: &Path, manifest: &AppManifest, opts: &PackOptions) -> Result<Value> {
    let started = Instant::now();
    let (stub_path, runtime_flavor) = match &opts.runtime_bin {
        Some(p) => (p.clone(), "custom"),
        None if cfg!(target_os = "windows") => resolve_runtime_bin(None, "potto-runtime.exe")
            .context("failed to locate current potto.exe")?,
        None => {
            bail!(
                "cross-packing for Windows requires --runtime <path/to/potto-runtime.exe>"
            )
        }
    };
    if !stub_path.is_file() {
        bail!("Windows runtime stub not found at {}", stub_path.display());
    }

    let stub_bytes = fs::read(&stub_path)?;
    let (pak_bytes, pak_sha256, file_count) = pack_directory(app_dir)?;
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
    }))
}
