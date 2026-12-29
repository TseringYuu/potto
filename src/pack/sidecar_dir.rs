//! Copies the `bundle_dir` of a sidecar into the packed app.

use anyhow::{Context, Result};
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Copies a directory and returns the files in it, relative to it. With `keep_links`, symbolic links
/// that lead to another place in the directory stay links. Any other link would not work in the app
/// and is left out with a warning.
pub fn copy(
    src: &Path,
    dst: &Path,
    keep_links: bool,
    warnings: &mut Vec<String>,
) -> Result<Vec<PathBuf>> {
    let mut copy = Copy {
        src: src
            .canonicalize()
            .with_context(|| format!("cannot read {}", src.display()))?,
        dst,
        keep_links: keep_links && cfg!(unix),
        files: Vec::new(),
        warnings,
    };
    copy.directory(Path::new(""))
        .with_context(|| format!("cannot copy {}", src.display()))?;
    Ok(copy.files)
}

struct Copy<'a> {
    src: PathBuf,
    dst: &'a Path,
    keep_links: bool,
    files: Vec<PathBuf>,
    warnings: &'a mut Vec<String>,
}

impl Copy<'_> {
    fn directory(&mut self, directory: &Path) -> Result<()> {
        fs::create_dir_all(self.dst.join(directory))?;
        let mut entries: Vec<_> =
            fs::read_dir(self.src.join(directory))?.collect::<Result<_, _>>()?;
        entries.sort_by_key(fs::DirEntry::file_name);
        for entry in entries {
            let name = entry.file_name();
            if name == ".DS_Store" || name.to_string_lossy().starts_with("._") {
                continue;
            }
            let path = directory.join(name);
            let kind = entry.file_type()?;
            if kind.is_dir() {
                self.directory(&path)?;
            } else if kind.is_symlink() {
                self.link(path)?;
            } else if kind.is_file() {
                self.file(path)?;
            }
        }
        Ok(())
    }

    fn file(&mut self, path: PathBuf) -> Result<()> {
        fs::copy(self.src.join(&path), self.dst.join(&path))
            .with_context(|| path.display().to_string())?;
        self.files.push(path);
        Ok(())
    }

    fn link(&mut self, path: PathBuf) -> Result<()> {
        let link = self.src.join(&path);
        let target = fs::read_link(&link)?;
        let leads_inside = stays_inside(&path, &target)
            && link
                .canonicalize()
                .is_ok_and(|target| target.starts_with(&self.src));
        if leads_inside && self.keep_links {
            #[cfg(unix)]
            std::os::unix::fs::symlink(target, self.dst.join(path))?;
        } else if leads_inside && link.is_file() {
            self.file(path)?;
        } else {
            self.warnings.push(format!(
                "sidecar: left out {}, a link to {} that would not work in the app",
                link.display(),
                target.display()
            ));
        }
        Ok(())
    }
}

/// Whether the target of a link, as written, does not leave the directory on the way.
fn stays_inside(link: &Path, target: &Path) -> bool {
    let mut depth = link.components().count() - 1;
    for part in target.components() {
        match part {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir if depth > 0 => depth -= 1,
            _ => return false,
        }
    }
    true
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn keeps_links_that_work_in_the_app_and_names_the_others() {
        let dir = std::env::temp_dir().join(format!("potto-sidecar-{}", uuid::Uuid::new_v4()));
        let src = dir.join("node");
        fs::create_dir_all(src.join("lib/v1")).unwrap();
        fs::write(src.join("lib/v1/tool"), "tool").unwrap();
        fs::set_permissions(src.join("lib/v1/tool"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(src.join(".DS_Store"), "x").unwrap();
        fs::write(dir.join("secret"), "x").unwrap();
        for (link, target) in [
            ("tool", "lib/v1/tool"),
            ("lib/current", "v1"),
            ("lib/v1/up", "../../lib"),
            ("missing", "lib/v2"),
            ("absolute", dir.join("node/lib").to_str().unwrap()),
            ("outside", "../secret"),
            ("around", "../node/lib"),
        ] {
            symlink(target, src.join(link)).unwrap();
        }

        let mut warnings = Vec::new();
        let files = copy(&src, &dir.join("mac"), true, &mut warnings).unwrap();
        assert_eq!(files, [Path::new("lib/v1/tool")]);
        let target = |link: &str| fs::read_link(dir.join("mac").join(link)).ok();
        assert_eq!(target("tool"), Some("lib/v1/tool".into()));
        assert_eq!(target("lib/current"), Some("v1".into()));
        assert_eq!(target("lib/v1/up"), Some("../../lib".into()));
        let mode = fs::metadata(dir.join("mac/tool")).unwrap().permissions();
        assert_eq!(mode.mode() & 0o777, 0o755);
        for (link, warning) in ["absolute", "around", "missing", "outside"]
            .iter()
            .zip(&warnings)
        {
            assert!(target(link).is_none());
            assert!(
                warning.contains(&format!("/{link}, a link to ")),
                "{warning}"
            );
        }
        assert_eq!(warnings.len(), 4);
        assert!(!dir.join("mac/.DS_Store").exists());

        // A zip file or an installer for Windows has no links.
        let mut warnings = Vec::new();
        let files = copy(&src, &dir.join("win"), false, &mut warnings).unwrap();
        assert_eq!(files, [Path::new("lib/v1/tool"), Path::new("tool")]);
        assert_eq!(fs::read(dir.join("win/tool")).unwrap(), b"tool");
        assert_eq!(warnings.len(), 6);
        fs::remove_dir_all(dir).unwrap();
    }
}
