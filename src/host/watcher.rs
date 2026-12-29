use crate::host::{HostEvent, SharedAppState};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime};
use tao::event_loop::EventLoopProxy;

const IGNORED: &[&str] = &[".potto", ".git", "target", "dist", "node_modules"];

/// The files of an app with their size and the time of the last change.
type Files = BTreeMap<PathBuf, (u64, Option<SystemTime>)>;

/// Lightweight polling watcher for `potto dev` that hot-reloads whenever app files change.
///
/// Directories in the app that it may write to (`fs_write`) do not count: what the app saves when
/// it starts would reload it again and again.
pub fn spawn_dev_watcher(
    rt: &tokio::runtime::Runtime,
    shared: Arc<RwLock<SharedAppState>>,
    proxy: EventLoopProxy<HostEvent>,
) {
    let directories = move || {
        let state = shared.read().ok()?;
        let written = state.policy.writable_dirs().to_vec();
        Some((state.app_dir.clone(), written))
    };
    rt.spawn(async move {
        let Some((app_dir, written)) = directories() else {
            return;
        };
        let mut last = list_files(&app_dir, &written);
        loop {
            tokio::time::sleep(Duration::from_millis(300)).await;
            let Some((app_dir, written)) = directories() else {
                return;
            };
            let now = list_files(&app_dir, &written);
            // A permission that is new in `app.toml` is not a change of these files.
            last.retain(|path, _| {
                let mut dirs = written.iter().filter(|dir| **dir != app_dir);
                !dirs.any(|dir| dir.starts_with(&app_dir) && path.starts_with(dir))
            });
            if now != last {
                last = now;
                if proxy.send_event(HostEvent::DevReload).is_err() {
                    break;
                }
            }
        }
    });
}

fn list_files(app_dir: &Path, written: &[PathBuf]) -> Files {
    let mut files = Files::new();
    collect(app_dir, written, &mut files);
    files
}

fn collect(dir: &Path, written: &[PathBuf], out: &mut Files) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for item in rd.flatten() {
        let mut path = item.path();
        let Ok(mut meta) = item.metadata() else {
            continue;
        };
        if meta.is_symlink() {
            // Shared files are often linked. A link to a directory that it is in itself has no end.
            let Ok(target) = path.canonicalize() else {
                continue;
            };
            let Ok(target_meta) = fs::metadata(&target) else {
                continue;
            };
            if target_meta.is_dir() && dir.starts_with(&target) {
                continue;
            }
            meta = target_meta;
            path = target;
        }
        if !meta.is_dir() {
            out.insert(path, (meta.len(), meta.modified().ok()));
        } else if !IGNORED.contains(&item.file_name().to_string_lossy().as_ref())
            && !written.contains(&path)
        {
            collect(&path, written, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_the_app_writes_is_not_a_change_of_the_app() {
        let dir = std::env::temp_dir().join(format!("potto-watch-{}", uuid::Uuid::new_v4()));
        for sub in ["app/src", "app/data", "app/node_modules", "shared"] {
            fs::create_dir_all(dir.join(sub)).unwrap();
        }
        let dir = dir.canonicalize().unwrap();
        let app = dir.join("app");
        fs::write(app.join("index.html"), "1").unwrap();
        fs::write(dir.join("shared/theme.css"), "1").unwrap();
        let written = [app.clone(), app.join("data")];
        let mut last = list_files(&app, &written);
        let mut changed = |files: &[&str]| {
            for file in files {
                fs::write(dir.join(file), "another length").unwrap();
            }
            let now = list_files(&app, &written);
            std::mem::replace(&mut last, now.clone()) != now
        };
        assert!(!changed(&["app/data/state.json", "app/node_modules/x.js"]));
        assert!(changed(&["app/index.html"]));
        assert!(changed(&["app/src/new.ts"]));
        assert!(!changed(&[]));

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink("../shared", app.join("shared")).unwrap();
            symlink("..", app.join("src/up")).unwrap();
            symlink("../../app", app.join("src/self")).unwrap();
            symlink("missing", app.join("dangling")).unwrap();
            assert!(changed(&[]));
            assert!(changed(&["shared/theme.css"]));
            assert!(!changed(&["app/data/state.json"]));
        }
        fs::remove_dir_all(&dir).unwrap();
    }
}
