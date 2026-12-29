use crate::core::{replace_file, IGNORED_DIRS};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;

const SNAPSHOT_DIR: &str = ".potto/snapshots";
const BLOB_DIR: &str = "_blobs";
/// Names the snapshot that passed `potto verify` last.
const VERIFIED_FILE: &str = "verified";
const MAX_SNAPSHOTS: usize = 5;

#[derive(Debug, Error)]
pub enum SnapshotError {
    #[error("snapshot '{id}' not found; available: {available}")]
    NotFound { id: String, available: String },
    #[error("no previous snapshot to roll back to")]
    NoPrevious,
    #[error("could not restore everything: {0}")]
    Incomplete(String),
    #[error("{error}; the state before the rollback is in snapshot '{before}'")]
    Interrupted {
        error: Box<SnapshotError>,
        before: String,
    },
    #[error("snapshot IO error: {0}")]
    Io(#[from] io::Error),
    #[error("snapshot metadata error: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotMeta {
    pub id: String,
    pub created_ms: u128,
    pub digest: String,
    pub files: Vec<String>,
    /// Permission bits of the files. Snapshots from potto 0.9.0 and older do not have them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modes: Option<BTreeMap<String, u32>>,
    /// Symbolic links with what they lead to.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub links: BTreeMap<String, String>,
}

pub struct SnapshotStore {
    app_dir: PathBuf,
    store_dir: PathBuf,
}

/// What the app consists of at the moment. The content of the files is in the blob directory.
struct State {
    digest: String,
    blobs: BTreeMap<String, String>,
    modes: Option<BTreeMap<String, u32>>,
    links: BTreeMap<String, String>,
}

impl SnapshotStore {
    pub fn new(app_dir: &Path) -> Self {
        Self {
            app_dir: app_dir.to_path_buf(),
            store_dir: app_dir.join(SNAPSHOT_DIR),
        }
    }

    pub fn capture(&self) -> Result<SnapshotMeta, SnapshotError> {
        let _lock = self.lock()?;
        let state = self.read_state()?;
        self.save(state, None)
    }

    /// Restores a snapshot, by default the one before the current state. That stays available as a
    /// snapshot as well. Returns the restored one and the one of the state before.
    pub fn roll_back(
        &self,
        id: Option<&str>,
    ) -> Result<(SnapshotMeta, SnapshotMeta), SnapshotError> {
        let _lock = self.lock()?;
        let state = self.read_state()?;
        let mut all = self.list()?;
        let current = all.iter().rposition(|meta| meta.digest == state.digest);
        let target = match id {
            Some(id) => self.find(id)?,
            None => all[..current.unwrap_or(all.len())]
                .last()
                .cloned()
                .ok_or(SnapshotError::NoPrevious)?,
        };
        let before = match current {
            Some(index) => all.swap_remove(index),
            None => self.save(state, Some(&target.id))?,
        };
        match self.put_back(&target) {
            Ok(()) => Ok((target, before)),
            Err(error) => Err(SnapshotError::Interrupted {
                error: Box::new(error),
                before: before.id,
            }),
        }
    }

    /// Keeps a snapshot until another version of the app passes `potto verify`.
    pub fn mark_verified(&self, id: &str) -> Result<(), SnapshotError> {
        Ok(fs::write(self.store_dir.join(VERIFIED_FILE), id)?)
    }

    /// The snapshot that passed `potto verify` last.
    pub fn verified(&self) -> Option<SnapshotMeta> {
        let id = fs::read_to_string(self.store_dir.join(VERIFIED_FILE)).ok()?;
        self.find(id.trim()).ok()
    }

    /// Restores a snapshot. Changes since the latest one are lost, see `roll_back`.
    pub fn restore(&self, id: &str) -> Result<SnapshotMeta, SnapshotError> {
        let _lock = self.lock()?;
        let meta = self.find(id)?;
        self.put_back(&meta)?;
        Ok(meta)
    }

    /// Keeps other potto commands from changing the store until the file is dropped.
    fn lock(&self) -> io::Result<File> {
        fs::create_dir_all(&self.store_dir)?;
        let file = File::create(self.store_dir.join("lock"))?;
        // Some network drives do not have locks. There, only commands at the same time are a risk.
        let _ = file.lock();
        Ok(file)
    }

    fn read_state(&self) -> Result<State, SnapshotError> {
        let blobs_dir = self.store_dir.join(BLOB_DIR);
        fs::create_dir_all(&blobs_dir)?;
        let mut files = Vec::new();
        let mut links = BTreeMap::new();
        collect_files(&self.app_dir, &self.app_dir, &mut files, &mut links)?;
        files.sort();

        let mut hasher = Sha256::new();
        let mut blobs = BTreeMap::new();
        let mut modes = cfg!(unix).then(BTreeMap::new);
        for file in files {
            let path = self.app_dir.join(&file);
            let bytes = match fs::read(&path) {
                // A running app can have removed it since, for example the journal of a database.
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                result => result?,
            };
            let hash = hex::encode(Sha256::digest(&bytes));
            // Content-addressed: unchanged large assets (fonts, images) are on disk once, however
            // many snapshots they are in.
            let blob = blobs_dir.join(&hash);
            if !blob.is_file() {
                replace_file(&blob, &bytes)?;
            }
            hasher.update(format!("{file}\0{hash}\0"));
            if let (Some(modes), Some(mode)) = (&mut modes, mode_of(&path)?) {
                if mode != 0o644 {
                    hasher.update(format!("{mode:o}\0"));
                }
                modes.insert(file.clone(), mode);
            }
            blobs.insert(file, hash);
        }
        for (link, target) in &links {
            hasher.update(format!("{link}\0->{target}\0"));
        }
        Ok(State {
            digest: hex::encode(hasher.finalize()),
            blobs,
            modes,
            links,
        })
    }

    /// Makes a snapshot, unless it would be the same as the latest one. Old ones make way for it,
    /// but not `keep`.
    fn save(&self, state: State, keep: Option<&str>) -> Result<SnapshotMeta, SnapshotError> {
        let latest = self.list()?.pop();
        let number = latest.as_ref().map_or(0, |meta| number_of(&meta.id)) + 1;
        if let Some(latest) = latest.filter(|meta| meta.digest == state.digest) {
            return Ok(latest);
        }
        let id = format!("snap_{number:04}");
        let snap_dir = self.store_dir.join(&id);
        if snap_dir.exists() {
            // Left by a process that did not get to the end. Its files are linked to the blobs.
            fs::remove_dir_all(&snap_dir)?;
        }
        let files_dir = snap_dir.join("files");
        fs::create_dir_all(&files_dir)?;
        for (file, hash) in &state.blobs {
            let blob = self.store_dir.join(BLOB_DIR).join(hash);
            let dst = files_dir.join(file);
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)?;
            }
            if fs::hard_link(&blob, &dst).is_err() {
                fs::copy(&blob, &dst)?;
            }
        }
        let meta = SnapshotMeta {
            id,
            created_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
            digest: state.digest,
            files: state.blobs.into_keys().collect(),
            modes: state.modes,
            links: state.links,
        };
        fs::write(
            snap_dir.join("meta.json"),
            serde_json::to_vec_pretty(&meta)?,
        )?;
        self.prune(keep)?;
        Ok(meta)
    }

    /// All snapshots, from the oldest to the latest.
    pub fn list(&self) -> Result<Vec<SnapshotMeta>, SnapshotError> {
        if !self.store_dir.exists() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for entry in fs::read_dir(&self.store_dir)? {
            // Another command can be about to add or remove one.
            if let Ok(raw) = fs::read(entry?.path().join("meta.json")) {
                if let Ok(meta) = serde_json::from_slice::<SnapshotMeta>(&raw) {
                    out.push(meta);
                }
            }
        }
        out.sort_by_key(|meta| number_of(&meta.id));
        Ok(out)
    }

    fn find(&self, id: &str) -> Result<SnapshotMeta, SnapshotError> {
        let mut all = self.list()?;
        if let Some(index) = all.iter().position(|meta| meta.id == id) {
            return Ok(all.swap_remove(index));
        }
        let available = if all.is_empty() {
            "none".to_string()
        } else {
            let ids: Vec<String> = all.into_iter().map(|meta| meta.id).collect();
            ids.join(", ")
        };
        Err(SnapshotError::NotFound {
            id: id.to_string(),
            available,
        })
    }

    fn put_back(&self, meta: &SnapshotMeta) -> Result<(), SnapshotError> {
        let mut files = Vec::new();
        let mut links = BTreeMap::new();
        collect_files(&self.app_dir, &self.app_dir, &mut files, &mut links)?;

        // Goes on after a failure, for example with a file that another program has open, to leave
        // as little as possible of the other state.
        let mut failures = Vec::new();
        let mut attempt = |path: &str, result: io::Result<()>| {
            if let Err(error) = result {
                failures.push(format!("{path} ({error})"));
            }
        };
        let old_files = files.iter().filter(|file| !meta.files.contains(file));
        let old_links = links
            .iter()
            .filter(|(link, target)| meta.links.get(*link) != Some(target))
            .map(|(link, _)| link);
        for path in old_files.chain(old_links) {
            attempt(path, remove_link_or_file(&self.app_dir.join(path)));
        }
        let files_dir = self.store_dir.join(&meta.id).join("files");
        for file in &meta.files {
            let dst = self.app_dir.join(file);
            let mode = match &meta.modes {
                Some(modes) => modes.get(file).copied(),
                None => mode_of(&dst).ok().flatten(),
            };
            let restore = fs::read(files_dir.join(file))
                .and_then(|bytes| make_room(&dst).and_then(|()| replace_file(&dst, &bytes)))
                .and_then(|()| set_mode(&dst, mode));
            attempt(file, restore);
        }
        for (link, target) in &meta.links {
            if links.get(link) != Some(target) {
                let dst = self.app_dir.join(link);
                attempt(link, make_room(&dst).and_then(|()| make_link(target, &dst)));
            }
        }
        if !failures.is_empty() {
            return Err(SnapshotError::Incomplete(failures.join(", ")));
        }
        Ok(())
    }

    fn prune(&self, keep: Option<&str>) -> Result<(), SnapshotError> {
        let verified = self.verified().map(|meta| meta.id);
        let all = self.list()?;
        let excess = all.len().saturating_sub(MAX_SNAPSHOTS);
        let removable = all
            .iter()
            .filter(|meta| keep != Some(&meta.id) && verified.as_ref() != Some(&meta.id));
        for meta in removable.take(excess) {
            let _ = fs::remove_dir_all(self.store_dir.join(&meta.id));
        }
        // Garbage-collect unreferenced blobs (Unix nlink <= 1 means no remaining snapshot references it).
        #[cfg(unix)]
        if excess > 0 {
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

fn number_of(id: &str) -> u64 {
    id.strip_prefix("snap_")
        .and_then(|number| number.parse().ok())
        .unwrap_or(0)
}

/// Lists the files of the app, and its symbolic links without what is behind them: that can be
/// outside of the app, where a rollback must not change anything.
fn collect_files(
    root: &Path,
    dir: &Path,
    files: &mut Vec<String>,
    links: &mut BTreeMap<String, String>,
) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == ".DS_Store"
            || name.starts_with("._")
            || (!kind.is_file() && IGNORED_DIRS.contains(&name.as_ref()))
        {
            continue;
        }
        if kind.is_dir() {
            collect_files(root, &path, files, links)?;
            continue;
        }
        let rel = path.strip_prefix(root).unwrap_or(&path);
        let rel = rel.to_string_lossy().replace('\\', "/");
        if kind.is_symlink() {
            let target = fs::read_link(&path)?;
            links.insert(rel, target.to_string_lossy().into_owned());
        } else if kind.is_file() {
            files.push(rel);
        }
    }
    Ok(())
}

/// Makes a path available for a file or link.
fn make_room(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    match path.symlink_metadata() {
        // Whatever the app had in it is gone by now.
        Ok(meta) if meta.is_dir() => remove_empty_dirs(path),
        _ => Ok(()),
    }
}

fn remove_empty_dirs(dir: &Path) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            remove_empty_dirs(&entry.path())?;
        }
    }
    fs::remove_dir(dir)
}

fn remove_link_or_file(path: &Path) -> io::Result<()> {
    let result = fs::remove_file(path);
    if cfg!(windows) && result.is_err() && path.is_symlink() {
        // A link to a directory is removed like one there.
        return fs::remove_dir(path);
    }
    result
}

fn make_link(target: &str, link: &Path) -> io::Result<()> {
    #[cfg(unix)]
    return std::os::unix::fs::symlink(target, link);
    #[cfg(windows)]
    {
        use std::os::windows::fs::{symlink_dir, symlink_file};
        let is_dir = link.parent().is_some_and(|dir| dir.join(target).is_dir());
        if is_dir {
            symlink_dir(target, link)
        } else {
            symlink_file(target, link)
        }
    }
}

#[cfg(unix)]
fn mode_of(path: &Path) -> io::Result<Option<u32>> {
    use std::os::unix::fs::PermissionsExt;
    Ok(Some(fs::metadata(path)?.permissions().mode() & 0o777))
}

#[cfg(not(unix))]
fn mode_of(_path: &Path) -> io::Result<Option<u32>> {
    Ok(None)
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: Option<u32>) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    match mode {
        Some(mode) => fs::set_permissions(path, fs::Permissions::from_mode(mode)),
        None => Ok(()),
    }
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: Option<u32>) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct App(PathBuf);

    impl App {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("potto-snap-{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn write(&self, path: &str, content: &str) {
            let path = self.0.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }

        fn read(&self, path: &str) -> Option<String> {
            fs::read_to_string(self.0.join(path)).ok()
        }

        fn store(&self) -> SnapshotStore {
            SnapshotStore::new(&self.0)
        }
    }

    impl Drop for App {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn captures_deduplicates_and_restores() {
        let app = App::new();
        app.write("index.html", "<h1>v1</h1>");
        let store = app.store();
        let s1 = store.capture().unwrap();
        let s1_dup = store.capture().unwrap();
        assert_eq!(s1.id, s1_dup.id);

        app.write("index.html", "<h1>v2</h1>");
        app.write("extra.js", "console.log(2)");
        let s2 = store.capture().unwrap();
        assert_ne!(s1.id, s2.id);

        store.restore(&s1.id).unwrap();
        assert_eq!(app.read("index.html").unwrap(), "<h1>v1</h1>");
        assert_eq!(app.read("extra.js"), None);
        for id in ["../escape", "", "snap_9999"] {
            assert!(store.restore(id).is_err());
        }
    }

    #[test]
    fn a_rollback_loses_nothing() {
        let app = App::new();
        let store = app.store();
        assert!(matches!(
            store.roll_back(None),
            Err(SnapshotError::NoPrevious)
        ));
        app.write("index.html", "v1");
        let v1 = store.capture().unwrap();
        app.write("index.html", "v2");
        let v2 = store.capture().unwrap();

        // Work that no snapshot has yet.
        app.write("index.html", "draft");
        app.write("notes/new.md", "new");
        let (restored, draft) = store.roll_back(None).unwrap();
        assert_eq!(restored.id, v2.id);
        assert_eq!(app.read("index.html").unwrap(), "v2");
        assert_eq!(app.read("notes/new.md"), None);

        // The next one goes further back, not forward to the draft.
        let (restored, before) = store.roll_back(None).unwrap();
        assert_eq!((restored.id, before.id), (v1.id, v2.id));
        assert_eq!(app.read("index.html").unwrap(), "v1");
        assert!(store.roll_back(None).is_err());

        store.roll_back(Some(&draft.id)).unwrap();
        assert_eq!(app.read("index.html").unwrap(), "draft");
        assert_eq!(app.read("notes/new.md").unwrap(), "new");
    }

    #[test]
    fn keeps_the_snapshots_that_are_still_needed() {
        let app = App::new();
        let store = app.store();
        let mut ids = Vec::new();
        for version in 0..12 {
            app.write("index.html", &format!("v{version}"));
            ids.push(store.capture().unwrap().id);
            if version == 1 {
                store.mark_verified(&ids[1]).unwrap();
            }
        }
        let kept = |store: &SnapshotStore| -> Vec<String> {
            store.list().unwrap().into_iter().map(|m| m.id).collect()
        };
        assert_eq!(kept(&store).len(), MAX_SNAPSHOTS);
        assert_eq!(store.verified().unwrap().id, ids[1]);

        // Saving the current state must not push out the one to restore.
        let oldest = kept(&store)[1].clone();
        app.write("index.html", "draft");
        store.roll_back(Some(&oldest)).unwrap();
        assert_eq!(app.read("index.html").unwrap(), "v8");
        store.roll_back(Some(&ids[1])).unwrap();
        assert_eq!(app.read("index.html").unwrap(), "v1");

        // The order is by number, not by letter.
        let meta = store.list().unwrap().pop().unwrap();
        for id in ["snap_9999", "snap_10000"] {
            let dir = store.store_dir.join(id);
            fs::create_dir_all(&dir).unwrap();
            let meta = SnapshotMeta {
                id: id.into(),
                ..meta.clone()
            };
            fs::write(dir.join("meta.json"), serde_json::to_vec(&meta).unwrap()).unwrap();
        }
        app.write("index.html", "later");
        assert_eq!(store.capture().unwrap().id, "snap_10001");
    }

    #[test]
    fn restores_when_files_and_directories_have_changed_places() {
        let app = App::new();
        let store = app.store();
        app.write("a", "file");
        app.write("b/c/d", "in a directory");
        let v1 = store.capture().unwrap();
        fs::remove_file(app.0.join("a")).unwrap();
        fs::remove_dir_all(app.0.join("b")).unwrap();
        app.write("a/deep/er", "in a directory");
        app.write("b", "file");
        let v2 = store.capture().unwrap();

        store.restore(&v1.id).unwrap();
        assert_eq!(app.read("a").unwrap(), "file");
        assert_eq!(app.read("b/c/d").unwrap(), "in a directory");
        store.restore(&v2.id).unwrap();
        assert_eq!(app.read("a/deep/er").unwrap(), "in a directory");
        assert_eq!(app.read("b").unwrap(), "file");
    }

    #[cfg(unix)]
    #[test]
    fn restores_permissions_and_links_but_nothing_behind_them() {
        use std::os::unix::fs::symlink;
        let app = App::new();
        let outside = App::new();
        outside.write("shared.css", "shared");
        app.write("run.sh", "#!/bin/sh");
        app.write("key", "secret");
        app.write("locked", "v1");
        set_mode(&app.0.join("run.sh"), Some(0o755)).unwrap();
        set_mode(&app.0.join("key"), Some(0o600)).unwrap();
        set_mode(&app.0.join("locked"), Some(0o444)).unwrap();
        symlink(&outside.0, app.0.join("shared")).unwrap();
        symlink("shared", app.0.join("alias")).unwrap();
        symlink(".", app.0.join("loop")).unwrap();
        let store = app.store();
        let v1 = store.capture().unwrap();
        assert_eq!(v1.files, ["key", "locked", "run.sh"]);

        set_mode(&app.0.join("run.sh"), Some(0o644)).unwrap();
        let v2 = store.capture().unwrap();
        assert_ne!(v1.id, v2.id);
        fs::remove_file(app.0.join("key")).unwrap();
        fs::remove_file(app.0.join("locked")).unwrap();
        app.write("locked", "v2");
        set_mode(&app.0.join("locked"), Some(0o444)).unwrap();
        fs::remove_file(app.0.join("alias")).unwrap();
        app.write("alias/x", "a directory now");
        outside.write("new.css", "new");
        symlink(&outside.0, app.0.join("another")).unwrap();

        store.roll_back(Some(&v1.id)).unwrap();
        for (file, mode) in [("run.sh", 0o755), ("key", 0o600), ("locked", 0o444)] {
            assert_eq!(mode_of(&app.0.join(file)).unwrap(), Some(mode), "{file}");
        }
        assert_eq!(app.read("locked").unwrap(), "v1");
        let target = |link: &str| fs::read_link(app.0.join(link)).ok();
        assert_eq!(target("shared").as_ref(), Some(&outside.0));
        assert_eq!(target("alias"), Some("shared".into()));
        assert_eq!(target("another"), None);
        assert_eq!(outside.read("shared.css").unwrap(), "shared");
        assert_eq!(outside.read("new.css").unwrap(), "new");
    }

    #[test]
    fn reads_snapshots_of_older_versions() {
        let app = App::new();
        app.write("run.sh", "v1");
        let store = app.store();
        let v1 = store.capture().unwrap();
        let meta_path = store.store_dir.join(&v1.id).join("meta.json");
        let mut meta: serde_json::Value =
            serde_json::from_slice(&fs::read(&meta_path).unwrap()).unwrap();
        meta.as_object_mut().unwrap().remove("modes");
        fs::write(&meta_path, meta.to_string()).unwrap();
        app.write("run.sh", "v2");
        set_mode(&app.0.join("run.sh"), Some(0o755)).unwrap();
        store.roll_back(Some(&v1.id)).unwrap();
        assert_eq!(app.read("run.sh").unwrap(), "v1");
        #[cfg(unix)]
        assert_eq!(mode_of(&app.0.join("run.sh")).unwrap(), Some(0o755));
    }

    #[test]
    fn commands_at_the_same_time_get_whole_snapshots() {
        let app = App::new();
        for round in 0..20 {
            app.write("index.html", &format!("{round}"));
            let ids: Vec<String> = std::thread::scope(|scope| {
                let capture = || app.store().capture().unwrap().id;
                let commands: Vec<_> = (0..4).map(|_| scope.spawn(capture)).collect();
                commands.into_iter().map(|c| c.join().unwrap()).collect()
            });
            assert!(ids.iter().all(|id| *id == ids[0]), "{ids:?}");
        }
    }
}
