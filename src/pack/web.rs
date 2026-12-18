use crate::core::deps::{self, PKG_SUBDIR};
use crate::core::html_inject::{inject_runtime_head, synthesize_js_entry_html};
use crate::core::import_scan;
use crate::core::manifest::AppManifest;
use crate::core::transpiler::{self, TranspileConfig};
use crate::host::protocol::SYS_JS;
use crate::pack::{dir_size_bytes, sanitize_bundle_name, PackOptions};
use anyhow::{anyhow, Result};
use percent_encoding::percent_decode_str;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::Instant;

const WEB_BRIDGE_JS: &str = include_str!("../../runtime-js/web_bridge.js");

const IGNORED_DIRS: &[&str] = &[
    ".potto",
    ".git",
    "target",
    "dist",
    "node_modules",
    "screenshots",
    "tests",
    "__tests__",
    "exports",
];

pub fn pack_web(app_dir: &Path, manifest: &AppManifest, opts: &PackOptions) -> Result<Value> {
    let started = Instant::now();
    let (lock_opt, _) = deps::ensure_synced(app_dir, manifest, false)?;
    let cfg = TranspileConfig {
        jsx_import_source: manifest.effective_jsx_import_source(),
        app_dir: Some(app_dir.to_path_buf()),
    };

    let folder = sanitize_bundle_name(&manifest.name)
        .replace(' ', "-")
        .to_ascii_lowercase();
    let out_dir = opts.out_dir.join(format!("{folder}-web"));
    if out_dir.exists() {
        fs::remove_dir_all(&out_dir)?;
    }
    fs::create_dir_all(out_dir.join("__potto__"))?;

    let mut exported = 0usize;
    let mut ts_rewrites: Vec<(String, String)> = Vec::new();
    export_dir_filtered(app_dir, app_dir, &out_dir, &cfg, &mut exported, &mut ts_rewrites)?;

    // Copy mirrored offline packages into `__pkg__/`
    let mut web_imports = BTreeMap::new();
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
        for (spec, target) in &lock.imports {
            web_imports.insert(spec.clone(), format!(".{target}"));
        }
    }

    // Write graceful browser runtime bridge (`env = "web"`) + `potto:sys` re-exporter.
    fs::write(out_dir.join("__potto__/bridge.js"), WEB_BRIDGE_JS)?;
    fs::write(out_dir.join("__potto__/sys.js"), SYS_JS)?;

    // Materialize `/__potto__/css?href=...` imports into real static ESM CSS loader files
    // and rewrite TS/JSX extensions across all exported JS files.
    let css_shims = finalize_exported_js(&out_dir, &out_dir, &ts_rewrites, &web_imports)?;
    exported += css_shims;

    let entry_norm = manifest.entry.trim_start_matches("./").trim_start_matches('/');
    let web_entry = rewrite_script_ext(entry_norm);
    let mut index_html = if manifest.is_js_entry() {
        synthesize_js_entry_html(&manifest.name, &web_entry, ".", &web_imports)
    } else {
        let raw = fs::read_to_string(app_dir.join(entry_norm))?;
        inject_runtime_head(&rewrite_specifiers(&raw, &ts_rewrites), ".", &web_imports)
    };
    if let Some(ref icon_rel) = manifest.icon {
        let lower_html = index_html.to_ascii_lowercase();
        if !lower_html.contains("rel=\"icon\"") && !lower_html.contains("rel='icon'") {
            let clean = icon_rel.trim_start_matches("./").trim_start_matches('/');
            let tag = format!("<link rel=\"icon\" href=\"./{clean}\">\n");
            if let Some(idx) = index_html.find("</head>") {
                index_html.insert_str(idx, &tag);
            }
        }
    }
    let rel_html = make_html_paths_relative(&index_html, &web_entry);
    fs::write(out_dir.join("index.html"), rel_html)?;

    let mut warnings = Vec::new();
    if !manifest.permissions.exec.is_empty() {
        warnings.push("app.toml declares [permissions].exec (unavailable in browser web builds)");
    }
    if manifest.permissions.db {
        warnings.push("app.toml declares [permissions].db (SQLite is desktop-only; check potto.env === 'web' for browser fallback)");
    }

    Ok(json!({
        "ok": true,
        "target": "web",
        "output": out_dir.to_string_lossy(),
        "duration_ms": started.elapsed().as_millis(),
        "total_bytes": dir_size_bytes(&out_dir),
        "files_exported": exported + 2,
        "ts_transpiled": ts_rewrites.len(),
        "css_shims": css_shims,
        "warnings": warnings,
    }))
}

fn export_dir_filtered(
    root: &Path,
    dir: &Path,
    out_root: &Path,
    cfg: &TranspileConfig,
    count: &mut usize,
    ts_rewrites: &mut Vec<(String, String)>,
) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if path.is_dir() {
            if IGNORED_DIRS.contains(&name_str.as_ref()) {
                continue;
            }
            export_dir_filtered(root, &path, out_root, cfg, count, ts_rewrites)?;
        } else if path.is_file() {
            if name_str == ".DS_Store" || name_str == "app.toml" || name_str == "potto.lock" {
                continue;
            }
            let rel = path.strip_prefix(root)?;
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            if transpiler::is_script_path(&path) {
                let raw = fs::read_to_string(&path)?;
                let js = transpiler::transpile_source(rel, &raw, cfg).map_err(|diags| {
                    let msg = diags
                        .iter()
                        .map(|d| format!("{}:{}:{}: {}", d.file, d.line, d.col, d.message))
                        .collect::<Vec<_>>()
                        .join("; ");
                    anyhow!("script syntax error while exporting web: {msg}")
                })?;
                let out_rel = rewrite_script_ext(&rel_str);
                let dst = out_root.join(&out_rel);
                if let Some(parent) = dst.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(&dst, js)?;
                if out_rel != rel_str {
                    ts_rewrites.push((rel_str, out_rel));
                }
            } else {
                let dst = out_root.join(rel);
                if let Some(parent) = dst.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::copy(&path, &dst)?;
            }
            *count += 1;
        }
    }
    Ok(())
}

/// Rewrites TS/JSX extensions and materializes `/__potto__/css?href=...` dynamic protocol
/// imports into real static ESM files under `__potto__/css_<hash>.js` so static hosts work!
fn finalize_exported_js(
    out_root: &Path,
    dir: &Path,
    ts_rewrites: &[(String, String)],
    web_imports: &BTreeMap<String, String>,
) -> Result<usize> {
    let mut created_shims = BTreeMap::<String, String>::new();
    walk_and_finalize_js(out_root, dir, ts_rewrites, web_imports, &mut created_shims)?;
    Ok(created_shims.len())
}

fn walk_and_finalize_js(
    out_root: &Path,
    dir: &Path,
    ts_rewrites: &[(String, String)],
    web_imports: &BTreeMap<String, String>,
    created_shims: &mut BTreeMap<String, String>,
) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            let n = entry.file_name();
            if n == "__potto__" || n == "__pkg__" {
                continue;
            }
            walk_and_finalize_js(out_root, &path, ts_rewrites, web_imports, created_shims)?;
        } else if matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("js") | Some("mjs")
        ) {
            let raw = fs::read_to_string(&path)?;
            let mut updated = rewrite_js_module_specifiers_ast(&raw, ts_rewrites);
            if updated.contains("/__potto__/css?href=") {
                let rel = path.strip_prefix(out_root).unwrap_or(Path::new(""));
                let depth = rel.components().count().saturating_sub(1);
                let up = if depth == 0 {
                    "./".to_string()
                } else {
                    "../".repeat(depth)
                };
                updated = materialize_css_imports(
                    &updated,
                    &up,
                    out_root,
                    web_imports,
                    created_shims,
                )?;
            }
            if updated != raw {
                fs::write(&path, updated)?;
            }
        }
    }
    Ok(())
}

fn materialize_css_imports(
    js: &str,
    up_prefix: &str,
    out_root: &Path,
    web_imports: &BTreeMap<String, String>,
    created_shims: &mut BTreeMap<String, String>,
) -> Result<String> {
    const PREFIX: &str = "/__potto__/css?href=";
    let mut out = String::with_capacity(js.len() + 64);
    let mut rest = js;
    while let Some(idx) = rest.find(PREFIX) {
        out.push_str(&rest[..idx]);
        let after = &rest[idx + PREFIX.len()..];
        let end_rel = after
            .find(|c| c == '"' || c == '\'' || c == '`')
            .unwrap_or(after.len());
        let encoded = &after[..end_rel];
        let decoded = percent_decode_str(encoded).decode_utf8_lossy().into_owned();

        // Resolve CSS path relative to `__potto__/` (one directory below out_root).
        let css_from_root = if let Some(pkg_rel) = web_imports.get(&decoded) {
            pkg_rel.trim_start_matches("./").to_string()
        } else {
            decoded.trim_start_matches('/').trim_start_matches("./").to_string()
        };

        let shim_name = created_shims
            .entry(css_from_root.clone())
            .or_insert_with(|| {
                let hash = hex::encode(Sha256::digest(css_from_root.as_bytes()));
                let fname = format!("css_{}.js", &hash[..10]);
                // Inside `__potto__/css_xxx.js`, `../<css_from_root>` resolves cleanly even under subpath hosting.
                let rel_from_potto = format!("../{css_from_root}");
                let rel_json = serde_json::to_string(&rel_from_potto).unwrap_or_else(|_| "\"\"".into());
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

fn make_html_paths_relative(html: &str, web_entry: &str) -> String {
    html.replace("src=\"/__potto__/bridge.js\"", "src=\"./__potto__/bridge.js\"")
        .replace(&format!("src=\"/{web_entry}\""), &format!("src=\"./{web_entry}\""))
        .replace("href=\"/", "href=\"./")
        .replace("src=\"/", "src=\"./")
}

fn rewrite_script_ext(path: &str) -> String {
    for suffix in [".tsx", ".jsx", ".mts", ".ts"] {
        if let Some(stem) = path.strip_suffix(suffix) {
            return format!("{stem}.js");
        }
    }
    path.to_string()
}

/// AST-safe rewrite of relative TS/TSX/JSX/MTS import specifiers to `.js` in exported static Web JS.
fn rewrite_js_module_specifiers_ast(js: &str, _ts_rewrites: &[(String, String)]) -> String {
    let spans = import_scan::extract_all_js_specifiers(js);
    if spans.is_empty() {
        return js.to_string();
    }
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    for (start, end, spec) in spans {
        if !(spec.starts_with("./") || spec.starts_with("../") || spec.starts_with('/')) {
            continue;
        }
        let (clean, qs) = match spec.find(['?', '#']) {
            Some(i) => (&spec[..i], &spec[i..]),
            None => (spec.as_str(), ""),
        };
        let rewritten = rewrite_script_ext(clean);
        if rewritten != clean && end > start + 2 && end <= js.len() {
            edits.push((start + 1, end - 1, format!("{rewritten}{qs}")));
        }
    }
    if edits.is_empty() {
        return js.to_string();
    }
    edits.sort_by(|a, b| b.0.cmp(&a.0));
    let mut out = js.to_string();
    for (s, e, rep) in edits {
        out.replace_range(s..e, &rep);
    }
    out
}

fn rewrite_specifiers(text: &str, rewrites: &[(String, String)]) -> String {
    let mut out = text.to_string();
    for (old, new) in rewrites {
        out = out.replace(old, new);
        if let (Some(o_base), Some(n_base)) = (old.rsplit('/').next(), new.rsplit('/').next()) {
            out = out.replace(&format!("./{o_base}"), &format!("./{n_base}"));
            out = out.replace(&format!("/{o_base}"), &format!("/{n_base}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn pack_web_materializes_css_imports_and_embeds_web_bridge() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("potto-web-test-{nanos}"));
        let out = dir.join("out");
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("app.toml"), "id = \"dev.test.web\"\nname = \"Web Demo\"\nentry = \"src/main.ts\"\n").unwrap();
        fs::write(dir.join("src/style.css"), "body { color: green; }\n").unwrap();
        fs::write(dir.join("src/helper.ts"), "export const msg: string = 'hi';\n").unwrap();
        fs::write(dir.join("src/main.ts"), "import \"./style.css\";\nimport { msg } from \"./helper\";\nexport const x: string = msg;\n").unwrap();

        let manifest = AppManifest::load_from_dir(&dir).unwrap();
        let res = pack_web(&dir, &manifest, &PackOptions {
            app_dir: dir.clone(),
            target: "web".into(),
            out_dir: out.clone(),
            runtime_bin: None,
            sign_identity: None,
        }).unwrap();
        assert_eq!(res["ok"], true);
        assert_eq!(res["css_shims"], 1);
        let web_dir = out.join("web-demo-web");
        let main_js = fs::read_to_string(web_dir.join("src/main.js")).unwrap();
        assert!(!main_js.contains("/__potto__/css?href="));
        assert!(main_js.contains("../__potto__/css_"));
        assert!(main_js.contains("\"./helper.js\""), "extensionless import should become .js: {main_js}");
        let bridge = fs::read_to_string(web_dir.join("__potto__/bridge.js")).unwrap();
        assert!(bridge.contains("env: \"web\""));
        let _ = fs::remove_dir_all(&dir);
    }
}
