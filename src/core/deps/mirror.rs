use super::{compute_deps_digest, LockedFile, PottoLock, LOCK_FILE, PKG_SUBDIR};
use crate::core::import_scan::{
    analyze_and_prune_barrel, extract_all_js_specifiers, extract_css_asset_spans,
    is_bare_specifier, match_dep_for_specifier, patch_missing_cjs_named_exports, AppImportScan,
    BarrelAction,
};
use crate::core::manifest::AppManifest;
use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::task::JoinSet;
use url::Url;

const MAX_MIRROR_MODULES: usize = 2500;
const FETCH_CONCURRENCY: usize = 16;

#[derive(Default)]
pub(super) struct MirrorStats {
    pub pruned_barrels: usize,
    pub global_cache_hits: usize,
    pub network_fetches: usize,
}

#[derive(Clone)]
pub(super) struct RootEntry {
    pub spec: String,
    pub url: String,
    pub wanted: Option<BTreeSet<String>>,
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

pub(super) fn build_on_demand_roots(manifest: &AppManifest, scan: &AppImportScan) -> Vec<RootEntry> {
    let registry = manifest.effective_registry();
    let all_ext = collect_externals(manifest);
    let mut roots: Vec<RootEntry> = Vec::new();
    let mut seen_specs: BTreeSet<String> = BTreeSet::new();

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
            push_root(dep_key.clone(), ver, None, false);
        }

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

pub(super) async fn mirror_all(
    app_dir: &Path,
    manifest: &AppManifest,
    scan: &AppImportScan,
) -> Result<(PottoLock, MirrorStats)> {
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
    let bypass_cache = env_flag_enabled("POTTO_NO_CACHE");
    let fallback_reg = std::env::var("POTTO_FALLBACK_REGISTRY")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty());

    let mut roots = build_on_demand_roots(manifest, scan);
    let mut url_to_local: HashMap<String, String> = HashMap::new();
    let mut enqueued: BTreeSet<String> = BTreeSet::new();
    let mut wanted_by_url: HashMap<String, Option<BTreeSet<String>>> = HashMap::new();
    let mut queue: VecDeque<String> = VecDeque::new();
    let mut raw_modules: HashMap<String, (Url, Vec<u8>, String)> = HashMap::new();
    let mut root_urls: Vec<(String, String)> = Vec::new();
    let mut root_spec_set: BTreeSet<String> = BTreeSet::new();
    let mut stats = MirrorStats::default();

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
            let primary_reg = registry.clone();
            let fb_reg = fallback_reg.clone();
            join_set.spawn(async move {
                let res = fetch_cached(
                    &c,
                    &cache,
                    &req_url,
                    bypass_cache,
                    &primary_reg,
                    fb_reg.as_deref(),
                )
                .await;
                (req_url, res)
            });
        }

        while let Some(joined) = join_set.join_next().await {
            let (req_url, res) = joined?;
            let (mut final_url, mut bytes, mut content_type, from_global_cache) = res?;
            if from_global_cache {
                stats.global_cache_hits += 1;
            } else {
                stats.network_fetches += 1;
            }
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
                                stats.pruned_barrels += 1;
                            }
                            BarrelAction::MassiveStarBarrel => {
                                let tree_url = append_exports_query(&final_url, wanted_set);
                                if let Ok((tfu, tbytes, tct, tcached)) = fetch_cached(
                                    &client,
                                    &global_cache,
                                    &tree_url,
                                    bypass_cache,
                                    &registry,
                                    fallback_reg.as_deref(),
                                )
                                .await
                                {
                                    if tcached {
                                        stats.global_cache_hits += 1;
                                    } else {
                                        stats.network_fetches += 1;
                                    }
                                    final_url = tfu;
                                    bytes = tbytes;
                                    content_type = tct;
                                    local_name = local_filename_for(&final_url, &content_type, Some(wanted_set));
                                    stats.pruned_barrels += 1;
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
    Ok((lock, stats))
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
            (slot @ Some(_), None) => *slot = None,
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
    bypass_cache: bool,
    primary_registry: &str,
    fallback_registry: Option<&str>,
) -> Result<(Url, Vec<u8>, String, bool)> {
    let key = hex::encode(Sha256::digest(url.as_bytes()));
    let meta_path = cache_dir.join(format!("{key}.meta.json"));
    let body_path = cache_dir.join(format!("{key}.body"));
    if !bypass_cache && meta_path.is_file() && body_path.is_file() {
        if let (Ok(meta_raw), Ok(body)) = (fs::read(&meta_path), fs::read(&body_path)) {
            if !body.is_empty() {
                if let Ok(meta) = serde_json::from_slice::<serde_json::Value>(&meta_raw) {
                    if let (Some(fu), Some(ct)) = (
                        meta.get("final_url").and_then(|v| v.as_str()),
                        meta.get("content_type").and_then(|v| v.as_str()),
                    ) {
                        if let Ok(parsed) = Url::parse(fu) {
                            return Ok((parsed, body, ct.to_string(), true));
                        }
                    }
                }
            }
        }
    }

    let (final_url, bytes, content_type) = match fetch_with_retry(client, url).await {
        Ok(ok) => ok,
        Err(primary_err) => {
            if let Some(fb_url) = rewrite_to_fallback_registry(url, primary_registry, fallback_registry) {
                fetch_with_retry(client, &fb_url)
                    .await
                    .with_context(|| format!("primary fetch failed ({primary_err}); fallback {fb_url} also failed"))?
            } else {
                return Err(primary_err);
            }
        }
    };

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
    Ok((final_url, bytes, content_type, false))
}

async fn fetch_with_retry(client: &reqwest::Client, url: &str) -> Result<(Url, Vec<u8>, String)> {
    const MAX_ATTEMPTS: usize = 3;
    let mut last_err: Option<anyhow::Error> = None;
    for attempt in 0..MAX_ATTEMPTS {
        if attempt > 0 {
            let backoff_ms = 300u64 * (1u64 << (attempt - 1));
            tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
        }
        match client.get(url).send().await {
            Ok(resp) => {
                let status = resp.status();
                if status.is_success() {
                    let final_url = resp.url().clone();
                    let content_type = resp
                        .headers()
                        .get(reqwest::header::CONTENT_TYPE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("application/javascript")
                        .to_string();
                    match resp.bytes().await {
                        Ok(b) => return Ok((final_url, b.to_vec(), content_type)),
                        Err(e) => {
                            last_err = Some(anyhow::Error::new(e).context(format!("failed reading body of {url}")));
                        }
                    }
                } else if status.as_u16() == 429 || status.is_server_error() {
                    last_err = Some(anyhow::anyhow!("HTTP {status} fetching dependency {url}"));
                } else {
                    bail!("HTTP {status} fetching dependency {url}");
                }
            }
            Err(e) => {
                last_err = Some(anyhow::Error::new(e).context(format!("failed to fetch {url}")));
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("failed to fetch {url}")))
}

fn rewrite_to_fallback_registry(
    url: &str,
    primary_registry: &str,
    fallback_registry: Option<&str>,
) -> Option<String> {
    let fb = fallback_registry?.trim_end_matches('/');
    let primary = primary_registry.trim_end_matches('/');
    if fb.is_empty() || fb == primary {
        return None;
    }
    url.strip_prefix(primary).map(|rest| format!("{fb}{rest}"))
}

fn env_flag_enabled(name: &str) -> bool {
    matches!(
        std::env::var(name).ok().as_deref().map(str::trim),
        Some("1" | "true" | "TRUE" | "yes" | "YES")
    )
}

pub(super) async fn resolve_latest_version(
    client: &reqwest::Client,
    registry: &str,
    pkg: &str,
) -> Result<String> {
    match resolve_latest_from_registry(client, registry, pkg).await {
        Ok(ver) => Ok(ver),
        Err(primary_err) => {
            if let Ok(fb) = std::env::var("POTTO_FALLBACK_REGISTRY") {
                let fb = fb.trim().trim_end_matches('/');
                if !fb.is_empty() && fb != registry.trim_end_matches('/') {
                    return resolve_latest_from_registry(client, fb, pkg)
                        .await
                        .with_context(|| {
                            format!("primary registry failed ({primary_err}); fallback {fb} also failed")
                        });
                }
            }
            Err(primary_err)
        }
    }
}

async fn resolve_latest_from_registry(
    client: &reqwest::Client,
    registry: &str,
    pkg: &str,
) -> Result<String> {
    let url = format!("{registry}/{pkg}?target=es2022");
    let mut last_err: Option<anyhow::Error> = None;
    for attempt in 0..3 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(300u64 * (1u64 << (attempt - 1)))).await;
        }
        match client.get(&url).send().await {
            Ok(resp) => {
                let status = resp.status();
                if status.is_success() {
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
                    return Ok("latest".into());
                } else if status.as_u16() == 429 || status.is_server_error() {
                    last_err = Some(anyhow::anyhow!(
                        "failed to resolve latest version for '{pkg}' (HTTP {status})"
                    ));
                } else {
                    bail!("failed to resolve latest version for '{pkg}' (HTTP {status})");
                }
            }
            Err(e) => {
                last_err = Some(anyhow::Error::new(e).context(format!("failed to resolve '{pkg}'")));
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("failed to resolve latest version for '{pkg}'")))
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

pub(super) fn split_pkg_spec(spec: &str) -> (String, Option<String>) {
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
    edits.sort_by_key(|a| std::cmp::Reverse(a.0));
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
    edits.sort_by_key(|a| std::cmp::Reverse(a.0));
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

pub(super) fn build_http_client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent(concat!("potto/", env!("CARGO_PKG_VERSION")))
        .build()?)
}

fn global_cache_dir() -> PathBuf {
    if let Ok(custom) = std::env::var("POTTO_CACHE_DIR") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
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
        assert!(!specs.contains(&"echarts"));
        assert!(!specs.contains(&"katex"));
        assert!(specs.contains(&"echarts/core"));
        assert!(specs.contains(&"echarts/charts"));
        assert!(specs.contains(&"katex/dist/katex.min.css"));
        let charts = roots.iter().find(|r| r.spec == "echarts/charts").unwrap();
        assert_eq!(charts.wanted.as_ref().unwrap(), &BTreeSet::from(["BarChart".into()]));
    }

    #[test]
    fn rewrites_url_to_fallback_registry_only_when_prefix_matches() {
        assert_eq!(
            rewrite_to_fallback_registry(
                "https://esm.sh/react@19.0.0?target=es2022",
                "https://esm.sh",
                Some("https://esm.mirror.example/")
            ),
            Some("https://esm.mirror.example/react@19.0.0?target=es2022".into())
        );
        assert_eq!(
            rewrite_to_fallback_registry(
                "https://esm.sh/react@19.0.0",
                "https://esm.sh",
                Some("https://esm.sh")
            ),
            None
        );
    }
}
