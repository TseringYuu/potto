#[cfg(feature = "dev-cli")]
pub mod deps;
pub mod html_inject;
#[cfg(feature = "dev-cli")]
pub mod html_scan;
#[cfg(feature = "dev-cli")]
pub mod import_scan;
pub mod manifest;
#[cfg(feature = "dev-cli")]
pub mod pack_graph;
pub mod pak;
pub mod pe;
#[cfg(feature = "dev-cli")]
pub mod plugin_host;
pub mod policy;
#[cfg(feature = "dev-cli")]
pub mod snapshot;
#[cfg(feature = "dev-cli")]
pub mod transpiler;
#[cfg(feature = "dev-cli")]
pub mod types_gen;

/// Single source of truth for workspace directories skipped by packing, snapshotting,
/// AST checking, and import scanning.
#[cfg(feature = "dev-cli")]
pub const IGNORED_DIRS: &[&str] = &[
    ".potto",
    ".git",
    "target",
    "dist",
    "node_modules",
    "screenshots",
    "tests",
    "__tests__",
    "exports",
];

/// Writes a file in one step, so that nobody finds half of it. It takes the place of a file that is
/// write-protected as well.
#[cfg(feature = "dev-cli")]
pub fn replace_file(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    if std::fs::read(path).is_ok_and(|existing| existing == bytes) {
        return Ok(());
    }
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".potto-{}", std::process::id()));
    let new = path.with_file_name(name);
    std::fs::write(&new, bytes)
        .and_then(|()| std::fs::rename(&new, path))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&new);
        })
}
