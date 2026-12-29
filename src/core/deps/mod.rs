mod fetch;
mod mirror;
#[cfg(test)]
mod tests;

use crate::core::import_scan::{
    match_dep_for_specifier, scan_app_imports_excluding, AppImportScan,
};
use crate::core::manifest::{set_entries, AppManifest};
use anyhow::{bail, Context, Result};
use fetch::{build_http_client, resolve_latest_version, Fetcher};
use mirror::{mirror_all, split_pkg_spec, Mirror, MirrorStats};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

pub const LOCK_FILE: &str = "potto.lock";
pub const PKG_SUBDIR: &str = ".potto/pkg";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PottoLock {
    pub schema: u32,
    pub registry: String,
    pub deps_digest: String,
    pub imports: BTreeMap<String, String>,
    /// The versions behind the URLs with a version range. Locks from potto 0.9.0 and older do not
    /// have them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved: Option<BTreeMap<String, String>>,
    pub files: BTreeMap<String, LockedFile>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LockedFile {
    pub url: String,
    pub sha256: String,
    pub bytes: usize,
}

impl PottoLock {
    /// Whether the files in `.potto/pkg` are those of the lock.
    fn is_installed(&self, app_dir: &Path) -> bool {
        let pkg_dir = app_dir.join(PKG_SUBDIR);
        self.files.iter().all(|(name, file)| {
            let path = pkg_dir.join(name);
            fs::metadata(&path).is_ok_and(|meta| meta.len() == file.bytes as u64)
                && fs::read(&path)
                    .is_ok_and(|bytes| hex::encode(Sha256::digest(&bytes)) == file.sha256)
        })
    }

    /// The URLs of the files that are not the same in both locks.
    fn differences<'a>(&'a self, other: &'a PottoLock) -> Vec<&'a str> {
        let changed = |a: &'a PottoLock, b: &'a PottoLock| {
            let files = a.files.iter();
            files.filter(|(name, file)| b.files.get(*name) != Some(file))
        };
        let mut urls: Vec<&str> = changed(self, other)
            .chain(changed(other, self))
            .map(|(_, file)| file.url.as_str())
            .collect();
        urls.sort();
        urls.dedup();
        if urls.is_empty() && self.imports != other.imports {
            urls.push("the import map");
        }
        urls
    }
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

/// Identifies what the app needs. With the same digest, a sync must give the files that
/// `potto.lock` lists. Raise the version when a change in potto makes others out of them.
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
    let (lock, stats) = sync(app_dir, manifest, &scan, force, |use_cache| {
        Fetcher::new(manifest, use_cache)
    })?;
    let report = SyncReport {
        synced: true,
        from_cache: stats.is_none(),
        duration_ms: started.elapsed().as_millis(),
        dep_count: manifest.deps.len(),
        on_demand_entries: lock.imports.len(),
        pruned_barrels: stats.as_ref().map_or(0, |s| s.pruned_barrels),
        module_count: lock.files.len(),
        total_bytes: lock.files.values().map(|f| f.bytes).sum(),
        global_cache_hits: stats.as_ref().map_or(0, |s| s.global_cache_hits),
        network_fetches: stats.as_ref().map_or(0, |s| s.network_fetches),
    };
    Ok((Some(lock), report))
}

/// Brings `.potto/pkg` and `potto.lock` up to date, or changes neither. There are no statistics if
/// they were already.
///
/// As long as the app needs the same, the files must be those of the lock. If they cannot be got
/// any more, that is an error unless `force` is set.
fn sync(
    app_dir: &Path,
    manifest: &AppManifest,
    scan: &AppImportScan,
    force: bool,
    new_fetcher: impl Fn(bool) -> Result<Fetcher>,
) -> Result<(PottoLock, Option<MirrorStats>)> {
    let locked = load_lock(app_dir).filter(|_| !force);
    let digest = compute_deps_digest(manifest, scan);
    let expected = locked.as_ref().filter(|lock| lock.deps_digest == digest);
    if let Some(lock) = expected.filter(|lock| lock.is_installed(app_dir)) {
        return Ok((lock.clone(), None));
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()?;
    let mirror = |use_cache: bool| -> Result<Mirror> {
        let mut fetcher = new_fetcher(use_cache)?;
        if let Some(lock) = &locked {
            fetcher.keep_versions_of(lock, expected.is_some());
        }
        rt.block_on(mirror_all(manifest, scan, Arc::new(fetcher)))
    };
    let mut result = mirror(true)?;
    if let Some(lock) = expected {
        let mut differences = lock.differences(&result.lock);
        if !differences.is_empty() && lock.resolved.is_some() {
            // Perhaps it is only the cache that has a damaged file.
            result = mirror(false).context(
                "the cached dependencies are not those of potto.lock, and getting them again failed",
            )?;
            differences = lock.differences(&result.lock);
            if !differences.is_empty() {
                bail!(
                    "this is not what it was when potto.lock was written: {}. Nothing was changed. Accept it with `potto sync --force` if you know why.",
                    first_of(&differences)
                );
            }
        } else if !differences.is_empty() {
            // The versions behind the ranges are not known for certain.
            eprintln!(
                "[potto sync] potto.lock is from an older version of potto, and this is different now: {}",
                first_of(&differences)
            );
        }
    }
    result.install(app_dir)?;
    Ok((result.lock, Some(result.stats)))
}

fn first_of(names: &[&str]) -> String {
    match names {
        [first, rest @ ..] if !rest.is_empty() => format!("{first} and {} more", rest.len()),
        names => names.concat(),
    }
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
    let manifest_before = AppManifest::load_for_deps(app_dir)?;
    let registry = manifest_before.effective_registry();

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let client = build_http_client()?;

    let mut added = Vec::new();
    for spec in specs {
        let (pkg, ver) = match split_pkg_spec(spec) {
            (p, Some(v)) => (p, v),
            (p, None) => {
                let resolved = rt.block_on(resolve_latest_version(&client, &registry, &p))?;
                (p, resolved)
            }
        };
        added.push((pkg, ver));
    }

    fs::write(&manifest_path, set_entries(&raw, "deps", &added)?)?;
    let sync_result = (|| -> Result<SyncReport> {
        let _ = crate::core::types_gen::ensure_sys_types(app_dir);
        let manifest_after = AppManifest::load_for_deps(app_dir)?;
        let (_, report) = ensure_synced(app_dir, &manifest_after, false)?;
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
