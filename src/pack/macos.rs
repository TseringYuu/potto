use crate::core::manifest::AppManifest;
use crate::core::pak::pack_directory;
use crate::pack::{
    dir_size_bytes, resolve_runtime_bin, sanitize_bundle_name, sanitize_exec_name, PackOptions,
};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Instant;

pub fn pack_macos(app_dir: &Path, manifest: &AppManifest, opts: &PackOptions) -> Result<Value> {
    let started = Instant::now();
    let (runtime_src, runtime_flavor) = resolve_runtime_bin(opts.runtime_bin.as_ref(), "potto-runtime")
        .context("failed to locate potto runtime binary")?;
    if !runtime_src.is_file() {
        bail!("runtime binary not found at {}", runtime_src.display());
    }
    let runtime_bytes = fs::metadata(&runtime_src).map(|m| m.len()).unwrap_or(0);

    let (pak_bytes, pak_sha256, file_count) = pack_directory(app_dir)?;
    let app_name = sanitize_bundle_name(&manifest.name);
    let exec_name = sanitize_exec_name(&manifest.name, &manifest.id);
    let bundle_dir = opts.out_dir.join(format!("{app_name}.app"));
    let contents_dir = bundle_dir.join("Contents");
    let macos_dir = contents_dir.join("MacOS");
    let res_dir = contents_dir.join("Resources");

    if bundle_dir.exists() {
        fs::remove_dir_all(&bundle_dir)?;
    }
    fs::create_dir_all(&macos_dir)?;
    fs::create_dir_all(&res_dir)?;

    let exec_dst = macos_dir.join(&exec_name);
    fs::copy(&runtime_src, &exec_dst)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&exec_dst)?.permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&exec_dst, perms)?;
    }

    fs::write(res_dir.join("app.pak"), &pak_bytes)?;
    fs::write(
        contents_dir.join("Info.plist"),
        render_info_plist(manifest, &exec_name),
    )?;

    let sign_identity = opts.sign_identity.as_deref().unwrap_or("-");
    let mut signed = false;
    let mut sign_verified = false;
    let mut sign_note = String::new();

    if cfg!(target_os = "macos") {
        let status = Command::new("codesign")
            .args(["--force", "--deep", "--sign", sign_identity])
            .arg(&bundle_dir)
            .output()
            .context("failed to execute macOS codesign")?;
        if status.status.success() {
            signed = true;
            let verify = Command::new("codesign")
                .args(["--verify", "--deep", "--strict"])
                .arg(&bundle_dir)
                .output();
            sign_verified = verify.map(|o| o.status.success()).unwrap_or(false);
        } else {
            sign_note = String::from_utf8_lossy(&status.stderr).trim().to_string();
        }
    } else {
        sign_note = "assembled unsigned .app off-macOS; sign on macOS before distribution".into();
    }

    let total_bytes = dir_size_bytes(&bundle_dir);
    Ok(json!({
        "ok": true,
        "target": "macos",
        "output": bundle_dir.to_string_lossy(),
        "duration_ms": started.elapsed().as_millis(),
        "bundle_bytes": total_bytes,
        "runtime_flavor": runtime_flavor,
        "runtime_bytes": runtime_bytes,
        "pak_bytes": pak_bytes.len(),
        "pak_sha256": pak_sha256,
        "files_packed": file_count,
        "signed": signed,
        "sign_identity": sign_identity,
        "sign_verified": sign_verified,
        "sign_note": if sign_note.is_empty() { Value::Null } else { Value::String(sign_note) },
    }))
}

fn render_info_plist(manifest: &AppManifest, exec_name: &str) -> String {
    let name = escape_xml(&manifest.name);
    let id = escape_xml(&manifest.id);
    let version = escape_xml(&manifest.version);
    let exec = escape_xml(exec_name);
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>en</string>
  <key>CFBundleDisplayName</key>
  <string>{name}</string>
  <key>CFBundleExecutable</key>
  <string>{exec}</string>
  <key>CFBundleIdentifier</key>
  <string>{id}</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>{name}</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>{version}</string>
  <key>CFBundleVersion</key>
  <string>{version}</string>
  <key>NSHighResolutionCapable</key>
  <true/>
  <key>LSMinimumSystemVersion</key>
  <string>13.3</string>
</dict>
</plist>
"#
    )
}

fn escape_xml(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}
