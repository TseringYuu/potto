pub mod macos;
mod sidecar_dir;
pub mod web;
pub mod windows;

use crate::core::manifest::AppManifest;
use anyhow::{bail, Result};
use serde_json::Value;
use std::path::{Path, PathBuf};

pub struct PackOptions {
    pub app_dir: PathBuf,
    pub target: String,
    pub out_dir: PathBuf,
    pub runtime_bin: Option<PathBuf>,
    pub sign_identity: Option<String>,
    pub dmg: bool,
    pub notarize_profile: Option<String>,
    pub installer: bool,
    pub download_runtime: bool,
}

pub fn run_pack(opts: PackOptions) -> Result<Value> {
    let app_dir = opts.app_dir.canonicalize()?;
    let manifest = AppManifest::load_from_dir(&app_dir)?;
    let _ = crate::core::plugin_host::run_precompile_plugins(&app_dir, &manifest, "pack")?;
    std::fs::create_dir_all(&opts.out_dir)?;

    match opts.target.to_ascii_lowercase().as_str() {
        "macos" | "mac" | "darwin" => macos::pack_macos(&app_dir, &manifest, &opts),
        "windows" | "win" | "exe" => windows::pack_windows(&app_dir, &manifest, &opts),
        "web" | "static" => web::pack_web(&app_dir, &manifest, &opts),
        other => bail!("unsupported pack target '{other}'; expected macos, windows, or web"),
    }
}

/// Preserves Unicode / CJK characters for user-facing bundle names (e.g. `WPS 表格.app`),
/// stripping only filesystem-forbidden characters.
pub fn sanitize_bundle_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '-'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.');
    if trimmed.is_empty() {
        "PottoApp".into()
    } else {
        trimmed.to_string()
    }
}

/// Produces an ASCII-safe Mach-O `CFBundleExecutable` stem, falling back to the app ID's
/// last segment when `name` contains no ASCII alphanumerics.
pub fn sanitize_exec_name(name: &str, app_id: &str) -> String {
    let ascii: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .collect();
    let ascii_trimmed = ascii.trim_matches(|c| c == '-' || c == '_');
    if !ascii_trimmed.is_empty() {
        return ascii_trimmed.to_string();
    }
    let from_id: String = app_id
        .rsplit('.')
        .next()
        .unwrap_or("")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .collect();
    let id_trimmed = from_id.trim_matches(|c| c == '-' || c == '_');
    if !id_trimmed.is_empty() {
        id_trimmed.to_string()
    } else {
        "PottoApp".into()
    }
}

pub fn resolve_runtime_bin(
    explicit: Option<&PathBuf>,
    stub_filename: &str,
) -> Result<(PathBuf, &'static str)> {
    if let Some(p) = explicit {
        return Ok((p.clone(), "custom"));
    }
    let cur = std::env::current_exe()?;
    if let Some(dir) = cur.parent() {
        let sibling = dir.join(stub_filename);
        if sibling.is_file() {
            return Ok((sibling, "potto-runtime"));
        }
    }
    Ok((cur, "potto-full"))
}

pub fn dir_size_bytes(path: &Path) -> u64 {
    // Does not follow links, which would count files twice or lead in circles.
    match path.symlink_metadata() {
        Ok(meta) if meta.is_dir() => std::fs::read_dir(path)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| dir_size_bytes(&entry.path()))
            .sum(),
        Ok(meta) => meta.len(),
        Err(_) => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_unicode_bundle_names_and_clean_ascii_exec() {
        assert_eq!(sanitize_bundle_name("WPS 表格"), "WPS 表格");
        assert_eq!(
            sanitize_bundle_name("跑跑卡丁车 Classic"),
            "跑跑卡丁车 Classic"
        );
        assert_eq!(sanitize_bundle_name("Bad/Name:Test"), "Bad-Name-Test");
        assert_eq!(
            sanitize_exec_name("WPS 表格 - 电子表格", "dev.wps.excel"),
            "WPS"
        );
        assert_eq!(
            sanitize_exec_name("跑跑卡丁车", "dev.kart.classic"),
            "classic"
        );
    }
}
