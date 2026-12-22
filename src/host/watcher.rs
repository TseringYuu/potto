use crate::host::HostEvent;
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};
use tao::event_loop::EventLoopProxy;

const IGNORED: &[&str] = &[".potto", ".git", "target", "dist", "node_modules"];

/// Lightweight polling watcher for `potto dev` that hot-reloads whenever app files change.
pub fn spawn_dev_watcher(
    rt: &tokio::runtime::Runtime,
    app_dir: PathBuf,
    proxy: EventLoopProxy<HostEvent>,
) {
    rt.spawn(async move {
        let mut last = dir_fingerprint(&app_dir);
        loop {
            tokio::time::sleep(Duration::from_millis(300)).await;
            let now = dir_fingerprint(&app_dir);
            if now != last {
                last = now;
                if proxy.send_event(HostEvent::DevReload).is_err() {
                    break;
                }
            }
        }
    });
}

fn dir_fingerprint(root: &Path) -> String {
    let mut entries = Vec::new();
    collect(root, root, &mut entries);
    entries.sort();
    let mut hasher = Sha256::new();
    for line in entries {
        hasher.update(line.as_bytes());
        hasher.update(b"\n");
    }
    hex::encode(hasher.finalize())
}

fn collect(root: &Path, dir: &Path, out: &mut Vec<String>) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for item in rd.flatten() {
        let path = item.path();
        let name = item.file_name();
        let name_str = name.to_string_lossy();
        if path.is_dir() {
            if IGNORED.contains(&name_str.as_ref()) {
                continue;
            }
            collect(root, &path, out);
        } else if let Ok(meta) = item.metadata() {
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let rel = path.strip_prefix(root).unwrap_or(&path);
            out.push(format!(
                "{}:{}:{}",
                rel.to_string_lossy(),
                meta.len(),
                mtime
            ));
        }
    }
}
