use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
#[cfg(feature = "dev-cli")]
use std::fs;
use std::path::Path;
#[cfg(feature = "dev-cli")]
use std::path::PathBuf;
use thiserror::Error;

pub const CURRENT_SCHEMA: u32 = 1;

#[derive(Debug, Error)]
pub enum ManifestError {
    #[cfg(feature = "dev-cli")]
    #[error("manifest not found at {0}")]
    NotFound(PathBuf),
    #[cfg(feature = "dev-cli")]
    #[error("failed to read manifest {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid TOML in app.toml: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("manifest validation failed: {0}")]
    Validation(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AppManifest {
    #[serde(default = "default_schema")]
    pub schema: u32,
    pub id: String,
    pub name: String,
    #[serde(default = "default_version")]
    pub version: String,
    #[serde(default = "default_entry")]
    pub entry: String,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub window: WindowConfig,
    #[serde(default)]
    pub build: BuildConfig,
    #[serde(default)]
    pub deps: BTreeMap<String, String>,
    #[serde(default)]
    pub permissions: PermissionsConfig,
    #[serde(default)]
    pub verify: VerifyManifestConfig,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct VerifyManifestConfig {
    #[serde(default)]
    pub profile: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct BuildConfig {
    #[serde(default)]
    pub jsx_import_source: Option<String>,
    #[serde(default)]
    pub registry: Option<String>,
    /// Directories served/packed verbatim (excluded from OXC transpiling & browser ESM scan),
    /// e.g. `raw_dirs = ["resources"]` for external CLI/Node helper scripts.
    #[serde(default)]
    pub raw_dirs: Vec<String>,
    /// Optional extra files or directories (or globs) to include in packaged bundles even when
    /// loaded via dynamically constructed paths (e.g. `include = ["levels", "assets/sfx"]`).
    #[serde(default)]
    pub include: Vec<String>,
    /// Opt-in companion `potto-tailwind` compiler for migrated Tailwind apps whose owner
    /// declined refactoring CSS to native stylesheets.
    #[serde(default)]
    pub tailwind: bool,
    #[serde(default)]
    pub tailwind_entry: Option<String>,
    #[serde(default)]
    pub tailwind_out: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WindowConfig {
    #[serde(default = "default_width")]
    pub width: u32,
    #[serde(default = "default_height")]
    pub height: u32,
    #[serde(default = "default_min_width")]
    pub min_width: u32,
    #[serde(default = "default_min_height")]
    pub min_height: u32,
    #[serde(default = "default_titlebar")]
    pub titlebar: TitlebarStyle,
    #[serde(default = "default_true")]
    pub resizable: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TitlebarStyle {
    Native,
    Overlay,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct PermissionsConfig {
    #[serde(default)]
    pub fs_read: Vec<String>,
    #[serde(default)]
    pub fs_write: Vec<String>,
    #[serde(default)]
    pub db: bool,
    #[serde(default)]
    pub exec: Vec<String>,
    #[serde(default)]
    pub net: Vec<String>,
    #[serde(default)]
    pub clipboard: ClipboardPermission,
    #[serde(default)]
    pub events: bool,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ClipboardPermission {
    #[default]
    None,
    Read,
    Write,
    ReadWrite,
}

impl Default for WindowConfig {
    fn default() -> Self {
        Self {
            width: default_width(),
            height: default_height(),
            min_width: default_min_width(),
            min_height: default_min_height(),
            titlebar: default_titlebar(),
            resizable: true,
        }
    }
}

fn default_schema() -> u32 {
    CURRENT_SCHEMA
}
fn default_version() -> String {
    "0.1.0".to_string()
}
fn default_entry() -> String {
    "index.html".to_string()
}
fn default_width() -> u32 {
    1100
}
fn default_height() -> u32 {
    720
}
fn default_min_width() -> u32 {
    320
}
fn default_min_height() -> u32 {
    240
}
fn default_titlebar() -> TitlebarStyle {
    TitlebarStyle::Native
}
fn default_true() -> bool {
    true
}

impl AppManifest {
    #[cfg(feature = "dev-cli")]
    pub fn load_from_dir(dir: &Path) -> Result<Self, ManifestError> {
        Self::load_internal(dir, true)
    }

    /// Loads and validates `app.toml` without requiring the `entry` file to exist yet
    /// (used by `potto add` / `potto sync` before initial scaffolding).
    #[cfg(feature = "dev-cli")]
    pub fn load_for_deps(dir: &Path) -> Result<Self, ManifestError> {
        Self::load_internal(dir, false)
    }

    #[cfg(feature = "dev-cli")]
    fn load_internal(dir: &Path, require_entry_exists: bool) -> Result<Self, ManifestError> {
        let path = dir.join("app.toml");
        if !path.exists() {
            return Err(ManifestError::NotFound(path));
        }
        let raw = fs::read_to_string(&path).map_err(|source| ManifestError::Io {
            path: path.clone(),
            source,
        })?;
        let manifest: Self = toml::from_str(&raw)?;
        manifest.validate_with_options(dir, require_entry_exists)?;
        Ok(manifest)
    }

    #[cfg(feature = "dev-cli")]
    pub fn is_raw_path(&self, rel: &Path) -> bool {
        if self.build.raw_dirs.is_empty() {
            return false;
        }
        let norm = rel
            .to_string_lossy()
            .replace('\\', "/")
            .trim_start_matches("./")
            .trim_start_matches('/')
            .to_string();
        self.build.raw_dirs.iter().any(|raw_dir| {
            let clean = raw_dir.trim().replace('\\', "/");
            let prefix = clean
                .trim_start_matches("./")
                .trim_start_matches('/')
                .trim_end_matches('/');
            !prefix.is_empty()
                && (norm == prefix || norm.starts_with(&format!("{prefix}/")))
        })
    }

    /// Validates all manifest fields without touching disk — runs in BOTH dev CLI
    /// and standalone `potto-runtime` to block tampered `app.pak` path traversal (`manifest.id`, `entry`, etc.).
    pub fn validate_fields(&self) -> Result<(), ManifestError> {
        if self.schema != CURRENT_SCHEMA {
            return Err(ManifestError::Validation(format!(
                "unsupported schema {}, expected {}",
                self.schema, CURRENT_SCHEMA
            )));
        }
        if !is_valid_app_id(&self.id) {
            return Err(ManifestError::Validation(format!(
                "invalid app id '{}': use reverse-DNS ASCII segments like 'dev.example.app'",
                self.id
            )));
        }
        if self.name.trim().is_empty() {
            return Err(ManifestError::Validation("app name must not be empty".into()));
        }
        if self.window.width < 120 || self.window.height < 120 {
            return Err(ManifestError::Validation(
                "window width and height must be >= 120".into(),
            ));
        }
        if self.window.min_width > self.window.width || self.window.min_height > self.window.height {
            return Err(ManifestError::Validation(
                "window min_width/min_height cannot exceed initial width/height".into(),
            ));
        }
        let entry_path = Path::new(&self.entry);
        if self.entry.trim().is_empty()
            || entry_path.is_absolute()
            || entry_path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(ManifestError::Validation(format!(
                "entry '{}' must be a safe relative path inside the app directory",
                self.entry
            )));
        }
        if let Some(ref icon_rel) = self.icon {
            let icon_path = Path::new(icon_rel);
            if icon_rel.trim().is_empty()
                || icon_path.is_absolute()
                || icon_path
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                return Err(ManifestError::Validation(format!(
                    "icon '{}' must be a safe relative path inside the app directory",
                    icon_rel
                )));
            }
        }
        for bin in &self.permissions.exec {
            if bin.trim().is_empty() || bin.contains('/') || bin.contains('\\') || bin.contains(' ') {
                return Err(ManifestError::Validation(format!(
                    "exec permission '{}' must be a bare program name without paths or arguments",
                    bin
                )));
            }
        }
        for host in &self.permissions.net {
            if host.trim().is_empty() || host.contains("://") || host.contains('/') {
                return Err(ManifestError::Validation(format!(
                    "net permission '{}' must be a host pattern like 'api.github.com' or '*.example.com'",
                    host
                )));
            }
        }
        Ok(())
    }

    #[cfg(feature = "dev-cli")]
    fn validate_with_options(
        &self,
        app_dir: &Path,
        require_entry_exists: bool,
    ) -> Result<(), ManifestError> {
        self.validate_fields()?;
        if require_entry_exists && !app_dir.join(Path::new(&self.entry)).exists() {
            return Err(ManifestError::Validation(format!(
                "entry file '{}' does not exist in {}",
                self.entry,
                app_dir.display()
            )));
        }
        if let Some(ref icon_rel) = self.icon {
            if require_entry_exists && !app_dir.join(Path::new(icon_rel)).is_file() {
                return Err(ManifestError::Validation(format!(
                    "icon file '{}' does not exist in {}",
                    icon_rel,
                    app_dir.display()
                )));
            }
        }
        Ok(())
    }

    pub fn is_js_entry(&self) -> bool {
        let lower = self.entry.to_ascii_lowercase();
        lower.ends_with(".js")
            || lower.ends_with(".mjs")
            || lower.ends_with(".jsx")
            || lower.ends_with(".ts")
            || lower.ends_with(".mts")
            || lower.ends_with(".tsx")
    }

    #[cfg(feature = "dev-cli")]
    pub fn effective_jsx_import_source(&self) -> Option<String> {
        if let Some(ref src) = self.build.jsx_import_source {
            if !src.trim().is_empty() {
                return Some(src.clone());
            }
        }
        if self.deps.contains_key("preact") && !self.deps.contains_key("react") {
            Some("preact".to_string())
        } else {
            Some("react".to_string())
        }
    }

    #[cfg(feature = "dev-cli")]
    pub fn effective_registry(&self) -> String {
        self.build
            .registry
            .as_deref()
            .unwrap_or("https://esm.sh")
            .trim_end_matches('/')
            .to_string()
    }
}

pub fn is_valid_app_id(id: &str) -> bool {
    if id.is_empty() || id.len() > 128 {
        return false;
    }
    id.split('.').all(|seg| {
        !seg.is_empty()
            && seg
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    })
}

#[cfg(test)]
mod standalone_manifest_tests {
    use super::*;

    #[test]
    fn standalone_validation_rejects_id_traversal_and_unsafe_fields() {
        let bad_id: AppManifest = toml::from_str("id = \"../../Desktop\"\nname = \"Evil\"\n").unwrap();
        assert!(bad_id.validate_fields().is_err());

        let bad_entry: AppManifest =
            toml::from_str("id = \"dev.potto.ok\"\nname = \"Ok\"\nentry = \"../pwn.html\"\n").unwrap();
        assert!(bad_entry.validate_fields().is_err());

        let good: AppManifest = toml::from_str("id = \"dev.potto.ok\"\nname = \"Ok\"\n").unwrap();
        assert!(good.validate_fields().is_ok());
    }
}

#[cfg(all(test, feature = "dev-cli"))]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("potto-manifest-{label}-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn loads_valid_manifest_with_defaults() {
        let dir = make_temp_dir("valid");
        fs::write(dir.join("index.html"), "<!doctype html><html></html>").unwrap();
        fs::write(
            dir.join("app.toml"),
            r#"
id = "dev.potto.demo"
name = "Demo App"
"#,
        )
        .unwrap();

        let m = AppManifest::load_from_dir(&dir).unwrap();
        assert_eq!(m.schema, 1);
        assert_eq!(m.entry, "index.html");
        assert_eq!(m.window.width, 1100);
        assert_eq!(m.permissions.clipboard, ClipboardPermission::None);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn rejects_parent_traversal_in_entry() {
        let dir = make_temp_dir("escape");
        fs::write(
            dir.join("app.toml"),
            r#"
id = "dev.potto.bad"
name = "Bad"
entry = "../secret.html"
"#,
        )
        .unwrap();

        let err = AppManifest::load_from_dir(&dir).unwrap_err();
        assert!(err.to_string().contains("safe relative path"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn rejects_shell_args_in_exec_allowlist() {
        let dir = make_temp_dir("exec");
        fs::write(dir.join("index.html"), "<html></html>").unwrap();
        fs::write(
            dir.join("app.toml"),
            r#"
id = "dev.potto.exec"
name = "Exec"

[permissions]
exec = ["sh -c"]
"#,
        )
        .unwrap();

        let err = AppManifest::load_from_dir(&dir).unwrap_err();
        assert!(err.to_string().contains("bare program name"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn load_for_deps_allows_missing_entry_before_scaffolding() {
        let dir = make_temp_dir("deps-only");
        fs::write(dir.join("app.toml"), "id = \"dev.potto.new\"\nname = \"新应用\"\n").unwrap();
        assert!(AppManifest::load_from_dir(&dir).is_err());
        let m = AppManifest::load_for_deps(&dir).unwrap();
        assert_eq!(m.name, "新应用");
        let _ = fs::remove_dir_all(dir);
    }
}
