use crate::core::import_scan::{
    analyze_and_prune_barrel, extract_all_js_specifiers, extract_css_asset_spans,
    is_bare_specifier, match_dep_for_specifier, patch_missing_cjs_named_exports,
    scan_app_imports, AppImportScan, BarrelAction,
};
use crate::core::manifest::AppManifest;
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::task::JoinSet;
use url::Url;

pub const LOCK_FILE: &str = "potto.lock";
pub const PKG_SUBDIR: &str = ".potto/pkg";
const MAX_MIRROR_MODULES: usize = 2500;
const FETCH_CONCURRENCY: usize = 16;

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
}

pub fn compute_deps_digest(manifest: &AppManifest, scan: &AppImportScan) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"potto-deps-v2\n");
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
            hasher.update(b"\n");
        }
    }
    hex::encode(hasher.finalize())
}

pub fn load_lock(app_dir: &Path) -> Option<PottoLock> {
    let raw = fs::read(app_dir.join(LOCK_FILE)).ok()?;
    serde_json::from_slice(&raw).ok()
}

pub fn is_lock_fresh(app_dir: &Path, manifest: &AppManifest, scan: &AppImportScan) -> bool {
    if manifest.deps.is_empty() {
        return true;
    }
    let Some(lock) = load_lock(app_dir) else {
        return false;
    };
    if lock.deps_digest != compute_deps_digest(manifest, scan) {
        return false;
    }
    let pkg_dir = app_dir.join(PKG_SUBDIR);
    lock.files.keys().all(|name| pkg_dir.join(name).is_file())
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
            },
        ));
    }
    let scan = scan_app_imports(app_dir).unwrap_or_default();
    if !force && is_lock_fresh(app_dir, manifest, &scan) {
        let lock = load_lock(app_dir).unwrap();
        let total_bytes: usize = lock.files.values().map(|f| f.bytes).sum();
        return Ok((
            Some(lock.clone()),
            SyncReport {
                synced: true,
                from_cache: true,
                duration_ms: started.elapsed().as_millis(),
                dep_count: manifest.deps.len(),
                on_demand_entries: lock.imports.len(),
                pruned_barrels: 0,
                module_count: lock.files.len(),
                total_bytes,
            },
        ));
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()?;
    let (lock, pruned_barrels) = rt.block_on(mirror_all(app_dir, manifest, &scan))?;
    let total_bytes: usize = lock.files.values().map(|f| f.bytes).sum();
    Ok((
        Some(lock.clone()),
        SyncReport {
            synced: true,
            from_cache: false,
            duration_ms: started.elapsed().as_millis(),
            dep_count: manifest.deps.len(),
            on_demand_entries: lock.imports.len(),
            pruned_barrels,
            module_count: lock.files.len(),
            total_bytes,
        },
    ))
}

/// Adds `pkg[@ver]` entries to `app.toml [deps]` and runs `ensure_synced`.
pub fn add_deps_to_manifest(app_dir: &Path, specs: &[String]) -> Result<(Vec<(String, String)>, SyncReport)> {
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
    let manifest_after = AppManifest::load_for_deps(app_dir)?;
    let (_, report) = ensure_synced(app_dir, &manifest_after, true)?;
    Ok((added, report))
}

#[derive(Clone)]
struct RootEntry {
    spec: String,
    url: String,
    wanted: Option<BTreeSet<String>>,
}

fn collect_externals(manifest: &AppManifest) -> Vec<String> {
    let mut externals = Vec::new();
    for core in ["react", "react-dom", "preact", "vue", "three", "zustand"] {
        if manifest.deps.contains_key(core) {
            externals.push(core.to_string());
        }
    }
    externals
}

fn externals_for_spec(spec: &str, all_externals: &[String]) -> Vec<String> {
    if spec == "react" || spec.starts_with("react/") {
        return Vec::new();
    }
    if spec == "react-dom" || spec.starts_with("react-dom/") {
        return all_externals
            .iter()
            .filter(|e| e.as_str() == "react")
            .cloned()
            .collect();
    }
    if spec == "preact" || spec.starts_with("preact/") {
        return Vec::new();
    }
    all_externals
        .iter()
        .filter(|e| e.as_str() != spec)
        .cloned()
        .collect()
}

fn build_on_demand_roots(manifest: &AppManifest, scan: &AppImportScan) -> Vec<RootEntry> {
    let registry = manifest.effective_registry();
    let all_ext = collect_externals(manifest);
    let mut roots: Vec<RootEntry> = Vec::new();
    let mut seen_specs: BTreeSet<String> = BTreeSet::new();

    // Group user-imported specifiers by declared [deps] package.
    let mut used_by_dep: HashMap<&str, Vec<&str>> = HashMap::new();
    for spec in scan.imports.keys() {
        if let Some((dep_key, _)) = match_dep_for_specifier(spec, &manifest.deps) {
            used_by_dep.entry(dep_key).or_default().push(spec.as_str());
        }
    }

    let mut push_root = |spec: String, ver: &str, wanted: Option<BTreeSet<String>>, is_css: bool| {
        if !seen_specs.insert(spec.clone()) {
            return;
        }
        let url = if is_css || spec.to_ascii_lowercase().ends_with(".css") {
            build_raw_asset_url(&registry, &spec, ver)
        } else {
            let ext = externals_for_spec(&spec, &all_ext);
            build_esm_url(&registry, &spec, ver, &ext)
        };
        let norm = Url::parse(&url).map(|u| u.to_string()).unwrap_or(url);
        roots.push(RootEntry { spec, url: norm, wanted });
    };

    for (dep_key, ver) in &manifest.deps {
        let matched = used_by_dep.get(dep_key.as_str());
        if let Some(specs) = matched {
            // On-demand: ONLY mirror the exact root/subpath entries imported by user code!
            for &spec in specs {
                let usage = &scan.imports[spec];
                let wanted = if !usage.needs_full && !usage.is_css && !usage.named.is_empty() {
                    Some(usage.named.clone())
                } else {
                    None
                };
                push_root(spec.to_string(), ver, wanted, usage.is_css);
            }
        } else {
            // No source imports for this dep yet (e.g. right after `potto add`) -> mirror root entry.
            push_root(dep_key.clone(), ver, None, false);
        }

        // Auto-register runtime helper subpaths needed by JSX/DOM frameworks.
        if dep_key == "react" {
            if scan.has_jsx || matched.is_none() {
                push_root("react/jsx-runtime".into(), ver, None, false);
                push_root("react/jsx-dev-runtime".into(), ver, None, false);
            }
            push_root("react".into(), ver, None, false);
        } else if dep_key == "react-dom" {
            if scan.has_jsx || matched.is_none() {
                push_root("react-dom/client".into(), ver, None, false);
            }
        } else if dep_key == "preact" {
            if scan.has_jsx || matched.is_none() {
                push_root("preact/hooks".into(), ver, None, false);
                push_root("preact/jsx-runtime".into(), ver, None, false);
                push_root("preact/compat".into(), ver, None, false);
            }
            push_root("preact".into(), ver, None, false);
        }
    }

    roots
}

async fn mirror_all(
    app_dir: &Path,
    manifest: &AppManifest,
    scan: &AppImportScan,
) -> Result<(PottoLock, usize)> {
    let registry = manifest.effective_registry();
    let all_ext = collect_externals(manifest);
    let client = build_http_client()?;
    let pkg_dir = app_dir.join(PKG_SUBDIR);
    if pkg_dir.exists() {
        fs::remove_dir_all(&pkg_dir)?;
    }
    fs::create_dir_all(&pkg_dir)?;
    let global_cache = global_cache_dir();
    let _ = fs::create_dir_all(&global_cache);

    let mut roots = build_on_demand_roots(manifest, scan);
    let mut url_to_local: HashMap<String, String> = HashMap::new();
    let mut enqueued: BTreeSet<String> = BTreeSet::new();
    let mut wanted_by_url: HashMap<String, Option<BTreeSet<String>>> = HashMap::new();
    let mut queue: VecDeque<String> = VecDeque::new();
    let mut raw_modules: HashMap<String, (Url, Vec<u8>, String)> = HashMap::new();
    let mut root_urls: Vec<(String, String)> = Vec::new();
    let mut root_spec_set: BTreeSet<String> = BTreeSet::new();
    let mut pruned_barrels = 0usize;

    for r in roots.drain(..) {
        root_spec_set.insert(r.spec.clone());
        merge_wanted(&mut wanted_by_url, &r.url, r.wanted);
        if enqueued.insert(r.url.clone()) {
            queue.push_back(r.url.clone());
        }
        root_urls.push((r.spec, r.url));
    }

    while !queue.is_empty() {
        let mut batch = Vec::with_capacity(FETCH_CONCURRENCY);
        while batch.len() < FETCH_CONCURRENCY {
            let Some(u) = queue.pop_front() else { break };
            if url_to_local.contains_key(&u) {
                continue;
            }
            batch.push(u);
        }
        if batch.is_empty() {
            continue;
        }
        if raw_modules.len() + batch.len() > MAX_MIRROR_MODULES {
            bail!("dependency graph exceeded {MAX_MIRROR_MODULES} mirrored modules");
        }

        let mut join_set = JoinSet::new();
        for req_url in batch {
            let c = client.clone();
            let cache = global_cache.clone();
            join_set.spawn(async move {
                let res = fetch_cached(&c, &cache, &req_url).await;
                (req_url, res)
            });
        }

        while let Some(joined) = join_set.join_next().await {
            let (req_url, res) = joined?;
            let (mut final_url, mut bytes, mut content_type) = res?;
            let wanted = wanted_by_url.get(&req_url).cloned().flatten();

            let mut local_name = local_filename_for(&final_url, &content_type, wanted.as_ref());
            let mut forwarded_target: Option<(String, BTreeSet<String>)> = None;

            if is_js_content(&local_name, &content_type) {
                if let Ok(text) = std::str::from_utf8(&bytes) {
                    if let Some(ref wanted_set) = wanted {
                        match analyze_and_prune_barrel(text, wanted_set) {
                            BarrelAction::Passthrough(target_spec) => {
                                if let Some(child_url) = resolve_remote_spec(&final_url, &target_spec) {
                                    forwarded_target = Some((child_url, wanted_set.clone()));
                                }
                            }
                            BarrelAction::StripPreloadsAndPassthrough { target, stripped_js } => {
                                if let Some(child_url) = resolve_remote_spec(&final_url, &target) {
                                    forwarded_target = Some((child_url, wanted_set.clone()));
                                }
                                bytes = stripped_js.into_bytes();
                            }
                            BarrelAction::Pruned(pruned_js) => {
                                bytes = pruned_js.into_bytes();
                                pruned_barrels += 1;
                            }
                            BarrelAction::MassiveStarBarrel => {
                                let tree_url = append_exports_query(&final_url, wanted_set);
                                if let Ok((tfu, tbytes, tct)) = fetch_cached(&client, &global_cache, &tree_url).await {
                                    final_url = tfu;
                                    bytes = tbytes;
                                    content_type = tct;
                                    local_name = local_filename_for(&final_url, &content_type, Some(wanted_set));
                                    pruned_barrels += 1;
                                }
                            }
                            BarrelAction::None => {}
                        }
                    }
                }
            }

            url_to_local.insert(req_url.clone(), local_name.clone());
            url_to_local.insert(final_url.as_str().to_string(), local_name.clone());

            if is_js_content(&local_name, &content_type) {
                if let Ok(text) = std::str::from_utf8(&bytes) {
                    for (_, _, spec) in extract_all_js_specifiers(text) {
                        if let Some(child_url) = resolve_remote_spec(&final_url, &spec) {
                            if let Some((ref f_url, ref f_wanted)) = forwarded_target {
                                if &child_url == f_url {
                                    merge_wanted(&mut wanted_by_url, &child_url, Some(f_wanted.clone()));
                                } else {
                                    merge_wanted(&mut wanted_by_url, &child_url, None);
                                }
                            } else {
                                merge_wanted(&mut wanted_by_url, &child_url, None);
                            }
                            if !url_to_local.contains_key(&child_url) && enqueued.insert(child_url.clone()) {
                                queue.push_back(child_url);
                            }
                        } else if is_bare_specifier(&spec) && !root_spec_set.contains(&spec) {
                            // Automatic bare-specifier closure for externalized deps (e.g. react-dom/client).
                            if let Some((_, dep_ver)) = match_dep_for_specifier(&spec, &manifest.deps) {
                                root_spec_set.insert(spec.clone());
                                let ext = externals_for_spec(&spec, &all_ext);
                                let raw_u = if spec.to_ascii_lowercase().ends_with(".css") {
                                    build_raw_asset_url(&registry, &spec, dep_ver)
                                } else {
                                    build_esm_url(&registry, &spec, dep_ver, &ext)
                                };
                                let norm_u = Url::parse(&raw_u).map(|u| u.to_string()).unwrap_or(raw_u);
                                root_urls.push((spec, norm_u.clone()));
                                merge_wanted(&mut wanted_by_url, &norm_u, None);
                                if !url_to_local.contains_key(&norm_u) && enqueued.insert(norm_u.clone()) {
                                    queue.push_back(norm_u);
                                }
                            }
                        }
                    }
                }
            } else if is_css_content(&local_name, &content_type) {
                if let Ok(css) = std::str::from_utf8(&bytes) {
                    for (_, _, raw_ref) in extract_css_asset_spans(css) {
                        if let Some(child_url) = resolve_css_remote_url(&final_url, &raw_ref) {
                            if !url_to_local.contains_key(&child_url) && enqueued.insert(child_url.clone()) {
                                queue.push_back(child_url);
                            }
                        }
                    }
                }
            }

            raw_modules.insert(local_name, (final_url, bytes, content_type));
        }
    }

    // Rewrite module & CSS asset specifiers locally, run generic CJS named-export bridge,
    // and write `.potto/pkg/` + lock entries.
    let mut rewritten_js: HashMap<String, String> = HashMap::new();
    let mut final_entries: Vec<(String, Url, Option<Vec<u8>>)> = Vec::new();
    for (local_name, (final_url, bytes, content_type)) in raw_modules {
        if is_js_content(&local_name, &content_type) {
            if let Ok(text) = std::str::from_utf8(&bytes) {
                rewritten_js.insert(
                    local_name.clone(),
                    rewrite_js_specifiers(text, &final_url, &url_to_local),
                );
                final_entries.push((local_name, final_url, None));
                continue;
            }
        }
        let final_bytes = if is_css_content(&local_name, &content_type) {
            if let Ok(css) = std::str::from_utf8(&bytes) {
                rewrite_css_assets(css, &final_url, &url_to_local).into_bytes()
            } else {
                bytes
            }
        } else {
            bytes
        };
        final_entries.push((local_name, final_url, Some(final_bytes)));
    }

    let _cjs_bridged = patch_missing_cjs_named_exports(&mut rewritten_js);

    let mut locked_files = BTreeMap::new();
    for (local_name, final_url, raw_opt) in final_entries {
        let final_bytes = match raw_opt {
            Some(b) => b,
            None => rewritten_js.remove(&local_name).unwrap_or_default().into_bytes(),
        };
        let sha256 = hex::encode(Sha256::digest(&final_bytes));
        let len = final_bytes.len();
        fs::write(pkg_dir.join(&local_name), &final_bytes)?;
        locked_files.insert(
            local_name,
            LockedFile {
                url: final_url.to_string(),
                sha256,
                bytes: len,
            },
        );
    }

    let mut imports = BTreeMap::new();
    for (spec, req_url) in root_urls {
        if let Some(local_name) = url_to_local.get(&req_url) {
            imports.insert(spec, format!("/__pkg__/{local_name}"));
        }
    }

    let lock = PottoLock {
        schema: 1,
        registry,
        deps_digest: compute_deps_digest(manifest, scan),
        imports,
        files: locked_files,
    };
    fs::write(app_dir.join(LOCK_FILE), serde_json::to_vec_pretty(&lock)?)?;
    Ok((lock, pruned_barrels))
}

fn merge_wanted(
    map: &mut HashMap<String, Option<BTreeSet<String>>>,
    url: &str,
    incoming: Option<BTreeSet<String>>,
) {
    match map.get_mut(url) {
        None => {
            map.insert(url.to_string(), incoming);
        }
        Some(existing) => match (existing, incoming) {
            (slot @ Some(_), None) => *slot = None, // another consumer needs full module
            (Some(set), Some(more)) => set.extend(more),
            (None, _) => {}
        },
    }
}

fn append_exports_query(url: &Url, wanted: &BTreeSet<String>) -> String {
    let mut u = url.clone();
    let list: Vec<&str> = wanted.iter().map(String::as_str).collect();
    u.query_pairs_mut()
        .append_pair("bundle", "true")
        .append_pair("exports", &list.join(","));
    u.to_string()
}

async fn fetch_cached(
    client: &reqwest::Client,
    cache_dir: &Path,
    url: &str,
) -> Result<(Url, Vec<u8>, String)> {
    let key = hex::encode(Sha256::digest(url.as_bytes()));
    let meta_path = cache_dir.join(format!("{key}.meta.json"));
    let body_path = cache_dir.join(format!("{key}.body"));
    if meta_path.is_file() && body_path.is_file() {
        if let (Ok(meta_raw), Ok(body)) = (fs::read(&meta_path), fs::read(&body_path)) {
            if let Ok(meta) = serde_json::from_slice::<serde_json::Value>(&meta_raw) {
                if let (Some(fu), Some(ct)) = (
                    meta.get("final_url").and_then(|v| v.as_str()),
                    meta.get("content_type").and_then(|v| v.as_str()),
                ) {
                    if let Ok(parsed) = Url::parse(fu) {
                        return Ok((parsed, body, ct.to_string()));
                    }
                }
            }
        }
    }

    let resp = client
        .get(url)
        .send()
        .await
        .with_context(|| format!("failed to fetch {url}"))?;
    if !resp.status().is_success() {
        bail!("HTTP {} fetching dependency {}", resp.status(), url);
    }
    let final_url = resp.url().clone();
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/javascript")
        .to_string();
    let bytes = resp.bytes().await?.to_vec();

    let meta = serde_json::json!({
        "final_url": final_url.as_str(),
        "content_type": content_type,
    });
    let nonce = format!("{}-{}", std::process::id(), uuid::Uuid::new_v4().simple());
    let tmp_body = cache_dir.join(format!("{key}.{nonce}.body.tmp"));
    let tmp_meta = cache_dir.join(format!("{key}.{nonce}.meta.tmp"));
    if fs::write(&tmp_body, &bytes).is_ok() {
        let _ = fs::rename(&tmp_body, &body_path);
    }
    if fs::write(&tmp_meta, serde_json::to_vec(&meta).unwrap_or_default()).is_ok() {
        let _ = fs::rename(&tmp_meta, &meta_path);
    }
    Ok((final_url, bytes, content_type))
}

async fn resolve_latest_version(client: &reqwest::Client, registry: &str, pkg: &str) -> Result<String> {
    let url = format!("{registry}/{pkg}?target=es2022");
    let resp = client.get(&url).send().await?;
    if !resp.status().is_success() {
        bail!("failed to resolve latest version for '{pkg}' (HTTP {})", resp.status());
    }
    if let Some(esm_path) = resp.headers().get("x-esm-path").and_then(|v| v.to_str().ok()) {
        if let Some(ver) = parse_version_from_esm_path(esm_path, pkg) {
            return Ok(ver);
        }
    }
    let body = resp.text().await?;
    if let Some(first_line) = body.lines().next() {
        if let Some(ver) = parse_version_from_esm_path(first_line, pkg) {
            return Ok(ver);
        }
    }
    Ok("latest".into())
}

fn parse_version_from_esm_path(text: &str, pkg: &str) -> Option<String> {
    let needle = format!("{pkg}@");
    let idx = text.find(&needle)?;
    let rest = &text[idx + needle.len()..];
    let ver: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'))
        .collect();
    if ver.is_empty() { None } else { Some(ver) }
}

fn split_pkg_spec(spec: &str) -> (String, Option<String>) {
    let trimmed = spec.trim();
    if let Some(rest) = trimmed.strip_prefix('@') {
        if let Some((scope_name, ver)) = rest.rsplit_once('@') {
            if !scope_name.is_empty() && !ver.is_empty() {
                return (format!("@{scope_name}"), Some(ver.to_string()));
            }
        }
        (trimmed.to_string(), None)
    } else if let Some((name, ver)) = trimmed.rsplit_once('@') {
        if !name.is_empty() && !ver.is_empty() {
            return (name.to_string(), Some(ver.to_string()));
        }
        (trimmed.to_string(), None)
    } else {
        (trimmed.to_string(), None)
    }
}

fn build_raw_asset_url(registry: &str, spec: &str, ver: &str) -> String {
    format!("{registry}/{}", inject_version_into_spec(spec, ver))
}

fn build_esm_url(registry: &str, spec: &str, ver: &str, externals: &[String]) -> String {
    let pkg_with_ver = inject_version_into_spec(spec, ver);
    let mut url = format!("{registry}/{pkg_with_ver}?target=es2022");
    if !externals.is_empty() {
        url.push_str("&external=");
        url.push_str(&externals.join(","));
    }
    url
}

fn inject_version_into_spec(spec: &str, ver: &str) -> String {
    let ver_part = if ver == "latest" || ver.is_empty() {
        String::new()
    } else {
        format!("@{ver}")
    };
    if let Some(rest) = spec.strip_prefix('@') {
        let mut parts = rest.splitn(3, '/');
        match (parts.next(), parts.next(), parts.next()) {
            (Some(scope), Some(name), Some(sub)) => format!("@{scope}/{name}{ver_part}/{sub}"),
            (Some(scope), Some(name), None) => format!("@{scope}/{name}{ver_part}"),
            _ => format!("{spec}{ver_part}"),
        }
    } else if let Some((name, sub)) = spec.split_once('/') {
        format!("{name}{ver_part}/{sub}")
    } else {
        format!("{spec}{ver_part}")
    }
}

fn resolve_remote_spec(base: &Url, spec: &str) -> Option<String> {
    if spec.starts_with('/') || spec.starts_with("./") || spec.starts_with("../") {
        base.join(spec).ok().map(|u| u.to_string())
    } else if spec.starts_with("http://") || spec.starts_with("https://") {
        Url::parse(spec).ok().map(|u| u.to_string())
    } else {
        None
    }
}

fn resolve_css_remote_url(base: &Url, raw_ref: &str) -> Option<String> {
    if raw_ref.starts_with("http://") || raw_ref.starts_with("https://") {
        let parsed = Url::parse(raw_ref).ok()?;
        // Mirror only same-host CDN assets (e.g. esm.sh) to avoid scraping external websites.
        if parsed.host_str() == base.host_str() {
            return Some(parsed.to_string());
        }
        return None;
    }
    base.join(raw_ref).ok().map(|u| u.to_string())
}

fn rewrite_js_specifiers(source: &str, base: &Url, map: &HashMap<String, String>) -> String {
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    for (start, end, spec) in extract_all_js_specifiers(source) {
        if let Some(abs_url) = resolve_remote_spec(base, &spec) {
            if let Some(local) = map.get(&abs_url) {
                if end > start + 2 && end <= source.len() {
                    edits.push((start + 1, end - 1, format!("/__pkg__/{local}")));
                }
            }
        }
    }
    edits.sort_by(|a, b| b.0.cmp(&a.0));
    let mut out = source.to_string();
    for (s, e, replacement) in edits {
        out.replace_range(s..e, &replacement);
    }
    out
}

fn rewrite_css_assets(css: &str, base: &Url, map: &HashMap<String, String>) -> String {
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    for (start, end, raw_ref) in extract_css_asset_spans(css) {
        if let Some(abs_url) = resolve_css_remote_url(base, &raw_ref) {
            if let Some(local) = map.get(&abs_url) {
                if end > start && end <= css.len() {
                    edits.push((start, end, format!("/__pkg__/{local}")));
                }
            }
        }
    }
    edits.sort_by(|a, b| b.0.cmp(&a.0));
    let mut out = css.to_string();
    for (s, e, replacement) in edits {
        out.replace_range(s..e, &replacement);
    }
    out
}

fn local_filename_for(url: &Url, content_type: &str, wanted: Option<&BTreeSet<String>>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(url.as_str().as_bytes());
    if let Some(w) = wanted {
        hasher.update(b"|exports=");
        for name in w {
            hasher.update(name.as_bytes());
            hasher.update(b",");
        }
    }
    let hash = hex::encode(hasher.finalize());
    let short = &hash[..10];
    let base_raw = url
        .path_segments()
        .and_then(|mut s| s.next_back())
        .filter(|s| !s.is_empty())
        .unwrap_or("index");
    let clean: String = base_raw
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' })
        .collect();
    let known_ext = matches!(
        Path::new(&clean)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str(),
        "mjs" | "js" | "css" | "wasm" | "json" | "svg" | "png" | "jpg" | "webp" | "woff" | "woff2" | "ttf" | "eot" | "map"
    );
    if known_ext {
        format!("{short}-{clean}")
    } else if content_type.contains("css") {
        format!("{short}-{clean}.css")
    } else {
        format!("{short}-{clean}.mjs")
    }
}

fn is_js_content(filename: &str, content_type: &str) -> bool {
    filename.ends_with(".js")
        || filename.ends_with(".mjs")
        || content_type.contains("javascript")
        || content_type.contains("ecmascript")
}

fn is_css_content(filename: &str, content_type: &str) -> bool {
    filename.ends_with(".css") || content_type.contains("text/css")
}

fn build_http_client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent("potto/0.2")
        .build()?)
}

fn global_cache_dir() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("potto")
        .join("pkg")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_scoped_and_unscoped_specs() {
        assert_eq!(split_pkg_spec("three@0.172.0"), ("three".into(), Some("0.172.0".into())));
        assert_eq!(split_pkg_spec("preact"), ("preact".into(), None));
        assert_eq!(
            split_pkg_spec("@shoelace-style/shoelace@2.20.0"),
            ("@shoelace-style/shoelace".into(), Some("2.20.0".into()))
        );
        assert_eq!(
            inject_version_into_spec("react-dom/client", "19.0.0"),
            "react-dom@19.0.0/client"
        );
        assert_eq!(
            inject_version_into_spec("@scope/pkg/sub.js", "1.2.3"),
            "@scope/pkg@1.2.3/sub.js"
        );
    }

    #[test]
    fn rewrites_esm_sh_root_relative_imports_while_keeping_bare_specifiers() {
        let src = r#"import React from "react";
import "/scheduler@^0.25.0?target=es2022";
export * from "/react-dom@19.0.0/es2022/client.mjs";
"#;
        let base = Url::parse("https://esm.sh/react-dom@19.0.0/client?target=es2022").unwrap();
        let mut map = HashMap::new();
        map.insert(
            Url::parse("https://esm.sh/scheduler@^0.25.0?target=es2022").unwrap().to_string(),
            "aaa-sched.mjs".into(),
        );
        map.insert(
            Url::parse("https://esm.sh/react-dom@19.0.0/es2022/client.mjs").unwrap().to_string(),
            "bbb-client.mjs".into(),
        );
        let out = rewrite_js_specifiers(src, &base, &map);
        assert!(out.contains(r#"import React from "react";"#));
        assert!(out.contains(r#"import "/__pkg__/aaa-sched.mjs";"#));
        assert!(out.contains(r#"export * from "/__pkg__/bbb-client.mjs";"#));
    }

    #[test]
    fn rewrites_css_font_urls_to_local_pkg_paths() {
        let css = r#"@font-face{src:url(fonts/KaTeX_Main.woff2) format("woff2"),url(fonts/KaTeX_Main.woff) format("woff")}"#;
        let base = Url::parse("https://esm.sh/katex@0.16.21/dist/katex.min.css").unwrap();
        let mut map = HashMap::new();
        map.insert(
            "https://esm.sh/katex@0.16.21/dist/fonts/KaTeX_Main.woff2".into(),
            "abc-KaTeX_Main.woff2".into(),
        );
        let out = rewrite_css_assets(css, &base, &map);
        assert!(out.contains("url(/__pkg__/abc-KaTeX_Main.woff2)"));
    }

    #[test]
    fn on_demand_roots_skip_unused_monolithic_root_when_subpaths_imported() {
        let mut manifest: AppManifest =
            toml::from_str("id = \"dev.test.od\"\nname = \"OD\"\n[deps]\necharts = \"5.6.0\"\n").unwrap();
        manifest.deps.insert("katex".into(), "0.16.21".into());
        let mut scan = AppImportScan::default();
        crate::core::import_scan::scan_script(
            r#"
import * as echarts from "echarts/core";
import { BarChart } from "echarts/charts";
import "katex/dist/katex.min.css";
"#,
            oxc_span::SourceType::ts(),
            &mut scan,
        );
        let roots = build_on_demand_roots(&manifest, &scan);
        let specs: Vec<&str> = roots.iter().map(|r| r.spec.as_str()).collect();
        assert!(!specs.contains(&"echarts")); // monolithic root skipped!
        assert!(!specs.contains(&"katex")); // root skipped when only CSS imported!
        assert!(specs.contains(&"echarts/core"));
        assert!(specs.contains(&"echarts/charts"));
        assert!(specs.contains(&"katex/dist/katex.min.css"));
        let charts = roots.iter().find(|r| r.spec == "echarts/charts").unwrap();
        assert_eq!(charts.wanted.as_ref().unwrap(), &BTreeSet::from(["BarChart".into()]));
    }
}
