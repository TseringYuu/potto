//! Downloads from the ESM registry, by way of a cache that all projects share.

use super::PottoLock;
use crate::core::import_scan::extract_all_js_specifiers;
use crate::core::manifest::AppManifest;
use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;
use url::Url;

/// The URL a file comes from, its content and type, and whether it was in the cache.
pub(super) type Fetched = (Url, Vec<u8>, String, bool);
type Downloaded = (Url, Vec<u8>, String);

pub(super) struct Fetcher {
    client: reqwest::Client,
    cache_dir: PathBuf,
    use_cache: bool,
    registry: String,
    fallback_registry: Option<String>,
    registry_is_down: AtomicBool,
    /// The versions that URLs with a version range led to when `potto.lock` was written.
    locked: BTreeMap<String, String>,
    /// The same by package, as far as it can be told from a lock that does not list them.
    locked_packages: HashMap<String, String>,
    /// What such URLs led to this time.
    resolved: Mutex<BTreeMap<String, String>>,
}

impl Fetcher {
    pub fn new(manifest: &AppManifest, use_cache: bool) -> Result<Self> {
        let cache_dir = global_cache_dir();
        let _ = fs::create_dir_all(&cache_dir);
        Ok(Self::from_parts(
            build_http_client()?,
            cache_dir,
            use_cache && !env_flag_enabled("POTTO_NO_CACHE"),
            manifest.effective_registry(),
            manifest.effective_fallback_registry(),
        ))
    }

    pub fn from_parts(
        client: reqwest::Client,
        cache_dir: PathBuf,
        use_cache: bool,
        registry: String,
        fallback_registry: Option<String>,
    ) -> Self {
        Self {
            client,
            cache_dir,
            use_cache,
            registry,
            fallback_registry,
            registry_is_down: AtomicBool::new(false),
            locked: BTreeMap::new(),
            locked_packages: HashMap::new(),
            resolved: Mutex::default(),
        }
    }

    /// Makes version ranges lead to what they led to for `lock`.
    pub fn keep_versions_of(&mut self, lock: &PottoLock, same_deps: bool) {
        if let Some(resolved) = &lock.resolved {
            self.locked = resolved.clone();
        } else if same_deps {
            // Whatever a range led to is somewhere in the lock. That is clear as long as there is
            // only one version of the package.
            let mut versions: HashMap<&str, Option<&str>> = HashMap::new();
            for file in lock.files.values() {
                let Some(found) = PackageUrl::parse(&file.url).filter(PackageUrl::is_exact) else {
                    continue;
                };
                versions
                    .entry(found.package)
                    .and_modify(|version| *version = version.filter(|v| *v == found.version))
                    .or_insert(Some(found.version));
            }
            self.locked_packages = versions
                .into_iter()
                .filter_map(|(package, version)| Some((package.into(), version?.into())))
                .collect();
        }
    }

    /// The versions behind the URLs with a version range, for `potto.lock`.
    pub fn resolved(&self) -> BTreeMap<String, String> {
        self.resolved.lock().unwrap().clone()
    }

    pub async fn fetch(&self, url: &str) -> Result<Fetched> {
        let found = self.fetch_cached(url).await?;
        let Some(requested) = PackageUrl::parse(url).filter(|requested| !requested.is_exact())
        else {
            return Ok(found);
        };
        let Some(version) = version_behind(requested.package, &found) else {
            return Ok(found);
        };
        let locked = self
            .locked
            .get(url)
            .or_else(|| self.locked_packages.get(requested.package))
            .filter(|locked| **locked != version);
        let Some(locked) = locked else {
            self.resolved.lock().unwrap().insert(url.into(), version);
            return Ok(found);
        };

        // There is a newer version since.
        let exact = requested.with_version(locked);
        let (exact_url, bytes, content_type, from_cache) =
            self.fetch_cached(&exact).await.with_context(|| {
                format!(
                    "potto.lock has {}@{locked}; `potto sync --force` updates it",
                    requested.package
                )
            })?;
        // A module that forwards to the version is known by the URL with the range. For other files
        // the registry redirects to the exact one.
        let forwards = PackageUrl::parse(found.0.as_str()).is_some_and(|url| !url.is_exact());
        let final_url = if forwards { found.0 } else { exact_url };
        self.resolved
            .lock()
            .unwrap()
            .insert(url.into(), locked.clone());
        Ok((final_url, bytes, content_type, from_cache))
    }

    async fn fetch_cached(&self, url: &str) -> Result<Fetched> {
        let key = hex::encode(Sha256::digest(url.as_bytes()));
        let meta_path = self.cache_dir.join(format!("{key}.meta.json"));
        let body_path = self.cache_dir.join(format!("{key}.body"));
        if self.use_cache {
            if let Some((final_url, bytes, content_type)) = read_cache(&meta_path, &body_path) {
                return Ok((self.by_registry(final_url), bytes, content_type, true));
            }
        }

        let (final_url, bytes, content_type) = self.download(url).await?;
        let final_url = self.by_registry(final_url);
        let meta = serde_json::json!({
            "final_url": final_url.as_str(),
            "content_type": content_type,
        });
        let nonce = format!("{}-{}", std::process::id(), uuid::Uuid::new_v4().simple());
        let tmp_body = self.cache_dir.join(format!("{key}.{nonce}.body.tmp"));
        let tmp_meta = self.cache_dir.join(format!("{key}.{nonce}.meta.tmp"));
        if fs::write(&tmp_body, &bytes).is_ok() {
            let _ = fs::rename(&tmp_body, &body_path);
        }
        if fs::write(&tmp_meta, serde_json::to_vec(&meta).unwrap_or_default()).is_ok() {
            let _ = fs::rename(&tmp_meta, &meta_path);
        }
        Ok((final_url, bytes, content_type, false))
    }

    /// The names of files and the lock are the same, whichever registry a file came from.
    fn by_registry(&self, url: Url) -> Url {
        self.fallback_registry
            .as_ref()
            .and_then(|fallback| url.as_str().strip_prefix(fallback.as_str()))
            .filter(|rest| rest.starts_with('/'))
            .and_then(|rest| Url::parse(&format!("{}{rest}", self.registry)).ok())
            .unwrap_or(url)
    }

    async fn download(&self, url: &str) -> Result<Downloaded> {
        let fallback_url =
            rewrite_to_fallback_registry(url, &self.registry, self.fallback_registry.as_deref());
        if let (Some(url), true) = (&fallback_url, self.registry_is_down.load(Ordering::Relaxed)) {
            return self.download_from(url).await;
        }
        let error = match self.download_from(url).await {
            Ok(found) => return Ok(found),
            Err(error) => error,
        };
        let Some(fallback_url) = fallback_url else {
            return Err(error);
        };
        let found = self.download_from(&fallback_url).await.with_context(|| {
            format!("primary fetch failed ({error}); fallback {fallback_url} also failed")
        })?;
        // Without this, every file would wait for the timeouts of a registry that is out of reach.
        let message = error.to_string();
        let refused = message.starts_with("HTTP 4")
            && !["HTTP 408", "HTTP 429"]
                .iter()
                .any(|m| message.starts_with(m));
        if !refused {
            self.registry_is_down.store(true, Ordering::Relaxed);
        }
        Ok(found)
    }

    /// Downloads a file, under another name if there is none with this one.
    async fn download_from(&self, url: &str) -> Result<Downloaded> {
        let error = match fetch_with_retry(&self.client, url).await {
            Ok(found) => return Ok(found),
            Err(error) => error,
        };
        if error.to_string().contains("HTTP 404") {
            for compat_url in esm_sh_404_compat_fallbacks(url) {
                if let Ok(found) = fetch_with_retry(&self.client, &compat_url).await {
                    return Ok(found);
                }
            }
            if let Some(exports_url) = resolve_pkg_exports_404_fallback(&self.client, url).await {
                if let Ok(found) = fetch_with_retry(&self.client, &exports_url).await {
                    return Ok(found);
                }
            }
        }
        Err(error)
    }
}

/// The parts of a URL like `https://esm.sh/@scope/name@^1.2.0/sub?target=es2022`.
struct PackageUrl<'a> {
    before: &'a str,
    package: &'a str,
    /// Empty if the URL does not have one.
    version: &'a str,
    after: &'a str,
}

impl<'a> PackageUrl<'a> {
    fn parse(url: &'a str) -> Option<Self> {
        let host = url.find("://")? + 3;
        let start = host + url[host..].find('/')? + 1;
        let (before, rest) = url.split_at(start);
        let end = |text: &str, chars: &[char]| text.find(chars).unwrap_or(text.len());
        let scope = if rest.starts_with('@') {
            rest.find('/')? + 1
        } else {
            0
        };
        let name = scope + end(&rest[scope..], &['@', '/', '?']);
        let (package, rest) = rest.split_at(name);
        let (version, after) = match rest.strip_prefix('@') {
            Some(rest) => rest.split_at(end(rest, &['/', '?'])),
            None => ("", rest),
        };
        (!package.is_empty()).then_some(Self {
            before,
            package,
            version,
            after,
        })
    }

    /// Whether the URL is for one version, like `1.2.3` or `1.2.3-beta.1`, that does not change.
    fn is_exact(&self) -> bool {
        let numbers = self.version.split(['-', '+']).next().unwrap_or_default();
        let is_number = |n: &str| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit());
        numbers.split('.').count() == 3 && numbers.split('.').all(is_number)
    }

    fn with_version(&self, version: &str) -> String {
        format!("{}{}@{version}{}", self.before, self.package, self.after)
    }
}

/// The exact version that a URL with a version range led to.
fn version_behind(package: &str, (url, bytes, ..): &Fetched) -> Option<String> {
    let exact_version_in = |url: &str| {
        PackageUrl::parse(url)
            .filter(|found| found.package == package && found.is_exact())
            .map(|found| found.version.to_string())
    };
    if let Some(version) = exact_version_in(url.as_str()) {
        return Some(version);
    }
    // Modules start with `/* esm.sh - react@19.0.0 */` and forward to `/react@19.0.0/…`.
    let text = std::str::from_utf8(bytes).ok()?;
    if let Some(banner) = text.trim_start().strip_prefix("/* esm.sh - ") {
        let end = banner.find([' ', '*']).unwrap_or(banner.len());
        if let Some(version) = exact_version_in(&format!("https://esm.sh/{}", &banner[..end])) {
            return Some(version);
        }
    }
    extract_all_js_specifiers(text)
        .into_iter()
        .filter(|(_, _, specifier)| specifier.starts_with('/'))
        .find_map(|(_, _, specifier)| exact_version_in(url.join(&specifier).ok()?.as_str()))
}

fn read_cache(meta_path: &Path, body_path: &Path) -> Option<Downloaded> {
    let meta: serde_json::Value = serde_json::from_slice(&fs::read(meta_path).ok()?).ok()?;
    let final_url = Url::parse(meta.get("final_url")?.as_str()?).ok()?;
    let content_type = meta.get("content_type")?.as_str()?.to_string();
    let body = fs::read(body_path).ok().filter(|body| !body.is_empty())?;
    Some((final_url, body, content_type))
}

async fn fetch_with_retry(client: &reqwest::Client, url: &str) -> Result<(Url, Vec<u8>, String)> {
    const MAX_ATTEMPTS: usize = 5;
    const FIRST_DELAY_MS: u64 = if cfg!(test) { 1 } else { 250 };
    let mut last_err: Option<anyhow::Error> = None;
    for attempt in 0..MAX_ATTEMPTS {
        if attempt > 0 {
            let backoff_ms = FIRST_DELAY_MS * (1u64 << (attempt - 1));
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
    fn finds_the_version_in_a_url_and_behind_it() {
        for (url, package, version, exact) in [
            (
                "https://esm.sh/react@19.0.0?target=es2022",
                "react",
                "19.0.0",
                true,
            ),
            (
                "https://esm.sh/@a/b@1.2.3-beta.1/sub/x.css",
                "@a/b",
                "1.2.3-beta.1",
                true,
            ),
            (
                "https://esm.sh/@a/b@%5E1.2.3/x.css",
                "@a/b",
                "%5E1.2.3",
                false,
            ),
            (
                "https://esm.sh/date-fns@2/format?target=es2022",
                "date-fns",
                "2",
                false,
            ),
            (
                "https://esm.sh/react/jsx-runtime?target=es2022",
                "react",
                "",
                false,
            ),
            ("https://esm.sh/react?deps=x@1.0.0/y", "react", "", false),
        ] {
            let found = PackageUrl::parse(url).unwrap();
            assert_eq!((found.package, found.version), (package, version), "{url}");
            assert_eq!(found.is_exact(), exact, "{url}");
        }
        let versioned = |url: &str| PackageUrl::parse(url).unwrap().with_version("2.0.0");
        assert_eq!(
            versioned("https://esm.sh/@a/b?x=1"),
            "https://esm.sh/@a/b@2.0.0?x=1"
        );
        assert_eq!(
            versioned("https://esm.sh/a@%5E1.0.0/b"),
            "https://esm.sh/a@2.0.0/b"
        );

        let behind = |package: &str, url: &str, body: &str| {
            let url = Url::parse(url).unwrap();
            version_behind(package, &(url, body.into(), String::new(), false))
        };
        let url = "https://esm.sh/react@^19?target=es2022";
        for (body, version) in [
            ("/* esm.sh - react@19.3.1 */\nexport * from \"/x@1.0.0/x.mjs\";", Some("19.3.1")),
            ("/* esm.sh - react@19.3.1/jsx-runtime */", Some("19.3.1")),
            // The banner of older builds has the range.
            (
                "/* esm.sh - react@^19 */\nimport \"/preact@10.0.0/p.mjs\";export * from \"/react@19.2.0/es2022/react.mjs\";",
                Some("19.2.0"),
            ),
            ("export default \"/react@19.2.0/\";", None),
        ] {
            assert_eq!(behind("react", url, body).as_deref(), version, "{body}");
        }
        assert_eq!(
            behind("a", "https://esm.sh/a@1.0.4/x.css", "").as_deref(),
            Some("1.0.4")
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
    }
}
