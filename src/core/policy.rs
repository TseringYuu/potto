use crate::core::manifest::{ClipboardPermission, PermissionsConfig};
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use thiserror::Error;

#[allow(dead_code)] // Enforced by M2 exec/net/db/clipboard/events providers
const SHELL_DENYLIST: &[&str] = &[
    "sh", "bash", "zsh", "dash", "fish", "cmd", "cmd.exe", "powershell", "pwsh",
];

#[derive(Debug, Error, PartialEq, Eq)]
pub enum PolicyError {
    #[error("PERMISSION_DENIED: {0}")]
    Denied(String),
    #[error("INVALID_PATH: {0}")]
    InvalidPath(String),
}

#[allow(dead_code)] // M2 providers wire these policy fields & checks
#[derive(Debug, Clone)]
pub struct PermissionPolicy {
    app_root: PathBuf,
    fs_read_roots: Vec<PathBuf>,
    fs_write_roots: Vec<PathBuf>,
    allow_dropped_read: bool,
    allow_dialog_read: bool,
    allow_dialog_write: bool,
    dynamic_read_paths: HashSet<PathBuf>,
    dynamic_write_paths: HashSet<PathBuf>,
    exec_allowlist: HashSet<String>,
    net_allowlist: Vec<String>,
    db_allowed: bool,
    clipboard: ClipboardPermission,
    events_allowed: bool,
}

#[allow(dead_code)]
impl PermissionPolicy {
    pub fn from_config(app_dir: &Path, cfg: &PermissionsConfig) -> Result<Self, PolicyError> {
        let app_root = app_dir
            .canonicalize()
            .map_err(|e| PolicyError::InvalidPath(format!("{}: {e}", app_dir.display())))?;

        let mut fs_read_roots = Vec::new();
        let mut allow_dropped_read = false;
        let mut allow_dialog_read = false;
        for entry in &cfg.fs_read {
            match entry.as_str() {
                "$DROPPED" => allow_dropped_read = true,
                "$DIALOG" => allow_dialog_read = true,
                rel => fs_read_roots.push(resolve_configured_root(&app_root, rel)?),
            }
        }

        let mut fs_write_roots = Vec::new();
        let mut allow_dialog_write = false;
        for entry in &cfg.fs_write {
            match entry.as_str() {
                "$DIALOG" => allow_dialog_write = true,
                "$DROPPED" => {
                    return Err(PolicyError::Denied(
                        "$DROPPED cannot grant implicit fs_write".into(),
                    ))
                }
                rel => fs_write_roots.push(resolve_configured_root(&app_root, rel)?),
            }
        }

        let exec_allowlist = cfg.exec.iter().cloned().collect();
        let net_allowlist = cfg.net.iter().map(|s| s.to_ascii_lowercase()).collect();

        Ok(Self {
            app_root,
            fs_read_roots,
            fs_write_roots,
            allow_dropped_read,
            allow_dialog_read,
            allow_dialog_write,
            dynamic_read_paths: HashSet::new(),
            dynamic_write_paths: HashSet::new(),
            exec_allowlist,
            net_allowlist,
            db_allowed: cfg.db,
            clipboard: cfg.clipboard,
            events_allowed: cfg.events,
        })
    }

    pub fn app_root(&self) -> &Path {
        &self.app_root
    }

    pub fn grant_dropped_paths(&mut self, paths: &[PathBuf]) {
        if !self.allow_dropped_read {
            return;
        }
        for p in paths {
            if let Ok(canon) = p.canonicalize() {
                self.dynamic_read_paths.insert(canon);
            }
        }
    }

    pub fn grant_dialog_read(&mut self, path: &Path) {
        if self.allow_dialog_read {
            if let Ok(canon) = path.canonicalize() {
                self.dynamic_read_paths.insert(canon);
            }
        }
    }

    pub fn grant_dialog_write(&mut self, path: &Path) {
        if self.allow_dialog_write {
            if let Ok(norm) = normalize_target_path(&self.app_root, path) {
                self.dynamic_write_paths.insert(norm);
            }
        }
    }

    pub fn check_fs_read(&self, raw_path: &Path) -> Result<PathBuf, PolicyError> {
        let candidate = join_relative(&self.app_root, raw_path);
        let canon = candidate
            .canonicalize()
            .map_err(|e| PolicyError::InvalidPath(format!("{}: {e}", raw_path.display())))?;

        if self.fs_read_roots.iter().any(|r| canon.starts_with(r))
            || self.dynamic_read_paths.iter().any(|g| canon.starts_with(g))
        {
            Ok(canon)
        } else {
            Err(PolicyError::Denied(format!(
                "fs_read denied for '{}'",
                raw_path.display()
            )))
        }
    }

    pub fn check_fs_write(&self, raw_path: &Path) -> Result<PathBuf, PolicyError> {
        let target = normalize_target_path(&self.app_root, raw_path)?;
        if self.fs_write_roots.iter().any(|r| target.starts_with(r))
            || self.dynamic_write_paths.iter().any(|g| target == *g)
        {
            Ok(target)
        } else {
            Err(PolicyError::Denied(format!(
                "fs_write denied for '{}'",
                raw_path.display()
            )))
        }
    }

    pub fn check_exec(&self, program: &str) -> Result<(), PolicyError> {
        let trimmed = program.trim();
        if trimmed.is_empty() || trimmed.contains('/') || trimmed.contains('\\') {
            return Err(PolicyError::Denied(format!(
                "exec program '{}' must be a bare name",
                program
            )));
        }
        let lower = trimmed.to_ascii_lowercase();
        if SHELL_DENYLIST.contains(&lower.as_str()) {
            return Err(PolicyError::Denied(format!(
                "shell interpreter '{}' is blocked by policy",
                program
            )));
        }
        if self.exec_allowlist.contains(trimmed) {
            Ok(())
        } else {
            Err(PolicyError::Denied(format!(
                "exec '{}' is not listed in [permissions].exec",
                program
            )))
        }
    }

    pub fn check_net_host(&self, host: &str) -> Result<(), PolicyError> {
        let target = host.trim().to_ascii_lowercase();
        if target.is_empty() {
            return Err(PolicyError::Denied("empty network host".into()));
        }
        let allowed = self.net_allowlist.iter().any(|pat| {
            if let Some(suffix) = pat.strip_prefix("*.") {
                target.ends_with(&format!(".{suffix}")) && target.len() > suffix.len() + 1
            } else {
                target == *pat
            }
        });
        if allowed {
            Ok(())
        } else {
            Err(PolicyError::Denied(format!(
                "net host '{}' is not listed in [permissions].net",
                host
            )))
        }
    }

    pub fn check_db(&self) -> Result<(), PolicyError> {
        if self.db_allowed {
            Ok(())
        } else {
            Err(PolicyError::Denied("db permission is false".into()))
        }
    }

    pub fn check_clipboard_read(&self) -> Result<(), PolicyError> {
        match self.clipboard {
            ClipboardPermission::Read | ClipboardPermission::ReadWrite => Ok(()),
            _ => Err(PolicyError::Denied("clipboard read denied".into())),
        }
    }

    pub fn check_clipboard_write(&self) -> Result<(), PolicyError> {
        match self.clipboard {
            ClipboardPermission::Write | ClipboardPermission::ReadWrite => Ok(()),
            _ => Err(PolicyError::Denied("clipboard write denied".into())),
        }
    }

    pub fn check_events(&self) -> Result<(), PolicyError> {
        if self.events_allowed {
            Ok(())
        } else {
            Err(PolicyError::Denied("events permission is false".into()))
        }
    }

    pub fn has_net_permissions(&self) -> bool {
        !self.net_allowlist.is_empty()
    }
}

fn join_relative(app_root: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        app_root.join(path)
    }
}

fn resolve_configured_root(app_root: &Path, raw: &str) -> Result<PathBuf, PolicyError> {
    let joined = join_relative(app_root, Path::new(raw));
    if joined.exists() {
        joined
            .canonicalize()
            .map_err(|e| PolicyError::InvalidPath(format!("{raw}: {e}")))
    } else {
        Ok(lexical_clean(&joined))
    }
}

/// Canonicalizes the deepest existing ancestor so non-existent write targets still defeat symlinks & `..`.
fn normalize_target_path(app_root: &Path, raw: &Path) -> Result<PathBuf, PolicyError> {
    let joined = lexical_clean(&join_relative(app_root, raw));
    let mut existing = joined.as_path();
    let mut tail = Vec::new();
    while !existing.exists() {
        let name = existing
            .file_name()
            .ok_or_else(|| PolicyError::InvalidPath(format!("no existing ancestor for {}", raw.display())))?;
        tail.push(name.to_os_string());
        existing = existing
            .parent()
            .ok_or_else(|| PolicyError::InvalidPath(format!("no parent for {}", raw.display())))?;
    }
    let mut out = existing
        .canonicalize()
        .map_err(|e| PolicyError::InvalidPath(format!("{}: {e}", raw.display())))?;
    for part in tail.into_iter().rev() {
        out.push(part);
    }
    Ok(out)
}

fn lexical_clean(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn tmp_workspace(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("potto-policy-{name}-{nanos}"));
        fs::create_dir_all(root.join("data")).unwrap();
        fs::create_dir_all(root.join("out")).unwrap();
        fs::write(root.join("data/ok.txt"), "hello").unwrap();
        fs::write(root.join("secret.txt"), "nope").unwrap();
        root
    }

    #[test]
    fn enforces_fs_read_and_blocks_traversal() {
        let root = tmp_workspace("fs");
        let cfg = PermissionsConfig {
            fs_read: vec!["./data".into(), "$DROPPED".into()],
            fs_write: vec!["./out".into()],
            ..Default::default()
        };
        let mut policy = PermissionPolicy::from_config(&root, &cfg).unwrap();

        assert!(policy.check_fs_read(Path::new("./data/ok.txt")).is_ok());
        assert!(policy.check_fs_read(Path::new("./data/../secret.txt")).is_err());
        assert!(policy.check_fs_write(Path::new("./out/report.csv")).is_ok());
        assert!(policy.check_fs_write(Path::new("./out/../pwn.txt")).is_err());

        // Dynamic dropped file grant
        let secret = root.join("secret.txt");
        assert!(policy.check_fs_read(&secret).is_err());
        policy.grant_dropped_paths(&[secret.clone()]);
        assert!(policy.check_fs_read(&secret).is_ok());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn blocks_shells_and_unlisted_hosts() {
        let root = tmp_workspace("exec-net");
        let cfg = PermissionsConfig {
            exec: vec!["git".into(), "sh".into()],
            net: vec!["api.github.com".into(), "*.example.com".into()],
            ..Default::default()
        };
        let policy = PermissionPolicy::from_config(&root, &cfg).unwrap();

        assert!(policy.check_exec("git").is_ok());
        assert!(policy.check_exec("sh").is_err());
        assert!(policy.check_exec("rm").is_err());

        assert!(policy.check_net_host("api.github.com").is_ok());
        assert!(policy.check_net_host("sub.example.com").is_ok());
        assert!(policy.check_net_host("example.com").is_err());
        assert!(policy.check_net_host("evil.example.com.attacker.io").is_err());

        let _ = fs::remove_dir_all(root);
    }
}
