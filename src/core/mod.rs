#[cfg(feature = "dev-cli")]
pub mod deps;
pub mod html_inject;
#[cfg(feature = "dev-cli")]
pub mod import_scan;
pub mod manifest;
#[cfg(feature = "dev-cli")]
pub mod pack_graph;
pub mod pak;
#[cfg(feature = "dev-cli")]
pub mod plugin_host;
pub mod policy;
#[cfg(feature = "dev-cli")]
pub mod snapshot;
#[cfg(feature = "dev-cli")]
pub mod tailwind_hook;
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
