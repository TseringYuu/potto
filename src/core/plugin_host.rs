//! Decentralized `potto plugin` host & registry runner (`#[cfg(feature = "dev-cli")]`).
//!
//! Keeps `potto-runtime` at 0 bytes overhead while letting apps opt into zero-Node
//! companion precompilers (`tailwind`, `sass`, `vue`, or third-party `potto-plugin-<name>`)
//! via `app.toml [plugins]` and a static verifiable `plugins.json` store index.

use crate::core::manifest::AppManifest;
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const EMBEDDED_PLUGINS_JSON: &str = include_str!("../../registry/plugins.json");
pub const DEFAULT_PLUGIN_REGISTRY_URL: &str = "https://potto.aiware.store/plugins.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginRegistryIndex {
    pub schema: u32,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub registry_url: String,
    #[serde(default)]
    pub plugins: Vec<RegistryPluginEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegistryPluginEntry {
    pub name: String,
    pub binary: String,
    #[serde(default)]
    pub alt_binaries: Vec<String>,
    pub version: String,
    #[serde(default = "default_native")]
    pub format: String,
    #[serde(default)]
    pub official: bool,
    #[serde(default)]
    pub hooks: Vec<String>,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub repo: String,
    #[serde(default)]
    pub skill_hint: String,
    #[serde(default)]
    pub triggers: Vec<String>,
    #[serde(default)]
    pub artifacts: BTreeMap<String, RegistryArtifact>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegistryArtifact {
    pub url: String,
    #[serde(default)]
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginManifest {
    #[serde(default = "default_one")]
    pub schema: u32,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub hooks: Vec<String>,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub skill_hint: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PluginRunReport {
    pub plugin: String,
    pub hook: String,
    pub binary: String,
    pub ok: bool,
    pub duration_ms: u128,
    pub generated_files: Vec<String>,
    pub output: Value,
}

fn default_native() -> String {
    "native".into()
}
fn default_one() -> u32 {
    1
}

/// Canonical user plugin installation root: `~/.potto/plugins` (or `$POTTO_PLUGINS_DIR`).
pub fn plugins_root_dir() -> PathBuf {
    if let Ok(custom) = std::env::var("POTTO_PLUGINS_DIR") {
        let t = custom.trim();
        if !t.is_empty() {
            return PathBuf::from(t);
        }
    }
    dirs::home_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join(".potto")
        .join("plugins")
}

/// Loads the plugin store index: tries `POTTO_PLUGIN_REGISTRY` (local file path or HTTP URL)
/// if set, otherwise parses the embedded official `registry/plugins.json` offline (zero latency).
pub fn load_registry_index(fetch_remote: bool) -> Result<PluginRegistryIndex> {
    if let Ok(custom) = std::env::var("POTTO_PLUGIN_REGISTRY") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            let p = Path::new(trimmed);
            if p.is_file() {
                let raw = fs::read_to_string(p)?;
                return Ok(serde_json::from_str(&raw)?);
            }
            if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                if let Ok(idx) = fetch_remote_registry(trimmed) {
                    return Ok(idx);
                }
            }
        }
    }
    if fetch_remote {
        if let Ok(idx) = fetch_remote_registry(DEFAULT_PLUGIN_REGISTRY_URL) {
            return Ok(idx);
        }
    }
    Ok(serde_json::from_str(EMBEDDED_PLUGINS_JSON)?)
}

fn fetch_remote_registry(url: &str) -> Result<PluginRegistryIndex> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(4))
        .timeout(Duration::from_secs(6))
        .user_agent(concat!("potto/", env!("CARGO_PKG_VERSION")))
        .build()?;
    let text = rt.block_on(async {
        let resp = client.get(url).send().await?;
        if !resp.status().is_success() {
            bail!("HTTP {}", resp.status());
        }
        Ok::<String, anyhow::Error>(resp.text().await?)
    })?;
    Ok(serde_json::from_str(&text)?)
}

/// Resolves an installed plugin binary by short name (e.g. `tailwind`, `sass`, `vue`) across:
/// 1. `~/.potto/plugins/<name>/`
/// 2. Sibling directory next to `potto` executable (`~/.local/bin/`)
/// 3. System `PATH`
pub fn resolve_plugin_binary(name: &str) -> Option<PathBuf> {
    let clean = sanitize_plugin_name(name)?;
    let candidates = candidate_binary_names(&clean);
    let ext = if cfg!(windows) { ".exe" } else { "" };

    // 1. Installed under ~/.potto/plugins/<name>/
    let plugin_dir = plugins_root_dir().join(&clean);
    for base in &candidates {
        let p = plugin_dir.join(format!("{base}{ext}"));
        if p.is_file() {
            return Some(p);
        }
    }

    // 2. Sibling next to current `potto` binary
    if let Ok(cur) = std::env::current_exe() {
        if let Some(dir) = cur.parent() {
            for base in &candidates {
                let p = dir.join(format!("{base}{ext}"));
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }

    // 3. System PATH
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            for base in &candidates {
                let p = dir.join(format!("{base}{ext}"));
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    None
}

fn resolve_sibling_plugin_binary(clean: &str) -> Option<PathBuf> {
    let candidates = candidate_binary_names(clean);
    let ext = if cfg!(windows) { ".exe" } else { "" };
    if let Ok(cur) = std::env::current_exe() {
        if let Some(dir) = cur.parent() {
            for base in &candidates {
                let p = dir.join(format!("{base}{ext}"));
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    None
}

fn candidate_binary_names(clean_name: &str) -> Vec<String> {
    let mut out = Vec::new();
    if clean_name == "tailwind" {
        out.push("potto-tailwind".to_string());
        out.push("potto-plugin-tailwind".to_string());
    } else {
        out.push(format!("potto-plugin-{clean_name}"));
        out.push(format!("potto-{clean_name}"));
    }
    out
}

pub fn sanitize_plugin_name(raw: &str) -> Option<String> {
    let t = raw.trim().to_ascii_lowercase();
    let stripped = t
        .strip_prefix("potto-plugin-")
        .or_else(|| t.strip_prefix("potto-"))
        .unwrap_or(&t);
    if !stripped.is_empty()
        && stripped.len() <= 48
        && stripped
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        Some(stripped.to_string())
    } else {
        None
    }
}

/// Probes a plugin binary via `--plugin-manifest` to obtain its self-declared schema/hooks.
pub fn probe_plugin_manifest(bin: &Path) -> Option<PluginManifest> {
    let out = Command::new(bin).arg("--plugin-manifest").output().ok()?;
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice::<PluginManifest>(&out.stdout).ok()
}

/// Runs all enabled `precompile` plugins declared in `app.toml [plugins]` (plus legacy
/// `[build] tailwind = true`) in deterministic order: `vue` -> `svelte` -> `mdx` -> `sass` -> others -> `tailwind`.
pub fn run_precompile_plugins(
    app_dir: &Path,
    manifest: &AppManifest,
    mode: &str,
) -> Result<Vec<PluginRunReport>> {
    let mut active: BTreeMap<String, Value> = BTreeMap::new();

    if manifest.build.tailwind {
        let mut cfg = serde_json::Map::new();
        if let Some(ref e) = manifest.build.tailwind_entry {
            cfg.insert("entry".into(), Value::String(e.clone()));
        }
        if let Some(ref o) = manifest.build.tailwind_out {
            cfg.insert("out".into(), Value::String(o.clone()));
        }
        cfg.insert("rewrite_entry".into(), Value::Bool(true));
        active.insert("tailwind".into(), Value::Object(cfg));
    }

    for (name, entry) in &manifest.plugins {
        if !entry.is_enabled() {
            continue;
        }
        let Some(clean) = sanitize_plugin_name(name) else {
            bail!("invalid plugin name '{name}' in app.toml [plugins]");
        };
        let mut cfg_val = entry.config_json();
        if clean == "tailwind" {
            if let Some(obj) = cfg_val.as_object_mut() {
                if !obj.contains_key("entry") {
                    if let Some(ref e) = manifest.build.tailwind_entry {
                        obj.insert("entry".into(), Value::String(e.clone()));
                    }
                }
                if !obj.contains_key("out") {
                    if let Some(ref o) = manifest.build.tailwind_out {
                        obj.insert("out".into(), Value::String(o.clone()));
                    }
                }
                obj.entry("rewrite_entry".to_string())
                    .or_insert(Value::Bool(true));
            }
        }
        active.insert(clean, cfg_val);
    }

    if active.is_empty() {
        return Ok(Vec::new());
    }

    // Run SFC precompilers (`vue`, `svelte`, `mdx`) before `sass` (so `<style lang="scss">`
    // extracted by SFC plugins gets compiled too), and run utility CSS scanners (`tailwind`) last
    // so all generated `.css` / `.vue.ts` files are visible to Tailwind and OXC!
    let mut ordered: Vec<(String, Value)> = Vec::new();
    for priority in ["vue", "svelte", "mdx", "sass"] {
        if let Some(cfg) = active.remove(priority) {
            ordered.push((priority.to_string(), cfg));
        }
    }
    let tailwind_cfg = active.remove("tailwind");
    for (k, v) in active {
        ordered.push((k, v));
    }
    if let Some(tw) = tailwind_cfg {
        ordered.push(("tailwind".to_string(), tw));
    }

    let mut reports = Vec::new();
    for (plugin_name, cfg) in ordered {
        let rep = invoke_plugin_hook(&plugin_name, "precompile", app_dir, mode, &cfg)?;
        reports.push(rep);
    }
    Ok(reports)
}

pub fn invoke_plugin_hook(
    plugin_name: &str,
    hook: &str,
    app_dir: &Path,
    mode: &str,
    config: &Value,
) -> Result<PluginRunReport> {
    let started = Instant::now();
    let bin = resolve_plugin_binary(plugin_name).ok_or_else(|| {
        anyhow!(
            "Plugin '{plugin_name}' is declared in app.toml [plugins], but its binary is not installed. Run `potto plugin install {plugin_name}` to install it."
        )
    })?;

    let payload = json!({
        "schema": 1,
        "hook": hook,
        "mode": mode,
        "app_dir": app_dir.to_string_lossy(),
        "config": config,
    });

    let mut child = Command::new(&bin)
        .arg("--plugin-run")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to launch plugin '{}' ({})", plugin_name, bin.display()))?;

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(payload.to_string().as_bytes());
    }
    let out = child
        .wait_with_output()
        .with_context(|| format!("plugin '{plugin_name}' failed while executing"))?;

    let stdout_str = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let stderr_str = String::from_utf8_lossy(&out.stderr).trim().to_string();
    let parsed: Value = serde_json::from_str(&stdout_str).unwrap_or_else(|_| {
        json!({
            "ok": out.status.success(),
            "stdout": stdout_str,
            "stderr": stderr_str,
        })
    });

    let ok = out.status.success() && parsed.get("ok").and_then(Value::as_bool).unwrap_or(true);
    if !ok {
        let err_msg = parsed
            .get("error")
            .and_then(Value::as_str)
            .map(String::from)
            .unwrap_or_else(|| {
                if !stderr_str.is_empty() {
                    stderr_str.clone()
                } else {
                    stdout_str.clone()
                }
            });
        bail!("plugin '{plugin_name}' ({hook}) failed: {err_msg}");
    }

    let generated_files = parsed
        .get("generated_files")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();

    Ok(PluginRunReport {
        plugin: plugin_name.to_string(),
        hook: hook.to_string(),
        binary: bin.to_string_lossy().into_owned(),
        ok: true,
        duration_ms: started.elapsed().as_millis(),
        generated_files,
        output: parsed,
    })
}

/// Checks whether a given plugin is enabled in `manifest` (either `[plugins]` or legacy `[build]`).
pub fn is_plugin_enabled(manifest: &AppManifest, name: &str) -> bool {
    if name == "tailwind" && manifest.build.tailwind {
        return true;
    }
    manifest
        .plugins
        .iter()
        .any(|(k, v)| sanitize_plugin_name(k).as_deref() == Some(name) && v.is_enabled())
}

/// Installs a plugin from:
/// - a local binary file path (`/path/to/potto-plugin-foo`),
/// - an already-built sibling binary next to `potto` (e.g. from `install.sh --from-source`), or
/// - an official registry `plugins.json` artifact URL with optional SHA256 verification.
pub fn install_plugin(target: &str, save_to_app: Option<&Path>) -> Result<Value> {
    let target_path = Path::new(target);
    let root = plugins_root_dir();
    fs::create_dir_all(&root)?;

    // Case 1: Local executable file install
    if target_path.is_file() {
        let manifest = probe_plugin_manifest(target_path);
        let inferred_name = manifest
            .as_ref()
            .map(|m| m.name.clone())
            .or_else(|| {
                target_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .and_then(sanitize_plugin_name)
            })
            .ok_or_else(|| anyhow!("could not determine plugin name from {}", target_path.display()))?;
        let dest_dir = root.join(&inferred_name);
        fs::create_dir_all(&dest_dir)?;
        let bin_name = target_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("plugin");
        let dest_bin = dest_dir.join(bin_name);
        fs::copy(target_path, &dest_bin)?;
        make_executable(&dest_bin);
        let version = manifest
            .as_ref()
            .map(|m| m.version.clone())
            .unwrap_or_else(|| "0.1.0".into());
        if let Some(app_dir) = save_to_app {
            save_plugin_to_app_toml(app_dir, &inferred_name, &version)?;
        }
        return Ok(json!({
            "ok": true,
            "name": inferred_name,
            "version": version,
            "source": "local",
            "installed_path": dest_bin.to_string_lossy(),
            "manifest": manifest,
        }));
    }

    // Case 2: Registry lookup by name (or github:owner/repo)
    let clean = sanitize_plugin_name(target)
        .ok_or_else(|| anyhow!("invalid plugin spec '{target}'"))?;
    let index = load_registry_index(false)?;
    let reg_entry = index.plugins.iter().find(|p| p.name == clean).cloned();

    // Fast path: if matching binary exists next to `potto` (source build / full bundle),
    // install/upgrade directly into `~/.potto/plugins/<name>/` with zero network latency.
    if let Some(existing) = resolve_sibling_plugin_binary(&clean) {
        let dest_dir = root.join(&clean);
        fs::create_dir_all(&dest_dir)?;
        let bin_name = existing
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&clean);
        let dest_bin = dest_dir.join(bin_name);
        if existing != dest_bin {
            fs::copy(&existing, &dest_bin)?;
            make_executable(&dest_bin);
        }
        let probed = probe_plugin_manifest(&dest_bin);
        let version = probed
            .as_ref()
            .map(|m| m.version.clone())
            .or_else(|| reg_entry.as_ref().map(|r| r.version.clone()))
            .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
        if let Some(app_dir) = save_to_app {
            save_plugin_to_app_toml(app_dir, &clean, &version)?;
        }
        return Ok(json!({
            "ok": true,
            "name": clean,
            "version": version,
            "source": "local-bundle",
            "installed_path": dest_bin.to_string_lossy(),
            "manifest": probed,
        }));
    }

    // Remote download from registry artifact
    let Some(entry) = reg_entry else {
        bail!("plugin '{target}' not found in registry (run `potto plugin search` to list available plugins, or pass a local binary path)");
    };
    let platform = current_platform_key();
    let artifact = entry.artifacts.get(platform).ok_or_else(|| {
        anyhow!("plugin '{}' has no prebuilt artifact for platform '{}'", entry.name, platform)
    })?;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(90))
        .user_agent(concat!("potto/", env!("CARGO_PKG_VERSION")))
        .build()?;
    let bytes = rt.block_on(async {
        let resp = client.get(&artifact.url).send().await?;
        if !resp.status().is_success() {
            bail!("HTTP {} downloading plugin artifact {}", resp.status(), artifact.url);
        }
        Ok::<Vec<u8>, anyhow::Error>(resp.bytes().await?.to_vec())
    })?;

    let actual_sha = hex::encode(Sha256::digest(&bytes));
    if !artifact.sha256.is_empty() && !artifact.sha256.eq_ignore_ascii_case(&actual_sha) {
        bail!(
            "SHA256 mismatch for plugin '{}': expected {}, got {}",
            entry.name,
            artifact.sha256,
            actual_sha
        );
    }

    let dest_dir = root.join(&entry.name);
    fs::create_dir_all(&dest_dir)?;
    let bin_name = if cfg!(windows) {
        format!("{}.exe", entry.binary)
    } else {
        entry.binary.clone()
    };
    let dest_bin = dest_dir.join(&bin_name);
    if artifact.url.ends_with(".tar.gz") || artifact.url.ends_with(".tgz") {
        let tmp = dest_dir.join("download.tar.gz");
        fs::write(&tmp, &bytes)?;
        let st = Command::new("tar")
            .args(["-xzf"])
            .arg(&tmp)
            .arg("-C")
            .arg(&dest_dir)
            .status()?;
        let _ = fs::remove_file(&tmp);
        if !st.success() {
            bail!("failed extracting {}", artifact.url);
        }
    } else {
        fs::write(&dest_bin, &bytes)?;
    }
    make_executable(&dest_bin);
    let probed = probe_plugin_manifest(&dest_bin);
    if let Some(app_dir) = save_to_app {
        save_plugin_to_app_toml(app_dir, &entry.name, &entry.version)?;
    }
    Ok(json!({
        "ok": true,
        "name": entry.name,
        "version": entry.version,
        "source": artifact.url,
        "sha256": actual_sha,
        "installed_path": dest_bin.to_string_lossy(),
        "manifest": probed,
    }))
}

pub fn save_plugin_to_app_toml(app_dir: &Path, name: &str, version: &str) -> Result<()> {
    let manifest_path = app_dir.join("app.toml");
    let raw = fs::read_to_string(&manifest_path)
        .with_context(|| format!("failed to read {}", manifest_path.display()))?;
    let mut doc: toml::Value = toml::from_str(&raw)?;
    let table = doc
        .as_table_mut()
        .ok_or_else(|| anyhow!("app.toml root must be a table"))?;
    let plugins_val = table
        .entry("plugins")
        .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
    let plugins_tbl = plugins_val
        .as_table_mut()
        .ok_or_else(|| anyhow!("[plugins] in app.toml must be a table"))?;
    plugins_tbl.insert(name.to_string(), toml::Value::String(format!("^{version}")));
    fs::write(&manifest_path, toml::to_string_pretty(&doc)?)?;
    Ok(())
}

pub fn remove_plugin(name: &str) -> Result<bool> {
    let clean = sanitize_plugin_name(name).ok_or_else(|| anyhow!("invalid plugin name '{name}'"))?;
    let dir = plugins_root_dir().join(&clean);
    if dir.exists() {
        fs::remove_dir_all(&dir)?;
        Ok(true)
    } else {
        Ok(false)
    }
}

pub fn list_installed_plugins() -> Vec<Value> {
    let mut found: BTreeMap<String, PathBuf> = BTreeMap::new();
    let root = plugins_root_dir();
    if let Ok(rd) = fs::read_dir(&root) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() {
                let name = entry.file_name().to_string_lossy().to_string();
                if let Some(bin) = resolve_plugin_binary(&name) {
                    found.insert(name, bin);
                }
            }
        }
    }
    // Also detect official bundled plugins installed alongside `potto`
    for official in ["tailwind", "sass", "vue"] {
        if !found.contains_key(official) {
            if let Some(bin) = resolve_plugin_binary(official) {
                found.insert(official.to_string(), bin);
            }
        }
    }
    found
        .into_iter()
        .map(|(name, bin)| {
            let manifest = probe_plugin_manifest(&bin);
            json!({
                "name": name,
                "binary": bin.to_string_lossy(),
                "version": manifest.as_ref().map(|m| m.version.as_str()).unwrap_or("unknown"),
                "hooks": manifest.as_ref().map(|m| m.hooks.clone()).unwrap_or_default(),
                "description": manifest.as_ref().map(|m| m.description.as_str()).unwrap_or(""),
                "skill_hint": manifest.as_ref().map(|m| m.skill_hint.as_str()).unwrap_or(""),
            })
        })
        .collect()
}

fn current_platform_key() -> &'static str {
    if cfg!(target_os = "macos") && cfg!(target_arch = "aarch64") {
        "darwin-arm64"
    } else if cfg!(target_os = "macos") {
        "darwin-x64"
    } else if cfg!(target_os = "windows") {
        "windows-x64"
    } else {
        "linux-x64"
    }
}

fn make_executable(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(md) = fs::metadata(path) {
            let mut perms = md.permissions();
            perms.set_mode(0o755);
            let _ = fs::set_permissions(path, perms);
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_embedded_registry_with_official_plugins() {
        let idx = load_registry_index(false).unwrap();
        assert_eq!(idx.schema, 1);
        let names: Vec<&str> = idx.plugins.iter().map(|p| p.name.as_str()).collect();
        assert!(names.contains(&"tailwind"));
        assert!(names.contains(&"sass"));
        assert!(names.contains(&"vue"));
    }

    #[test]
    fn parses_app_toml_plugins_table_variants() {
        let m: AppManifest = toml::from_str(
            r#"
id = "dev.potto.plug"
name = "Plug"

[plugins]
tailwind = "^0.6"
sass = true
vue = { version = "^0.6", enabled = true }
disabled_one = false
"#,
        )
        .unwrap();
        assert!(is_plugin_enabled(&m, "tailwind"));
        assert!(is_plugin_enabled(&m, "sass"));
        assert!(is_plugin_enabled(&m, "vue"));
        assert!(!is_plugin_enabled(&m, "disabled_one"));
    }
}
