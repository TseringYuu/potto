use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;

const SNAPSHOT_DIR: &str = ".potto/snapshots";
const BLOB_DIR: &str = "_blobs";
const MAX_SNAPSHOTS: usize = 5;
use crate::core::IGNORED_DIRS;

#[derive(Debug, Error)]
pub enum SnapshotError {
    #[error("snapshot '{0}' not found")]
    NotFound(String),
    #[error("snapshot IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("snapshot metadata error: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotMeta {
    pub id: String,
    pub created_ms: u128,
    pub digest: String,
    pub files: Vec<String>,
}

pub struct SnapshotStore {
    app_dir: PathBuf,
    store_dir: PathBuf,
}

impl SnapshotStore {
    pub fn new(app_dir: &Path) -> Self {
        Self {
            app_dir: app_dir.to_path_buf(),
            store_dir: app_dir.join(SNAPSHOT_DIR),
        }
    }

    pub fn capture(&self) -> Result<SnapshotMeta, SnapshotError> {
        fs::create_dir_all(&self.store_dir)?;
        let mut rel_files = Vec::new();
        collect_files(&self.app_dir, &self.app_dir, &mut rel_files)?;
        rel_files.sort();

        let mut hasher = Sha256::new();
        let mut file_blobs: Vec<(String, String, Vec<u8>)> = Vec::with_capacity(rel_files.len());
        for rel in &rel_files {
            let bytes = fs::read(self.app_dir.join(rel))?;
            let blob_hash = hex::encode(Sha256::digest(&bytes));
            hasher.update(rel.as_bytes());
            hasher.update(b"\0");
            hasher.update(blob_hash.as_bytes());
            hasher.update(b"\0");
            file_blobs.push((rel.clone(), blob_hash, bytes));
        }
        let digest = hex::encode(hasher.finalize());

        // Deduplicate if latest snapshot has identical content digest.
        let existing = self.list()?;
        if let Some(latest) = existing.last() {
            if latest.digest == digest {
                return Ok(latest.clone());
            }
        }

        let next_num = existing
            .last()
            .and_then(|m| m.id.strip_prefix("snap_"))
            .and_then(|n| n.parse::<u64>().ok())
            .unwrap_or(0)
            + 1;
        let id = format!("snap_{next_num:04}");
        let snap_dir = self.store_dir.join(&id);
        let files_dir = snap_dir.join("files");
        let blobs_dir = self.store_dir.join(BLOB_DIR);
        fs::create_dir_all(&files_dir)?;
        fs::create_dir_all(&blobs_dir)?;

        // Content-addressed hard-link dedup: unchanged large assets (fonts, images) share one inode
        // in `_blobs/` across snapshots instead of duplicating 50-250 MB on disk.
        for (rel, blob_hash, bytes) in file_blobs {
            let blob_path = blobs_dir.join(&blob_hash);
            if !blob_path.is_file() {
                fs::write(&blob_path, &bytes)?;
            }
            let dst = files_dir.join(&rel);
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)?;
            }
            if fs::hard_link(&blob_path, &dst).is_err() {
                fs::copy(&blob_path, &dst)?;
            }
        }

        let created_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let meta = SnapshotMeta {
            id,
            created_ms,
            digest,
            files: rel_files,
        };
        fs::write(
            snap_dir.join("meta.json"),
            serde_json::to_vec_pretty(&meta)?,
        )?;
        self.prune()?;
        Ok(meta)
    }

    pub fn list(&self) -> Result<Vec<SnapshotMeta>, SnapshotError> {
        if !self.store_dir.exists() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for entry in fs::read_dir(&self.store_dir)? {
            let entry = entry?;
            let meta_path = entry.path().join("meta.json");
            if meta_path.is_file() {
                let raw = fs::read(meta_path)?;
                if let Ok(meta) = serde_json::from_slice::<SnapshotMeta>(&raw) {
                    out.push(meta);
                }
            }
        }
        out.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(out)
    }

    pub fn restore(&self, id: &str) -> Result<SnapshotMeta, SnapshotError> {
        if id.is_empty()
            || id.contains('/')
            || id.contains('\\')
            || id.contains("..")
            || !id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return Err(SnapshotError::NotFound(id.to_string()));
        }
        let snap_dir = self.store_dir.join(id);
        let meta_path = snap_dir.join("meta.json");
        if !meta_path.is_file() {
            return Err(SnapshotError::NotFound(id.to_string()));
        }
        let meta: SnapshotMeta = serde_json::from_slice(&fs::read(meta_path)?)?;

        // Remove current user files that are not in the target snapshot.
        let mut current = Vec::new();
        collect_files(&self.app_dir, &self.app_dir, &mut current)?;
        for rel in current {
            if !meta.files.contains(&rel) {
                let _ = fs::remove_file(self.app_dir.join(&rel));
            }
        }

        let files_dir = snap_dir.join("files");
        for rel in &meta.files {
            let dst = self.app_dir.join(rel);
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(files_dir.join(rel), dst)?;
        }
        Ok(meta)
    }

    fn prune(&self) -> Result<(), SnapshotError> {
        let all = self.list()?;
        if all.len() <= MAX_SNAPSHOTS {
            return Ok(());
        }
        let to_remove = all.len() - MAX_SNAPSHOTS;
        for meta in all.into_iter().take(to_remove) {
            let _ = fs::remove_dir_all(self.store_dir.join(meta.id));
        }
        // Garbage-collect unreferenced blobs (Unix nlink <= 1 means no remaining snapshot references it).
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let blobs_dir = self.store_dir.join(BLOB_DIR);
            if let Ok(rd) = fs::read_dir(&blobs_dir) {
                for entry in rd.flatten() {
                    if let Ok(md) = entry.metadata() {
                        if md.is_file() && md.nlink() <= 1 {
                            let _ = fs::remove_file(entry.path());
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

fn collect_files(root: &Path, dir: &Path, out: &mut Vec<String>) -> Result<(), SnapshotError> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if path.is_dir() {
            if IGNORED_DIRS.contains(&name_str.as_ref()) {
                continue;
            }
            collect_files(root, &path, out)?;
        } else if path.is_file() {
            if name_str == ".DS_Store" || name_str.starts_with("._") {
                continue;
            }
            if let Ok(rel) = path.strip_prefix(root) {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captures_deduplicates_and_restores() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("potto-snap-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("index.html"), "<h1>v1</h1>").unwrap();

        let store = SnapshotStore::new(&dir);
        let s1 = store.capture().unwrap();
        let s1_dup = store.capture().unwrap();
        assert_eq!(s1.id, s1_dup.id);

        fs::write(dir.join("index.html"), "<h1>v2</h1>").unwrap();
        fs::write(dir.join("extra.js"), "console.log(2)").unwrap();
        let s2 = store.capture().unwrap();
        assert_ne!(s1.id, s2.id);

        store.restore(&s1.id).unwrap();
        assert_eq!(
            fs::read_to_string(dir.join("index.html")).unwrap(),
            "<h1>v1</h1>"
        );
        assert!(!dir.join("extra.js").exists());
        assert!(store.restore("../escape").is_err());

        let _ = fs::remove_dir_all(dir);
    }
}
