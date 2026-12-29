mod page;

use crate::core::deps::{self, PKG_SUBDIR};
use crate::core::html_inject::{
    inject_runtime_head, inject_runtime_head_with_entry, synthesize_js_entry_html,
};
use crate::core::html_scan;
use crate::core::manifest::AppManifest;
use crate::core::pack_graph;
use crate::core::transpiler::{self, TranspileConfig};
use crate::host::protocol::SYS_JS;
use crate::pack::{dir_size_bytes, sanitize_bundle_name, PackOptions};
use anyhow::{anyhow, Result};
use page::Site;
use percent_encoding::percent_decode_str;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::Instant;

const WEB_BRIDGE_JS: &str = include_str!("../../runtime-js/web_bridge.js");

pub fn pack_web(app_dir: &Path, manifest: &AppManifest, opts: &PackOptions) -> Result<Value> {
    let started = Instant::now();
    let (lock_opt, _) = deps::ensure_synced(app_dir, manifest, false)?;
    let mut cfg = TranspileConfig::from_manifest(app_dir, manifest);
    if let Some(ref lock) = lock_opt {
        cfg.import_map = lock.imports.clone();
    }
    let imports = &cfg.import_map;

    let folder = slugify_web_folder(&manifest.name);
    let out_dir = opts.out_dir.join(format!("{folder}-web"));
    if out_dir.exists() {
        fs::remove_dir_all(&out_dir)?;
    }
    fs::create_dir_all(out_dir.join("__potto__"))?;

    let reach = pack_graph::collect_reachable_files_with_warnings(app_dir, manifest)?;
    let mut warnings: Vec<String> = reach.warnings;
    let site = export_reachable_files(app_dir, &out_dir, manifest, &cfg, &reach.files)?;
    let mut exported = site.paths().len();

    // Copy mirrored offline packages into `__pkg__/`
    if let Some(ref lock) = lock_opt {
        let pkg_out = out_dir.join("__pkg__");
        fs::create_dir_all(&pkg_out)?;
        let pkg_src = app_dir.join(PKG_SUBDIR);
        for fname in lock.files.keys() {
            let src = pkg_src.join(fname);
            if src.is_file() {
                let raw = fs::read(&src)?;
                if let Ok(text) = std::str::from_utf8(&raw) {
                    let rewritten = text
                        .replace("\"/__pkg__/", "\"./")
                        .replace("'/__pkg__/", "'./")
                        .replace("(/__pkg__/", "(./");
                    fs::write(pkg_out.join(fname), rewritten)?;
                } else {
                    fs::write(pkg_out.join(fname), raw)?;
                }
                exported += 1;
            }
        }
    }

    // Write graceful browser runtime bridge (`env = "web"`) + `potto:sys` re-exporter.
    fs::write(out_dir.join("__potto__/bridge.js"), WEB_BRIDGE_JS)?;
    fs::write(out_dir.join("__potto__/sys.js"), SYS_JS)?;
    exported += 2;

    // Materialize `/__potto__/css?href=...` imports into real static ESM CSS loader files
    // across BOTH user exported JS AND mirrored `__pkg__/*.mjs` modules (e.g. Semi UI).
    let mut created_shims = BTreeMap::<String, String>::new();
    for path in site.paths() {
        finalize_file(&out_dir, path, &site, imports, &mut created_shims)?;
    }
    let pkg_out_dir = out_dir.join("__pkg__");
    if pkg_out_dir.is_dir() {
        finalize_pkg_css_imports(&out_dir, &pkg_out_dir, imports, &mut created_shims)?;
    }
    let css_shims = created_shims.len();
    exported += css_shims;

    // The start page is the one at `/` in the desktop app, wherever its source is.
    let entry = manifest
        .entry
        .trim_start_matches("./")
        .trim_start_matches('/');
    let mut start_page = if manifest.is_js_entry() {
        synthesize_js_entry_html(&manifest.name, entry, "", imports)
    } else {
        let raw = fs::read_to_string(app_dir.join(entry))?;
        inject_runtime_head_with_entry(&raw, "", imports, Some(entry))
    };
    if let Some(ref icon) = manifest.icon {
        add_icon(&mut start_page, icon);
    }
    let start_page = page::relocate_page(&start_page, "index.html", &site);
    fs::write(out_dir.join("index.html"), start_page)?;
    if !site.contains("index.html") {
        exported += 1;
    } else if entry != "index.html" {
        warnings.push(format!(
            "index.html is left out of the web export: the start page made from {entry} takes its place"
        ));
    }

    let is_html = |path: &&str| matches!(extension_of(path).as_str(), "html" | "htm");
    let other_pages = site
        .paths()
        .filter(is_html)
        .filter(|path| *path != entry && *path != "index.html");
    for path in std::iter::once("index.html").chain(other_pages) {
        let Ok(html) = fs::read_to_string(out_dir.join(path)) else {
            continue;
        };
        if page::is_document(&html) {
            for url in page::missing_files(&html, path, &out_dir) {
                warnings.push(format!(
                    "{path} loads {url}, which is not in the web export"
                ));
            }
        }
    }

    if !manifest.permissions.exec.is_empty() {
        warnings.push(
            "app.toml declares [permissions].exec (unavailable in browser web builds)".into(),
        );
    }
    if manifest.permissions.pty.is_enabled() {
        warnings.push(
            "app.toml declares [permissions].pty (native PTY is desktop-only; check potto.env === 'web')".into(),
        );
    }
    if !manifest.sidecars.is_empty() {
        warnings.push(
            "app.toml declares [sidecars.*] (bundled native sidecars are desktop-only; check potto.env === 'web')".into(),
        );
    }
    if manifest.permissions.db {
        warnings.push("app.toml declares [permissions].db (SQLite is desktop-only; check potto.env === 'web' for browser fallback)".into());
    }

    Ok(json!({
        "ok": true,
        "target": "web",
        "output": out_dir.to_string_lossy(),
        "duration_ms": started.elapsed().as_millis(),
        "total_bytes": dir_size_bytes(&out_dir),
        "files_exported": exported,
        "ts_transpiled": site.renamed(),
        "css_shims": css_shims,
        "warnings": warnings,
    }))
}

fn export_reachable_files(
    root: &Path,
    out_root: &Path,
    manifest: &AppManifest,
    cfg: &TranspileConfig,
    reachable: &[String],
) -> Result<Site> {
    let mut site = Site::default();
    for rel_str in reachable {
        let rel = Path::new(rel_str);
        let path = root.join(rel);
        if !path.is_file() {
            continue;
        }
        let is_compiled = transpiler::is_script_path(&path) && !manifest.is_raw_path(rel);
        let mut target = rel_str.clone();
        if is_compiled {
            target = rewrite_script_ext(rel_str);
            let is_taken = site.contains(&target) || reachable.contains(&target);
            if target != *rel_str && is_taken {
                target = format!("{rel_str}.js");
            }
        }
        site.add(rel_str, &target)?;
        let dst = out_root.join(&target);
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        if is_compiled {
            let raw = fs::read_to_string(&path)?;
            let js = transpiler::transpile_source(rel, &raw, cfg).map_err(|diags| {
                let msg = diags
                    .iter()
                    .map(|d| format!("{}:{}:{}: {}", d.file, d.line, d.col, d.message))
                    .collect::<Vec<_>>()
                    .join("; ");
                anyhow!("script syntax error while exporting web: {msg}")
            })?;
            fs::write(&dst, js)?;
        } else {
            fs::copy(&path, &dst)?;
        }
    }
    Ok(site)
}

/// Adapts an exported file to the names and places the others have in the site. Pages also get
/// what the desktop host adds to them.
fn finalize_file(
    out_root: &Path,
    path: &str,
    site: &Site,
    imports: &BTreeMap<String, String>,
    created_shims: &mut BTreeMap<String, String>,
) -> Result<()> {
    let extension = extension_of(path);
    if !matches!(extension.as_str(), "js" | "mjs" | "css" | "html" | "htm") {
        return Ok(());
    }
    let file = out_root.join(path);
    let Ok(raw) = fs::read_to_string(&file) else {
        return Ok(()); // Not UTF-8, so better left alone.
    };
    let directory = page::directory_of(path);
    let updated = match extension.as_str() {
        "js" | "mjs" => {
            let js = page::relocate_script(&raw, directory, site);
            let to_root = page::relative_url(directory, "");
            materialize_css_imports(&js, &to_root, out_root, imports, created_shims)?
        }
        "css" => page::relocate_css(&raw, directory, site, imports),
        _ if page::is_document(&raw) => {
            let html = inject_runtime_head(&raw, "", imports);
            page::relocate_page(&html, path, site)
        }
        _ => return Ok(()),
    };
    if updated != raw {
        fs::write(&file, updated)?;
    }
    Ok(())
}

fn extension_of(path: &str) -> String {
    let extension = Path::new(path).extension().unwrap_or_default();
    extension.to_string_lossy().to_ascii_lowercase()
}

/// Adds the icon of the app to a page that does not name one.
fn add_icon(html: &mut String, icon: &str) {
    let has_icon = html_scan::scan(html).iter().any(|tag| {
        tag.name == "link" && tag.get(html, "rel").to_ascii_lowercase().contains("icon")
    });
    if let (false, Some(at)) = (has_icon, html.find("</head>")) {
        let icon = icon.trim_start_matches("./").trim_start_matches('/');
        let url = page::relative_url("", icon);
        let from_root = url.trim_start_matches('.');
        html.insert_str(at, &format!("<link rel=\"icon\" href=\"{from_root}\">\n"));
    }
}

/// Materializes `/__potto__/css?href=...` inside mirrored `__pkg__/*.mjs` files so static Web
/// hosts never serve `.css` files with JS module MIME expectations (e.g. Semi UI component CSS).
fn finalize_pkg_css_imports(
    out_root: &Path,
    pkg_dir: &Path,
    imports: &BTreeMap<String, String>,
    created_shims: &mut BTreeMap<String, String>,
) -> Result<()> {
    for entry in fs::read_dir(pkg_dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_file()
            && matches!(
                path.extension().and_then(|e| e.to_str()),
                Some("js") | Some("mjs")
            )
        {
            if let Ok(raw) = fs::read_to_string(&path) {
                if raw.contains("/__potto__/css?href=") {
                    let updated =
                        materialize_css_imports(&raw, "../", out_root, imports, created_shims)?;
                    if updated != raw {
                        fs::write(&path, updated)?;
                    }
                }
            }
        }
    }
    Ok(())
}

fn materialize_css_imports(
    js: &str,
    up_prefix: &str,
    out_root: &Path,
    imports: &BTreeMap<String, String>,
    created_shims: &mut BTreeMap<String, String>,
) -> Result<String> {
    const PREFIX: &str = "/__potto__/css?href=";
    let mut out = String::with_capacity(js.len() + 64);
    let mut rest = js;
    while let Some(idx) = rest.find(PREFIX) {
        out.push_str(&rest[..idx]);
        let after = &rest[idx + PREFIX.len()..];
        let end_rel = after.find(['"', '\'', '`']).unwrap_or(after.len());
        let encoded = &after[..end_rel];
        let decoded = percent_decode_str(encoded).decode_utf8_lossy().into_owned();

        // Resolve CSS path relative to `__potto__/` (one directory below out_root).
        let css_from_root = imports
            .get(&decoded)
            .unwrap_or(&decoded)
            .trim_start_matches('/')
            .trim_start_matches("./")
            .to_string();

        let shim_name = created_shims
            .entry(css_from_root.clone())
            .or_insert_with(|| {
                let hash = hex::encode(Sha256::digest(css_from_root.as_bytes()));
                let fname = format!("css_{}.js", &hash[..10]);
                // Inside `__potto__/css_xxx.js`, `../<css_from_root>` resolves cleanly even under subpath hosting.
                let rel_from_potto = format!("../{css_from_root}");
                let rel_json =
                    serde_json::to_string(&rel_from_potto).unwrap_or_else(|_| "\"\"".into());
                let shim_src = format!(
                    "const href = new URL({rel_json}, import.meta.url).href;\n\
                     if (!document.querySelector(`link[data-potto-css=\"${{href}}\"]`)) {{\n\
                       const link = document.createElement('link');\n\
                       link.rel = 'stylesheet';\n\
                       link.href = href;\n\
                       link.dataset.pottoCss = href;\n\
                       document.head.appendChild(link);\n\
                     }}\n\
                     export default href;\n"
                );
                let _ = fs::write(out_root.join("__potto__").join(&fname), shim_src);
                fname
            })
            .clone();

        out.push_str(&format!("{up_prefix}__potto__/{shim_name}"));
        rest = &after[end_rel..];
    }
    out.push_str(rest);
    Ok(out)
}

fn slugify_web_folder(raw: &str) -> String {
    let base = sanitize_bundle_name(raw).to_ascii_lowercase();
    let mut out = String::with_capacity(base.len());
    let mut prev_dash = true;
    for ch in base.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "potto-app".to_string()
    } else {
        trimmed.to_string()
    }
}

fn rewrite_script_ext(path: &str) -> String {
    for suffix in [".tsx", ".jsx", ".mts", ".ts"] {
        if let Some(stem) = path.strip_suffix(suffix) {
            return format!("{stem}.js");
        }
    }
    path.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct Export {
        dir: PathBuf,
        report: Value,
    }

    impl Export {
        fn new(files: &[(&str, &str)]) -> Self {
            let dir = std::env::temp_dir().join(format!("potto-web-{}", uuid::Uuid::new_v4()));
            for (path, content) in files {
                let file = dir.join(path);
                fs::create_dir_all(file.parent().unwrap()).unwrap();
                fs::write(file, content).unwrap();
            }
            let manifest = AppManifest::load_from_dir(&dir).unwrap();
            let options = PackOptions {
                app_dir: dir.clone(),
                target: "web".into(),
                out_dir: dir.join("out"),
                runtime_bin: None,
                sign_identity: None,
                dmg: false,
                notarize_profile: None,
                installer: false,
                download_runtime: false,
            };
            let report = pack_web(&dir, &manifest, &options).unwrap();
            Self { dir, report }
        }

        fn read(&self, path: &str) -> String {
            let file = self.dir.join("out/web-demo-web").join(path);
            fs::read_to_string(&file).unwrap_or_else(|e| panic!("{path}: {e}"))
        }

        fn warnings(&self) -> &[Value] {
            self.report["warnings"].as_array().unwrap()
        }
    }

    impl Drop for Export {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    #[track_caller]
    fn assert_contains(text: &str, parts: &[&str]) {
        for part in parts {
            assert!(text.contains(part), "{part} is missing in: {text}");
        }
    }

    #[test]
    fn pack_web_materializes_css_imports_and_embeds_web_bridge() {
        let export = Export::new(&[
            (
                "app.toml",
                "id = \"dev.test.web\"\nname = \"Web Demo\"\nentry = \"src/main.ts\"\n",
            ),
            ("src/style.css", "body { color: green; }\n"),
            ("src/helper.ts", "export const msg: string = 'hi';\n"),
            ("src/main.ts", "import \"./style.css\";\nimport { msg } from \"./helper\";\nexport const x: string = msg;\n"),
        ]);
        assert_eq!(export.report["ok"], true);
        assert_eq!(export.report["css_shims"], 1);
        // Two scripts, a stylesheet with its loader, two parts of the runtime and the start page.
        assert_eq!(export.report["files_exported"], 7);
        let main_js = export.read("src/main.js");
        assert!(!main_js.contains("/__potto__/css?href="));
        assert_contains(&main_js, &["../__potto__/css_", "\"./helper.js\""]);
        assert_contains(
            &export.read("index.html"),
            &[
                "src=\"./src/main.js\"",
                "src=\"./__potto__/bridge.js\"",
                "\"potto:sys\":\"./__potto__/sys.js\"",
            ],
        );
        assert_contains(&export.read("__potto__/bridge.js"), &["env: \"web\""]);
    }

    #[test]
    fn files_with_the_same_name_do_not_get_mixed_up() {
        let export = Export::new(&[
            (
                "app.toml",
                "id = \"dev.test.web\"\nname = \"Web Demo\"\nentry = \"index.html\"\n",
            ),
            (
                "index.html",
                "<!doctype html><html><head></head><body>See /index.tsx\
                 <script type=\"module\" src=\"/src/index.tsx\"></script></body></html>",
            ),
            ("src/index.tsx", "import { a } from './components';\nimport { b } from './same.js';\nimport { c } from './same.ts';\ndocument.title = a + b + c;\n"),
            ("src/components/index.ts", "export const a: string = 'a';\n"),
            ("src/same.js", "export const b = 'js';\n"),
            ("src/same.ts", "export const c: string = 'ts';\n"),
        ]);
        assert_eq!(export.warnings(), &[] as &[Value]);
        assert_contains(
            &export.read("index.html"),
            &["See /index.tsx", "src=\"./src/index.js\""],
        );
        assert_contains(
            &export.read("src/index.js"),
            &[
                "\"./components/index.js\"",
                "\"./same.js\"",
                "\"./same.ts.js\"",
            ],
        );
        assert_contains(&export.read("src/components/index.js"), &["a = "]);
        assert_contains(&export.read("src/same.js"), &["'js'"]);
        assert_contains(&export.read("src/same.ts.js"), &["\"ts\""]);
    }

    #[test]
    fn a_start_page_below_the_root_works_in_both_places() {
        let export = Export::new(&[
            (
                "app.toml",
                "id = \"dev.test.web\"\nname = \"Web Demo\"\nentry = \"src/renderer/index.html\"\nicon = \"icon.png\"\n",
            ),
            ("icon.png", "png"),
            (
                "src/renderer/index.html",
                "<!doctype html><html><head><title>x</title></head><body><img src='logo.svg'>\
                 <script type=\"module\" src=\"./index.tsx\"></script></body></html>",
            ),
            ("src/renderer/logo.svg", "<svg/>"),
            ("src/renderer/index.tsx", "document.title = 'x' as string;\n"),
        ]);
        assert_eq!(export.warnings(), &[] as &[Value]);
        assert_contains(
            &export.read("index.html"),
            &[
                "<base href=\"./src/renderer/\">",
                "src=\"./index.js\"",
                "src='logo.svg'",
                "src=\"../../__potto__/bridge.js\"",
                "\"potto:sys\":\"../../__potto__/sys.js\"",
                "<link rel=\"icon\" href=\"../../icon.png\">",
            ],
        );
        let original = export.read("src/renderer/index.html");
        assert_contains(
            &original,
            &["src=\"./index.js\"", "src=\"../../__potto__/bridge.js\""],
        );
        assert!(!original.contains("<base"), "{original}");
    }

    #[test]
    fn other_pages_get_the_bridge_too() {
        let export = Export::new(&[
            (
                "app.toml",
                "id = \"dev.test.web\"\nname = \"Web Demo\"\nentry = \"index.html\"\n",
            ),
            (
                "index.html",
                "<!doctype html><html><head></head><body><a href=\"/pages/about.html\">About</a>\
                 <img srcset=\"/a.png 1x, b.png 2x\" style=\"background:url(c.png)\"><img src=\"/gone.png\">\
                 <template data-src=\"/pages/row.html\"></template></body></html>",
            ),
            ("a.png", "a"),
            ("b.png", "b"),
            ("c.png", "c"),
            (
                "pages/about.html",
                "<!doctype html><html><head></head><body>\
                 <script type=\"module\">import { fs } from 'potto:sys'; import '../src/about';</script></body></html>",
            ),
            ("pages/row.html", "<tr><td><a href=\"/\">row</a></td></tr>"),
            ("src/about.ts", "export const about: number = 1;\n"),
        ]);
        assert_contains(
            &export.read("pages/about.html"),
            &[
                "src=\"../__potto__/bridge.js\"",
                "\"potto:sys\":\"../__potto__/sys.js\"",
                "import '../src/about.js'",
            ],
        );
        assert_eq!(
            export.read("pages/row.html"),
            "<tr><td><a href=\"/\">row</a></td></tr>"
        );
        for image in ["a.png", "b.png", "c.png"] {
            export.read(image);
        }
        assert_eq!(
            export.warnings(),
            &["index.html loads ./gone.png, which is not in the web export"]
        );
    }
}
