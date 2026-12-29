use anyhow::{Context, Result};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

/// Keeps the originals of the files that a migration in place changes or removes. A migration to
/// another directory leaves the originals alone, so there is nothing to save.
pub(super) struct Backup {
    place: Option<(PathBuf, PathBuf)>,
    saved: BTreeSet<String>,
}

impl Backup {
    pub fn new(project: Option<&PathBuf>) -> Self {
        let place = project.map(|project| {
            // What an earlier migration saved is older, and so closer to the original.
            let parent = project.join(".potto");
            let first = parent.join("migrate-backup");
            let others = (2..).map(|n| parent.join(format!("migrate-backup-{n}")));
            let mut dirs = std::iter::once(first).chain(others);
            let unused = dirs.find(|dir| !dir.exists()).unwrap_or_default();
            (project.clone(), unused)
        });
        Self {
            place,
            saved: BTreeSet::new(),
        }
    }

    /// Saves a file as it was before the migration, if there is one.
    pub fn save(&mut self, rel: &str) -> Result<()> {
        let Some((project, dir)) = &self.place else {
            return Ok(());
        };
        let original = project.join(rel);
        if !original.is_file() || self.saved.contains(rel) {
            return Ok(());
        }
        let copy = dir.join(rel);
        let parent = copy.parent().unwrap_or(dir);
        fs::create_dir_all(parent)
            .and_then(|()| fs::copy(&original, &copy))
            .with_context(|| format!("failed to back up {rel}; it was not changed"))?;
        self.saved.insert(rel.to_string());
        Ok(())
    }

    pub fn dir(&self) -> Option<&Path> {
        let (_, dir) = self.place.as_ref()?;
        (!self.saved.is_empty()).then_some(dir)
    }
}
