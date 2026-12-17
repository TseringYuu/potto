pub mod macos;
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
}

pub fn run_pack(opts: PackOptions) -> Result<Value> {
    let app_dir = opts.app_dir.canonicalize()?;
    let manifest = AppManifest::load_from_dir(&app_dir)?;
    std::fs::create_dir_all(&opts.out_dir)?;

    match opts.target.to_ascii_lowercase().as_str() {
        "macos" | "mac" | "darwin" => macos::pack_macos(&app_dir, &manifest, &opts),
        "windows" | "win" | "exe" => windows::pack_windows(&app_dir, &manifest, &opts),
        "web" | "static" => web::pack_web(&app_dir, &manifest, &opts),
        other => bail!("unsupported pack target '{other}'; expected macos, windows, or web"),
    }
}

pub fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == ' ' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "PottoApp".into()
    } else {
        trimmed.to_string()
    }
}

pub fn dir_size_bytes(path: &Path) -> u64 {
    if path.is_file() {
        return path.metadata().map(|m| m.len()).unwrap_or(0);
    }
    let mut total = 0u64;
    if let Ok(rd) = std::fs::read_dir(path) {
        for entry in rd.flatten() {
            total += dir_size_bytes(&entry.path());
        }
    }
    total
}
