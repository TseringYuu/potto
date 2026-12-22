use super::{compute_deps_digest, LockedFile, PottoLock, LOCK_FILE, PKG_SUBDIR};
use crate::core::import_scan::{
    analyze_and_prune_barrel, extract_all_js_specifiers, extract_css_asset_spans,
    is_bare_specifier, match_dep_for_specifier, patch_missing_cjs_named_exports, AppImportScan,
    BarrelAction,
};
use crate::core::manifest::AppManifest;
use anyhow::{bail, Context, Result};
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::task::JoinSet;
use url::Url;

const MAX_MIRROR_MODULES: usize = 8000;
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
    pub is_fallback_root: bool,
    pub is_css: bool,
}

fn collect_externals(manifest: &AppManifest) -> Vec<String> {
    // Keep global externals strictly to singleton framework/UI-context cores so esm.sh
    // never generates mismatched `X-...` cache keys for unrelated sibling packages.
    let mut externals = Vec::new();
    for core in [
        "react",
        "react-dom",
        "preact",
        "vue",
        "@mantine/core",
        "@mantine/hooks",
        "@mui/material",
        "@emotion/react",
        "@emotion/styled",
        "@tanstack/react-query",
        "pinia",
        "vue-router",
        "jotai",
        "three",
        "@react-three/fiber",
    ] {
        if manifest.deps.contains_key(core) {
            externals.push(core.to_string());
        }
    }
    externals
}

fn collect_peer_pins(manifest: &AppManifest) -> Vec<(String, String)> {
    const PEER_FAMILIES: &[&str] = &[
        "react",
        "react-dom",
        "preact",
        "vue",
        "pinia",
        "vue-router",
        "@vueuse/core",
        "@vueuse/shared",
        "lexical",
        "@emotion/react",
        "@emotion/styled",
        "@mui/material",
        "i18next",
        "three",
        "@react-three/fiber",
        "zustand",
        "redux",
        "react-redux",
        "framer-motion",
        "motion",
        "markdown-it",
        "codemirror",
        "prosemirror-state",
        "prosemirror-view",
        "prosemirror-model",
        "slate",
        "yjs",
        "chart.js",
        "echarts",
    ];
    let mut pins: Vec<(String, String)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut push_pin = |pkg: &str, ver: &str| {
        let (real_pkg, real_ver) = resolve_npm_alias(pkg, ver);
        let v = real_ver.trim().trim_start_matches(['^', '~']);
        if !v.is_empty() && v != "latest" && seen.insert(real_pkg.clone()) {
            pins.push((real_pkg, v.to_string()));
        }
    };
    for key in PEER_FAMILIES {
        if let Some(ver) = manifest.deps.get(*key) {
            push_pin(key, ver);
        }
    }
    // Also collect same-`@scope/*` declared packages so multi-package scopes
    // (`@react-three/*`, `@mantine/*`, `@tiptap/*`, `@codemirror/*`, `@lexical/*`) stay lockstep.
    let mut scope_counts: HashMap<&str, usize> = HashMap::new();
    for key in manifest.deps.keys() {
        if let Some(scope) = scope_of_pkg(key) {
            *scope_counts.entry(scope).or_default() += 1;
        }
    }
    for (key, ver) in &manifest.deps {
        if let Some(scope) = scope_of_pkg(key) {
            if scope_counts.get(scope).copied().unwrap_or(0) > 1 {
                push_pin(key, ver);
            }
        }
    }
    // `@vueuse/core` and `@vueuse/shared` release in lockstep; pin `@vueuse/shared` too so
    // companions like `@vueuse/head@1.0.0` (which declares `"@vueuse/shared": "*"`) don't pull v15+.
    if !manifest.deps.contains_key("@vueuse/shared") {
        if let Some(ver) = manifest.deps.get("@vueuse/core") {
            push_pin("@vueuse/shared", ver);
        }
    }
    pins
}

fn scope_of_pkg(pkg: &str) -> Option<&str> {
    if pkg.starts_with('@') {
        pkg.split('/').next()
    } else {
        None
    }
}

fn peer_pins_for_spec(
    spec: &str,
    externals: &[String],
    all_pins: &[(String, String)],
) -> Vec<(String, String)> {
    let spec_pkg = package_name_of_spec(spec);
    if matches!(spec_pkg, "react" | "react-dom" | "preact" | "vue") {
        return Vec::new();
    }
    let spec_scope = scope_of_pkg(spec_pkg);
    let mut out: Vec<(String, String)> = all_pins
        .iter()
        .filter(|(pkg, _)| {
            let pk = pkg.as_str();
            if pk == spec_pkg || externals.iter().any(|e| e == pkg) {
                return false;
            }
            if let (Some(ss), Some(ps)) = (spec_scope, scope_of_pkg(pk)) {
                if ss == ps {
                    return true;
                }
            }
            match pk {
                "@vueuse/core" | "@vueuse/shared" => {
                    spec_pkg.starts_with("@vueuse/") || spec_pkg.contains("vue")
                }
                "lexical" => spec_pkg.starts_with("@lexical/"),
                "@emotion/react" | "@emotion/styled" | "@mui/material" => {
                    spec_pkg.starts_with("@mui/") || spec_pkg.starts_with("@emotion/")
                }
                "i18next" => spec_pkg.contains("i18next"),
                "three" | "@react-three/fiber" => {
                    spec_pkg.starts_with("@react-three/") || spec_pkg.starts_with("three-")
                }
                "pinia" | "vue-router" => spec_pkg.contains("vue") || spec_pkg.contains("pinia"),
                "markdown-it" => spec_pkg.starts_with("markdown-it-"),
                "codemirror" => {
                    spec_pkg.starts_with("@codemirror/") || spec_pkg.starts_with("codemirror-")
                }
                "prosemirror-state" | "prosemirror-view" | "prosemirror-model" => {
                    spec_pkg.starts_with("prosemirror-") || spec_pkg.starts_with("@tiptap/")
                }
                "slate" => spec_pkg.starts_with("slate-"),
                "yjs" => spec_pkg.starts_with("y-") || spec_pkg.contains("yjs"),
                "redux" | "react-redux" => {
                    spec_pkg.contains("redux") || spec_pkg.starts_with("@reduxjs/")
                }
                "chart.js" => spec_pkg.contains("chartjs") || spec_pkg.contains("chart.js"),
                "echarts" => spec_pkg.contains("echarts"),
                "react" | "react-dom" | "preact" | "vue" | "zustand" | "framer-motion"
                | "motion" => true,
                _ => false,
            }
        })
        .cloned()
        .collect();
    out.truncate(12);
    out
}

fn package_name_of_spec(spec: &str) -> &str {
    if let Some(rest) = spec.strip_prefix('@') {
        if let Some(slash1) = rest.find('/') {
            let after_scope = &rest[slash1 + 1..];
            if let Some(slash2) = after_scope.find('/') {
                return &spec[..1 + slash1 + 1 + slash2];
            }
        }
        spec
    } else if let Some(slash) = spec.find('/') {
        &spec[..slash]
    } else {
        spec
    }
}

fn externals_for_spec(spec: &str, all_externals: &[String]) -> Vec<String> {
    let spec_pkg = package_name_of_spec(spec);
    if matches!(spec_pkg, "react" | "preact" | "vue") {
        return Vec::new();
    }
    if spec_pkg == "react-dom" {
        return all_externals
            .iter()
            .filter(|e| e.as_str() == "react")
            .cloned()
            .collect();
    }
    all_externals
        .iter()
        .filter(|e| {
            let ek = e.as_str();
            if ek == spec_pkg {
                return false;
            }
            match ek {
                "react" | "react-dom" | "preact" | "vue" => true,
                "@mantine/core" | "@mantine/hooks" => spec_pkg.starts_with("@mantine/"),
                "@mui/material" | "@emotion/react" | "@emotion/styled" => {
                    spec_pkg.starts_with("@mui/") || spec_pkg.starts_with("@emotion/")
                }
                "@tanstack/react-query" => spec_pkg.starts_with("@tanstack/"),
                "pinia" | "vue-router" => spec_pkg.contains("vue") || spec_pkg.contains("pinia"),
                "jotai" => spec_pkg.starts_with("jotai-") || spec_pkg.starts_with("@jotai/"),
                "three" | "@react-three/fiber" => {
                    spec_pkg.starts_with("@react-three/") || spec_pkg.starts_with("three-")
                }
                _ => false,
            }
        })
        .cloned()
        .collect()
}

/// Returns true when a dependency is a shared React/Vue Context or multi-package UI family core
/// whose exports may be imported transitively by sibling packages (so pruning it to only direct
/// user-app imports would drop internal helpers like `@mantine/core`'s `createOptionalContext`).
fn is_shared_family_core(dep_key: &str, deps: &BTreeMap<String, String>) -> bool {
    if matches!(
        dep_key,
        "react"
            | "react-dom"
            | "preact"
            | "vue"
            | "@mantine/core"
            | "@mantine/hooks"
            | "@mui/material"
            | "@emotion/react"
            | "@emotion/styled"
            | "@douyinfe/semi-ui"
            | "antd"
            | "naive-ui"
            | "@radix-ui/themes"
            | "@tanstack/react-query"
            | "pinia"
            | "vue-router"
            | "jotai"
            | "zustand"
            | "three"
            | "@react-three/fiber"
    ) {
        return true;
    }
    if let Some(scope) = dep_key.split('/').next().filter(|s| s.starts_with('@')) {
        let prefix = format!("{scope}/");
        let same_scope_count = deps.keys().filter(|k| k.starts_with(&prefix)).count();
        if same_scope_count > 1 && (dep_key.ends_with("/core") || dep_key.ends_with("/shared")) {
            return true;
        }
    }
    false
}

pub(super) fn build_on_demand_roots(
    manifest: &AppManifest,
    scan: &AppImportScan,
) -> Vec<RootEntry> {
    let registry = manifest.effective_registry();
    let all_ext = collect_externals(manifest);
    let all_pins = collect_peer_pins(manifest);
    let mut roots: Vec<RootEntry> = Vec::new();
    let mut seen_specs: BTreeSet<String> = BTreeSet::new();

    let mut used_by_dep: HashMap<&str, Vec<&str>> = HashMap::new();
    for spec in scan.imports.keys() {
        if let Some((dep_key, _)) = match_dep_for_specifier(spec, &manifest.deps) {
            used_by_dep.entry(dep_key).or_default().push(spec.as_str());
        }
    }

    let mut push_root = |spec: String,
                         ver: &str,
                         wanted: Option<BTreeSet<String>>,
                         is_css: bool,
                         is_fallback_root: bool| {
        if !seen_specs.insert(spec.clone()) {
            return;
        }
        let lower = spec.to_ascii_lowercase();
        let is_raw = is_css || lower.ends_with(".css") || lower.ends_with(".json");
        let url = if is_raw {
            build_raw_asset_url(&registry, &spec, ver)
        } else {
            let ext = externals_for_spec(&spec, &all_ext);
            let pins = peer_pins_for_spec(&spec, &ext, &all_pins);
            build_esm_url(&registry, &spec, ver, &ext, &pins)
        };
        let norm = Url::parse(&url).map(|u| u.to_string()).unwrap_or(url);
        roots.push(RootEntry {
            spec,
            url: norm,
            wanted,
            is_fallback_root,
            is_css: is_css || lower.ends_with(".css"),
        });
    };

    for (dep_key, ver) in &manifest.deps {
        let matched = used_by_dep.get(dep_key.as_str());
        let protect_barrel = is_shared_family_core(dep_key, &manifest.deps);
        if let Some(specs) = matched {
            for &spec in specs {
                let usage = &scan.imports[spec];
                let wanted = if !protect_barrel
                    && !usage.needs_full
                    && !usage.is_css
                    && !usage.named.is_empty()
                {
                    Some(usage.named.clone())
                } else {
                    None
                };
                push_root(spec.to_string(), ver, wanted, usage.is_css, false);
            }
        } else {
            let is_core = matches!(dep_key.as_str(), "react" | "react-dom" | "preact");
            push_root(dep_key.clone(), ver, None, false, !is_core);
        }

        if dep_key == "react" {
            if scan.has_jsx || matched.is_none() {
                push_root("react/jsx-runtime".into(), ver, None, false, true);
                push_root("react/jsx-dev-runtime".into(), ver, None, false, true);
            }
            push_root("react".into(), ver, None, false, false);
        } else if dep_key == "react-dom" {
            if scan.has_jsx || matched.is_none() {
                push_root("react-dom/client".into(), ver, None, false, true);
            }
            push_root("react-dom".into(), ver, None, false, false);
        } else if dep_key == "preact" {
            if scan.has_jsx || matched.is_none() {
                push_root("preact/hooks".into(), ver, None, false, true);
                push_root("preact/jsx-runtime".into(), ver, None, false, true);
                push_root("preact/compat".into(), ver, None, false, true);
            }
            push_root("preact".into(), ver, None, false, false);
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
    let all_pins = collect_peer_pins(manifest);
    let client = build_http_client()?;
    let pkg_dir = app_dir.join(PKG_SUBDIR);
    if pkg_dir.exists() {
        fs::remove_dir_all(&pkg_dir)?;
    }
    fs::create_dir_all(&pkg_dir)?;
    let global_cache = global_cache_dir();
    let _ = fs::create_dir_all(&global_cache);
    let bypass_cache = env_flag_enabled("POTTO_NO_CACHE");
    let fallback_reg = manifest.effective_fallback_registry();

    let mut roots = build_on_demand_roots(manifest, scan);
    let mut url_to_local: HashMap<String, String> = HashMap::new();
    let mut enqueued: BTreeSet<String> = BTreeSet::new();
    let mut wanted_by_url: HashMap<String, Option<BTreeSet<String>>> = HashMap::new();
    let mut fallback_root_urls: HashSet<String> = HashSet::new();
    let mut js_imported_urls: HashSet<String> = HashSet::new();
    let mut queue: VecDeque<String> = VecDeque::new();
    let mut raw_modules: HashMap<String, (Url, Vec<u8>, String)> = HashMap::new();
    let mut root_urls: Vec<(String, String)> = Vec::new();
    let mut root_spec_set: BTreeSet<String> = BTreeSet::new();
    let mut seen_pkg_versions: HashMap<String, String> = HashMap::new();
    for (k, v) in &manifest.deps {
        let (real_pkg, real_ver) = resolve_npm_alias(k, v);
        let clean = real_ver.trim().trim_start_matches(['^', '~']);
        if !clean.is_empty() && clean != "latest" {
            seen_pkg_versions.insert(real_pkg, clean.to_string());
        }
    }
    let mut stats = MirrorStats::default();

    for r in roots.drain(..) {
        root_spec_set.insert(r.spec.clone());
        if r.is_fallback_root {
            fallback_root_urls.insert(r.url.clone());
        }
        if !r.is_css {
            js_imported_urls.insert(r.url.clone());
        }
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
            let mut pkg_counts: HashMap<String, usize> = HashMap::new();
            for (fu, _, _) in raw_modules.values() {
                let seg = fu.path().trim_start_matches('/');
                let pkg = if seg.starts_with('@') {
                    let mut p = seg.splitn(3, '/');
                    match (p.next(), p.next()) {
                        (Some(s), Some(n)) => format!("{s}/{}", n.split('@').next().unwrap_or(n)),
                        _ => seg.to_string(),
                    }
                } else {
                    seg.split('/')
                        .next()
                        .unwrap_or(seg)
                        .split('@')
                        .next()
                        .unwrap_or(seg)
                        .to_string()
                };
                *pkg_counts.entry(pkg).or_default() += 1;
            }
            let mut top: Vec<(String, usize)> = pkg_counts.into_iter().collect();
            top.sort_by_key(|a| std::cmp::Reverse(a.1));
            let breakdown: Vec<String> = top
                .into_iter()
                .take(5)
                .map(|(p, c)| format!("{p} ({c})"))
                .collect();
            bail!(
                "dependency graph exceeded {MAX_MIRROR_MODULES} mirrored modules (heaviest packages: {}). Consider subpath imports or removing large barrel packages.",
                breakdown.join(", ")
            );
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
            let (mut final_url, mut bytes, mut content_type, from_global_cache) = match res {
                Ok(v) => v,
                Err(err) => {
                    // Gracefully skip rootless umbrella packages (e.g. `@tiptap/pm`, `meta-json-schema`)
                    // and implicit helper roots (e.g. `react-dom/client` on React 16/17) that 404/400.
                    let msg = err.to_string();
                    if fallback_root_urls.contains(&req_url)
                        && (msg.contains("HTTP 404") || msg.contains("HTTP 400"))
                    {
                        continue;
                    }
                    return Err(err);
                }
            };
            if let Some((seen_pkg, seen_ver)) = extract_pkg_version_from_url(&final_url) {
                seen_pkg_versions.entry(seen_pkg).or_insert(seen_ver);
            }
            if from_global_cache {
                stats.global_cache_hits += 1;
            } else {
                stats.network_fetches += 1;
            }
            let wanted = wanted_by_url.get(&req_url).cloned().flatten();

            let mut local_name = local_filename_for(&final_url, &content_type, wanted.as_ref());
            // Ensure JS-imported `.json` modules ALWAYS have a `.mjs` extension and valid ESM
            // body (wrapping raw JSON via `wrap_json_as_esm`, or keeping already-ESM `.json`
            // responses from `esm.sh`) so WebViews never fail with application/json MIME errors.
            if (is_json_content(&local_name, &content_type)
                || local_name.to_ascii_lowercase().ends_with(".json"))
                && js_imported_urls.contains(&req_url)
            {
                if let Ok(json_text) = std::str::from_utf8(&bytes) {
                    if let Some(esm_wrapped) = wrap_json_as_esm(json_text) {
                        bytes = esm_wrapped.into_bytes();
                    }
                    content_type = "application/javascript; charset=utf-8".to_string();
                    if !local_name.ends_with(".mjs") {
                        local_name.push_str(".mjs");
                    }
                }
            }
            // Auto-wrap bare JS-imported npm packages returning `text/css` (e.g. `import 'inter-ui'`)
            // into a `.css.mjs` ESM loader shim while preserving & mirroring the underlying `.css`
            // file and all its font/asset `url(...)` edges.
            if is_css_content(&local_name, &content_type) && js_imported_urls.contains(&req_url) {
                let css_local_name = local_name.clone();
                let shim_name = format!("{css_local_name}.mjs");
                let shim_src = build_pkg_css_shim_js(&css_local_name);
                if let Ok(css) = std::str::from_utf8(&bytes) {
                    for (_, _, raw_ref) in extract_css_asset_spans(css) {
                        if let Some(child_url) =
                            resolve_css_remote_url(&final_url, &raw_ref, &registry, &manifest.deps)
                        {
                            if !url_to_local.contains_key(&child_url)
                                && enqueued.insert(child_url.clone())
                            {
                                queue.push_back(child_url);
                            }
                        }
                    }
                }
                url_to_local.insert(req_url.clone(), shim_name.clone());
                url_to_local.insert(final_url.as_str().to_string(), shim_name.clone());
                raw_modules.insert(css_local_name, (final_url.clone(), bytes, content_type));
                raw_modules.insert(
                    shim_name,
                    (
                        final_url,
                        shim_src.into_bytes(),
                        "application/javascript; charset=utf-8".to_string(),
                    ),
                );
                let fetched_total = stats.global_cache_hits + stats.network_fetches;
                if fetched_total > 0 && fetched_total % 50 == 0 {
                    eprintln!(
                        "[potto sync] mirrored {fetched_total} modules ({} network, {} cached, {} queued)...",
                        stats.network_fetches,
                        stats.global_cache_hits,
                        queue.len()
                    );
                }
                continue;
            }

            let mut forwarded_target: Option<(String, BTreeSet<String>)> = None;

            if is_js_content(&local_name, &content_type) {
                if let Ok(text) = std::str::from_utf8(&bytes) {
                    if let Some(ref wanted_set) = wanted {
                        match analyze_and_prune_barrel(text, wanted_set) {
                            BarrelAction::Passthrough(target_spec) => {
                                if let Some(child_url) =
                                    resolve_remote_spec(&final_url, &target_spec)
                                {
                                    forwarded_target = Some((child_url, wanted_set.clone()));
                                }
                            }
                            BarrelAction::StripPreloadsAndPassthrough {
                                target,
                                stripped_js,
                            } => {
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
                                    local_name = local_filename_for(
                                        &final_url,
                                        &content_type,
                                        Some(wanted_set),
                                    );
                                    stats.pruned_barrels += 1;
                                }
                            }
                            BarrelAction::None => {
                                // Large monolithic ESM bundles (e.g. `lucide-react` ~888KB) can often be
                                // pruned to ~4KB by probing `bundle=false` and running the local AST barrel
                                // pruner on the individual-icon entry barrel.
                                if bytes.len() >= 100 * 1024
                                    && wanted_set.len() <= 120
                                    && !req_url.contains("bundle=false")
                                    && !final_url.as_str().contains(".nobundle.")
                                {
                                    if let Some((pruned_url, pruned_js, pruned_ct, hit_cache)) =
                                        try_probe_nobundle_barrel(
                                            &client,
                                            &global_cache,
                                            &req_url,
                                            wanted_set,
                                            bypass_cache,
                                            &registry,
                                            fallback_reg.as_deref(),
                                        )
                                        .await
                                    {
                                        if hit_cache {
                                            stats.global_cache_hits += 1;
                                        } else {
                                            stats.network_fetches += 1;
                                        }
                                        final_url = pruned_url;
                                        bytes = pruned_js.into_bytes();
                                        content_type = pruned_ct;
                                        local_name = local_filename_for(
                                            &final_url,
                                            &content_type,
                                            Some(wanted_set),
                                        );
                                        stats.pruned_barrels += 1;
                                    }
                                }
                            }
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
                            js_imported_urls.insert(child_url.clone());
                            if let Some((ref f_url, ref f_wanted)) = forwarded_target {
                                if &child_url == f_url {
                                    merge_wanted(
                                        &mut wanted_by_url,
                                        &child_url,
                                        Some(f_wanted.clone()),
                                    );
                                } else {
                                    merge_wanted(&mut wanted_by_url, &child_url, None);
                                }
                            } else {
                                merge_wanted(&mut wanted_by_url, &child_url, None);
                            }
                            if !url_to_local.contains_key(&child_url)
                                && enqueued.insert(child_url.clone())
                            {
                                queue.push_back(child_url);
                            }
                        } else if is_bare_specifier(&spec)
                            && !root_spec_set.contains(&spec)
                            && !is_node_builtin_spec(&spec)
                        {
                            let resolved_ver = match_dep_for_specifier(&spec, &manifest.deps)
                                .map(|(_, v)| v.to_string())
                                .or_else(|| {
                                    // Resolve transitive bare subpaths (e.g. `markdown-it/lib/token`
                                    // -> `markdown-it@13.0.2/lib/token`) using already-seen versions.
                                    let pkg = package_name_of_spec(&spec);
                                    if pkg != spec {
                                        seen_pkg_versions.get(pkg).cloned()
                                    } else {
                                        None
                                    }
                                });
                            if let Some(dep_ver) = resolved_ver {
                                root_spec_set.insert(spec.clone());
                                let ext = externals_for_spec(&spec, &all_ext);
                                let pins = peer_pins_for_spec(&spec, &ext, &all_pins);
                                let lower_s = spec.to_ascii_lowercase();
                                let raw_u =
                                    if lower_s.ends_with(".css") || lower_s.ends_with(".json") {
                                        build_raw_asset_url(&registry, &spec, &dep_ver)
                                    } else {
                                        build_esm_url(&registry, &spec, &dep_ver, &ext, &pins)
                                    };
                                let norm_u =
                                    Url::parse(&raw_u).map(|u| u.to_string()).unwrap_or(raw_u);
                                if !lower_s.ends_with(".css") {
                                    js_imported_urls.insert(norm_u.clone());
                                }
                                root_urls.push((spec, norm_u.clone()));
                                merge_wanted(&mut wanted_by_url, &norm_u, None);
                                if !url_to_local.contains_key(&norm_u)
                                    && enqueued.insert(norm_u.clone())
                                {
                                    queue.push_back(norm_u);
                                }
                            }
                        }
                    }
                }
            } else if is_css_content(&local_name, &content_type) {
                if let Ok(css) = std::str::from_utf8(&bytes) {
                    for (_, _, raw_ref) in extract_css_asset_spans(css) {
                        if let Some(child_url) =
                            resolve_css_remote_url(&final_url, &raw_ref, &registry, &manifest.deps)
                        {
                            if !url_to_local.contains_key(&child_url)
                                && enqueued.insert(child_url.clone())
                            {
                                queue.push_back(child_url);
                            }
                        }
                    }
                }
            }

            raw_modules.insert(local_name, (final_url, bytes, content_type));
            let fetched_total = stats.global_cache_hits + stats.network_fetches;
            if fetched_total > 0 && fetched_total % 50 == 0 {
                eprintln!(
                    "[potto sync] mirrored {fetched_total} modules ({} network, {} cached, {} queued)...",
                    stats.network_fetches,
                    stats.global_cache_hits,
                    queue.len()
                );
            }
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
                rewrite_css_assets(css, &final_url, &url_to_local, &registry, &manifest.deps)
                    .into_bytes()
            } else {
                bytes
            }
        } else {
            bytes
        };
        final_entries.push((local_name, final_url, Some(final_bytes)));
    }

    // Pass named imports AND namespace member accesses (`import * as ns from "pkg"; ns.FOO`)
    // requested directly by user app source into the CJS named-export bridge.
    let mut user_demanded: HashMap<String, BTreeSet<String>> = HashMap::new();
    for (spec, req_url) in &root_urls {
        if let Some(usage) = scan.imports.get(spec) {
            if !usage.named.is_empty() || !usage.ns_members.is_empty() {
                if let Some(local_name) = url_to_local.get(req_url) {
                    let slot = user_demanded.entry(local_name.clone()).or_default();
                    slot.extend(usage.named.iter().cloned());
                    slot.extend(usage.ns_members.iter().cloned());
                }
            }
        }
    }
    let _cjs_bridged = patch_missing_cjs_named_exports(&mut rewritten_js, &user_demanded);
    // Fixpoint content-hash deduplication across mirrored `.mjs` modules so identical bundles
    // fetched via distinct semver/query URLs share a single ES module singleton in the WebView.
    let deduped_names = dedup_identical_js_modules(&mut rewritten_js, &mut url_to_local);

    let mut locked_files = BTreeMap::new();
    for (local_name, final_url, raw_opt) in final_entries {
        if raw_opt.is_none() && deduped_names.contains(&local_name) {
            continue;
        }
        let final_bytes = match raw_opt {
            Some(b) => b,
            None => rewritten_js
                .remove(&local_name)
                .unwrap_or_default()
                .into_bytes(),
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

/// Iteratively collapses mirrored `.mjs` modules with identical SHA-256 content into a single
/// canonical filename and rewrites all `/__pkg__/` references + `url_to_local` mappings until
/// fixpoint. Prevents duplicate ES module singletons (e.g. Chart.js registries, React Contexts).
fn dedup_identical_js_modules(
    rewritten_js: &mut HashMap<String, String>,
    url_to_local: &mut HashMap<String, String>,
) -> HashSet<String> {
    let mut removed_all = HashSet::new();
    for _pass in 0..8 {
        let mut by_hash: HashMap<String, Vec<String>> = HashMap::new();
        for (name, body) in rewritten_js.iter() {
            let normalized = strip_esm_sh_banner(body);
            let hash = hex::encode(Sha256::digest(normalized.as_bytes()));
            by_hash.entry(hash).or_default().push(name.clone());
        }
        let mut alias_map: HashMap<String, String> = HashMap::new();
        for mut group in by_hash.into_values() {
            if group.len() < 2 {
                continue;
            }
            group.sort();
            let canonical = group[0].clone();
            for dup in group.into_iter().skip(1) {
                alias_map.insert(dup, canonical.clone());
            }
        }
        if alias_map.is_empty() {
            break;
        }
        for dup in alias_map.keys() {
            rewritten_js.remove(dup);
            removed_all.insert(dup.clone());
        }
        // Rewrite `/__pkg__/<dup>` -> `/__pkg__/<canonical>` in remaining modules
        for body in rewritten_js.values_mut() {
            if !body.contains("/__pkg__/") {
                continue;
            }
            for (dup, canonical) in &alias_map {
                let needle = format!("/__pkg__/{dup}");
                if body.contains(&needle) {
                    let repl = format!("/__pkg__/{canonical}");
                    *body = body.replace(&needle, &repl);
                }
            }
        }
        // Update url_to_local map so importmap entries point directly to the canonical module
        for target in url_to_local.values_mut() {
            if let Some(canonical) = alias_map.get(target.as_str()) {
                *target = canonical.clone();
            }
        }
    }
    removed_all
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

fn append_no_bundle_query(raw_url: &str) -> Option<String> {
    let mut u = Url::parse(raw_url).ok()?;
    let path = u.path().to_string();
    if path.ends_with(".mjs") && !path.ends_with(".nobundle.mjs") {
        let nb_path = format!("{}.nobundle.mjs", &path[..path.len() - 4]);
        u.set_path(&nb_path);
        return Some(u.to_string());
    }
    u.query_pairs_mut().append_pair("bundle", "false");
    Some(u.to_string())
}

async fn try_probe_nobundle_barrel(
    client: &reqwest::Client,
    global_cache: &Path,
    req_url: &str,
    wanted: &BTreeSet<String>,
    bypass_cache: bool,
    primary_registry: &str,
    fallback_registry: Option<&str>,
) -> Option<(Url, String, String, bool)> {
    let nb_url = append_no_bundle_query(req_url)?;
    let (mut cur_url, mut cur_bytes, mut cur_ct, mut cached) = fetch_cached(
        client,
        global_cache,
        &nb_url,
        bypass_cache,
        primary_registry,
        fallback_registry,
    )
    .await
    .ok()?;
    for _hop in 0..2 {
        let text = std::str::from_utf8(&cur_bytes).ok()?;
        match analyze_and_prune_barrel(text, wanted) {
            BarrelAction::Pruned(pruned_js) => {
                return Some((cur_url, pruned_js, cur_ct, cached));
            }
            BarrelAction::Passthrough(target)
            | BarrelAction::StripPreloadsAndPassthrough { target, .. } => {
                let next_url = resolve_remote_spec(&cur_url, &target)?;
                let (nu, nb, nct, nc) = fetch_cached(
                    client,
                    global_cache,
                    &next_url,
                    bypass_cache,
                    primary_registry,
                    fallback_registry,
                )
                .await
                .ok()?;
                cur_url = nu;
                cur_bytes = nb;
                cur_ct = nct;
                cached = cached && nc;
            }
            _ => return None,
        }
    }
    None
}

async fn resolve_pkg_exports_404_fallback(client: &reqwest::Client, url: &str) -> Option<String> {
    let parsed = Url::parse(url).ok()?;
    let path = parsed.path().trim_start_matches('/');
    let (pkg_ver, subpath) = if path.starts_with('@') {
        let mut parts = path.splitn(3, '/');
        let scope = parts.next()?;
        let name_ver = parts.next()?;
        let sub = parts.next()?;
        (format!("{scope}/{name_ver}"), sub)
    } else {
        let (name_ver, sub) = path.split_once('/')?;
        (name_ver.to_string(), sub)
    };
    if subpath.is_empty() || subpath == "package.json" {
        return None;
    }
    let origin = parsed.origin().ascii_serialization();
    let pkg_json_url = format!("{origin}/{pkg_ver}/package.json");
    let (_, raw_bytes, _) = fetch_with_retry(client, &pkg_json_url).await.ok()?;
    let pkg_json: serde_json::Value = serde_json::from_slice(&raw_bytes).ok()?;
    let resolved_rel = resolve_exports_subpath_from_pkg_json(&pkg_json, subpath)?;
    let clean_rel = resolved_rel
        .trim_start_matches("./")
        .trim_start_matches('/');
    let mut out = format!("{origin}/{pkg_ver}/{clean_rel}");
    if let Some(q) = parsed.query() {
        out.push('?');
        out.push_str(q);
    }
    Some(out)
}

fn resolve_exports_subpath_from_pkg_json(
    pkg_json: &serde_json::Value,
    subpath: &str,
) -> Option<String> {
    let exports = pkg_json.get("exports")?.as_object()?;
    let key_dot = format!("./{}", subpath.trim_start_matches("./"));
    let target = exports.get(&key_dot).or_else(|| exports.get(subpath))?;
    extract_export_target_string(target)
}

fn extract_export_target_string(val: &serde_json::Value) -> Option<String> {
    match val {
        serde_json::Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        serde_json::Value::Object(map) => {
            for key in [
                "production",
                "style",
                "default",
                "import",
                "browser",
                "development",
            ] {
                if let Some(v) = map.get(key) {
                    if let Some(found) = extract_export_target_string(v) {
                        return Some(found);
                    }
                }
            }
            None
        }
        _ => None,
    }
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
            let mut recovered = None;
            if primary_err.to_string().contains("HTTP 404") {
                for compat_url in esm_sh_404_compat_fallbacks(url) {
                    if let Ok(ok) = fetch_with_retry(client, &compat_url).await {
                        recovered = Some(ok);
                        break;
                    }
                }
                if recovered.is_none() {
                    if let Some(exports_url) = resolve_pkg_exports_404_fallback(client, url).await {
                        if let Ok(ok) = fetch_with_retry(client, &exports_url).await {
                            recovered = Some(ok);
                        }
                    }
                }
            }
            if let Some(ok) = recovered {
                ok
            } else if let Some(fb_url) =
                rewrite_to_fallback_registry(url, primary_registry, fallback_registry)
            {
                fetch_with_retry(client, &fb_url).await.with_context(|| {
                    format!("primary fetch failed ({primary_err}); fallback {fb_url} also failed")
                })?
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
    const MAX_ATTEMPTS: usize = 5;
    let mut last_err: Option<anyhow::Error> = None;
    for attempt in 0..MAX_ATTEMPTS {
        if attempt > 0 {
            let backoff_ms = 250u64 * (1u64 << (attempt - 1));
            tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
        }
        let mut req = client.get(url);
        if attempt > 0 {
            // Force a fresh TLS handshake on retry so dead pooled sockets never cascade-fail.
            req = req.header(reqwest::header::CONNECTION, "close");
        }
        match req.send().await {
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
                            last_err = Some(
                                anyhow::Error::new(e)
                                    .context(format!("failed reading body of {url}")),
                            );
                        }
                    }
                } else if status.as_u16() == 408
                    || status.as_u16() == 429
                    || status.is_server_error()
                {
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

/// Generates targeted compatibility fallback URLs when `esm.sh` returns HTTP 404 on a
/// transitive subpath import:
/// 1. Semver range lower-bound major pin: `date-fns@%3E=2.0.0/format/index?...` -> `date-fns@2/format/index?...`
///    (fixes packages like `@douyinfe/semi-ui` whose `>=2.0.0` peer resolves to v4 where `/format/index` was removed).
/// 2. Trailing `/index` strip: `pkg@ver/sub/index?...` -> `pkg@ver/sub?...`.
fn esm_sh_404_compat_fallbacks(url: &str) -> Vec<String> {
    let mut out = Vec::new();
    let (base, query) = match url.split_once('?') {
        Some((b, q)) => (b, Some(q)),
        None => (url, None),
    };
    let append_q = |b: String| match query {
        Some(q) => format!("{b}?{q}"),
        None => b,
    };

    for marker in ["@%3E=", "@%3e=", "@>="] {
        if let Some(idx) = base.find(marker) {
            let after_marker = &base[idx + marker.len()..];
            let range_end = after_marker.find('/').unwrap_or(after_marker.len());
            let range_str = &after_marker[..range_end];
            let major: String = range_str
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            if !major.is_empty() {
                let tail = &after_marker[range_end..];
                let pinned = format!("{}@{major}{tail}", &base[..idx]);
                out.push(append_q(pinned));
            }
            break;
        }
    }

    if let Some(stripped) = base.strip_suffix("/index") {
        out.push(append_q(stripped.to_string()));
    }

    out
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
                    if let Some(esm_path) = resp
                        .headers()
                        .get("x-esm-path")
                        .and_then(|v| v.to_str().ok())
                    {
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
                } else if status.as_u16() == 408
                    || status.as_u16() == 429
                    || status.is_server_error()
                {
                    last_err = Some(anyhow::anyhow!(
                        "failed to resolve latest version for '{pkg}' (HTTP {status})"
                    ));
                } else {
                    bail!("failed to resolve latest version for '{pkg}' (HTTP {status})");
                }
            }
            Err(e) => {
                last_err =
                    Some(anyhow::Error::new(e).context(format!("failed to resolve '{pkg}'")));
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
    if ver.is_empty() {
        None
    } else {
        Some(ver)
    }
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

fn build_esm_url(
    registry: &str,
    spec: &str,
    ver: &str,
    externals: &[String],
    peer_pins: &[(String, String)],
) -> String {
    let pkg_with_ver = inject_version_into_spec(spec, ver);
    let mut url = format!("{registry}/{pkg_with_ver}?target=es2022");
    if !externals.is_empty() {
        url.push_str("&external=");
        url.push_str(&externals.join(","));
    }
    if !peer_pins.is_empty() {
        url.push_str("&deps=");
        let joined: Vec<String> = peer_pins.iter().map(|(p, v)| format!("{p}@{v}")).collect();
        url.push_str(&joined.join(","));
    }
    url
}

fn strip_esm_sh_banner(body: &str) -> &str {
    let trimmed = body.trim_start();
    if trimmed.starts_with("/* esm.sh") {
        if let Some(end) = trimmed.find("*/") {
            return trimmed[end + 2..].trim_start();
        }
    }
    body
}

fn build_pkg_css_shim_js(css_local_name: &str) -> String {
    let rel_q = serde_json::to_string(&format!("./{css_local_name}"))
        .unwrap_or_else(|_| format!("\"./{css_local_name}\""));
    format!(
        "/* potto CSS package ESM shim */\n\
         const __href = new URL({rel_q}, import.meta.url).href;\n\
         if (typeof document !== \"undefined\" && !document.querySelector(`link[data-potto-css=\"${{__href}}\"]`)) {{\n\
           const __link = document.createElement(\"link\");\n\
           __link.rel = \"stylesheet\";\n\
           __link.href = __href;\n\
           __link.dataset.pottoCss = __href;\n\
           document.head.appendChild(__link);\n\
         }}\n\
         export default __href;\n"
    )
}

fn extract_pkg_version_from_url(url: &Url) -> Option<(String, String)> {
    let path = url.path().trim_start_matches('/');
    if path.is_empty() {
        return None;
    }
    let seg = if path.starts_with('@') {
        let mut parts = path.splitn(3, '/');
        match (parts.next(), parts.next()) {
            (Some(scope), Some(name_ver)) => format!("{scope}/{name_ver}"),
            _ => return None,
        }
    } else {
        path.split('/').next()?.to_string()
    };
    let (pkg, ver_opt) = split_pkg_spec(&seg);
    let ver = ver_opt?;
    let clean = ver.trim().trim_start_matches(['^', '~']);
    if !pkg.is_empty()
        && !clean.is_empty()
        && clean
            .chars()
            .next()
            .map(|c| c.is_ascii_digit())
            .unwrap_or(false)
    {
        Some((pkg, clean.to_string()))
    } else {
        None
    }
}

fn is_node_builtin_spec(spec: &str) -> bool {
    spec.starts_with("node:")
        || matches!(
            spec,
            "fs" | "fs/promises"
                | "path"
                | "os"
                | "crypto"
                | "child_process"
                | "http"
                | "https"
                | "net"
                | "tls"
                | "url"
                | "stream"
                | "buffer"
                | "util"
                | "events"
                | "zlib"
                | "worker_threads"
                | "readline"
                | "process"
                | "vm"
                | "module"
                | "assert"
        )
}

/// Resolves npm alias version specs (`npm:real-pkg@^2.5.3`) into `(real_spec, real_ver)`,
/// preserving any subpath after the alias name (e.g. `react-window-v2/foo` -> `react-window/foo`).
fn resolve_npm_alias(spec: &str, ver: &str) -> (String, String) {
    let trimmed = ver.trim();
    let Some(rest) = trimmed.strip_prefix("npm:") else {
        return (spec.to_string(), ver.to_string());
    };
    let (real_pkg, real_ver_opt) = split_pkg_spec(rest);
    let real_ver = real_ver_opt
        .map(|v| v.trim().trim_start_matches(['^', '~']).to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "latest".into());
    let alias_pkg = package_name_of_spec(spec);
    let subpath = spec.strip_prefix(alias_pkg).unwrap_or("");
    (format!("{real_pkg}{subpath}"), real_ver)
}

fn inject_version_into_spec(spec: &str, ver: &str) -> String {
    let (eff_spec, eff_ver) = resolve_npm_alias(spec, ver);
    let spec = eff_spec.as_str();
    let ver = eff_ver.as_str();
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

fn resolve_css_remote_url(
    base: &Url,
    raw_ref: &str,
    registry: &str,
    deps: &BTreeMap<String, String>,
) -> Option<String> {
    if raw_ref.starts_with("http://") || raw_ref.starts_with("https://") {
        let parsed = Url::parse(raw_ref).ok()?;
        if parsed.host_str() == base.host_str() {
            return Some(parsed.to_string());
        }
        return None;
    }
    // Resolve bare npm CSS `@import "@usememos/ui/styles.css"` against the registry root,
    // NEVER as a relative path under `dist/` (which produced `dist/@usememos/ui/styles.css` 404).
    if is_bare_specifier(raw_ref) {
        if let Some((_, ver)) = match_dep_for_specifier(raw_ref, deps) {
            return Some(build_raw_asset_url(registry, raw_ref, ver));
        }
        if raw_ref.starts_with('@') && raw_ref.to_ascii_lowercase().ends_with(".css") {
            return Some(format!("{registry}/{raw_ref}"));
        }
    }
    base.join(raw_ref).ok().map(|u| u.to_string())
}

fn rewrite_js_specifiers(source: &str, base: &Url, map: &HashMap<String, String>) -> String {
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    for (start, end, spec) in extract_all_js_specifiers(source) {
        if let Some(abs_url) = resolve_remote_spec(base, &spec) {
            if let Some(local) = map.get(&abs_url) {
                if end > start + 2 && end <= source.len() {
                    let target = if local.to_ascii_lowercase().ends_with(".css") {
                        let href = format!("/__pkg__/{local}");
                        let encoded = utf8_percent_encode(&href, NON_ALPHANUMERIC).to_string();
                        format!("/__potto__/css?href={encoded}")
                    } else {
                        format!("/__pkg__/{local}")
                    };
                    edits.push((start + 1, end - 1, target));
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

fn rewrite_css_assets(
    css: &str,
    base: &Url,
    map: &HashMap<String, String>,
    registry: &str,
    deps: &BTreeMap<String, String>,
) -> String {
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    for (start, end, raw_ref) in extract_css_asset_spans(css) {
        if let Some(abs_url) = resolve_css_remote_url(base, &raw_ref, registry, deps) {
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
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let known_ext = matches!(
        Path::new(&clean)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str(),
        "mjs"
            | "js"
            | "css"
            | "wasm"
            | "json"
            | "svg"
            | "png"
            | "jpg"
            | "webp"
            | "woff"
            | "woff2"
            | "ttf"
            | "eot"
            | "map"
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

fn is_json_content(filename: &str, content_type: &str) -> bool {
    filename.to_ascii_lowercase().ends_with(".json") || content_type.contains("application/json")
}

fn wrap_json_as_esm(json_text: &str) -> Option<String> {
    let val: serde_json::Value = serde_json::from_str(json_text).ok()?;
    let trimmed = json_text.trim();
    let mut out = format!("const __potto_json = {trimmed};\nexport default __potto_json;\n");
    if let Some(obj) = val.as_object() {
        for key in obj.keys() {
            if is_safe_js_export_ident(key) {
                let kq = serde_json::to_string(key).unwrap_or_else(|_| format!("\"{key}\""));
                out.push_str(&format!("export const {key} = __potto_json[{kq}];\n"));
            }
        }
    }
    Some(out)
}

fn is_safe_js_export_ident(s: &str) -> bool {
    if matches!(
        s,
        "default"
            | "class"
            | "function"
            | "var"
            | "let"
            | "const"
            | "return"
            | "import"
            | "export"
            | "new"
            | "delete"
            | "in"
            | "instanceof"
            | "typeof"
            | "void"
            | "with"
            | "yield"
            | "await"
            | "break"
            | "case"
            | "catch"
            | "continue"
            | "debugger"
            | "do"
            | "else"
            | "finally"
            | "for"
            | "if"
            | "switch"
            | "this"
            | "throw"
            | "try"
            | "while"
            | "enum"
            | "null"
            | "true"
            | "false"
    ) {
        return false;
    }
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_' || first == '$')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

pub(super) fn build_http_client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(90))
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
        assert_eq!(
            split_pkg_spec("three@0.172.0"),
            ("three".into(), Some("0.172.0".into()))
        );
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
            Url::parse("https://esm.sh/scheduler@^0.25.0?target=es2022")
                .unwrap()
                .to_string(),
            "aaa-sched.mjs".into(),
        );
        map.insert(
            Url::parse("https://esm.sh/react-dom@19.0.0/es2022/client.mjs")
                .unwrap()
                .to_string(),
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
        let out = rewrite_css_assets(css, &base, &map, "https://esm.sh", &BTreeMap::new());
        assert!(out.contains("url(/__pkg__/abc-KaTeX_Main.woff2)"));

        // Verify bare scoped CSS `@import "@usememos/ui/styles.css"` resolves to registry root, NOT `dist/@usememos/...`
        let base_ui = Url::parse("https://esm.sh/@usememos/ui@26.12.2/dist/tailwind.css").unwrap();
        let mut deps = BTreeMap::new();
        deps.insert("@usememos/ui".into(), "26.12.2".into());
        assert_eq!(
            resolve_css_remote_url(&base_ui, "@usememos/ui/styles.css", "https://esm.sh", &deps),
            Some("https://esm.sh/@usememos/ui@26.12.2/styles.css".into())
        );

        // Verify @mantine/code-highlight externalizes @mantine/core so MantineProvider stays singleton
        let ext = externals_for_spec(
            "@mantine/code-highlight",
            &["react".into(), "react-dom".into(), "@mantine/core".into()],
        );
        assert!(ext.contains(&"@mantine/core".to_string()));
        assert!(
            !externals_for_spec("lodash-es", &["react".into(), "@mantine/core".into()])
                .contains(&"@mantine/core".to_string())
        );
    }

    #[test]
    fn on_demand_roots_skip_unused_monolithic_root_when_subpaths_imported() {
        let mut manifest: AppManifest =
            toml::from_str("id = \"dev.test.od\"\nname = \"OD\"\n[deps]\necharts = \"5.6.0\"\n")
                .unwrap();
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
        assert_eq!(
            charts.wanted.as_ref().unwrap(),
            &BTreeSet::from(["BarChart".into()])
        );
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

    #[test]
    fn generates_esm_sh_404_compat_fallbacks_for_gte_ranges_and_trailing_index() {
        let fb = esm_sh_404_compat_fallbacks(
            "https://esm.sh/date-fns@%3E=2.0.0/format/index?target=es2022",
        );
        assert_eq!(
            fb,
            vec![
                "https://esm.sh/date-fns@2/format/index?target=es2022".to_string(),
                "https://esm.sh/date-fns@%3E=2.0.0/format?target=es2022".to_string(),
            ]
        );
    }

    #[test]
    fn dedups_identical_mirrored_js_modules_and_rewrites_transitive_importers() {
        let mut js = HashMap::new();
        js.insert(
            "aaa-chart.mjs".into(),
            "export const REGISTRY = new Map();".into(),
        );
        js.insert(
            "zzz-chart.mjs".into(),
            "export const REGISTRY = new Map();".into(),
        );
        js.insert(
            "adapter.mjs".into(),
            "import { REGISTRY } from \"/__pkg__/zzz-chart.mjs\"; export default REGISTRY;".into(),
        );
        let mut url_to_local = HashMap::new();
        url_to_local.insert(
            "https://esm.sh/chart.js@4.6.3".into(),
            "aaa-chart.mjs".into(),
        );
        url_to_local.insert(
            "https://esm.sh/chart.js@^4.1.1".into(),
            "zzz-chart.mjs".into(),
        );

        let removed = dedup_identical_js_modules(&mut js, &mut url_to_local);
        assert!(removed.contains("zzz-chart.mjs"));
        assert!(!js.contains_key("zzz-chart.mjs"));
        assert_eq!(
            url_to_local["https://esm.sh/chart.js@^4.1.1"],
            "aaa-chart.mjs"
        );
        assert!(js["adapter.mjs"].contains("/__pkg__/aaa-chart.mjs"));
    }

    #[test]
    fn dedups_modules_ignoring_esm_sh_version_banner_and_resolves_npm_aliases() {
        let mut js = HashMap::new();
        js.insert(
            "aaa-time.mjs".into(),
            "/* esm.sh - javascript-time-ago@2.6.4 */\nexport const LOCALES = new Map();".into(),
        );
        js.insert(
            "zzz-time.mjs".into(),
            "/* esm.sh - javascript-time-ago@^2.3.7 */\nexport const LOCALES = new Map();".into(),
        );
        let mut url_to_local = HashMap::new();
        url_to_local.insert("u1".into(), "aaa-time.mjs".into());
        url_to_local.insert("u2".into(), "zzz-time.mjs".into());
        let removed = dedup_identical_js_modules(&mut js, &mut url_to_local);
        assert!(removed.contains("zzz-time.mjs"));
        assert_eq!(url_to_local["u2"], "aaa-time.mjs");

        assert_eq!(
            inject_version_into_spec("react-window-v2", "npm:react-window@^2.5.3"),
            "react-window@2.5.3"
        );
        assert_eq!(
            inject_version_into_spec("react-window-v2/dist/list", "npm:react-window@^2.5.3"),
            "react-window@2.5.3/dist/list"
        );

        let shim = build_pkg_css_shim_js("abc123-inter.css");
        assert!(shim.contains("new URL(\"./abc123-inter.css\", import.meta.url).href"));
        assert!(shim.contains("export default __href;"));
    }

    #[test]
    fn marks_implicit_react_subpaths_as_fallback_and_pins_same_scope_siblings() {
        let manifest: AppManifest = toml::from_str(
            r#"
id = "dev.test.r16"
name = "R16"
[deps]
react = "16.14.0"
react-dom = "16.14.0"
"@react-three/fiber" = "8.15.0"
"@react-three/drei" = "9.92.0"
"@react-three/cannon" = "6.6.0"
three = "0.160.0"
"#,
        )
        .unwrap();
        let scan = AppImportScan {
            has_jsx: true,
            ..Default::default()
        };
        let roots = build_on_demand_roots(&manifest, &scan);
        let rdc = roots.iter().find(|r| r.spec == "react-dom/client").unwrap();
        assert!(
            rdc.is_fallback_root,
            "implicit react-dom/client must be fallback root"
        );
        let jsx_rt = roots
            .iter()
            .find(|r| r.spec == "react/jsx-runtime")
            .unwrap();
        assert!(
            jsx_rt.is_fallback_root,
            "implicit react/jsx-runtime must be fallback root"
        );

        let exts = collect_externals(&manifest);
        let pins = collect_peer_pins(&manifest);
        let drei_ext = externals_for_spec("@react-three/drei", &exts);
        assert!(drei_ext.contains(&"@react-three/fiber".to_string()));
        assert!(drei_ext.contains(&"three".to_string()));
        let drei_pins = peer_pins_for_spec("@react-three/drei", &drei_ext, &pins);
        assert!(
            drei_pins
                .iter()
                .any(|(p, v)| p == "@react-three/cannon" && v == "6.6.0"),
            "expected same-scope sibling pin, got: {drei_pins:?}"
        );
    }

    #[test]
    fn resolves_package_json_exports_subpath_css_fallback() {
        let pkg = serde_json::json!({
            "name": "@excalidraw/excalidraw",
            "exports": {
                "./index.css": {
                    "development": "./dist/dev/index.css",
                    "production": "./dist/prod/index.css"
                },
                "./theme.css": "./dist/theme.css"
            }
        });
        assert_eq!(
            resolve_exports_subpath_from_pkg_json(&pkg, "index.css").as_deref(),
            Some("./dist/prod/index.css")
        );
        assert_eq!(
            resolve_exports_subpath_from_pkg_json(&pkg, "theme.css").as_deref(),
            Some("./dist/theme.css")
        );
        assert_eq!(
            append_no_bundle_query(
                "https://esm.sh/lucide-react@0.468.0?target=es2022&external=react"
            )
            .as_deref(),
            Some("https://esm.sh/lucide-react@0.468.0?target=es2022&external=react&bundle=false")
        );
        assert_eq!(
            append_no_bundle_query(
                "https://esm.sh/lucide-react@0.468.0/X-ZXJlYWN0/es2022/lucide-react.mjs"
            )
            .as_deref(),
            Some("https://esm.sh/lucide-react@0.468.0/X-ZXJlYWN0/es2022/lucide-react.nobundle.mjs")
        );
    }
}
