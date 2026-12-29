use super::*;
use crate::core::import_scan::scan_script;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Mutex;

/// A server with files by path. Those that start with `-> ` redirect.
struct Registry {
    url: String,
    files: Arc<Mutex<HashMap<String, String>>>,
}

impl Registry {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let files: Arc<Mutex<HashMap<String, String>>> = Arc::default();
        let served = files.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut lines = BufReader::new(&stream).lines().map_while(Result::ok);
                let request = lines.next().unwrap_or_default();
                lines.take_while(|line| !line.is_empty()).for_each(drop);
                let path = request.split(' ').nth(1).unwrap_or_default();
                let file = served.lock().unwrap().get(path).cloned();
                let (status, extra, body) = match &file {
                    None => ("404 Not Found", String::new(), ""),
                    Some(body) => match body.strip_prefix("-> ") {
                        Some(to) => ("302 Found", format!("location: {to}\r\n"), ""),
                        None => ("200 OK", String::new(), body.as_str()),
                    },
                };
                let kind = match path.contains(".css") {
                    true => "text/css",
                    false => "application/javascript",
                };
                let _ = write!(
                    &stream,
                    "HTTP/1.1 {status}\r\ncontent-type: {kind}\r\ncontent-length: {}\r\nconnection: close\r\n{extra}\r\n{body}",
                    body.len()
                );
            }
        });
        Self { url, files }
    }

    fn set(&self, path: &str, body: &str) {
        self.files.lock().unwrap().insert(path.into(), body.into());
    }

    /// Makes a version of a package available and the latest one for `^major.0.0`.
    fn publish(&self, package: &str, version: &str, code: &str) {
        let major = version.split('.').next().unwrap();
        let entry = format!(
            "/* esm.sh - {package}@{version} */\nexport * from \"/{package}@{version}/es2022/{package}.mjs\";\n"
        );
        for range in [version, &format!("%5E{major}.0.0")] {
            self.set(&format!("/{package}@{range}?target=es2022"), &entry);
            let to = format!("-> /{package}@{version}/theme.css");
            self.set(&format!("/{package}@{range}/theme.css"), &to);
        }
        self.set(&format!("/{package}@{version}/es2022/{package}.mjs"), code);
        let css = format!("/* {package} {version} */");
        self.set(&format!("/{package}@{version}/theme.css"), &css);
    }
}

/// An app that uses `lib`, which uses some version 2 of `dep`.
struct Project {
    dir: PathBuf,
    registry: String,
    fallback: Option<String>,
    manifest: AppManifest,
    scan: AppImportScan,
}

impl Project {
    fn new(registry: &Registry) -> Self {
        let code = "import { dep } from \"/dep@^2.0.0?target=es2022\";\nexport const lib = dep;\n";
        registry.publish("lib", "1.0.0", code);
        registry.publish("dep", "2.1.0", "export const dep = \"2.1.0\";\n");
        let toml =
            "id = \"dev.test.lock\"\nname = \"Lock\"\n[deps]\nlib = \"1.0.0\"\ndep = \"^2.0.0\"\n";
        let mut manifest: AppManifest = toml::from_str(toml).unwrap();
        manifest.build.registry = Some(registry.url.clone());
        let mut scan = AppImportScan::default();
        let code = "import * as lib from \"lib\";\nimport \"dep/theme.css\";\n";
        scan_script(code, oxc_span::SourceType::ts(), &mut scan);
        let dir = std::env::temp_dir().join(format!("potto-deps-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(dir.join("cache")).unwrap();
        Self {
            dir,
            registry: registry.url.clone(),
            fallback: None,
            manifest,
            scan,
        }
    }

    fn sync(&self, force: bool) -> Result<bool> {
        let (_, stats) = super::sync(&self.dir, &self.manifest, &self.scan, force, |use_cache| {
            Ok(Fetcher::from_parts(
                reqwest::Client::builder().no_proxy().build()?,
                self.dir.join("cache"),
                use_cache,
                self.registry.clone(),
                self.fallback.clone(),
            ))
        })?;
        Ok(stats.is_some())
    }

    fn lock(&self) -> PottoLock {
        load_lock(&self.dir).unwrap()
    }

    /// What is on disk, by name.
    fn installed(&self) -> BTreeMap<String, String> {
        let entries = fs::read_dir(self.dir.join(PKG_SUBDIR)).unwrap().flatten();
        entries
            .map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                (name, fs::read_to_string(entry.path()).unwrap())
            })
            .collect()
    }

    /// As if the project had been checked out on another computer.
    fn forget_downloads(&self) {
        fs::remove_dir_all(self.dir.join(".potto")).unwrap();
        fs::remove_dir_all(self.dir.join("cache")).unwrap();
        fs::create_dir_all(self.dir.join("cache")).unwrap();
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn an_unchanged_lock_gives_the_same_files() {
    let registry = Registry::start();
    let project = Project::new(&registry);
    assert!(project.sync(false).unwrap());
    let (lock, installed) = (project.lock(), project.installed());
    assert_eq!(installed.len(), lock.files.len());
    assert!(installed
        .values()
        .any(|code| code.contains("dep = \"2.1.0\"")));
    assert!(installed.values().any(|code| code == "/* dep 2.1.0 */"));
    let versions = lock.resolved.as_ref().unwrap();
    assert_eq!(versions.len(), 2, "{versions:?}");
    assert!(versions.values().all(|version| version == "2.1.0"));
    assert!(!project.sync(false).unwrap());

    // Newer versions do not get in by themselves.
    registry.publish("dep", "2.2.0", "export const dep = \"2.2.0\";\n");
    project.forget_downloads();
    assert!(project.sync(false).unwrap());
    assert_eq!(project.installed(), installed);
    assert_eq!(project.lock().files, lock.files);
    assert_eq!(project.lock().resolved, lock.resolved);
    fs::remove_dir_all(project.dir.join("cache")).unwrap();
    assert!(project.sync(true).unwrap());
    let installed = project.installed();
    assert!(installed
        .values()
        .any(|code| code.contains("dep = \"2.2.0\"")));
    assert!(installed.values().any(|code| code == "/* dep 2.2.0 */"));
    assert_eq!(installed.len(), project.lock().files.len());
}

#[test]
fn repairs_files_that_are_not_those_of_the_lock() {
    let registry = Registry::start();
    let project = Project::new(&registry);
    project.sync(false).unwrap();
    let installed = project.installed();
    let (name, code) = installed
        .iter()
        .find(|(_, code)| code.contains("const dep"))
        .unwrap();
    let path = project.dir.join(PKG_SUBDIR).join(name);
    let manipulated = code.replace("2.1.0", "6.6.6");
    fs::write(&path, &manipulated).unwrap();
    assert!(project.sync(false).unwrap());
    assert_eq!(project.installed(), installed);

    // The same with the cache.
    fs::remove_file(&path).unwrap();
    let cached = fs::read_dir(project.dir.join("cache")).unwrap().flatten();
    let cached = cached
        .map(|entry| entry.path())
        .find(|path| fs::read_to_string(path).unwrap() == *code)
        .unwrap();
    fs::write(&cached, &manipulated).unwrap();
    assert!(project.sync(false).unwrap());
    assert_eq!(project.installed(), installed);
    assert_eq!(&fs::read_to_string(&cached).unwrap(), code);
}

#[test]
fn does_not_accept_other_content_for_the_same_version() {
    let registry = Registry::start();
    let project = Project::new(&registry);
    project.sync(false).unwrap();
    let lock = fs::read(project.dir.join(LOCK_FILE)).unwrap();

    registry.set(
        "/dep@2.1.0/es2022/dep.mjs",
        "export const dep = \"other\";\n",
    );
    project.forget_downloads();
    let error = project.sync(false).unwrap_err().to_string();
    assert!(error.contains("/dep@2.1.0/es2022/dep.mjs"), "{error}");
    assert!(error.contains("--force"), "{error}");
    assert!(!project.dir.join(PKG_SUBDIR).exists());
    assert_eq!(fs::read(project.dir.join(LOCK_FILE)).unwrap(), lock);

    project.sync(true).unwrap();
    let installed = project.installed();
    assert!(installed.values().any(|code| code.contains("other")));
    assert!(!project.sync(false).unwrap());
}

#[test]
fn a_failed_sync_changes_nothing() {
    let registry = Registry::start();
    let mut project = Project::new(&registry);
    project.sync(false).unwrap();
    let (lock, installed) = (project.lock(), project.installed());
    project.manifest.deps.insert("typo".into(), "1.0.0".into());
    scan_script(
        "import * as typo from \"typo\";",
        oxc_span::SourceType::ts(),
        &mut project.scan,
    );
    assert!(project.sync(false).is_err());
    assert_eq!(project.installed(), installed);
    assert_eq!(project.lock().files, lock.files);
}

#[test]
fn reads_the_versions_from_a_lock_that_does_not_list_them() {
    let registry = Registry::start();
    let project = Project::new(&registry);
    project.sync(false).unwrap();
    let mut old = project.lock();
    old.resolved = None;
    let save = |lock: &PottoLock| {
        let json = serde_json::to_string(lock).unwrap();
        fs::write(project.dir.join(LOCK_FILE), json).unwrap();
    };
    save(&old);
    assert!(!project.sync(false).unwrap());
    registry.publish("dep", "2.2.0", "export const dep = \"2.2.0\";\n");
    project.forget_downloads();
    project.sync(false).unwrap();
    assert_eq!(project.lock().files, old.files);
    assert_eq!(project.lock().resolved.unwrap().len(), 2);

    // Such a lock cannot say whether a difference is all right.
    save(&old);
    registry.set(
        "/dep@2.1.0/es2022/dep.mjs",
        "export const dep = \"other\";\n",
    );
    project.forget_downloads();
    project.sync(false).unwrap();
    assert_ne!(project.lock().files, old.files);
}

#[test]
fn the_registry_that_answers_makes_no_difference() {
    let registry = Registry::start();
    let mut project = Project::new(&registry);
    project.sync(false).unwrap();
    let (lock, installed) = (project.lock(), project.installed());

    // The lock is for the first registry, which cannot be reached any more.
    let mirror = Registry::start();
    *mirror.files.lock().unwrap() = registry.files.lock().unwrap().clone();
    let unused = TcpListener::bind("127.0.0.1:0").unwrap();
    let gone = format!("http://{}", unused.local_addr().unwrap());
    drop(unused);
    let text = serde_json::to_string(&lock).unwrap();
    let text = text.replace(&registry.url, &gone);
    project.registry = gone.clone();
    project.manifest.build.registry = Some(gone);
    project.fallback = Some(mirror.url.clone());
    let mut lock: PottoLock = serde_json::from_str(&text).unwrap();
    lock.deps_digest = compute_deps_digest(&project.manifest, &project.scan);
    lock.resolved = None;
    fs::write(
        project.dir.join(LOCK_FILE),
        serde_json::to_string(&lock).unwrap(),
    )
    .unwrap();
    project.forget_downloads();
    project.sync(false).unwrap();
    let urls: Vec<String> = project.lock().files.into_values().map(|f| f.url).collect();
    assert!(
        urls.iter().all(|url| url.starts_with(&project.registry)),
        "{urls:?}"
    );
    assert_eq!(project.installed().len(), installed.len());
    project.forget_downloads();
    assert!(project.sync(false).unwrap());
}
