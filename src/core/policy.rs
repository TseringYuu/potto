use crate::core::manifest::{ClipboardPermission, PermissionsConfig, PtyPermission};
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use thiserror::Error;

const SHELLS: &[&str] = &[
    "sh",
    "ash",
    "bash",
    "csh",
    "dash",
    "elvish",
    "fish",
    "ksh",
    "ksh93",
    "mksh",
    "nu",
    "rbash",
    "tcsh",
    "xonsh",
    "yash",
    "zsh",
    "cmd",
    "command",
    "powershell",
    "powershell_ise",
    "pwsh",
];

/// Whether `program` names a command shell, however Windows lets it be spelled: `PowerShell.EXE`,
/// `cmd.` and `bash.cmd` all start one.
fn is_shell(program: &str) -> bool {
    let name = program.trim().to_ascii_lowercase();
    let name = name.trim_end_matches(['.', ' ']);
    let stem = [".exe", ".cmd", ".bat", ".com"]
        .iter()
        .find_map(|ext| name.strip_suffix(ext))
        .unwrap_or(name);
    SHELLS.contains(&stem)
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum PolicyError {
    #[error("PERMISSION_DENIED: {0}")]
    Denied(String),
    #[error("INVALID_PATH: {0}")]
    InvalidPath(String),
}

#[derive(Debug, Clone)]
pub struct PermissionPolicy {
    app_root: PathBuf,
    app_data_dir: PathBuf,
    app_data_allowed: bool,
    ephemeral_local_roots: Vec<(PathBuf, PathBuf)>,
    fs_read_roots: Vec<PathBuf>,
    fs_write_roots: Vec<PathBuf>,
    allow_dropped_read: bool,
    allow_dialog_read: bool,
    allow_dialog_write: bool,
    dynamic_read_paths: HashSet<PathBuf>,
    dynamic_write_paths: HashSet<PathBuf>,
    dynamic_write_dirs: HashSet<PathBuf>,
    exec_allowlist: HashSet<String>,
    pty_permission: PtyPermission,
    net_allowlist: Vec<String>,
    db_allowed: bool,
    clipboard: ClipboardPermission,
    events_allowed: bool,
    notify_allowed: bool,
    shortcut_allowed: bool,
}

/// Resolves the OS-standard persistent data directory for a Potto app, honoring explicit
/// overrides (used by hermetic `potto verify` ephemeral sandboxes) or `POTTO_DATA_DIR`.
pub fn resolve_app_data_dir(app_id: &str, override_dir: Option<&Path>) -> PathBuf {
    if let Some(d) = override_dir {
        return d.to_path_buf();
    }
    if let Ok(env_dir) = std::env::var("POTTO_DATA_DIR") {
        let trimmed = env_dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("potto")
        .join(app_id)
}

impl PermissionPolicy {
    #[allow(dead_code)]
    pub fn from_config(app_dir: &Path, cfg: &PermissionsConfig) -> Result<Self, PolicyError> {
        let default_data = dirs::data_local_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("potto")
            .join("default");
        Self::from_config_with_data_dir(app_dir, cfg, default_data)
    }

    pub fn from_config_with_data_dir(
        app_dir: &Path,
        cfg: &PermissionsConfig,
        app_data_dir: PathBuf,
    ) -> Result<Self, PolicyError> {
        Self::from_config_with_options(app_dir, cfg, app_data_dir, false)
    }

    pub fn from_config_with_options(
        app_dir: &Path,
        cfg: &PermissionsConfig,
        app_data_dir: PathBuf,
        isolate_local_write_dirs: bool,
    ) -> Result<Self, PolicyError> {
        let app_root = app_dir
            .canonicalize()
            .map_err(|e| PolicyError::InvalidPath(format!("{}: {e}", app_dir.display())))?;
        let app_data_norm = if app_data_dir.exists() {
            app_data_dir.canonicalize().unwrap_or(app_data_dir)
        } else {
            normalize_target_path(&app_root, &app_data_dir, &app_data_dir).unwrap_or(app_data_dir)
        };

        // In hermetic `--fresh-storage` verify sessions, redirect relative in-app writable
        // directories (e.g. `./data`) into `<app_data_dir>/__ephemeral_fs/<rel>` so legacy apps
        // start from a clean slate and never dirty the developer's workspace.
        let mut ephemeral_local_roots: Vec<(PathBuf, PathBuf)> = Vec::new();
        if isolate_local_write_dirs {
            for entry in &cfg.fs_write {
                if matches!(
                    entry.as_str(),
                    "$DIALOG" | "$DATA" | "$DROPPED" | "$HOME" | "~"
                ) || entry.starts_with("$DATA/")
                    || entry.starts_with("$DATA\\")
                    || entry.starts_with("$HOME/")
                    || entry.starts_with("$HOME\\")
                    || entry.starts_with("~/")
                    || entry.starts_with("~\\")
                    || Path::new(entry).is_absolute()
                {
                    continue;
                }
                let orig = resolve_configured_root(&app_root, &app_data_norm, entry)?;
                if let Ok(rel_sub) = orig.strip_prefix(&app_root) {
                    if !rel_sub.as_os_str().is_empty() {
                        let shadow = app_data_norm.join("__ephemeral_fs").join(rel_sub);
                        if !ephemeral_local_roots.iter().any(|(o, _)| o == &orig) {
                            ephemeral_local_roots.push((orig, shadow));
                        }
                    }
                }
            }
        }

        let mut fs_read_roots = Vec::new();
        let mut allow_dropped_read = false;
        let mut allow_dialog_read = false;
        let mut app_data_allowed = cfg.app_data;
        for entry in &cfg.fs_read {
            match entry.as_str() {
                "$DROPPED" => allow_dropped_read = true,
                "$DIALOG" => allow_dialog_read = true,
                "$DATA" => {
                    app_data_allowed = true;
                    fs_read_roots.push(app_data_norm.clone());
                }
                rel => {
                    let resolved = resolve_configured_root(&app_root, &app_data_norm, rel)?;
                    fs_read_roots.push(remap_ephemeral(&ephemeral_local_roots, resolved));
                }
            }
        }

        let mut fs_write_roots = Vec::new();
        let mut allow_dialog_write = false;
        for entry in &cfg.fs_write {
            match entry.as_str() {
                "$DIALOG" => allow_dialog_write = true,
                "$DATA" => {
                    app_data_allowed = true;
                    fs_write_roots.push(app_data_norm.clone());
                }
                "$DROPPED" => {
                    return Err(PolicyError::Denied(
                        "$DROPPED cannot grant implicit fs_write".into(),
                    ))
                }
                rel => {
                    let resolved = resolve_configured_root(&app_root, &app_data_norm, rel)?;
                    fs_write_roots.push(remap_ephemeral(&ephemeral_local_roots, resolved));
                }
            }
        }
        if cfg.app_data {
            if !fs_read_roots.contains(&app_data_norm) {
                fs_read_roots.push(app_data_norm.clone());
            }
            if !fs_write_roots.contains(&app_data_norm) {
                fs_write_roots.push(app_data_norm.clone());
            }
        }

        let exec_allowlist = cfg.exec.iter().cloned().collect();
        let net_allowlist = cfg.net.iter().map(|s| s.to_ascii_lowercase()).collect();

        Ok(Self {
            app_root,
            app_data_dir: app_data_norm,
            app_data_allowed,
            ephemeral_local_roots,
            fs_read_roots,
            fs_write_roots,
            allow_dropped_read,
            allow_dialog_read,
            allow_dialog_write,
            dynamic_read_paths: HashSet::new(),
            dynamic_write_paths: HashSet::new(),
            dynamic_write_dirs: HashSet::new(),
            exec_allowlist,
            pty_permission: cfg.pty.clone(),
            net_allowlist,
            db_allowed: cfg.db,
            clipboard: cfg.clipboard,
            events_allowed: cfg.events,
            notify_allowed: cfg.notify,
            shortcut_allowed: cfg.shortcut,
        })
    }

    pub fn app_data_dir(&self) -> &Path {
        &self.app_data_dir
    }

    /// The directories of `fs_write`, without what the user picks in dialogs.
    #[cfg(feature = "dev-cli")]
    pub fn writable_dirs(&self) -> &[PathBuf] {
        &self.fs_write_roots
    }

    pub fn app_data_allowed(&self) -> bool {
        self.app_data_allowed
    }

    #[cfg(feature = "dev-cli")]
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
            if let Ok(norm) = normalize_target_path(&self.app_root, &self.app_data_dir, path) {
                self.dynamic_write_paths.insert(norm);
            }
        }
    }

    pub fn grant_dialog_write_dir(&mut self, path: &Path) {
        if self.allow_dialog_write {
            if let Ok(canon) = path.canonicalize() {
                self.dynamic_write_dirs.insert(canon);
            } else if let Ok(norm) = normalize_target_path(&self.app_root, &self.app_data_dir, path)
            {
                self.dynamic_write_dirs.insert(norm);
            }
        }
    }

    pub fn check_fs_read(&self, raw_path: &Path) -> Result<PathBuf, PolicyError> {
        let joined = join_relative(&self.app_root, &self.app_data_dir, raw_path)?;
        let candidate = remap_ephemeral(&self.ephemeral_local_roots, lexical_clean(&joined));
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

    /// Checks whether a path (which may not exist yet) falls within an allowed read root.
    pub fn check_fs_read_path_allowed(&self, raw_path: &Path) -> Result<PathBuf, PolicyError> {
        let mapped = remap_ephemeral(
            &self.ephemeral_local_roots,
            lexical_clean(&join_relative(
                &self.app_root,
                &self.app_data_dir,
                raw_path,
            )?),
        );
        let target = normalize_target_path(&self.app_root, &self.app_data_dir, &mapped)?;
        if self.fs_read_roots.iter().any(|r| target.starts_with(r))
            || self
                .dynamic_read_paths
                .iter()
                .any(|g| target.starts_with(g))
        {
            Ok(target)
        } else {
            Err(PolicyError::Denied(format!(
                "fs_read denied for '{}'",
                raw_path.display()
            )))
        }
    }

    pub fn check_fs_write(&self, raw_path: &Path) -> Result<PathBuf, PolicyError> {
        let mapped = remap_ephemeral(
            &self.ephemeral_local_roots,
            lexical_clean(&join_relative(
                &self.app_root,
                &self.app_data_dir,
                raw_path,
            )?),
        );
        let target = normalize_target_path(&self.app_root, &self.app_data_dir, &mapped)?;
        if self.fs_write_roots.iter().any(|r| target.starts_with(r))
            || self.dynamic_write_paths.iter().any(|g| target == *g)
            || self
                .dynamic_write_dirs
                .iter()
                .any(|g| target.starts_with(g))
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
        if is_shell(trimmed) {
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

    pub fn check_pty(&self, program: Option<&str>) -> Result<(), PolicyError> {
        match &self.pty_permission {
            PtyPermission::Bool(false) => Err(PolicyError::Denied(
                "pty permission is false; set `pty = true` or `pty = [...]` in [permissions]"
                    .into(),
            )),
            PtyPermission::Bool(true) => match program {
                None => Ok(()),
                Some(raw) => {
                    let trimmed = raw.trim();
                    if trimmed.is_empty()
                        || trimmed.contains('/')
                        || trimmed.contains('\\')
                        || trimmed.contains(' ')
                    {
                        return Err(PolicyError::Denied(format!(
                            "pty program '{}' must be a bare name",
                            raw
                        )));
                    }
                    let is_login_shell = std::env::var("SHELL").is_ok_and(|shell| {
                        Path::new(&shell).file_name().is_some_and(|name| {
                            name.to_string_lossy().eq_ignore_ascii_case(trimmed)
                        })
                    });
                    if is_shell(trimmed) || is_login_shell || self.exec_allowlist.contains(trimmed)
                    {
                        Ok(())
                    } else {
                        Err(PolicyError::Denied(format!(
                            "pty program '{}' is not an OS shell or listed in [permissions].exec (or declare `pty = [\"{}\"]`)",
                            raw, trimmed
                        )))
                    }
                }
            },
            PtyPermission::Programs(list) => {
                if list.is_empty() {
                    return Err(PolicyError::Denied(
                        "pty permission allowlist is empty".into(),
                    ));
                }
                match program {
                    None => Ok(()),
                    Some(raw) => {
                        let trimmed = raw.trim();
                        if trimmed.is_empty()
                            || trimmed.contains('/')
                            || trimmed.contains('\\')
                            || trimmed.contains(' ')
                        {
                            return Err(PolicyError::Denied(format!(
                                "pty program '{}' must be a bare name",
                                raw
                            )));
                        }
                        if list.iter().any(|allowed| allowed == trimmed) {
                            Ok(())
                        } else {
                            Err(PolicyError::Denied(format!(
                                "pty program '{}' is not listed in [permissions].pty",
                                raw
                            )))
                        }
                    }
                }
            }
        }
    }

    pub fn pty_default_program(&self) -> Option<String> {
        match &self.pty_permission {
            PtyPermission::Bool(false) => None,
            PtyPermission::Programs(list) => list.first().cloned(),
            PtyPermission::Bool(true) => {
                #[cfg(target_os = "windows")]
                {
                    Some("powershell.exe".to_string())
                }
                #[cfg(not(target_os = "windows"))]
                {
                    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_string());
                    let base = Path::new(&shell)
                        .file_name()
                        .map(|s| s.to_string_lossy().into_owned())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "zsh".to_string());
                    Some(base)
                }
            }
        }
    }

    pub fn check_fs_watch(&self, raw_path: &Path) -> Result<PathBuf, PolicyError> {
        self.check_fs_read(raw_path)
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

    pub fn check_notify(&self) -> Result<(), PolicyError> {
        if self.notify_allowed {
            Ok(())
        } else {
            Err(PolicyError::Denied(
                "notify permission is false; set `notify = true` in [permissions]".into(),
            ))
        }
    }

    pub fn check_shortcut(&self) -> Result<(), PolicyError> {
        if self.shortcut_allowed {
            Ok(())
        } else {
            Err(PolicyError::Denied(
                "shortcut permission is false; set `shortcut = true` in [permissions]".into(),
            ))
        }
    }

    /// Full paths give away the user's name, so only apps that work with files or programs get to
    /// see where the home and data directories are.
    pub fn check_paths_visible(&self) -> Result<(), PolicyError> {
        let works_with_paths = self.app_data_allowed
            || self.allow_dropped_read
            || self.allow_dialog_read
            || self.allow_dialog_write
            || !self.fs_read_roots.is_empty()
            || !self.fs_write_roots.is_empty()
            || !self.exec_allowlist.is_empty()
            || self.pty_permission != PtyPermission::Bool(false);
        if works_with_paths {
            Ok(())
        } else {
            Err(PolicyError::Denied(
                "directories on this machine are only visible to apps with a file, exec or pty permission"
                    .into(),
            ))
        }
    }
}

fn expand_special_prefix(raw: &str, app_data_dir: &Path) -> Result<Option<PathBuf>, PolicyError> {
    if raw == "~" {
        return Err(PolicyError::Denied(
            "bare '~' is disallowed; declare '$HOME' or a scoped subpath like '~/.my-app'".into(),
        ));
    }
    if raw == "$DATA" {
        return Ok(Some(app_data_dir.to_path_buf()));
    }
    if let Some(rest) = raw
        .strip_prefix("$DATA/")
        .or_else(|| raw.strip_prefix("$DATA\\"))
    {
        return Ok(Some(app_data_dir.join(rest)));
    }
    if raw == "$HOME" {
        let home = dirs::home_dir()
            .ok_or_else(|| PolicyError::InvalidPath("could not resolve $HOME".into()))?;
        return Ok(Some(home));
    }
    if let Some(rest) = raw
        .strip_prefix("~/")
        .or_else(|| raw.strip_prefix("~\\"))
        .or_else(|| raw.strip_prefix("$HOME/"))
        .or_else(|| raw.strip_prefix("$HOME\\"))
    {
        let home = dirs::home_dir()
            .ok_or_else(|| PolicyError::InvalidPath("could not resolve $HOME".into()))?;
        return Ok(Some(home.join(rest)));
    }
    Ok(None)
}

fn join_relative(
    app_root: &Path,
    app_data_dir: &Path,
    path: &Path,
) -> Result<PathBuf, PolicyError> {
    if let Some(s) = path.to_str() {
        if let Some(expanded) = expand_special_prefix(s, app_data_dir)? {
            return Ok(expanded);
        }
    }
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(app_root.join(path))
    }
}

fn resolve_configured_root(
    app_root: &Path,
    app_data_dir: &Path,
    raw: &str,
) -> Result<PathBuf, PolicyError> {
    let joined = join_relative(app_root, app_data_dir, Path::new(raw))?;
    if joined.exists() {
        joined
            .canonicalize()
            .map_err(|e| PolicyError::InvalidPath(format!("{raw}: {e}")))
    } else {
        normalize_target_path(app_root, app_data_dir, &joined)
    }
}

/// Finds out where a path that may not exist yet really leads, so `..` and symlinks cannot take a
/// write outside the allowed roots. A link counts even when its target is missing: writing through
/// it would create the target.
fn normalize_target_path(
    app_root: &Path,
    app_data_dir: &Path,
    raw: &Path,
) -> Result<PathBuf, PolicyError> {
    const MAX_LINKS: usize = 32;
    let invalid = |reason: String| PolicyError::InvalidPath(format!("{}: {reason}", raw.display()));

    let mut path = lexical_clean(&join_relative(app_root, app_data_dir, raw)?);
    for _ in 0..MAX_LINKS {
        let mut existing = path.as_path();
        let mut tail = Vec::new();
        while existing.symlink_metadata().is_err() {
            let (Some(name), Some(parent)) = (existing.file_name(), existing.parent()) else {
                return Err(invalid("no existing parent directory".into()));
            };
            tail.push(name.to_os_string());
            existing = parent;
        }
        let (mut out, resolved) = match existing.canonicalize() {
            Ok(dir) => (dir, true),
            Err(e) => {
                let target = existing.read_link().map_err(|_| invalid(e.to_string()))?;
                let parent = existing
                    .parent()
                    .and_then(|dir| dir.canonicalize().ok())
                    .ok_or_else(|| invalid(e.to_string()))?;
                (parent.join(target), false)
            }
        };
        out.extend(tail.iter().rev());
        if resolved {
            return Ok(out);
        }
        path = out;
    }
    Err(invalid("too many symbolic links".into()))
}

fn remap_ephemeral(mappings: &[(PathBuf, PathBuf)], path: PathBuf) -> PathBuf {
    for (orig, shadow) in mappings {
        if let Ok(rest) = path.strip_prefix(orig) {
            return if rest.as_os_str().is_empty() {
                shadow.clone()
            } else {
                shadow.join(rest)
            };
        }
    }
    path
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
        assert!(policy
            .check_fs_read(Path::new("./data/../secret.txt"))
            .is_err());
        assert!(policy.check_fs_write(Path::new("./out/report.csv")).is_ok());
        assert!(policy
            .check_fs_write(Path::new("./out/../pwn.txt"))
            .is_err());

        // Dynamic dropped file grant
        let secret = root.join("secret.txt");
        assert!(policy.check_fs_read(&secret).is_err());
        policy.grant_dropped_paths(std::slice::from_ref(&secret));
        assert!(policy.check_fs_read(&secret).is_ok());

        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn links_to_missing_files_are_judged_by_where_they_lead() {
        use std::os::unix::fs::symlink;
        let root = tmp_workspace("dangling");
        let cfg = PermissionsConfig {
            fs_read: vec!["./data".into()],
            fs_write: vec!["./data".into(), "./later".into()],
            ..Default::default()
        };
        fs::create_dir_all(root.join("disk")).unwrap();
        symlink("disk/unmounted", root.join("later")).unwrap();
        let policy = PermissionPolicy::from_config(&root, &cfg).unwrap();
        let real = root.canonicalize().unwrap();

        symlink(root.join("escaped.txt"), root.join("data/absolute")).unwrap();
        symlink("../escaped.txt", root.join("data/relative")).unwrap();
        symlink("relative", root.join("data/chain")).unwrap();
        symlink("../gone", root.join("data/dir")).unwrap();
        symlink("loop", root.join("data/loop")).unwrap();
        for link in ["absolute", "relative", "chain", "dir/new.txt", "loop"] {
            let path = Path::new("./data").join(link);
            assert!(policy.check_fs_write(&path).is_err(), "write {link}");
            assert!(
                policy.check_fs_read_path_allowed(&path).is_err(),
                "read {link}"
            );
        }

        symlink("inside.txt", root.join("data/fine")).unwrap();
        assert_eq!(
            policy.check_fs_write(Path::new("./data/fine")).unwrap(),
            real.join("data/inside.txt")
        );
        // A declared directory that is itself a link to something not there yet.
        assert_eq!(
            policy.check_fs_write(Path::new("./later/a.txt")).unwrap(),
            real.join("disk/unmounted/a.txt")
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn blocks_shells_and_unlisted_hosts() {
        let root = tmp_workspace("exec-net");
        let shells = [
            "sh",
            "BASH",
            "ksh",
            "tcsh",
            "cmd.exe",
            "Cmd.",
            "PowerShell.EXE",
            "pwsh.exe",
            "bash.exe",
            "zsh.cmd",
        ];
        let programs = ["git", "node", "osascript", "cmdlet"];
        let cfg = PermissionsConfig {
            exec: shells
                .iter()
                .chain(&programs)
                .map(|s| s.to_string())
                .collect(),
            net: vec!["api.github.com".into(), "*.example.com".into()],
            ..Default::default()
        };
        let policy = PermissionPolicy::from_config(&root, &cfg).unwrap();

        for program in programs {
            assert!(policy.check_exec(program).is_ok(), "{program}");
        }
        for shell in shells {
            assert!(policy.check_exec(shell).is_err(), "{shell}");
        }
        assert!(policy.check_exec("rm").is_err());

        assert!(policy.check_net_host("api.github.com").is_ok());
        assert!(policy.check_net_host("sub.example.com").is_ok());
        assert!(policy.check_net_host("example.com").is_err());
        assert!(policy
            .check_net_host("evil.example.com.attacker.io")
            .is_err());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn supports_home_subpaths_and_dialog_dir_writes() {
        let root = tmp_workspace("home-dir");
        // Bare '~' is explicitly rejected
        let bad_cfg = PermissionsConfig {
            fs_read: vec!["~".into()],
            ..Default::default()
        };
        assert!(PermissionPolicy::from_config(&root, &bad_cfg).is_err());

        let cfg = PermissionsConfig {
            fs_read: vec!["~/.potto-test-scope".into(), "./data".into()],
            fs_write: vec!["~/.potto-test-scope".into(), "$DIALOG".into()],
            ..Default::default()
        };
        let mut policy = PermissionPolicy::from_config(&root, &cfg).unwrap();
        assert!(policy
            .check_fs_read_path_allowed(Path::new("~/.potto-test-scope/missing.json"))
            .is_ok());
        assert!(policy
            .check_fs_read_path_allowed(Path::new("~/.potto-test-scope/../.ssh/id_rsa"))
            .is_err());
        assert!(policy
            .check_fs_write(Path::new("~/.potto-test-scope/sub/cfg.json"))
            .is_ok());

        // Directory grant allows writing nested files inside picked dir, but not sibling paths
        let picked = root.join("picked_proj");
        fs::create_dir_all(&picked).unwrap();
        assert!(policy
            .check_fs_write(&picked.join(".pi/settings.json"))
            .is_err());
        policy.grant_dialog_write_dir(&picked);
        assert!(policy
            .check_fs_write(&picked.join(".pi/settings.json"))
            .is_ok());
        assert!(policy.check_fs_write(&root.join("outside.txt")).is_err());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn app_data_permission_and_dollar_data_prefix_enforce_isolation() {
        let root = tmp_workspace("app-data");
        let data_dir = root.join("isolated-appdata");
        let cfg = PermissionsConfig {
            app_data: true,
            ..Default::default()
        };
        let policy =
            PermissionPolicy::from_config_with_data_dir(&root, &cfg, data_dir.clone()).unwrap();
        assert!(policy.app_data_allowed());
        assert!(policy
            .check_fs_write(Path::new("$DATA/settings.json"))
            .is_ok());
        assert!(policy
            .check_fs_read_path_allowed(Path::new("$DATA/settings.json"))
            .is_ok());
        assert!(policy
            .check_fs_write(Path::new("$DATA/../secret.txt"))
            .is_err());
        assert!(policy
            .check_fs_read_path_allowed(Path::new("$DATA/../secret.txt"))
            .is_err());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn isolate_local_write_dirs_redirects_relative_data_into_ephemeral_sandbox() {
        let root = tmp_workspace("ephemeral-local");
        let data_dir = root.join("ephemeral-sandbox");
        fs::create_dir_all(&data_dir).unwrap();
        let cfg = PermissionsConfig {
            fs_read: vec!["./data".into()],
            fs_write: vec!["./data".into()],
            ..Default::default()
        };
        let policy =
            PermissionPolicy::from_config_with_options(&root, &cfg, data_dir.clone(), true)
                .unwrap();

        // Pre-existing `./data/ok.txt` inside app_root is hidden during hermetic verify
        assert!(policy.check_fs_read(Path::new("./data/ok.txt")).is_err());

        // Writes go into `<data_dir>/__ephemeral_fs/data/...`, never mutating app_root
        let write_target = policy
            .check_fs_write(Path::new("./data/state.json"))
            .unwrap();
        assert!(
            write_target.starts_with(data_dir.canonicalize().unwrap().join("__ephemeral_fs/data"))
        );

        // Traversal out of `./data` is still blocked
        assert!(policy
            .check_fs_write(Path::new("./data/../secret.txt"))
            .is_err());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn an_app_without_permissions_gets_nothing() {
        let root = tmp_workspace("none");
        let deny = PermissionPolicy::from_config(&root, &PermissionsConfig::default()).unwrap();
        assert!(deny.check_notify().is_err());
        assert!(deny.check_shortcut().is_err());
        assert!(deny.check_paths_visible().is_err());

        let toml = "notify = true\nshortcut = true\nfs_read = [\"$DIALOG\"]";
        let cfg: PermissionsConfig = toml::from_str(toml).unwrap();
        let allow = PermissionPolicy::from_config(&root, &cfg).unwrap();
        assert!(allow.check_notify().is_ok());
        assert!(allow.check_shortcut().is_ok());
        assert!(allow.check_paths_visible().is_ok());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn enforces_pty_permission_modes_and_fs_watch_sandbox() {
        let root = tmp_workspace("pty-watch");

        // Default: pty disabled
        let default_pol =
            PermissionPolicy::from_config(&root, &PermissionsConfig::default()).unwrap();
        assert!(default_pol.check_pty(None).is_err());
        assert!(default_pol.check_pty(Some("zsh")).is_err());
        assert!(default_pol.pty_default_program().is_none());

        // pty = true: OS shells & exec allowlist allowed, arbitrary non-shell binaries blocked
        let true_cfg = PermissionsConfig {
            pty: PtyPermission::Bool(true),
            exec: vec!["git".into()],
            fs_read: vec!["./data".into()],
            ..Default::default()
        };
        let true_pol = PermissionPolicy::from_config(&root, &true_cfg).unwrap();
        assert!(true_pol.check_pty(None).is_ok());
        assert!(true_pol.check_pty(Some("zsh")).is_ok());
        assert!(true_pol.check_pty(Some("git")).is_ok());
        assert!(true_pol.check_pty(Some("rm")).is_err());
        assert!(true_pol.check_pty(Some("/bin/zsh")).is_err());
        assert!(true_pol.pty_default_program().is_some());

        // fs.watch reuses fs_read sandbox
        assert!(true_pol.check_fs_watch(Path::new("./data")).is_ok());
        assert!(true_pol.check_fs_watch(Path::new("./out")).is_err());

        // Explicit allowlist
        let list_cfg = PermissionsConfig {
            pty: PtyPermission::Programs(vec!["python3".into()]),
            ..Default::default()
        };
        let list_pol = PermissionPolicy::from_config(&root, &list_cfg).unwrap();
        assert!(list_pol.check_pty(Some("python3")).is_ok());
        assert!(list_pol.check_pty(Some("zsh")).is_err());
        assert_eq!(list_pol.pty_default_program().as_deref(), Some("python3"));

        let _ = fs::remove_dir_all(root);
    }
}
