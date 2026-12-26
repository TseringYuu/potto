use crate::core::manifest::AppManifest;
use crate::core::pak::pack_directory_with_warnings;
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
    let (runtime_src, runtime_flavor) =
        resolve_runtime_bin(opts.runtime_bin.as_ref(), "potto-runtime")
            .context("failed to locate potto runtime binary")?;
    if !runtime_src.is_file() {
        bail!("runtime binary not found at {}", runtime_src.display());
    }
    let runtime_bytes = fs::metadata(&runtime_src).map(|m| m.len()).unwrap_or(0);

    let (pak_bytes, pak_sha256, file_count, warnings) = pack_directory_with_warnings(app_dir)?;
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
    let icon_embedded = embed_macos_icon(app_dir, manifest, &res_dir)?;
    fs::write(
        contents_dir.join("Info.plist"),
        render_info_plist(manifest, &exec_name, icon_embedded),
    )?;

    // Bundle declared native sidecars (never inside app.pak):
    // - single-file sidecar -> `Contents/MacOS/sidecars/<name>`
    // - directory sidecar (`bundle_dir`) -> `Contents/Resources/sidecars/<name>/...`
    // Sign every Mach-O binary/dylib/.node inside-out BEFORE signing the outer .app bundle so
    // `codesign --verify --deep --strict` passes cleanly.
    let mut sidecars_packed: Vec<String> = Vec::new();
    let mut sidecar_dsts: Vec<std::path::PathBuf> = Vec::new();
    if !manifest.sidecars.is_empty() {
        let target_key = if cfg!(target_arch = "aarch64") {
            "macos-arm64"
        } else {
            "macos-x64"
        };
        for (sc_name, sc_cfg) in &manifest.sidecars {
            let rel = sc_cfg.resolve_rel_path_for_target(target_key).ok_or_else(|| {
                anyhow::anyhow!(
                    "sidecar '{sc_name}' has no binary path configured for {target_key} (set macos_arm64 / macos_x64 / macos / path in app.toml)"
                )
            })?;
            let src = app_dir.join(rel);
            if !src.is_file() {
                bail!(
                    "sidecar '{sc_name}' binary '{}' not found for {target_key}",
                    src.display()
                );
            }
            if let Some(bdir) = sc_cfg.normalized_bundle_dir() {
                let src_dir = app_dir.join(&bdir);
                if !src_dir.is_dir() {
                    bail!(
                        "sidecar '{sc_name}' bundle_dir '{}' not found",
                        src_dir.display()
                    );
                }
                let dst_dir = res_dir.join("sidecars").join(sc_name);
                copy_dir_recursive(&src_dir, &dst_dir)?;
                #[cfg(unix)]
                {
                    let norm_rel = rel
                        .replace('\\', "/")
                        .trim_start_matches("./")
                        .trim_start_matches('/')
                        .to_string();
                    let rel_inside = norm_rel
                        .strip_prefix(&format!("{bdir}/"))
                        .unwrap_or(&norm_rel);
                    let entry_dst = dst_dir.join(rel_inside);
                    if entry_dst.is_file() {
                        use std::os::unix::fs::PermissionsExt;
                        let mut perms = fs::metadata(&entry_dst)?.permissions();
                        perms.set_mode(0o755);
                        fs::set_permissions(&entry_dst, perms)?;
                    }
                }
                collect_macho_binaries(&dst_dir, &mut sidecar_dsts);
                sidecars_packed.push(sc_name.clone());
            } else {
                let sc_dir = macos_dir.join("sidecars");
                fs::create_dir_all(&sc_dir)?;
                let dst = sc_dir.join(sc_name);
                fs::copy(&src, &dst)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let mut perms = fs::metadata(&dst)?.permissions();
                    perms.set_mode(0o755);
                    fs::set_permissions(&dst, perms)?;
                }
                sidecars_packed.push(sc_name.clone());
                sidecar_dsts.push(dst);
            }
        }
    }

    let sign_identity = opts.sign_identity.as_deref().unwrap_or("-");
    let mut signed = false;
    let mut sign_verified = false;
    let mut sign_note = String::new();

    if cfg!(target_os = "macos") {
        for sc_dst in &sidecar_dsts {
            let mut sc_sign = Command::new("codesign");
            sc_sign.arg("--force");
            if sign_identity != "-" {
                sc_sign.args(["--options", "runtime", "--timestamp"]);
            }
            let _ = sc_sign.args(["--sign", sign_identity]).arg(sc_dst).output();
        }
        let mut sign_cmd = Command::new("codesign");
        sign_cmd.args(["--force", "--deep"]);
        if sign_identity != "-" {
            // Hardened runtime + secure timestamp are required by Apple Notarization.
            sign_cmd.args(["--options", "runtime", "--timestamp"]);
        }
        let status = sign_cmd
            .args(["--sign", sign_identity])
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

    // Optional macOS DMG packaging (`--dmg`) with /Applications drag-install symlink
    let mut dmg_path_out: Option<String> = None;
    let mut dmg_bytes_out: Option<u64> = None;
    if opts.dmg {
        if !cfg!(target_os = "macos") {
            bail!("--dmg packaging is only supported on macOS");
        }
        let dmg_path = build_macos_dmg(&opts.out_dir, &bundle_dir, &app_name)?;
        if sign_identity != "-" {
            let _ = Command::new("codesign")
                .args(["--force", "--timestamp", "--sign", sign_identity])
                .arg(&dmg_path)
                .output();
        }
        dmg_bytes_out = fs::metadata(&dmg_path).ok().map(|m| m.len());
        dmg_path_out = Some(dmg_path.to_string_lossy().into_owned());
    }

    // Optional Apple Notarization (`--notarize <keychain-profile>`) + stapling
    let mut notarized = false;
    let mut notarize_note: Option<String> = None;
    if let Some(ref profile) = opts.notarize_profile {
        if !cfg!(target_os = "macos") {
            bail!("--notarize is only supported on macOS");
        }
        if sign_identity == "-" {
            bail!(
                "Apple notarization requires a real Developer ID certificate via --sign <identity>"
            );
        }
        let (ok_not, note) =
            notarize_and_staple(&bundle_dir, dmg_path_out.as_deref().map(Path::new), profile)?;
        notarized = ok_not;
        if !note.is_empty() {
            notarize_note = Some(note);
        }
    }

    let total_bytes = dir_size_bytes(&bundle_dir);
    Ok(json!({
        "ok": true,
        "target": "macos",
        "output": bundle_dir.to_string_lossy(),
        "dmg": dmg_path_out,
        "dmg_bytes": dmg_bytes_out,
        "duration_ms": started.elapsed().as_millis(),
        "bundle_bytes": total_bytes,
        "runtime_flavor": runtime_flavor,
        "runtime_bytes": runtime_bytes,
        "pak_bytes": pak_bytes.len(),
        "pak_sha256": pak_sha256,
        "files_packed": file_count,
        "sidecars_packed": sidecars_packed,
        "icon_embedded": icon_embedded,
        "signed": signed,
        "sign_identity": sign_identity,
        "sign_verified": sign_verified,
        "sign_note": if sign_note.is_empty() { Value::Null } else { Value::String(sign_note) },
        "notarized": notarized,
        "notarize_note": notarize_note,
        "warnings": warnings,
    }))
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str == ".DS_Store" || name_str.starts_with("._") {
            continue;
        }
        let sp = entry.path();
        let dp = dst.join(&name);
        let ft = entry.file_type()?;
        if ft.is_dir() {
            copy_dir_recursive(&sp, &dp)?;
        } else if ft.is_file() {
            fs::copy(&sp, &dp)?;
            #[cfg(unix)]
            if let Ok(meta) = fs::metadata(&sp) {
                let _ = fs::set_permissions(&dp, meta.permissions());
            }
        }
    }
    Ok(())
}

fn collect_macho_binaries(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_macho_binaries(&p, out);
        } else if p.is_file() && is_macho_file(&p) {
            out.push(p);
        }
    }
}

fn is_macho_file(path: &Path) -> bool {
    use std::io::Read;
    let Ok(mut f) = fs::File::open(path) else {
        return false;
    };
    let mut magic = [0u8; 4];
    if f.read_exact(&mut magic).is_err() {
        return false;
    }
    matches!(
        magic,
        [0xFE, 0xED, 0xFA, 0xCE]
            | [0xCE, 0xFA, 0xED, 0xFE]
            | [0xFE, 0xED, 0xFA, 0xCF]
            | [0xCF, 0xFA, 0xED, 0xFE]
            | [0xCA, 0xFE, 0xBA, 0xBE]
            | [0xBE, 0xBA, 0xFE, 0xCA]
    )
}

fn build_macos_dmg(
    out_dir: &Path,
    bundle_dir: &Path,
    app_name: &str,
) -> Result<std::path::PathBuf> {
    let dmg_path = out_dir.join(format!("{app_name}.dmg"));
    if dmg_path.exists() {
        let _ = fs::remove_file(&dmg_path);
    }
    let staging = std::env::temp_dir().join(format!(
        "potto-dmg-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    fs::create_dir_all(&staging)?;
    let bundle_name = bundle_dir
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("invalid .app bundle path"))?;
    let cp_status = Command::new("/bin/cp")
        .args(["-R"])
        .arg(bundle_dir)
        .arg(staging.join(bundle_name))
        .output()
        .context("failed to stage .app for DMG")?;
    if !cp_status.status.success() {
        let _ = fs::remove_dir_all(&staging);
        bail!(
            "failed to copy .app into DMG staging dir: {}",
            String::from_utf8_lossy(&cp_status.stderr)
        );
    }
    #[cfg(unix)]
    {
        let _ = std::os::unix::fs::symlink("/Applications", staging.join("Applications"));
    }

    let hdi = Command::new("/usr/bin/hdiutil")
        .args(["create", "-volname", app_name, "-srcfolder"])
        .arg(&staging)
        .args(["-ov", "-format", "UDZO"])
        .arg(&dmg_path)
        .output()
        .context("failed to run macOS hdiutil")?;
    let _ = fs::remove_dir_all(&staging);
    if !hdi.status.success() {
        bail!(
            "hdiutil create failed: {}",
            String::from_utf8_lossy(&hdi.stderr).trim()
        );
    }
    Ok(dmg_path)
}

fn notarize_and_staple(
    bundle_dir: &Path,
    dmg_opt: Option<&Path>,
    keychain_profile: &str,
) -> Result<(bool, String)> {
    let mut temp_zip: Option<std::path::PathBuf> = None;
    let submit_target = if let Some(dmg) = dmg_opt {
        dmg.to_path_buf()
    } else {
        let z = std::env::temp_dir().join(format!(
            "potto-notarize-{}-{}.zip",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        let ditto = Command::new("/usr/bin/ditto")
            .args(["-c", "-k", "--keepParent"])
            .arg(bundle_dir)
            .arg(&z)
            .output()
            .context("failed to zip .app for notarization via ditto")?;
        if !ditto.status.success() {
            bail!(
                "ditto zip failed: {}",
                String::from_utf8_lossy(&ditto.stderr).trim()
            );
        }
        temp_zip = Some(z.clone());
        z
    };

    let submit = Command::new("/usr/bin/xcrun")
        .args(["notarytool", "submit"])
        .arg(&submit_target)
        .args(["--keychain-profile", keychain_profile, "--wait"])
        .output()
        .context("failed to execute xcrun notarytool")?;
    if let Some(z) = temp_zip {
        let _ = fs::remove_file(z);
    }
    if !submit.status.success() {
        let msg = String::from_utf8_lossy(&submit.stderr).trim().to_string();
        return Ok((false, format!("notarytool submit failed: {msg}")));
    }

    let staple_target = dmg_opt.unwrap_or(bundle_dir);
    let staple = Command::new("/usr/bin/xcrun")
        .args(["stapler", "staple"])
        .arg(staple_target)
        .output();
    let stapled = staple.map(|o| o.status.success()).unwrap_or(false);
    Ok((
        true,
        if stapled {
            "notarized and stapled".into()
        } else {
            "notarized (stapler returned non-zero)".into()
        },
    ))
}

fn embed_macos_icon(app_dir: &Path, manifest: &AppManifest, res_dir: &Path) -> Result<bool> {
    let Some(ref icon_rel) = manifest.icon else {
        return Ok(false);
    };
    let src = app_dir.join(icon_rel);
    if !src.is_file() {
        return Ok(false);
    }
    let dst_icns = res_dir.join("AppIcon.icns");
    let ext = src
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ext == "icns" {
        fs::copy(&src, &dst_icns)?;
        return Ok(true);
    }
    if cfg!(target_os = "macos") {
        let tmp_root = std::env::temp_dir().join(format!(
            "potto-icon-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        let iconset = tmp_root.join("AppIcon.iconset");
        fs::create_dir_all(&iconset)?;
        // Avoid pointless upscaling (e.g. turning a 512px PNG into a 1.5MB 1024px .icns entry).
        let src_px = Command::new("/usr/bin/sips")
            .args(["-g", "pixelWidth"])
            .arg(&src)
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .and_then(|s| {
                s.lines().find_map(|l| {
                    l.trim()
                        .strip_prefix("pixelWidth:")
                        .and_then(|v| v.trim().parse::<u32>().ok())
                })
            })
            .unwrap_or(512);
        let mut sizes: Vec<(&str, u32)> = vec![
            ("icon_16x16.png", 16),
            ("icon_16x16@2x.png", 32),
            ("icon_32x32.png", 32),
            ("icon_32x32@2x.png", 64),
            ("icon_128x128.png", 128),
            ("icon_128x128@2x.png", 256),
            ("icon_256x256.png", 256),
            ("icon_256x256@2x.png", 512),
            ("icon_512x512.png", 512),
        ];
        if src_px >= 1024 {
            sizes.push(("icon_512x512@2x.png", 1024));
        }
        let mut sips_ok = true;
        for (fname, px) in sizes {
            let out = Command::new("/usr/bin/sips")
                .args([
                    "-s",
                    "format",
                    "png",
                    "-z",
                    &px.to_string(),
                    &px.to_string(),
                ])
                .arg(&src)
                .arg("--out")
                .arg(iconset.join(fname))
                .output();
            if !out.map(|o| o.status.success()).unwrap_or(false) {
                sips_ok = false;
                break;
            }
        }
        let converted = sips_ok
            && Command::new("/usr/bin/iconutil")
                .args(["-c", "icns"])
                .arg(&iconset)
                .arg("-o")
                .arg(&dst_icns)
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
        let _ = fs::remove_dir_all(&tmp_root);
        return Ok(converted && dst_icns.is_file());
    }
    Ok(false)
}

fn render_info_plist(manifest: &AppManifest, exec_name: &str, has_icon: bool) -> String {
    let name = escape_xml(&manifest.name);
    let id = escape_xml(&manifest.id);
    let version = escape_xml(&manifest.version);
    let exec = escape_xml(exec_name);
    let icon_entry = if has_icon {
        "  <key>CFBundleIconFile</key>\n  <string>AppIcon</string>\n"
    } else {
        ""
    };
    let ats_entry = if manifest.has_http_sidecar() {
        "  <key>NSAppTransportSecurity</key>\n  <dict>\n    <key>NSAllowsLocalNetworking</key>\n    <true/>\n  </dict>\n"
    } else {
        ""
    };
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
{icon_entry}  <key>CFBundleIdentifier</key>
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
{ats_entry}</dict>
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
