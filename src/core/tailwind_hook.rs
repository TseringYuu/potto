//! Optional companion `potto-tailwind` invoker (`#[cfg(feature = "dev-cli")]`).
//!
//! Only runs when an app explicitly opts into `[build] tailwind = true` (migrated
//! legacy Tailwind apps whose owner declined refactoring CSS). Keeps `potto` and
//! `potto-runtime` completely free of Tailwind compiler code.

use crate::core::manifest::AppManifest;
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

pub fn ensure_compiled(app_dir: &Path, manifest: &AppManifest) -> Result<()> {
    if !manifest.build.tailwind {
        return Ok(());
    }
    let bin = resolve_tailwind_bin().ok_or_else(|| {
        anyhow::anyhow!(
            "[build].tailwind = true is set in app.toml, but `potto-tailwind` binary was not found next to `potto` or on PATH. Install `potto-tailwind` or refactor CSS to native stylesheets."
        )
    })?;

    let mut cmd = Command::new(&bin);
    cmd.arg(app_dir).arg("--rewrite-entry").arg("--json");
    if let Some(ref entry) = manifest.build.tailwind_entry {
        cmd.arg("--entry").arg(entry);
    }
    if let Some(ref out) = manifest.build.tailwind_out {
        cmd.arg("--out").arg(out);
    }

    let output = cmd
        .output()
        .with_context(|| format!("failed to execute {}", bin.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        bail!(
            "potto-tailwind failed (exit {:?}): {}{}",
            output.status.code(),
            stderr.trim(),
            if stdout.trim().is_empty() {
                String::new()
            } else {
                format!(" {}", stdout.trim())
            }
        );
    }
    Ok(())
}

fn resolve_tailwind_bin() -> Option<PathBuf> {
    let bin_name = if cfg!(windows) {
        "potto-tailwind.exe"
    } else {
        "potto-tailwind"
    };
    if let Ok(cur) = std::env::current_exe() {
        if let Some(dir) = cur.parent() {
            let sibling = dir.join(bin_name);
            if sibling.is_file() {
                return Some(sibling);
            }
        }
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join(bin_name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}
