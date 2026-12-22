mod mirror;

use crate::core::import_scan::{
    match_dep_for_specifier, scan_app_imports_excluding, AppImportScan,
};
use crate::core::manifest::AppManifest;
use anyhow::{anyhow, bail, Context, Result};
use mirror::{build_http_client, mirror_all, resolve_latest_version, split_pkg_spec};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::Instant;

pub const LOCK_FILE: &str = "potto.lock";
pub const PKG_SUBDIR: &str = ".potto/pkg";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PottoLock {
    pub schema: u32,
    pub registry: String,
    pub deps_digest: String,
    pub imports: BTreeMap<String, String>,
    pub files: BTreeMap<String, LockedFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LockedFile {
    pub url: String,
    pub sha256: String,
    pub bytes: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct SyncReport {
    pub synced: bool,
    pub from_cache: bool,
    pub duration_ms: u128,
    pub dep_count: usize,
    pub on_demand_entries: usize,
    pub pruned_barrels: usize,
    pub module_count: usize,
    pub total_bytes: usize,
    pub global_cache_hits: usize,
    pub network_fetches: usize,
}

pub fn compute_deps_digest(manifest: &AppManifest, scan: &AppImportScan) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"potto-deps-v3\n");
    hasher.update(manifest.effective_registry().as_bytes());
    hasher.update(b"\n");
    for (k, v) in &manifest.deps {
        hasher.update(k.as_bytes());
        hasher.update(b"=");
        hasher.update(v.as_bytes());
        hasher.update(b"\n");
    }
    hasher.update(if scan.has_jsx { b"jsx=1\n" } else { b"jsx=0\n" });
    for (spec, usage) in &scan.imports {
        if match_dep_for_specifier(spec, &manifest.deps).is_some() {
            hasher.update(spec.as_bytes());
            hasher.update(b":");
            hasher.update(if usage.needs_full { b"*" } else { b"n" });
            hasher.update(if usage.is_css { &b"c:"[..] } else { &b":"[..] });
            for n in &usage.named {
                hasher.update(n.as_bytes());
                hasher.update(b",");
            }
            if !usage.ns_members.is_empty() {
                hasher.update(b"|ns:");
                for n in &usage.ns_members {
                    hasher.update(n.as_bytes());
                    hasher.update(b",");
                }
            }
            hasher.update(b"\n");
        }
    }
    hex::encode(hasher.finalize())
}

pub fn load_lock(app_dir: &Path) -> Option<PottoLock> {
    let raw = fs::read(app_dir.join(LOCK_FILE)).ok()?;
    serde_json::from_slice(&raw).ok()
}

/// Loads `potto.lock` once and returns `Some(lock)` only if its digest matches the
/// current `[deps]` + AST import scan and every mirrored file exists on disk.
pub fn load_fresh_lock(
    app_dir: &Path,
    manifest: &AppManifest,
    scan: &AppImportScan,
) -> Option<PottoLock> {
    let lock = load_lock(app_dir)?;
    if lock.deps_digest != compute_deps_digest(manifest, scan) {
        return None;
    }
    let pkg_dir = app_dir.join(PKG_SUBDIR);
    if lock.files.keys().all(|name| pkg_dir.join(name).is_file()) {
        Some(lock)
    } else {
        None
    }
}

pub fn ensure_synced(
    app_dir: &Path,
    manifest: &AppManifest,
    force: bool,
) -> Result<(Option<PottoLock>, SyncReport)> {
    let started = Instant::now();
    if manifest.deps.is_empty() {
        return Ok((
            None,
            SyncReport {
                synced: false,
                from_cache: true,
                duration_ms: 0,
                dep_count: 0,
                on_demand_entries: 0,
                pruned_barrels: 0,
                module_count: 0,
                total_bytes: 0,
                global_cache_hits: 0,
                network_fetches: 0,
            },
        ));
    }
    // Run any user-declared external precompile plugins before AST import scanning.
    let _ = crate::core::plugin_host::run_precompile_plugins(app_dir, manifest, "auto")?;
    let scan = scan_app_imports_excluding(app_dir, &manifest.build.raw_dirs).unwrap_or_default();
    if !force {
        if let Some(lock) = load_fresh_lock(app_dir, manifest, &scan) {
            let total_bytes: usize = lock.files.values().map(|f| f.bytes).sum();
            let on_demand_entries = lock.imports.len();
            let module_count = lock.files.len();
            return Ok((
                Some(lock),
                SyncReport {
                    synced: true,
                    from_cache: true,
                    duration_ms: started.elapsed().as_millis(),
                    dep_count: manifest.deps.len(),
                    on_demand_entries,
                    pruned_barrels: 0,
                    module_count,
                    total_bytes,
                    global_cache_hits: 0,
                    network_fetches: 0,
                },
            ));
        }
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()?;
    let (lock, stats) = rt.block_on(mirror_all(app_dir, manifest, &scan))?;
    let total_bytes: usize = lock.files.values().map(|f| f.bytes).sum();
    let on_demand_entries = lock.imports.len();
    let module_count = lock.files.len();
    Ok((
        Some(lock),
        SyncReport {
            synced: true,
            from_cache: false,
            duration_ms: started.elapsed().as_millis(),
            dep_count: manifest.deps.len(),
            on_demand_entries,
            pruned_barrels: stats.pruned_barrels,
            module_count,
            total_bytes,
            global_cache_hits: stats.global_cache_hits,
            network_fetches: stats.network_fetches,
        },
    ))
}

/// Adds `pkg[@ver]` entries to `app.toml [deps]` and runs `ensure_synced`.
pub fn add_deps_to_manifest(
    app_dir: &Path,
    specs: &[String],
) -> Result<(Vec<(String, String)>, SyncReport)> {
    if specs.is_empty() {
        bail!("potto add requires at least one package spec (e.g. three@0.172.0 or preact)");
    }
    let manifest_path = app_dir.join("app.toml");
    let raw = fs::read_to_string(&manifest_path)
        .with_context(|| format!("failed to read {}", manifest_path.display()))?;
    let mut doc: toml::Value = toml::from_str(&raw)?;
    let manifest_before = AppManifest::load_for_deps(app_dir)?;
    let registry = manifest_before.effective_registry();

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let client = build_http_client()?;

    let mut added = Vec::new();
    let table = doc
        .as_table_mut()
        .ok_or_else(|| anyhow!("app.toml root must be a TOML table"))?;
    let deps_val = table
        .entry("deps")
        .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
    let deps_tbl = deps_val
        .as_table_mut()
        .ok_or_else(|| anyhow!("[deps] in app.toml must be a table"))?;

    for spec in specs {
        let (pkg, ver) = match split_pkg_spec(spec) {
            (p, Some(v)) => (p, v),
            (p, None) => {
                let resolved = rt.block_on(resolve_latest_version(&client, &registry, &p))?;
                (p, resolved)
            }
        };
        deps_tbl.insert(pkg.clone(), toml::Value::String(ver.clone()));
        added.push((pkg, ver));
    }

    fs::write(&manifest_path, toml::to_string_pretty(&doc)?)?;
    let sync_result = (|| -> Result<SyncReport> {
        let _ = crate::core::types_gen::ensure_sys_types(app_dir);
        let manifest_after = AppManifest::load_for_deps(app_dir)?;
        let (_, report) = ensure_synced(app_dir, &manifest_after, true)?;
        Ok(report)
    })();
    match sync_result {
        Ok(report) => Ok((added, report)),
        Err(err) => {
            // Roll back `app.toml` cleanly so failed `potto add` never leaves broken entries behind.
            let _ = fs::write(&manifest_path, &raw);
            Err(err)
        }
    }
}
