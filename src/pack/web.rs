use crate::core::deps::{self, PKG_SUBDIR};
use crate::core::html_inject::{inject_runtime_head, synthesize_js_entry_html};
use crate::core::import_scan;
use crate::core::manifest::AppManifest;
use crate::core::pack_graph;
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

pub fn pack_web(app_dir: &Path, manifest: &AppManifest, opts: &PackOptions) -> Result<Value> {
    let started = Instant::now();
    let (lock_opt, _) = deps::ensure_synced(app_dir, manifest, false)?;
    let mut cfg = TranspileConfig::from_manifest(app_dir, manifest);
    if let Some(ref lock) = lock_opt {
        cfg.import_map = lock.imports.clone();
    }

    let folder = slugify_web_folder(&manifest.name);
    let out_dir = opts.out_dir.join(format!("{folder}-web"));
    if out_dir.exists() {
        fs::remove_dir_all(&out_dir)?;
    }
    fs::create_dir_all(out_dir.join("__potto__"))?;

    let mut exported = 0usize;
    let mut ts_rewrites: Vec<(String, String)> = Vec::new();
    let reach = pack_graph::collect_reachable_files_with_warnings(app_dir, manifest)?;
    let reachable = reach.files;
    export_reachable_files(
        app_dir,
        &out_dir,
        manifest,
        &cfg,
        &reachable,
        &mut exported,
        &mut ts_rewrites,
    )?;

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
    // across BOTH user exported JS AND mirrored `__pkg__/*.mjs` modules (e.g. Semi UI),
    // and rewrite bare CSS `@import "pkg/file.css"` in exported user CSS files.
    let mut created_shims = BTreeMap::<String, String>::new();
    walk_and_finalize_js(
        &out_dir,
        &out_dir,
        &ts_rewrites,
        &web_imports,
        &mut created_shims,
    )?;
    let pkg_out_dir = out_dir.join("__pkg__");
    if pkg_out_dir.is_dir() {
        finalize_pkg_css_imports(&out_dir, &pkg_out_dir, &web_imports, &mut created_shims)?;
    }
    let css_shims = created_shims.len();
    exported += css_shims;

    let entry_norm = manifest
        .entry
        .trim_start_matches("./")
        .trim_start_matches('/');
    let web_entry = rewrite_script_ext(entry_norm);
    let mut index_html = if manifest.is_js_entry() {
        synthesize_js_entry_html(&manifest.name, &web_entry, ".", &web_imports)
    } else {
        let raw = fs::read_to_string(app_dir.join(entry_norm))?;
        let rebased = rebase_nested_html_relative_attrs(&raw, entry_norm);
        inject_runtime_head(
            &rewrite_specifiers(&rebased, &ts_rewrites),
            ".",
            &web_imports,
        )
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

    let mut warnings: Vec<String> = reach.warnings;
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
        "files_exported": exported + 2,
        "ts_transpiled": ts_rewrites.len(),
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
    count: &mut usize,
    ts_rewrites: &mut Vec<(String, String)>,
) -> Result<()> {
    for rel_str in reachable {
        let rel = Path::new(rel_str);
        let path = root.join(rel);
        if !path.is_file() {
            continue;
        }
        if transpiler::is_script_path(&path) && !manifest.is_raw_path(rel) {
            let raw = fs::read_to_string(&path)?;
            let js = transpiler::transpile_source(rel, &raw, cfg).map_err(|diags| {
                let msg = diags
                    .iter()
                    .map(|d| format!("{}:{}:{}: {}", d.file, d.line, d.col, d.message))
                    .collect::<Vec<_>>()
                    .join("; ");
                anyhow!("script syntax error while exporting web: {msg}")
            })?;
            let out_rel = rewrite_script_ext(rel_str);
            let dst = out_root.join(&out_rel);
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&dst, js)?;
            if out_rel != *rel_str {
                ts_rewrites.push((rel_str.clone(), out_rel));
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
    Ok(())
}

/// Materializes `/__potto__/css?href=...` inside mirrored `__pkg__/*.mjs` files so static Web
/// hosts never serve `.css` files with JS module MIME expectations (e.g. Semi UI component CSS).
fn finalize_pkg_css_imports(
    out_root: &Path,
    pkg_dir: &Path,
    web_imports: &BTreeMap<String, String>,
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
                        materialize_css_imports(&raw, "../", out_root, web_imports, created_shims)?;
                    if updated != raw {
                        fs::write(&path, updated)?;
                    }
                }
            }
        }
    }
    Ok(())
}

fn rewrite_user_css_bare_imports(
    css: &str,
    up_prefix: &str,
    web_imports: &BTreeMap<String, String>,
) -> String {
    if !css.contains("@import") || web_imports.is_empty() {
        return css.to_string();
    }
    let bytes = css.as_bytes();
    let len = bytes.len();
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    let mut i = 0usize;
    while i < len {
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(len);
            continue;
        }
        if bytes[i] == b'@' && bytes[i..].starts_with(b"@import") {
            let mut j = i + 7;
            while j < len && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < len && (bytes[j] == b'"' || bytes[j] == b'\'') {
                let q = bytes[j];
                let start = j + 1;
                if let Some(rel_end) = bytes[start..].iter().position(|&b| b == q) {
                    let end = start + rel_end;
                    if let Some(raw) = css.get(start..end) {
                        let spec = raw.trim();
                        if let Some(mapped) = web_imports.get(spec) {
                            let clean = mapped.trim_start_matches("./");
                            edits.push((start, end, format!("{up_prefix}{clean}")));
                        }
                    }
                    i = end + 1;
                    continue;
                }
            }
        }
        i += 1;
    }
    if edits.is_empty() {
        return css.to_string();
    }
    edits.sort_by_key(|a| std::cmp::Reverse(a.0));
    let mut out = css.to_string();
    for (s, e, rep) in edits {
        out.replace_range(s..e, &rep);
    }
    out
}

/// For nested HTML entries (e.g. `src/renderer/index.html`) written to `dist/index.html`,
/// rebases `./foo` attributes in `src` / `href` to `./src/renderer/foo`.
fn rebase_nested_html_relative_attrs(html: &str, entry_norm: &str) -> String {
    let Some((dir, _)) = entry_norm.rsplit_once('/') else {
        return html.to_string();
    };
    if dir.is_empty() {
        return html.to_string();
    }
    html.replace("src=\"./", &format!("src=\"./{dir}/"))
        .replace("src='./", &format!("src='./{dir}/"))
        .replace("href=\"./", &format!("href=\"./{dir}/"))
        .replace("href='./", &format!("href='./{dir}/"))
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
        } else if matches!(path.extension().and_then(|e| e.to_str()), Some("css")) {
            if let Ok(raw) = fs::read_to_string(&path) {
                let rel = path.strip_prefix(out_root).unwrap_or(Path::new(""));
                let depth = rel.components().count().saturating_sub(1);
                let up = if depth == 0 {
                    "./".to_string()
                } else {
                    "../".repeat(depth)
                };
                let updated = rewrite_user_css_bare_imports(&raw, &up, web_imports);
                if updated != raw {
                    fs::write(&path, updated)?;
                }
            }
        } else if matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("js") | Some("mjs")
        ) {
            let raw = fs::read_to_string(&path)?;
            let rel = path.strip_prefix(out_root).unwrap_or(Path::new(""));
            let depth = rel.components().count().saturating_sub(1);
            let up = if depth == 0 {
                "./".to_string()
            } else {
                "../".repeat(depth)
            };
            let mut updated = rewrite_js_module_specifiers_ast(&raw, &up, ts_rewrites);
            if updated.contains("/__potto__/css?href=") {
                updated =
                    materialize_css_imports(&updated, &up, out_root, web_imports, created_shims)?;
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
        let end_rel = after.find(['"', '\'', '`']).unwrap_or(after.len());
        let encoded = &after[..end_rel];
        let decoded = percent_decode_str(encoded).decode_utf8_lossy().into_owned();

        // Resolve CSS path relative to `__potto__/` (one directory below out_root).
        let css_from_root = if let Some(pkg_rel) = web_imports.get(&decoded) {
            pkg_rel.trim_start_matches("./").to_string()
        } else {
            decoded
                .trim_start_matches('/')
                .trim_start_matches("./")
                .to_string()
        };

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

fn make_html_paths_relative(html: &str, web_entry: &str) -> String {
    html.replace(
        "src=\"/__potto__/bridge.js\"",
        "src=\"./__potto__/bridge.js\"",
    )
    .replace(
        &format!("src=\"/{web_entry}\""),
        &format!("src=\"./{web_entry}\""),
    )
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

/// AST-safe rewrite of:
/// 1. Relative TS/TSX/JSX/MTS import specifiers -> `.js`
/// 2. Root-relative `/__pkg__/<file>` specifiers -> `{up_prefix}__pkg__/<file>` (subpath & Worker safe)
/// 3. `new URL("./worker.ts", import.meta.url)` and `new Worker("./worker.ts", ...)` -> `.js`
fn rewrite_js_module_specifiers_ast(
    js: &str,
    up_prefix: &str,
    _ts_rewrites: &[(String, String)],
) -> String {
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    for (start, end, spec) in import_scan::extract_all_js_specifiers(js) {
        if let Some(pkg_rest) = spec.strip_prefix("/__pkg__/") {
            if end > start + 2 && end <= js.len() {
                edits.push((start + 1, end - 1, format!("{up_prefix}__pkg__/{pkg_rest}")));
            }
            continue;
        }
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

    // Also rewrite `new URL("./worker.ts", import.meta.url)` / `new Worker("./worker.ts", ...)`
    for (start, end, spec) in extract_worker_url_script_spans(js) {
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
    edits.sort_by_key(|a| std::cmp::Reverse(a.0));
    edits.dedup_by_key(|a| (a.0, a.1));
    let mut out = js.to_string();
    for (s, e, rep) in edits {
        out.replace_range(s..e, &rep);
    }
    out
}

fn extract_worker_url_script_spans(js: &str) -> Vec<(usize, usize, String)> {
    use oxc_allocator::Allocator;
    use oxc_ast::ast::{Argument, Expression, NewExpression};
    use oxc_ast_visit::Visit;
    use oxc_parser::Parser;
    use oxc_span::SourceType;

    if !js.contains("URL(") && !js.contains("Worker(") {
        return Vec::new();
    }
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, js, SourceType::mjs()).parse();
    let mut spans = Vec::new();

    struct UrlVisitor<'a> {
        spans: &'a mut Vec<(usize, usize, String)>,
    }
    impl<'a, 'b> Visit<'b> for UrlVisitor<'a> {
        fn visit_new_expression(&mut self, expr: &NewExpression<'b>) {
            let callee_name = match &expr.callee {
                Expression::Identifier(id) => Some(id.name.as_str()),
                _ => None,
            };
            if matches!(callee_name, Some("URL" | "Worker" | "SharedWorker")) {
                if let Some(Argument::StringLiteral(lit)) = expr.arguments.first() {
                    let s = lit.value.as_str();
                    if s.starts_with("./") || s.starts_with("../") || s.starts_with('/') {
                        self.spans.push((
                            lit.span.start as usize,
                            lit.span.end as usize,
                            s.to_string(),
                        ));
                    }
                }
            }
            oxc_ast_visit::walk::walk_new_expression(self, expr);
        }
    }

    let mut v = UrlVisitor { spans: &mut spans };
    v.visit_program(&parsed.program);
    spans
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
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("potto-web-test-{nanos}"));
        let out = dir.join("out");
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(
            dir.join("app.toml"),
            "id = \"dev.test.web\"\nname = \"Web Demo\"\nentry = \"src/main.ts\"\n",
        )
        .unwrap();
        fs::write(dir.join("src/style.css"), "body { color: green; }\n").unwrap();
        fs::write(
            dir.join("src/helper.ts"),
            "export const msg: string = 'hi';\n",
        )
        .unwrap();
        fs::write(dir.join("src/main.ts"), "import \"./style.css\";\nimport { msg } from \"./helper\";\nexport const x: string = msg;\n").unwrap();

        let manifest = AppManifest::load_from_dir(&dir).unwrap();
        let res = pack_web(
            &dir,
            &manifest,
            &PackOptions {
                app_dir: dir.clone(),
                target: "web".into(),
                out_dir: out.clone(),
                runtime_bin: None,
                sign_identity: None,
                dmg: false,
                notarize_profile: None,
                installer: false,
                download_runtime: false,
            },
        )
        .unwrap();
        assert_eq!(res["ok"], true);
        assert_eq!(res["css_shims"], 1);
        let web_dir = out.join("web-demo-web");
        let main_js = fs::read_to_string(web_dir.join("src/main.js")).unwrap();
        assert!(!main_js.contains("/__potto__/css?href="));
        assert!(main_js.contains("../__potto__/css_"));
        assert!(
            main_js.contains("\"./helper.js\""),
            "extensionless import should become .js: {main_js}"
        );
        let bridge = fs::read_to_string(web_dir.join("__potto__/bridge.js")).unwrap();
        assert!(bridge.contains("env: \"web\""));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rewrites_worker_new_url_ts_and_subpath_pkg_imports_for_web() {
        let js = r#"
import { opt } from "/__pkg__/aaa-svgo.mjs";
const w = new Worker(new URL("./workers/calc.ts", import.meta.url), { type: "module" });
console.log(opt, w);
"#;
        let out = rewrite_js_module_specifiers_ast(js, "../", &[]);
        assert!(out.contains("\"../__pkg__/aaa-svgo.mjs\""), "got: {out}");
        assert!(
            out.contains("new URL(\"./workers/calc.js\", import.meta.url)"),
            "got: {out}"
        );
    }
}
