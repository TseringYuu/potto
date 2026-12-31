use crate::core::manifest::AppManifest;
use crate::core::pak::{append_pak_trailer, pack_directory_with_warnings};
use crate::core::pe;
use crate::pack::{resolve_runtime_bin, sanitize_bundle_name, sidecar_dir, PackOptions};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

const PNG_SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

pub fn pack_windows(app_dir: &Path, manifest: &AppManifest, opts: &PackOptions) -> Result<Value> {
    let started = Instant::now();
    let (stub_path, runtime_flavor) =
        resolve_windows_stub(opts.runtime_bin.as_ref(), opts.download_runtime)?;
    if !stub_path.is_file() {
        bail!("Windows runtime stub not found at {}", stub_path.display());
    }

    let safe_name = sanitize_bundle_name(&manifest.name);
    let exe_name = format!("{safe_name}.exe");
    let out_path = opts.out_dir.join(&exe_name);

    // Prepare optional Windows `.ico` from manifest.icon (supports `.ico` directly or `.png` via PNG-in-ICO)
    let mut ico_file_name: Option<String> = None;
    let mut icon_png_or_ico: Option<(Vec<u8>, Vec<u8>)> = None; // (ico_bytes, primary_icon_payload)
    if let Some(ref icon_rel) = manifest.icon {
        let icon_src = app_dir.join(icon_rel);
        if icon_src.is_file() {
            if let Ok(raw) = fs::read(&icon_src) {
                if let Ok((ico_bytes, payload)) = build_windows_icon_assets(&raw) {
                    if opts.installer {
                        let name = format!("{safe_name}.ico");
                        let _ = fs::write(opts.out_dir.join(&name), &ico_bytes);
                        ico_file_name = Some(name);
                    }
                    icon_png_or_ico = Some((ico_bytes, payload));
                }
            }
        }
    }

    // Read PE stub and embed RT_ICON / RT_GROUP_ICON / RT_VERSION BEFORE appending POTTOPAK trailer!
    let mut stub_bytes = fs::read(&stub_path)?;
    pe::remove_signature(&mut stub_bytes);
    // The runtime is built this way, but other files given as such, like potto.exe, are not.
    if !pe::make_windowed(&mut stub_bytes) {
        bail!("{} is not a Windows executable", stub_path.display());
    }
    let ver_res = build_version_info_resource(manifest, &exe_name);
    let (icon_embedded, version_embedded) = embed_pe_resources_into_stub(
        &mut stub_bytes,
        manifest,
        &exe_name,
        icon_png_or_ico
            .as_ref()
            .map(|(ico, p)| (ico.as_slice(), p.as_slice())),
        &ver_res,
    );

    let (pak_bytes, pak_sha256, file_count, mut warnings) = pack_directory_with_warnings(app_dir)?;
    let combined = append_pak_trailer(&stub_bytes, &pak_bytes);
    fs::write(&out_path, &combined)?;

    // Copy declared Windows sidecars alongside the `.exe` under `sidecars/` (supporting both
    // single-file binaries and `bundle_dir` multi-file runtimes) and include them in portable `.zip` & NSIS.
    let mut sidecars_packed: Vec<String> = Vec::new();
    let mut bundled_sidecars: Vec<(String, PathBuf)> = Vec::new(); // (zip_rel_under_sidecars, host_path)
    let mut bundled_sidecar_files: Vec<String> = Vec::new();
    let mut bundled_sidecar_dirs: Vec<String> = Vec::new();
    if !manifest.sidecars.is_empty() {
        let sc_dir = opts.out_dir.join("sidecars");
        fs::create_dir_all(&sc_dir)?;
        for (sc_name, sc_cfg) in &manifest.sidecars {
            let rel = sc_cfg
                .resolve_rel_path_for_target("windows-x64")
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "sidecar '{sc_name}' has no binary path configured for windows-x64 (set windows_x64 or path in app.toml)"
                    )
                })?;
            let src = app_dir.join(rel);
            if !src.is_file() {
                bail!(
                    "sidecar '{sc_name}' binary '{}' not found for windows-x64",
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
                let dst_dir = sc_dir.join(sc_name);
                for file in sidecar_dir::copy(&src_dir, &dst_dir, false, &mut warnings)? {
                    let name = file.to_string_lossy().replace('\\', "/");
                    bundled_sidecars.push((format!("{sc_name}/{name}"), dst_dir.join(file)));
                }
                bundled_sidecar_dirs.push(sc_name.clone());
                sidecars_packed.push(sc_name.clone());
            } else {
                let file_name = if rel.to_ascii_lowercase().ends_with(".exe") {
                    format!("{sc_name}.exe")
                } else {
                    sc_name.clone()
                };
                let dst = sc_dir.join(&file_name);
                fs::copy(&src, &dst)?;
                sidecars_packed.push(sc_name.clone());
                bundled_sidecar_files.push(file_name.clone());
                bundled_sidecars.push((file_name, dst));
            }
        }
    }

    let mut nsis_script_out: Option<String> = None;
    let mut setup_exe_out: Option<String> = None;
    let mut portable_zip_out: Option<String> = None;
    let mut installer_note: Option<String> = None;

    if opts.installer {
        // 1. Always produce a clean portable `.zip` alongside the `.exe`.
        let zip_path = opts.out_dir.join(format!("{safe_name}-windows-x64.zip"));
        write_portable_zip(&zip_path, &exe_name, &combined, &bundled_sidecars)?;
        portable_zip_out = Some(zip_path.to_string_lossy().into_owned());

        // 2. Generate production per-user NSIS installer script (`<App>.nsi`) with WebView2 check.
        let nsi_path = opts.out_dir.join(format!("{safe_name}.nsi"));
        let setup_name = format!("{safe_name}-Setup.exe");
        let nsi_src = render_nsis_script_with_sidecars(
            manifest,
            &safe_name,
            &exe_name,
            &setup_name,
            ico_file_name.as_deref(),
            &bundled_sidecar_files,
            &bundled_sidecar_dirs,
        );
        fs::write(&nsi_path, nsi_src)?;
        nsis_script_out = Some(nsi_path.to_string_lossy().into_owned());

        // 3. Compile with `makensis` automatically if available on PATH.
        let compiled = Command::new("makensis")
            .arg(&nsi_path)
            .current_dir(&opts.out_dir)
            .output();
        match compiled {
            Ok(out) if out.status.success() => {
                let setup_path = opts.out_dir.join(&setup_name);
                if setup_path.is_file() {
                    setup_exe_out = Some(setup_path.to_string_lossy().into_owned());
                }
            }
            Ok(out) => {
                installer_note = Some(format!(
                    "makensis failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
            Err(_) => {
                installer_note = Some(format!(
                    "NSIS script generated; install NSIS (`brew install nsis` / `choco install nsis`) and run `makensis {}` to build {setup_name}.",
                    nsi_path.display()
                ));
            }
        }
    }

    Ok(json!({
        "ok": true,
        "target": "windows",
        "output": out_path.to_string_lossy(),
        "portable_zip": portable_zip_out,
        "nsis_script": nsis_script_out,
        "installer_exe": setup_exe_out,
        "installer_note": installer_note,
        "icon_embedded": icon_embedded,
        "version_info_embedded": version_embedded,
        "duration_ms": started.elapsed().as_millis(),
        "exe_bytes": combined.len(),
        "runtime_flavor": runtime_flavor,
        "runtime_bytes": stub_bytes.len(),
        "pak_bytes": pak_bytes.len(),
        "pak_sha256": pak_sha256,
        "files_packed": file_count,
        "sidecars_packed": sidecars_packed,
        "note": "PE overlay app.pak attached; run signtool/Authenticode after pack for public distribution",
        "warnings": warnings,
    }))
}

/// Converts a PNG image (Vista+ PNG-in-ICO) or an existing `.ico` file into
/// `(full_ico_bytes, primary_rt_icon_payload)` with zero external dependencies.
pub fn build_windows_icon_assets(raw: &[u8]) -> Result<(Vec<u8>, Vec<u8>)> {
    if raw.len() >= 22 && raw[0] == 0 && raw[1] == 0 && raw[2] == 1 && raw[3] == 0 {
        // Already an `.ico` file: extract first directory entry payload for RT_ICON
        let size = u32::from_le_bytes([raw[14], raw[15], raw[16], raw[17]]) as usize;
        let offset = u32::from_le_bytes([raw[18], raw[19], raw[20], raw[21]]) as usize;
        if offset + size <= raw.len() && size > 0 {
            return Ok((raw.to_vec(), raw[offset..offset + size].to_vec()));
        }
        bail!("invalid .ico directory entry bounds");
    }
    let ico = png_to_ico(raw)?;
    Ok((ico, raw.to_vec()))
}

/// Encodes a PNG buffer into a standards-compliant single-entry Windows `.ico` (Vista+ PNG-in-ICO).
pub fn png_to_ico(png: &[u8]) -> Result<Vec<u8>> {
    if png.len() < 24 || &png[..8] != PNG_SIG || &png[12..16] != b"IHDR" {
        bail!("icon must be a valid PNG or ICO file");
    }
    let w = u32::from_be_bytes([png[16], png[17], png[18], png[19]]);
    let h = u32::from_be_bytes([png[20], png[21], png[22], png[23]]);
    if w == 0 || h == 0 {
        bail!("PNG icon has zero dimensions");
    }
    let b_width = if w >= 256 { 0u8 } else { w as u8 };
    let b_height = if h >= 256 { 0u8 } else { h as u8 };

    let mut out = Vec::with_capacity(22 + png.len());
    // ICONDIR (6 bytes)
    out.extend_from_slice(&0u16.to_le_bytes()); // reserved
    out.extend_from_slice(&1u16.to_le_bytes()); // type = 1 (ICO)
    out.extend_from_slice(&1u16.to_le_bytes()); // count = 1
                                                // ICONDIRENTRY (16 bytes)
    out.push(b_width);
    out.push(b_height);
    out.push(0); // color count
    out.push(0); // reserved
    out.extend_from_slice(&1u16.to_le_bytes()); // color planes
    out.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
    out.extend_from_slice(&(png.len() as u32).to_le_bytes()); // bytes in res
    out.extend_from_slice(&22u32.to_le_bytes()); // offset to PNG payload
    out.extend_from_slice(png);
    Ok(out)
}

/// Builds a 20-byte Win32 `GRPICONDIR` (`RT_GROUP_ICON`) pointing to `RT_ICON` resource id `1`.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn build_group_icon_resource(ico_bytes: &[u8]) -> Option<Vec<u8>> {
    if ico_bytes.len() < 22 {
        return None;
    }
    let mut grp = Vec::with_capacity(20);
    grp.extend_from_slice(&0u16.to_le_bytes()); // reserved
    grp.extend_from_slice(&1u16.to_le_bytes()); // type = 1 (ICO)
    grp.extend_from_slice(&1u16.to_le_bytes()); // count = 1
                                                // GRPICONDIRENTRY (14 bytes: first 12 bytes of ICONDIRENTRY + 2-byte nID)
    grp.extend_from_slice(&ico_bytes[6..18]);
    grp.extend_from_slice(&1u16.to_le_bytes()); // nID = 1
    Some(grp)
}

fn parse_version_quad(ver: &str) -> [u16; 4] {
    let clean = ver
        .trim_start_matches('v')
        .split('-')
        .next()
        .unwrap_or("0.1.0");
    let mut parts = [0u16; 4];
    for (slot, seg) in parts.iter_mut().zip(clean.split('.')) {
        *slot = seg.parse::<u16>().unwrap_or(0);
    }
    parts
}

fn pad4(buf: &mut Vec<u8>) {
    while !buf.len().is_multiple_of(4) {
        buf.push(0);
    }
}

fn push_utf16_nul(buf: &mut Vec<u8>, s: &str) {
    for unit in s.encode_utf16() {
        buf.extend_from_slice(&unit.to_le_bytes());
    }
    buf.extend_from_slice(&0u16.to_le_bytes());
}

fn build_ver_block(
    key: &str,
    value_type: u16,
    value_len_field: u16,
    value: &[u8],
    children: &[Vec<u8>],
) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(&0u16.to_le_bytes()); // wLength placeholder
    buf.extend_from_slice(&value_len_field.to_le_bytes());
    buf.extend_from_slice(&value_type.to_le_bytes());
    push_utf16_nul(&mut buf, key);
    if !value.is_empty() {
        pad4(&mut buf);
        buf.extend_from_slice(value);
    }
    for child in children {
        pad4(&mut buf);
        buf.extend_from_slice(child);
    }
    let total = buf.len() as u16;
    buf[0..2].copy_from_slice(&total.to_le_bytes());
    buf
}

fn build_ver_string_entry(key: &str, val: &str) -> Vec<u8> {
    let mut vbytes = Vec::new();
    push_utf16_nul(&mut vbytes, val);
    let w_val_len = (vbytes.len() / 2) as u16; // wValueLength in UTF-16 words for string entries
    build_ver_block(key, 1, w_val_len, &vbytes, &[])
}

/// Builds a standards-compliant Win32 `VS_VERSION_INFO` (`RT_VERSION`) resource block.
pub fn build_version_info_resource(manifest: &AppManifest, exe_name: &str) -> Vec<u8> {
    let [maj, min, pat, bld] = parse_version_quad(&manifest.version);
    let ms = ((u32::from(maj)) << 16) | u32::from(min);
    let ls = ((u32::from(pat)) << 16) | u32::from(bld);

    // VS_FIXEDFILEINFO (52 bytes)
    let mut ffi = Vec::with_capacity(52);
    ffi.extend_from_slice(&0xFEEF_04BDu32.to_le_bytes()); // dwSignature
    ffi.extend_from_slice(&0x0001_0000u32.to_le_bytes()); // dwStrucVersion
    ffi.extend_from_slice(&ms.to_le_bytes()); // dwFileVersionMS
    ffi.extend_from_slice(&ls.to_le_bytes()); // dwFileVersionLS
    ffi.extend_from_slice(&ms.to_le_bytes()); // dwProductVersionMS
    ffi.extend_from_slice(&ls.to_le_bytes()); // dwProductVersionLS
    ffi.extend_from_slice(&0x0000_003Fu32.to_le_bytes()); // dwFileFlagsMask
    ffi.extend_from_slice(&0u32.to_le_bytes()); // dwFileFlags
    ffi.extend_from_slice(&0x0004_0004u32.to_le_bytes()); // dwFileOS = VOS_NT_WINDOWS32
    ffi.extend_from_slice(&0x0000_0001u32.to_le_bytes()); // dwFileType = VFT_APP
    ffi.extend_from_slice(&0u32.to_le_bytes()); // dwFileSubtype
    ffi.extend_from_slice(&0u32.to_le_bytes()); // dwFileDateMS
    ffi.extend_from_slice(&0u32.to_le_bytes()); // dwFileDateLS

    let ver_quad_str = format!("{maj}.{min}.{pat}.{bld}");
    let string_entries = vec![
        build_ver_string_entry("FileDescription", &manifest.name),
        build_ver_string_entry("ProductName", &manifest.name),
        build_ver_string_entry("ProductVersion", &manifest.version),
        build_ver_string_entry("FileVersion", &ver_quad_str),
        build_ver_string_entry("InternalName", &manifest.id),
        build_ver_string_entry("OriginalFilename", exe_name),
    ];
    let string_table = build_ver_block("040904B0", 1, 0, &[], &string_entries);
    let string_file_info = build_ver_block("StringFileInfo", 1, 0, &[], &[string_table]);

    // VarFileInfo -> Translation (0x0409 English US, 0x04B0 UTF-16)
    let translation_bytes: [u8; 4] = [0x09, 0x04, 0xB0, 0x04];
    let var_entry = build_ver_block("Translation", 0, 4, &translation_bytes, &[]);
    let var_file_info = build_ver_block("VarFileInfo", 1, 0, &[], &[var_entry]);

    build_ver_block(
        "VS_VERSION_INFO",
        0,
        ffi.len() as u16,
        &ffi,
        &[string_file_info, var_file_info],
    )
}

#[cfg(target_os = "windows")]
#[allow(clippy::upper_case_acronyms, clippy::manual_dangling_ptr)]
fn embed_pe_resources_into_stub(
    stub_bytes: &mut Vec<u8>,
    _manifest: &AppManifest,
    _exe_name: &str,
    icon_assets: Option<(&[u8], &[u8])>,
    version_res: &[u8],
) -> (bool, bool) {
    type HANDLE = isize;
    type BOOL = i32;

    const RT_ICON: *const u16 = 3 as *const u16;
    const RT_GROUP_ICON: *const u16 = 14 as *const u16;
    const RT_VERSION: *const u16 = 16 as *const u16;
    const RES_ID_1: *const u16 = 1 as *const u16;
    const LANG_EN_US: u16 = 0x0409;

    #[link(name = "kernel32")]
    extern "system" {
        fn BeginUpdateResourceW(
            p_file_name: *const u16,
            b_delete_existing_resources: BOOL,
        ) -> HANDLE;
        fn UpdateResourceW(
            h_update: HANDLE,
            lp_type: *const u16,
            lp_name: *const u16,
            w_language: u16,
            lp_data: *const u8,
            cb: u32,
        ) -> BOOL;
        fn EndUpdateResourceW(h_update: HANDLE, f_discard: BOOL) -> BOOL;
    }

    let tmp_exe = std::env::temp_dir().join(format!("potto-pe-res-{}.exe", uuid::Uuid::new_v4()));
    if fs::write(&tmp_exe, &*stub_bytes).is_err() {
        return (false, false);
    }

    let wide_path: Vec<u16> = tmp_exe
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

    let h = unsafe { BeginUpdateResourceW(wide_path.as_ptr(), 0) };
    if h == 0 {
        let _ = fs::remove_file(&tmp_exe);
        return (false, false);
    }

    let mut icon_ok = false;
    if let Some((ico_bytes, payload)) = icon_assets {
        if let Some(grp) = build_group_icon_resource(ico_bytes) {
            let r1 = unsafe {
                UpdateResourceW(
                    h,
                    RT_ICON,
                    RES_ID_1,
                    LANG_EN_US,
                    payload.as_ptr(),
                    payload.len() as u32,
                ) != 0
            };
            let r2 = unsafe {
                UpdateResourceW(
                    h,
                    RT_GROUP_ICON,
                    RES_ID_1,
                    LANG_EN_US,
                    grp.as_ptr(),
                    grp.len() as u32,
                ) != 0
            };
            icon_ok = r1 && r2;
        }
    }

    let ver_ok = unsafe {
        UpdateResourceW(
            h,
            RT_VERSION,
            RES_ID_1,
            LANG_EN_US,
            version_res.as_ptr(),
            version_res.len() as u32,
        ) != 0
    };

    let committed = unsafe { EndUpdateResourceW(h, 0) != 0 };
    if committed {
        if let Ok(updated) = fs::read(&tmp_exe) {
            *stub_bytes = updated;
        } else {
            let _ = fs::remove_file(&tmp_exe);
            return (false, false);
        }
    } else {
        let _ = fs::remove_file(&tmp_exe);
        return (false, false);
    }
    let _ = fs::remove_file(&tmp_exe);
    (icon_ok, ver_ok)
}

#[cfg(not(target_os = "windows"))]
fn embed_pe_resources_into_stub(
    stub_bytes: &mut Vec<u8>,
    manifest: &AppManifest,
    exe_name: &str,
    icon_assets: Option<(&[u8], &[u8])>,
    _version_res: &[u8],
) -> (bool, bool) {
    // On macOS/Linux cross-packs, optionally invoke `rcedit` if installed on PATH.
    let tmp_dir = std::env::temp_dir().join(format!("potto-rcedit-{}", uuid::Uuid::new_v4()));
    if fs::create_dir_all(&tmp_dir).is_err() {
        return (false, false);
    }
    let tmp_exe = tmp_dir.join("stub.exe");
    if fs::write(&tmp_exe, &*stub_bytes).is_err() {
        let _ = fs::remove_dir_all(&tmp_dir);
        return (false, false);
    }
    let mut cmd = Command::new("rcedit");
    cmd.arg(&tmp_exe)
        .args(["--set-version-string", "ProductName", &manifest.name])
        .args(["--set-version-string", "FileDescription", &manifest.name])
        .args(["--set-version-string", "InternalName", &manifest.id])
        .args(["--set-version-string", "OriginalFilename", exe_name])
        .args(["--set-product-version", &manifest.version])
        .args(["--set-file-version", &manifest.version]);
    let has_icon = if let Some((ico_bytes, _)) = icon_assets {
        let tmp_ico = tmp_dir.join("app.ico");
        if fs::write(&tmp_ico, ico_bytes).is_ok() {
            cmd.arg("--set-icon").arg(&tmp_ico);
            true
        } else {
            false
        }
    } else {
        false
    };
    let ok = cmd.output().map(|o| o.status.success()).unwrap_or(false);
    if ok {
        if let Ok(updated) = fs::read(&tmp_exe) {
            *stub_bytes = updated;
        }
    }
    let _ = fs::remove_dir_all(&tmp_dir);
    (ok && has_icon, ok)
}

fn write_portable_zip(
    zip_path: &Path,
    exe_name: &str,
    exe_bytes: &[u8],
    bundled_sidecars: &[(String, PathBuf)],
) -> Result<()> {
    let file = fs::File::create(zip_path)?;
    let mut writer = zip::ZipWriter::new(file);
    let opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    writer.start_file(exe_name, opts)?;
    writer.write_all(exe_bytes)?;
    for (sc_file, sc_path) in bundled_sidecars {
        let bytes = fs::read(sc_path)?;
        writer.start_file(format!("sidecars/{sc_file}"), opts)?;
        writer.write_all(&bytes)?;
    }
    writer.finish()?;
    Ok(())
}

#[allow(dead_code)]
pub fn render_nsis_script(
    manifest: &AppManifest,
    safe_name: &str,
    exe_name: &str,
    setup_name: &str,
) -> String {
    render_nsis_script_with_assets(manifest, safe_name, exe_name, setup_name, None, &[])
}

#[allow(dead_code)]
pub fn render_nsis_script_with_icon(
    manifest: &AppManifest,
    safe_name: &str,
    exe_name: &str,
    setup_name: &str,
    ico_file: Option<&str>,
) -> String {
    render_nsis_script_with_assets(manifest, safe_name, exe_name, setup_name, ico_file, &[])
}

#[allow(dead_code)]
pub fn render_nsis_script_with_assets(
    manifest: &AppManifest,
    safe_name: &str,
    exe_name: &str,
    setup_name: &str,
    ico_file: Option<&str>,
    sidecar_files: &[String],
) -> String {
    render_nsis_script_with_sidecars(
        manifest,
        safe_name,
        exe_name,
        setup_name,
        ico_file,
        sidecar_files,
        &[],
    )
}

pub fn render_nsis_script_with_sidecars(
    manifest: &AppManifest,
    safe_name: &str,
    exe_name: &str,
    setup_name: &str,
    ico_file: Option<&str>,
    sidecar_files: &[String],
    sidecar_dirs: &[String],
) -> String {
    let esc = |s: &str| s.replace('"', "$\\\"");
    let app_name = esc(&manifest.name);
    let app_id = esc(&manifest.id);
    let version = esc(&manifest.version);
    let exe = esc(exe_name);
    let setup = esc(setup_name);
    let safe = esc(safe_name);
    let icon_directives = match ico_file {
        Some(ico) => {
            let ico_esc = esc(ico);
            format!("!define MUI_ICON \"{ico_esc}\"\n!define MUI_UNICON \"{ico_esc}\"\n")
        }
        None => String::new(),
    };
    let mut sidecar_install = String::new();
    let mut sidecar_uninstall = String::new();
    if !sidecar_files.is_empty() || !sidecar_dirs.is_empty() {
        if !sidecar_files.is_empty() {
            sidecar_install.push_str("\n  SetOutPath \"$INSTDIR\\sidecars\"\n");
            for sc in sidecar_files {
                let sc_esc = esc(sc);
                sidecar_install.push_str(&format!("  File \"sidecars\\{sc_esc}\"\n"));
                sidecar_uninstall.push_str(&format!("  Delete \"$INSTDIR\\sidecars\\{sc_esc}\"\n"));
            }
        }
        for dir in sidecar_dirs {
            let d_esc = esc(dir);
            sidecar_install.push_str(&format!(
                "\n  SetOutPath \"$INSTDIR\\sidecars\\{d_esc}\"\n  File /r \"sidecars\\{d_esc}\\*.*\"\n"
            ));
            sidecar_uninstall.push_str(&format!("  RMDir /r \"$INSTDIR\\sidecars\\{d_esc}\"\n"));
        }
        sidecar_install.push_str("  SetOutPath \"$INSTDIR\"");
        sidecar_uninstall.push_str("  RMDir \"$INSTDIR\\sidecars\"\n");
    }
    format!(
        r#"; Auto-generated by potto v{}
Unicode True
Name "{app_name}"
OutFile "{setup}"
InstallDir "$LOCALAPPDATA\Programs\{safe}"
RequestExecutionLevel user
SetCompressor /SOLID lzma

!include "MUI2.nsh"
!define MUI_ABORTWARNING
{icon_directives}!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"

; Verify Microsoft Edge WebView2 Runtime is present (preinstalled on Win11 / updated Win10)
Function .onInit
  ReadRegStr $0 HKLM "SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}}" "pv"
  StrCmp $0 "" 0 webview2_ok
  ReadRegStr $0 HKCU "Software\Microsoft\EdgeUpdate\Clients\{{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}}" "pv"
  StrCmp $0 "" 0 webview2_ok
  ReadRegStr $0 HKLM "SOFTWARE\Microsoft\EdgeUpdate\Clients\{{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}}" "pv"
  StrCmp $0 "" 0 webview2_ok

  IfSilent webview2_ok
  MessageBox MB_YESNO|MB_ICONINFORMATION "{app_name} requires the Microsoft Edge WebView2 Runtime, which was not detected on this PC.$\r$\n$\r$\nOpen Microsoft's official WebView2 download page now?" IDYES open_wv2 IDNO webview2_ok
  open_wv2:
    ExecShell "open" "https://go.microsoft.com/fwlink/p/?LinkId=2124703"
  webview2_ok:
FunctionEnd

Section "Install"
  SetOutPath "$INSTDIR"
  File "{exe}"{sidecar_install}
  WriteUninstaller "$INSTDIR\Uninstall.exe"

  ; Start Menu & Desktop shortcuts
  CreateDirectory "$SMPROGRAMS\{safe}"
  CreateShortCut "$SMPROGRAMS\{safe}\{safe}.lnk" "$INSTDIR\{exe}"
  CreateShortCut "$DESKTOP\{safe}.lnk" "$INSTDIR\{exe}"

  ; Register per-user Add/Remove Programs entry
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\{app_id}" "DisplayName" "{app_name}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\{app_id}" "DisplayVersion" "{version}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\{app_id}" "DisplayIcon" "$INSTDIR\{exe},0"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\{app_id}" "UninstallString" "$\"$INSTDIR\Uninstall.exe$\""
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\{app_id}" "InstallLocation" "$INSTDIR"
SectionEnd

Section "Uninstall"
  Delete "$INSTDIR\{exe}"
{sidecar_uninstall}  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"
  Delete "$SMPROGRAMS\{safe}\{safe}.lnk"
  RMDir "$SMPROGRAMS\{safe}"
  Delete "$DESKTOP\{safe}.lnk"
  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\{app_id}"
SectionEnd
"#,
        env!("CARGO_PKG_VERSION")
    )
}

fn resolve_windows_stub(
    explicit: Option<&PathBuf>,
    download_runtime: bool,
) -> Result<(PathBuf, &'static str)> {
    if let Some(p) = explicit {
        return Ok((p.clone(), "custom"));
    }
    if let Ok(env_p) = std::env::var("POTTO_WINDOWS_RUNTIME") {
        let p = PathBuf::from(env_p);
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
    let download = RuntimeDownload::from_env();
    let cached = dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("potto")
        .join("runtimes")
        .join(download.cache_name());
    if cached.is_file() {
        return Ok((cached, "cached-windows-runtime"));
    }
    if cfg!(target_os = "windows") {
        return resolve_runtime_bin(None, "potto-runtime.exe")
            .context("failed to locate current potto.exe");
    }
    if download_runtime {
        download.save_to(&cached)?;
        return Ok((cached, "downloaded-windows-runtime"));
    }
    bail!(
        "no Windows runtime for potto {} found. Provide --runtime <path/to/potto-runtime.exe>, \
         pass --download-runtime (fetches from GitHub Releases), set POTTO_WINDOWS_RUNTIME, \
         or place it at {}",
        env!("CARGO_PKG_VERSION"),
        cached.display()
    )
}

/// Where the Windows runtime comes from. By default that is the release of this very version, as an
/// app and its runtime have to match.
struct RuntimeDownload {
    /// Another place, from `POTTO_WINDOWS_RUNTIME_URL`.
    mirror: Option<String>,
    /// The checksum from `POTTO_WINDOWS_RUNTIME_SHA256`. Otherwise the list next to the file counts.
    sha256: Option<String>,
}

impl RuntimeDownload {
    fn from_env() -> Self {
        let get = |name| {
            let value = std::env::var(name).unwrap_or_default().trim().to_string();
            (!value.is_empty()).then_some(value)
        };
        Self {
            mirror: get("POTTO_WINDOWS_RUNTIME_URL"),
            sha256: get("POTTO_WINDOWS_RUNTIME_SHA256"),
        }
    }

    fn cache_name(&self) -> String {
        let version = env!("CARGO_PKG_VERSION");
        match &self.mirror {
            None => format!("potto-runtime-v{version}-windows-x64.exe"),
            Some(url) => {
                let digest = hex::encode(Sha256::digest(url));
                format!("potto-runtime-v{version}-windows-x64-{}.exe", &digest[..8])
            }
        }
    }

    fn url(&self) -> String {
        self.mirror.clone().unwrap_or_else(|| {
            format!(
                "https://github.com/TseringYuu/potto/releases/download/v{ver}/potto-runtime-v{ver}-x86_64-pc-windows-msvc.exe",
                ver = env!("CARGO_PKG_VERSION")
            )
        })
    }

    fn save_to(&self, dst: &Path) -> Result<()> {
        let url = self.url();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (runtime, expected) = rt.block_on(async {
            let client = reqwest::Client::builder()
                .user_agent(concat!("potto/", env!("CARGO_PKG_VERSION")))
                .timeout(std::time::Duration::from_secs(60))
                .build()?;
            let runtime = match download(&client, &url).await {
                Ok(bytes) => bytes,
                Err(err) if self.mirror.is_none() && err.to_string().contains("HTTP 404") => {
                    let cached_hint = dst
                        .parent()
                        .and_then(|dir| fs::read_dir(dir).ok())
                        .and_then(|rd| {
                            rd.flatten()
                                .map(|e| e.path())
                                .find(|p| {
                                    p.extension().and_then(|s| s.to_str()) == Some("exe")
                                        && p.file_name()
                                            .and_then(|n| n.to_str())
                                            .is_some_and(|n| n.starts_with("potto-runtime-"))
                                })
                        })
                        .map(|p| format!(" (cached runtime found at `{}` — pass `--runtime {}` for local testing)", p.display(), p.display()))
                        .unwrap_or_default();
                    bail!(
                        "GitHub Release v{} does not have a published Windows runtime stub yet ({url} returned HTTP 404). \
                         When running an unreleased local build, provide `--runtime <path/to/potto-runtime.exe>` or set `POTTO_WINDOWS_RUNTIME`{cached_hint}.",
                        env!("CARGO_PKG_VERSION")
                    );
                }
                Err(err) => return Err(err),
            };
            let expected = match &self.sha256 {
                Some(sha256) => sha256.to_ascii_lowercase(),
                None => {
                    let (directory, name) = url
                        .rsplit_once('/')
                        .context("POTTO_WINDOWS_RUNTIME_URL is not a URL")?;
                    let list = download(&client, &format!("{directory}/SHA256SUMS.txt"))
                        .await
                        .and_then(|list| {
                            find_checksum(&String::from_utf8_lossy(&list), name)
                                .with_context(|| format!("SHA256SUMS.txt does not list {name}"))
                        });
                    list.context(
                        "cannot verify the Windows runtime; if you know its checksum, set POTTO_WINDOWS_RUNTIME_SHA256",
                    )?
                }
            };
            Ok::<_, anyhow::Error>((runtime, expected))
        })?;
        let actual = hex::encode(Sha256::digest(&runtime));
        if actual != expected {
            bail!(
                "the file at {url} is not the expected one (SHA-256 {actual}, expected {expected})"
            );
        }
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        // An interrupted download must not leave half a runtime under the final name.
        let partial = dst.with_extension(format!("{}.part", std::process::id()));
        fs::write(&partial, runtime)?;
        fs::rename(&partial, dst)?;
        Ok(())
    }
}

async fn download(client: &reqwest::Client, url: &str) -> Result<Vec<u8>> {
    let response = client
        .get(url)
        .send()
        .await
        .with_context(|| format!("failed to download {url}"))?;
    if !response.status().is_success() {
        bail!("failed to download {url} (HTTP {})", response.status());
    }
    Ok(response.bytes().await?.to_vec())
}

/// Looks up a file in the output of `sha256sum`.
fn find_checksum(list: &str, name: &str) -> Option<String> {
    list.lines().find_map(|line| {
        let (checksum, file) = line.split_once(char::is_whitespace)?;
        let file = file.trim().trim_start_matches('*');
        (file == name).then(|| checksum.to_ascii_lowercase())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_valid_per_user_nsis_installer_script() {
        let m: AppManifest =
            toml::from_str("id = \"dev.potto.win\"\nname = \"Win Demo\"\nversion = \"1.2.3\"\n")
                .unwrap();
        let nsi = render_nsis_script_with_icon(
            &m,
            "Win Demo",
            "Win Demo.exe",
            "Win Demo-Setup.exe",
            Some("Win Demo.ico"),
        );
        assert!(nsi.contains("RequestExecutionLevel user"));
        assert!(nsi.contains("OutFile \"Win Demo-Setup.exe\""));
        assert!(nsi.contains("DisplayVersion\" \"1.2.3\""));
        assert!(nsi.contains("DisplayIcon\" \"$INSTDIR\\Win Demo.exe,0\""));
        assert!(nsi.contains("!define MUI_ICON \"Win Demo.ico\""));
        assert!(nsi.contains("F3017226-FE2A-4295-8BDF-00C3A9A7E4C5"));
        assert!(nsi.contains("LinkId=2124703"));
        assert!(nsi.contains("WriteUninstaller"));
    }

    #[test]
    fn encodes_png_to_ico_and_builds_group_icon() {
        // Minimal valid 24-byte PNG header (16x16)
        let mut fake_png = Vec::new();
        fake_png.extend_from_slice(PNG_SIG);
        fake_png.extend_from_slice(&13u32.to_be_bytes());
        fake_png.extend_from_slice(b"IHDR");
        fake_png.extend_from_slice(&16u32.to_be_bytes());
        fake_png.extend_from_slice(&16u32.to_be_bytes());
        fake_png.extend_from_slice(&[8, 6, 0, 0, 0]);

        let ico = png_to_ico(&fake_png).unwrap();
        assert_eq!(&ico[0..6], &[0, 0, 1, 0, 1, 0]); // ICO header, 1 image
        assert_eq!(ico[6], 16); // width
        assert_eq!(ico[7], 16); // height
        assert_eq!(&ico[22..], fake_png.as_slice());

        let grp = build_group_icon_resource(&ico).unwrap();
        assert_eq!(grp.len(), 20);
        assert_eq!(&grp[18..20], &1u16.to_le_bytes()); // nID == 1
    }

    #[test]
    fn builds_valid_win32_version_info_resource() {
        let m: AppManifest =
            toml::from_str("id = \"dev.potto.win\"\nname = \"Win Demo\"\nversion = \"2.4.1\"\n")
                .unwrap();
        let res = build_version_info_resource(&m, "Win Demo.exe");
        let declared_len = u16::from_le_bytes([res[0], res[1]]) as usize;
        assert_eq!(declared_len, res.len());
        // Contains VS_FIXEDFILEINFO magic signature 0xFEEF04BD
        assert!(res.windows(4).any(|w| w == 0xFEEF_04BDu32.to_le_bytes()));
        // Contains UTF-16LE ProductName value "Win Demo"
        let needle: Vec<u8> = "Win Demo"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert!(res.windows(needle.len()).any(|w| w == needle.as_slice()));
    }

    /// Serves files over HTTP until the test ends.
    fn serve(files: Vec<(&'static str, Vec<u8>)>) -> String {
        use std::io::{BufRead, BufReader};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut request = BufReader::new(stream.try_clone().unwrap()).lines();
                let line = request.next().unwrap().unwrap();
                while !request.next().unwrap().unwrap().is_empty() {}
                let path = line.split(' ').nth(1).unwrap_or_default();
                let found = files.iter().find(|(name, _)| *name == path);
                let status = if found.is_some() {
                    "200 OK"
                } else {
                    "404 Not Found"
                };
                let body = found.map_or(&[][..], |(_, body)| body);
                let head = format!(
                    "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                    body.len()
                );
                stream.write_all(head.as_bytes()).unwrap();
                stream.write_all(body).unwrap();
            }
        });
        format!("http://{address}")
    }

    #[test]
    fn only_keeps_a_runtime_that_has_the_published_checksum() {
        let runtime = b"MZ the real one".to_vec();
        let checksum = hex::encode(Sha256::digest(&runtime));
        let list = format!("{}  other.exe\n{checksum} *rt.exe\n", "0".repeat(64));
        let server = serve(vec![
            ("/good/rt.exe", runtime.clone()),
            ("/good/SHA256SUMS.txt", list.clone().into_bytes()),
            ("/swapped/rt.exe", b"MZ something else".to_vec()),
            ("/swapped/SHA256SUMS.txt", list.into_bytes()),
            ("/bare/rt.exe", runtime.clone()),
        ]);
        let dir = std::env::temp_dir().join(format!("potto-stub-{}", uuid::Uuid::new_v4()));
        let fetch = |directory: &str, sha256: Option<&str>| {
            let download = RuntimeDownload {
                mirror: Some(format!("{server}/{directory}/rt.exe")),
                sha256: sha256.map(String::from),
            };
            let dst = dir.join(download.cache_name());
            let result = download.save_to(&dst).map_err(|e| format!("{e:#}"));
            assert_eq!(result.is_ok(), dst.is_file());
            result.map(|()| fs::read(&dst).unwrap())
        };

        assert_eq!(fetch("good", None).unwrap(), runtime);
        let error = fetch("swapped", None).unwrap_err();
        assert!(error.contains("not the expected one"), "{error}");
        let error = fetch("bare", None).unwrap_err();
        assert!(error.contains("POTTO_WINDOWS_RUNTIME_SHA256"), "{error}");
        assert!(fetch("bare", Some(&"0".repeat(64))).is_err());
        assert_eq!(
            fetch("bare", Some(&checksum.to_uppercase())).unwrap(),
            runtime
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn runtimes_of_other_versions_and_places_have_other_names() {
        let release = RuntimeDownload {
            mirror: None,
            sha256: None,
        };
        let version = env!("CARGO_PKG_VERSION");
        assert_eq!(
            release.cache_name(),
            format!("potto-runtime-v{version}-windows-x64.exe")
        );
        assert!(release.url().ends_with(&format!(
            "/v{version}/potto-runtime-v{version}-x86_64-pc-windows-msvc.exe"
        )));
        let mirror = RuntimeDownload {
            mirror: Some("https://example.com/rt.exe".into()),
            sha256: None,
        };
        assert_ne!(mirror.cache_name(), release.cache_name());
    }

    #[test]
    fn renders_nsis_installer_and_zip_with_sidecars() {
        let m: AppManifest =
            toml::from_str("id = \"dev.potto.sc\"\nname = \"SC App\"\nversion = \"1.0.0\"\n")
                .unwrap();
        let nsi = render_nsis_script_with_assets(
            &m,
            "SC App",
            "SC App.exe",
            "SC App-Setup.exe",
            None,
            &["backend.exe".into()],
        );
        assert!(nsi.contains("SetOutPath \"$INSTDIR\\sidecars\""));
        assert!(nsi.contains("File \"sidecars\\backend.exe\""));
        assert!(nsi.contains("Delete \"$INSTDIR\\sidecars\\backend.exe\""));
        assert!(nsi.contains("RMDir \"$INSTDIR\\sidecars\""));

        let nsi_dir = render_nsis_script_with_sidecars(
            &m,
            "SC App",
            "SC App.exe",
            "SC App-Setup.exe",
            None,
            &[],
            &["reh".into()],
        );
        assert!(nsi_dir.contains("SetOutPath \"$INSTDIR\\sidecars\\reh\""));
        assert!(nsi_dir.contains("File /r \"sidecars\\reh\\*.*\""));
        assert!(nsi_dir.contains("RMDir /r \"$INSTDIR\\sidecars\\reh\""));
    }
}
