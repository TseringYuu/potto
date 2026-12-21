//! Backwards-compatible precompile hook entry delegating to `plugin_host::run_precompile_plugins`.

use crate::core::manifest::AppManifest;
use anyhow::Result;
use std::path::Path;

pub fn ensure_compiled(app_dir: &Path, manifest: &AppManifest) -> Result<()> {
    let _ = crate::core::plugin_host::run_precompile_plugins(app_dir, manifest, "auto")?;
    Ok(())
}
