use crate::core::manifest::AppManifest;
use anyhow::{anyhow, bail, Context, Result};
use oxc_allocator::Allocator;
use oxc_ast::ast::{Expression, Statement};
use oxc_parser::Parser;
use oxc_span::SourceType;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use url::Url;

pub const LOCK_FILE: &str = "potto.lock";
pub const PKG_SUBDIR: &str = ".potto/pkg";
const MAX_MIRROR_MODULES: usize = 400;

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
    pub module_count: usize,
    pub total_bytes: usize,
}

pub fn compute_deps_digest(manifest: &AppManifest) -> String {
    let mut hasher = Sha256::new();
    hasher.update(manifest.effective_registry().as_bytes());
    hasher.update(b"\n");
    for (k, v) in &manifest.deps {
        hasher.update(k.as_bytes());
        hasher.update(b"=");
        hasher.update(v.as_bytes());
        hasher.update(b"\n");
    }
    hex::encode(hasher.finalize())
}

pub fn load_lock(app_dir: &Path) -> Option<PottoLock> {
    let raw = fs::read(app_dir.join(LOCK_FILE)).ok()?;
    serde_json::from_slice(&raw).ok()
}

pub fn is_lock_fresh(app_dir: &Path, manifest: &AppManifest) -> bool {
    if manifest.deps.is_empty() {
        return true;
    }
    let Some(lock) = load_lock(app_dir) else {
        return false;
    };
    if lock.deps_digest != compute_deps_digest(manifest) {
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
                module_count: 0,
                total_bytes: 0,
            },
        ));
    }
    if !force && is_lock_fresh(app_dir, manifest) {
        let lock = load_lock(app_dir).unwrap();
        let total_bytes: usize = lock.files.values().map(|f| f.bytes).sum();
        return Ok((
            Some(lock.clone()),
            SyncReport {
                synced: true,
                from_cache: true,
                duration_ms: started.elapsed().as_millis(),
                dep_count: manifest.deps.len(),
                module_count: lock.files.len(),
                total_bytes,
            },
        ));
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let lock = rt.block_on(mirror_all(app_dir, manifest))?;
    let total_bytes: usize = lock.files.values().map(|f| f.bytes).sum();
    Ok((
        Some(lock.clone()),
        SyncReport {
            synced: true,
            from_cache: false,
            duration_ms: started.elapsed().as_millis(),
            dep_count: manifest.deps.len(),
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

async fn mirror_all(app_dir: &Path, manifest: &AppManifest) -> Result<PottoLock> {
    let registry = manifest.effective_registry();
    let client = build_http_client()?;
    let pkg_dir = app_dir.join(PKG_SUBDIR);
    if pkg_dir.exists() {
        fs::remove_dir_all(&pkg_dir)?;
    }
    fs::create_dir_all(&pkg_dir)?;
    let global_cache = global_cache_dir();
    let _ = fs::create_dir_all(&global_cache);

    // Collect framework singletons to pass as `?external=...` so dependent libraries share 1 instance.
    let mut externals: Vec<&str> = Vec::new();
    if manifest.deps.contains_key("react") {
        externals.push("react");
    }
    if manifest.deps.contains_key("react-dom") {
        externals.push("react-dom");
    }
    if manifest.deps.contains_key("preact") {
        externals.push("preact");
    }

    // Expand root entries (user [deps] + automatic framework runtime subpaths).
    let mut roots: Vec<(String, String)> = Vec::new();
    for (spec, ver) in &manifest.deps {
        let is_core_ext = externals.contains(&spec.as_str());
        let ext_list: Vec<&str> = externals
            .iter()
            .copied()
            .filter(|e| *e != spec.as_str() && !(spec == "react-dom" && *e == "react-dom"))
            .collect();
        let url = build_esm_url(&registry, spec, ver, if is_core_ext && spec == "react" { &[] } else { &ext_list });
        roots.push((spec.clone(), url));

        if spec == "react" {
            roots.push(("react/jsx-runtime".into(), build_esm_url(&registry, "react/jsx-runtime", ver, &[])));
            roots.push(("react/jsx-dev-runtime".into(), build_esm_url(&registry, "react/jsx-dev-runtime", ver, &[])));
        } else if spec == "react-dom" {
            let ext = if manifest.deps.contains_key("react") { vec!["react"] } else { vec![] };
            roots.push(("react-dom/client".into(), build_esm_url(&registry, "react-dom/client", ver, &ext)));
        } else if spec == "preact" {
            roots.push(("preact/hooks".into(), build_esm_url(&registry, "preact/hooks", ver, &["preact"])));
            roots.push(("preact/jsx-runtime".into(), build_esm_url(&registry, "preact/jsx-runtime", ver, &["preact"])));
            roots.push(("preact/compat".into(), build_esm_url(&registry, "preact/compat", ver, &["preact"])));
        }
    }

    // BFS mirror: url -> local_filename
    let mut url_to_local: HashMap<String, String> = HashMap::new();
    let mut queue: VecDeque<String> = VecDeque::new();
    let mut raw_modules: HashMap<String, (Url, Vec<u8>, String)> = HashMap::new();
    let mut root_urls: Vec<(String, String)> = Vec::new();

    for (spec, url) in roots {
        let norm = Url::parse(&url).map(|u| u.to_string()).unwrap_or(url);
        if !url_to_local.contains_key(&norm) {
            queue.push_back(norm.clone());
        }
        root_urls.push((spec, norm));
    }

    while let Some(raw_url) = queue.pop_front() {
        let req_url = Url::parse(&raw_url).map(|u| u.to_string()).unwrap_or(raw_url);
        if url_to_local.contains_key(&req_url) {
            continue;
        }
        if raw_modules.len() >= MAX_MIRROR_MODULES {
            bail!("dependency graph exceeded {MAX_MIRROR_MODULES} mirrored modules");
        }
        let (final_url, bytes, content_type) = fetch_cached(&client, &global_cache, &req_url).await?;
        let local_name = local_filename_for(&final_url, &content_type);
        url_to_local.insert(req_url.clone(), local_name.clone());
        url_to_local.insert(final_url.as_str().to_string(), local_name.clone());

        if is_js_content(&local_name, &content_type) {
            if let Ok(text) = std::str::from_utf8(&bytes) {
                for (_, _, spec) in extract_js_specifiers(text) {
                    if let Some(child_url) = resolve_remote_spec(&final_url, &spec) {
                        if !url_to_local.contains_key(&child_url) {
                            queue.push_back(child_url);
                        }
                    }
                }
            }
        }
        raw_modules.insert(local_name, (final_url, bytes, content_type));
    }

    // Rewrite module specifiers locally and write `.potto/pkg/` + lock entries.
    let mut locked_files = BTreeMap::new();
    for (local_name, (final_url, bytes, content_type)) in raw_modules {
        let final_bytes = if is_js_content(&local_name, &content_type) {
            if let Ok(text) = std::str::from_utf8(&bytes) {
                rewrite_js_specifiers(text, &final_url, &url_to_local).into_bytes()
            } else {
                bytes
            }
        } else {
            bytes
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
        deps_digest: compute_deps_digest(manifest),
        imports,
        files: locked_files,
    };
    fs::write(app_dir.join(LOCK_FILE), serde_json::to_vec_pretty(&lock)?)?;
    Ok(lock)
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

fn build_esm_url(registry: &str, spec: &str, ver: &str, externals: &[&str]) -> String {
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

fn extract_js_specifiers(source: &str) -> Vec<(usize, usize, String)> {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, SourceType::mjs()).parse();
    let mut spans = Vec::new();
    for stmt in &parsed.program.body {
        match stmt {
            Statement::ImportDeclaration(decl) => {
                spans.push((decl.source.span.start as usize, decl.source.span.end as usize, decl.source.value.to_string()));
            }
            Statement::ExportNamedDeclaration(decl) => {
                if let Some(ref src) = decl.source {
                    spans.push((src.span.start as usize, src.span.end as usize, src.value.to_string()));
                }
            }
            Statement::ExportAllDeclaration(decl) => {
                spans.push((decl.source.span.start as usize, decl.source.span.end as usize, decl.source.value.to_string()));
            }
            Statement::ExpressionStatement(expr_stmt) => {
                if let Expression::ImportExpression(imp) = &expr_stmt.expression {
                    if let Expression::StringLiteral(lit) = &imp.source {
                        spans.push((lit.span.start as usize, lit.span.end as usize, lit.value.to_string()));
                    }
                }
            }
            _ => {}
        }
    }
    spans
}

fn resolve_remote_spec(base: &Url, spec: &str) -> Option<String> {
    if spec.starts_with('/') || spec.starts_with("./") || spec.starts_with("../") {
        base.join(spec).ok().map(|u| u.to_string())
    } else if spec.starts_with("http://") || spec.starts_with("https://") {
        Some(spec.to_string())
    } else {
        None // Bare specifier (e.g. "react") stays bare for Import Map singleton resolution!
    }
}

fn rewrite_js_specifiers(source: &str, base: &Url, map: &HashMap<String, String>) -> String {
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    for (start, end, spec) in extract_js_specifiers(source) {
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

fn local_filename_for(url: &Url, content_type: &str) -> String {
    let hash = hex::encode(Sha256::digest(url.as_str().as_bytes()));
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
        "mjs" | "js" | "css" | "wasm" | "json" | "svg" | "png" | "jpg" | "webp" | "woff" | "woff2" | "ttf" | "map"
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
}
