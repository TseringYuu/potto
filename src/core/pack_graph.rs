//! Dependency-driven reachability tracer for `potto pack` (macOS, Windows & Static Web).
//!
//! Starts from `manifest.entry`, `manifest.icon`, `manifest.build.raw_dirs`,
//! `manifest.build.include`, and scoped `./subpath` entries in `permissions.fs_read`,
//! then traces HTML tags, OXC JS/TS/JSX/TSX imports (`import`, `export ... from`,
//! dynamic `import()`, `new URL(..., import.meta.url)`, local `fetch(...)` / JSX asset paths),
//! and CSS `@import` / `url(...)` edges so unreferenced repo files (`docs/`, `README.md`,
//! `scripts/`, unused modules) are never bundled into `.app`/`.exe`/Web artifacts.

use crate::core::html_scan;
use crate::core::manifest::AppManifest;
use anyhow::Result;
use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Argument, Expression, ImportExpression, JSXAttributeValue, NewExpression, Statement,
    StringLiteral, TemplateLiteral,
};
use oxc_ast_visit::Visit;
use oxc_parser::Parser;
use oxc_span::SourceType;
use percent_encoding::percent_decode_str;
use std::collections::{BTreeSet, VecDeque};
use std::fs;
use std::path::{Component, Path};

/// Directories always excluded from packing even if reached.
/// Note: `"dist"` is intentionally NOT here so apps referencing prebuilt vendor files in `dist/`
/// (via `index.html`, `[build].include`, or `raw_dirs`) pack cleanly while unreferenced `dist/`
/// artifacts are never swept by reachability traversal.
const PACK_HARD_EXCLUDED_DIRS: &[&str] = &[
    ".potto",
    ".git",
    "target",
    "node_modules",
    "screenshots",
    "tests",
    "__tests__",
    "exports",
];

const BARE_ASSET_LITERAL_EXTS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "svg", "ico", "avif", "bmp", "mp3", "wav", "ogg", "oga",
    "flac", "m4a", "aac", "mp4", "m4v", "webm", "woff", "woff2", "ttf", "otf", "eot", "wasm",
    "glb", "gltf", "bin", "json", "csv", "xml", "glsl", "vert", "frag", "obj", "mtl", "hdr", "exr",
    "ktx2", "dds", "pdf", "txt", "md",
];

const EXCLUDED_BASENAMES: &[&str] = &[
    ".DS_Store",
    "potto.verify.toml",
    "potto.verdict.json",
    "app.toml",
    "potto.lock",
];

#[derive(Debug, Clone, Default)]
pub struct ReachabilityReport {
    pub files: Vec<String>,
    pub warnings: Vec<String>,
}

/// Returns sorted app-relative POSIX paths of every file transitively required by the app.
#[allow(dead_code)]
pub fn collect_reachable_files(app_dir: &Path, manifest: &AppManifest) -> Result<Vec<String>> {
    Ok(collect_reachable_files_with_warnings(app_dir, manifest)?.files)
}

/// Traces all transitively reachable files and reports warnings for non-literal dynamic `import(...)`.
pub fn collect_reachable_files_with_warnings(
    app_dir: &Path,
    manifest: &AppManifest,
) -> Result<ReachabilityReport> {
    let mut visited: BTreeSet<String> = BTreeSet::new();
    let mut queue: VecDeque<String> = VecDeque::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut warned_files: BTreeSet<String> = BTreeSet::new();
    let mut dynamic_asset_dirs: Vec<(String, String)> = Vec::new();

    let enqueue = |rel: String, visited: &mut BTreeSet<String>, queue: &mut VecDeque<String>| {
        if visited.insert(rel.clone()) {
            queue.push_back(rel);
        }
    };

    // 1. Entry file
    let entry_rel = normalize_rel_str(&manifest.entry);
    if !entry_rel.is_empty() && app_dir.join(&entry_rel).is_file() {
        enqueue(entry_rel, &mut visited, &mut queue);
    }

    // 2. Icon file
    if let Some(ref icon) = manifest.icon {
        let icon_rel = normalize_rel_str(icon);
        if !icon_rel.is_empty() && app_dir.join(&icon_rel).is_file() {
            enqueue(icon_rel, &mut visited, &mut queue);
        }
    }

    // 3. Explicit `[build].raw_dirs` (e.g. external CLI/Node helper scripts in `resources/`)
    for raw_dir in &manifest.build.raw_dirs {
        collect_path_or_dir(app_dir, raw_dir, &mut visited, &mut queue);
    }

    // 4. Explicit `[build].include` (files, directories, or glob patterns)
    for inc in &manifest.build.include {
        collect_include_pattern(app_dir, inc, &mut visited, &mut queue);
    }

    // 5. Scoped local data subdirectories declared in `[permissions].fs_read` (e.g. `./data`),
    //    never sweeping app root (`./` or `.`) or external paths (`$HOME`, `~/`, `/...`).
    for perm in &manifest.permissions.fs_read {
        let trimmed = perm.trim();
        if trimmed.starts_with('$') || trimmed.starts_with('~') || trimmed.starts_with('/') {
            continue;
        }
        let norm = normalize_rel_str(trimmed);
        if norm.is_empty() || norm == "." {
            continue;
        }
        collect_path_or_dir(app_dir, &norm, &mut visited, &mut queue);
    }

    // 6. BFS reachability traversal over HTML, JS/TS/JSX/TSX, and CSS
    while let Some(rel) = queue.pop_front() {
        let full = app_dir.join(&rel);
        if !full.is_file() {
            continue;
        }
        if manifest.is_raw_path(Path::new(&rel)) {
            continue;
        }

        let ext = full
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();

        match ext.as_str() {
            "html" | "htm" => {
                if let Ok(html) = fs::read_to_string(&full) {
                    for candidate in extract_html_refs(&html) {
                        if let Some(target) =
                            resolve_asset_candidate(app_dir, Path::new(&rel), &candidate, false)
                        {
                            enqueue(target, &mut visited, &mut queue);
                        }
                    }
                    for style_block in extract_html_inline_styles(&html) {
                        for candidate in extract_css_refs(&style_block) {
                            if let Some(target) =
                                resolve_asset_candidate(app_dir, Path::new(&rel), &candidate, false)
                            {
                                enqueue(target, &mut visited, &mut queue);
                            }
                        }
                    }
                    for block in extract_html_inline_scripts(&html) {
                        let (refs, bare_assets, dyn_prefixes, has_dyn_tpl) =
                            extract_script_refs(Path::new("inline.mjs"), &block);
                        for candidate in refs {
                            if let Some(target) =
                                resolve_asset_candidate(app_dir, Path::new(&rel), &candidate, true)
                            {
                                enqueue(target, &mut visited, &mut queue);
                            }
                        }
                        for bare in bare_assets {
                            if let Some(target) =
                                resolve_bare_asset_literal(app_dir, Path::new(&rel), &bare)
                            {
                                enqueue(target, &mut visited, &mut queue);
                            }
                        }
                        for pfx in dyn_prefixes {
                            dynamic_asset_dirs.push((rel.clone(), pfx));
                        }
                        if has_dyn_tpl && warned_files.insert(rel.clone()) {
                            warnings.push(format!(
                                "Non-literal dynamic import(...) in {rel} cannot be statically traced; add dynamically loaded files/dirs to [build].include in app.toml if needed."
                            ));
                        }
                    }
                }
            }
            "css" => {
                if let Ok(css) = fs::read_to_string(&full) {
                    for candidate in extract_css_refs(&css) {
                        if let Some(target) =
                            resolve_asset_candidate(app_dir, Path::new(&rel), &candidate, false)
                        {
                            enqueue(target, &mut visited, &mut queue);
                        }
                    }
                }
            }
            "js" | "mjs" | "jsx" | "ts" | "mts" | "tsx" => {
                if let Ok(src) = fs::read_to_string(&full) {
                    let (refs, bare_assets, dyn_prefixes, has_dyn_tpl) =
                        extract_script_refs(Path::new(&rel), &src);
                    for candidate in refs {
                        if let Some(target) =
                            resolve_asset_candidate(app_dir, Path::new(&rel), &candidate, true)
                        {
                            enqueue(target, &mut visited, &mut queue);
                        }
                    }
                    for bare in bare_assets {
                        if let Some(target) =
                            resolve_bare_asset_literal(app_dir, Path::new(&rel), &bare)
                        {
                            enqueue(target, &mut visited, &mut queue);
                        }
                    }
                    for pfx in dyn_prefixes {
                        dynamic_asset_dirs.push((rel.clone(), pfx));
                    }
                    if has_dyn_tpl && warned_files.insert(rel.clone()) {
                        warnings.push(format!(
                            "Non-literal dynamic import(...) in {rel} cannot be statically traced; add dynamically loaded files/dirs to [build].include in app.toml if needed."
                        ));
                    }
                }
            }
            _ => {}
        }
    }

    // Detect dynamic template-literal asset directories (e.g. `./assets/samples/${id}.png`)
    // that exist on disk with unpacked files and warn the user to declare `[build].raw_dirs` or `include`.
    let mut warned_dyn_dirs: BTreeSet<String> = BTreeSet::new();
    for (importer, raw_prefix) in dynamic_asset_dirs {
        let Some(dir_rel) = normalize_dynamic_dir_prefix(app_dir, &raw_prefix) else {
            continue;
        };
        if !warned_dyn_dirs.insert(dir_rel.clone()) {
            continue;
        }
        if manifest.is_raw_path(Path::new(&dir_rel)) {
            continue;
        }
        let dir_full = app_dir.join(&dir_rel);
        if dir_full.is_dir() && dir_has_unpacked_files(app_dir, &dir_full, &visited) {
            warnings.push(format!(
                "Dynamic asset template `{raw_prefix}...` in {importer} references local directory `{dir_rel}` containing unpacked files; add \"{dir_rel}\" to `[build].raw_dirs` or `[build].include` in app.toml."
            ));
        }
    }

    // Never embed declared sidecar binaries or bundle_dir trees into app.pak; packagers bundle
    // and sign them alongside the host executable (`Contents/MacOS/sidecars/` / `Contents/Resources/sidecars/`
    // on macOS, `sidecars/` on Windows).
    for sc in manifest.sidecars.values() {
        for raw_rel in sc.all_declared_paths() {
            let norm = normalize_rel_str(raw_rel);
            visited.remove(&norm);
        }
        if let Some(bdir) = sc.normalized_bundle_dir() {
            let prefix = format!("{bdir}/");
            visited.retain(|f| f != &bdir && !f.starts_with(&prefix));
        }
    }

    Ok(ReachabilityReport {
        files: visited.into_iter().collect(),
        warnings,
    })
}

fn normalize_dynamic_dir_prefix(app_dir: &Path, raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("./")
        .or_else(|| trimmed.strip_prefix('/'))?;
    // Trim partial filename prefix after the last '/' (e.g. "assets/model-comparison/icon-" -> "assets/model-comparison")
    let idx = stripped.rfind('/')?;
    let dir_part = &stripped[..idx];
    let clean = clean_components(Path::new(dir_part))?;
    if is_excluded_rel(&clean) {
        return None;
    }
    if app_dir.join(&clean).is_dir() {
        Some(clean)
    } else {
        None
    }
}

fn dir_has_unpacked_files(app_dir: &Path, dir: &Path, visited: &BTreeSet<String>) -> bool {
    let Ok(rd) = fs::read_dir(dir) else {
        return false;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            if dir_has_unpacked_files(app_dir, &p, visited) {
                return true;
            }
        } else if p.is_file() {
            if let Ok(rel) = p.strip_prefix(app_dir) {
                let norm = normalize_path_to_posix(rel);
                if !is_excluded_rel(&norm) && !visited.contains(&norm) {
                    return true;
                }
            }
        }
    }
    false
}

fn collect_include_pattern(
    app_dir: &Path,
    pattern: &str,
    visited: &mut BTreeSet<String>,
    queue: &mut VecDeque<String>,
) {
    let trimmed = pattern.trim();
    if trimmed.is_empty() {
        return;
    }
    if trimmed.contains('*') || trimmed.contains('?') || trimmed.contains('[') {
        let full_pat = app_dir.join(trimmed.trim_start_matches("./").trim_start_matches('/'));
        if let Ok(paths) = glob::glob(&full_pat.to_string_lossy()) {
            for p in paths.flatten() {
                if let Ok(rel) = p.strip_prefix(app_dir) {
                    let norm = normalize_path_to_posix(rel);
                    if !is_excluded_rel(&norm) && p.is_file() && visited.insert(norm.clone()) {
                        queue.push_back(norm);
                    }
                }
            }
        }
    } else {
        collect_path_or_dir(app_dir, trimmed, visited, queue);
    }
}

fn collect_path_or_dir(
    app_dir: &Path,
    raw: &str,
    visited: &mut BTreeSet<String>,
    queue: &mut VecDeque<String>,
) {
    let norm = normalize_rel_str(raw);
    if norm.is_empty() || norm == "." {
        return;
    }
    let full = app_dir.join(&norm);
    if full.is_file() {
        if !is_excluded_rel(&norm) && visited.insert(norm.clone()) {
            queue.push_back(norm);
        }
    } else if full.is_dir() {
        walk_dir_enqueue(app_dir, &full, visited, queue);
    }
}

fn walk_dir_enqueue(
    app_dir: &Path,
    dir: &Path,
    visited: &mut BTreeSet<String>,
    queue: &mut VecDeque<String>,
) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if path.is_dir() {
            if PACK_HARD_EXCLUDED_DIRS.contains(&name_str.as_ref())
                || name_str.ends_with(".app")
                || name_str.ends_with("-web")
            {
                continue;
            }
            walk_dir_enqueue(app_dir, &path, visited, queue);
        } else if path.is_file() {
            if let Ok(rel) = path.strip_prefix(app_dir) {
                let norm = normalize_path_to_posix(rel);
                if !is_excluded_rel(&norm) && visited.insert(norm.clone()) {
                    queue.push_back(norm);
                }
            }
        }
    }
}

fn extract_script_refs(
    rel_path: &Path,
    source: &str,
) -> (Vec<String>, Vec<String>, Vec<String>, bool) {
    let mut out = Vec::new();
    let mut bare_assets = Vec::new();
    let mut dynamic_prefixes = Vec::new();
    let st = source_type_for(rel_path);
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, st).parse();

    // 1. Static imports & re-exports (`import ... from`, `export ... from`)
    for stmt in &parsed.program.body {
        match stmt {
            Statement::ImportDeclaration(decl) => {
                out.push(decl.source.value.to_string());
            }
            Statement::ExportNamedDeclaration(decl) => {
                if let Some(ref src) = decl.source {
                    out.push(src.value.to_string());
                }
            }
            Statement::ExportAllDeclaration(decl) => {
                out.push(decl.source.value.to_string());
            }
            _ => {}
        }
    }

    // 2. Dynamic `import("./...")`, `new URL("./...", import.meta.url)`, local `fetch("/...")`,
    //    bare relative asset literals (`'LDR_LLL1_0.png'`, `'music.mp3'`), template prefixes
    //    (`./assets/samples/${id}.png`), and JSX asset attributes
    let mut visitor = AssetStringVisitor {
        refs: &mut out,
        bare_assets: &mut bare_assets,
        dynamic_prefixes: &mut dynamic_prefixes,
        has_dynamic_non_literal_import: false,
    };
    visitor.visit_program(&parsed.program);
    let has_dyn = visitor.has_dynamic_non_literal_import;
    (out, bare_assets, dynamic_prefixes, has_dyn)
}

struct AssetStringVisitor<'a> {
    refs: &'a mut Vec<String>,
    bare_assets: &'a mut Vec<String>,
    dynamic_prefixes: &'a mut Vec<String>,
    has_dynamic_non_literal_import: bool,
}

impl<'a, 'b> Visit<'b> for AssetStringVisitor<'a> {
    fn visit_import_expression(&mut self, expr: &ImportExpression<'b>) {
        if let Expression::StringLiteral(lit) = &expr.source {
            self.refs.push(lit.value.to_string());
        } else {
            self.has_dynamic_non_literal_import = true;
        }
        oxc_ast_visit::walk::walk_import_expression(self, expr);
    }

    /// `new Worker(new URL("./worker", import.meta.url))`: the host finds scripts without their
    /// extension, so unlike other strings these need none to count.
    fn visit_new_expression(&mut self, expr: &NewExpression<'b>) {
        let is_url = matches!(&expr.callee, Expression::Identifier(class)
            if matches!(class.name.as_str(), "URL" | "Worker" | "SharedWorker"));
        if let (true, Some(Argument::StringLiteral(url))) = (is_url, expr.arguments.first()) {
            let url = url.value.as_str();
            if ["/", "./", "../"].iter().any(|p| url.starts_with(p)) {
                self.refs.push(url.to_string());
            }
        }
        oxc_ast_visit::walk::walk_new_expression(self, expr);
    }

    fn visit_template_literal(&mut self, tpl: &TemplateLiteral<'b>) {
        if !tpl.expressions.is_empty() {
            if let Some(first) = tpl.quasis.first() {
                let raw = first.value.raw.as_str().trim();
                if (raw.starts_with("./") || raw.starts_with('/'))
                    && raw.len() > 2
                    && !raw.starts_with("/__")
                    && raw.contains('/')
                {
                    self.dynamic_prefixes.push(raw.to_string());
                }
            }
        }
        oxc_ast_visit::walk::walk_template_literal(self, tpl);
    }

    fn visit_string_literal(&mut self, lit: &StringLiteral<'b>) {
        let s = lit.value.as_str().trim();
        if looks_like_local_file_ref(s) {
            self.refs.push(s.to_string());
        } else if looks_like_bare_asset_literal(s) {
            self.bare_assets.push(s.to_string());
        }
    }

    fn visit_jsx_attribute_value(&mut self, val: &JSXAttributeValue<'b>) {
        if let JSXAttributeValue::StringLiteral(lit) = val {
            let s = lit.value.as_str().trim();
            if looks_like_local_file_ref(s) {
                self.refs.push(s.to_string());
            } else if looks_like_bare_asset_literal(s) {
                self.bare_assets.push(s.to_string());
            }
        }
        oxc_ast_visit::walk::walk_jsx_attribute_value(self, val);
    }
}

fn looks_like_bare_asset_literal(s: &str) -> bool {
    if s.len() < 4 || s.len() > 200 || s.contains('\n') || s.contains('\r') || s.contains(' ') {
        return false;
    }
    if s.starts_with("./")
        || s.starts_with("../")
        || s.starts_with('/')
        || s.starts_with("http://")
        || s.starts_with("https://")
        || s.starts_with("data:")
        || s.starts_with("blob:")
        || s.starts_with("mailto:")
        || s.starts_with("potto:")
        || s.starts_with('@')
    {
        return false;
    }
    let clean = strip_query_hash(s);
    let last = clean.rsplit('/').next().unwrap_or("");
    if let Some((stem, ext)) = last.rsplit_once('.') {
        !stem.is_empty() && BARE_ASSET_LITERAL_EXTS.contains(&ext.to_ascii_lowercase().as_str())
    } else {
        false
    }
}

fn resolve_bare_asset_literal(
    app_dir: &Path,
    importer_rel: &Path,
    raw_ref: &str,
) -> Option<String> {
    let clean = strip_query_hash(raw_ref.trim());
    // Probe relative to importer directory first, then relative to app root (document base).
    let base = importer_rel.parent().unwrap_or_else(|| Path::new(""));
    for candidate_path in [base.join(clean), Path::new(clean).to_path_buf()] {
        if let Some(norm) = clean_components(&candidate_path) {
            if !is_excluded_rel(&norm) && app_dir.join(&norm).is_file() {
                return Some(norm);
            }
        }
    }
    None
}

fn looks_like_local_file_ref(s: &str) -> bool {
    if s.len() < 3 || s.len() > 240 || s.contains('\n') || s.contains('\r') || s.contains(' ') {
        return false;
    }
    if s.starts_with("http://")
        || s.starts_with("https://")
        || s.starts_with("data:")
        || s.starts_with("blob:")
        || s.starts_with("mailto:")
        || s.starts_with("/__potto__/")
        || s.starts_with("/__pkg__/")
        || s.starts_with("/__fs__/")
    {
        return false;
    }
    let clean = strip_query_hash(s);
    if !(clean.starts_with("./") || clean.starts_with("../") || clean.starts_with('/')) {
        return false;
    }
    // Must end with a plausible file extension (avoid matching bare routes like `/api/users` or `/`)
    let last = clean.rsplit('/').next().unwrap_or("");
    if let Some((stem, ext)) = last.rsplit_once('.') {
        !stem.is_empty()
            && !ext.is_empty()
            && ext.len() <= 8
            && ext.chars().all(|c| c.is_ascii_alphanumeric())
    } else {
        false
    }
}

fn extract_html_refs(html: &str) -> Vec<String> {
    let mut out = Vec::new();
    let lower = html.to_ascii_lowercase();
    for attr in ["src=", "href=", "poster="] {
        let mut pos = 0usize;
        while let Some(rel) = lower[pos..].find(attr) {
            let start = pos + rel + attr.len();
            let bytes = html.as_bytes();
            if start >= bytes.len() {
                break;
            }
            let quote = bytes[start];
            if quote == b'"' || quote == b'\'' {
                let val_start = start + 1;
                if let Some(end_rel) = html[val_start..].find(quote as char) {
                    let val = html[val_start..val_start + end_rel].trim();
                    if !val.is_empty() {
                        out.push(val.to_string());
                    }
                    pos = val_start + end_rel + 1;
                    continue;
                }
            }
            pos = start;
        }
    }
    // What the search above cannot see: values without quotes and those that name several files.
    for tag in html_scan::scan(html) {
        for attribute in &tag.attributes {
            let value = &html[attribute.value.clone()];
            match attribute.name.as_str() {
                "src" | "href" | "poster" => out.push(value.trim().to_string()),
                "data" if tag.name == "object" => out.push(value.trim().to_string()),
                "srcset" | "imagesrcset" => {
                    let urls = html_scan::srcset_urls(value);
                    out.extend(urls.into_iter().map(|url| value[url].to_string()));
                }
                "style" => out.extend(extract_css_refs(&value.replace("&quot;", "\""))),
                _ => {}
            }
        }
    }
    out
}

fn extract_html_inline_styles(html: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let lower = html.to_ascii_lowercase();
    let mut pos = 0usize;
    while let Some(rel) = lower[pos..].find("<style") {
        let start = pos + rel;
        let Some(open_rel) = lower[start..].find('>') else {
            break;
        };
        let open_end = start + open_rel + 1;
        let Some(close_rel) = lower[open_end..].find("</style>") else {
            break;
        };
        let close_start = open_end + close_rel;
        blocks.push(html[open_end..close_start].to_string());
        pos = close_start + "</style>".len();
    }
    blocks
}

fn extract_html_inline_scripts(html: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let lower = html.to_ascii_lowercase();
    let mut pos = 0usize;
    while let Some(rel) = lower[pos..].find("<script") {
        let start = pos + rel;
        let Some(open_rel) = lower[start..].find('>') else {
            break;
        };
        let open_end = start + open_rel + 1;
        let open_tag = &lower[start..open_end];
        let Some(close_rel) = lower[open_end..].find("</script>") else {
            break;
        };
        let close_start = open_end + close_rel;
        if !open_tag.contains("src=")
            && !open_tag.contains("importmap")
            && !open_tag.contains("application/json")
        {
            blocks.push(html[open_end..close_start].to_string());
        }
        pos = close_start + "</script>".len();
    }
    blocks
}

fn extract_css_refs(css: &str) -> Vec<String> {
    let mut out = Vec::new();
    // Strip CSS `/* ... */` block comments so commented `@import`/`url(...)` are ignored.
    let mut stripped = String::with_capacity(css.len());
    let mut rest = css;
    while let Some(start) = rest.find("/*") {
        stripped.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        if let Some(end) = after.find("*/") {
            rest = &after[end + 2..];
        } else {
            rest = "";
            break;
        }
    }
    stripped.push_str(rest);
    let css = stripped.as_str();
    // 1. `@import "..."` / `@import '...'`
    for line in css.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("@import") {
            let r = rest.trim();
            if let Some(q) = r.strip_prefix('"').and_then(|s| s.split('"').next()) {
                out.push(q.to_string());
            } else if let Some(q) = r.strip_prefix('\'').and_then(|s| s.split('\'').next()) {
                out.push(q.to_string());
            }
        }
    }
    // 2. `url(...)`
    let lower = css.to_ascii_lowercase();
    let mut pos = 0usize;
    while let Some(rel) = lower[pos..].find("url(") {
        let start = pos + rel + 4;
        if let Some(end_rel) = css[start..].find(')') {
            let raw = css[start..start + end_rel]
                .trim()
                .trim_matches('"')
                .trim_matches('\'')
                .trim();
            if !raw.is_empty() {
                out.push(raw.to_string());
            }
            pos = start + end_rel + 1;
        } else {
            break;
        }
    }
    out
}

fn resolve_asset_candidate(
    app_dir: &Path,
    importer_rel: &Path,
    raw_ref: &str,
    allow_script_ext_probe: bool,
) -> Option<String> {
    let trimmed = raw_ref.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with("data:")
        || trimmed.starts_with("blob:")
        || trimmed.starts_with("mailto:")
        || trimmed.starts_with('#')
        || trimmed.starts_with("potto:")
        || trimmed.starts_with("/__potto__/")
        || trimmed.starts_with("/__pkg__/")
        || trimmed.starts_with("/__fs__/")
    {
        return None;
    }

    // `a%20b.png` is the URL of a file named `a b.png`.
    let decoded = percent_decode_str(strip_query_hash(trimmed)).decode_utf8_lossy();
    let clean = decoded.as_ref();
    let candidate_rel = if let Some(from_root) = clean.strip_prefix('/') {
        clean_components_allow_root(Path::new(from_root))?
    } else if clean == "." || clean == ".." || clean.starts_with("./") || clean.starts_with("../") {
        let base = importer_rel.parent().unwrap_or_else(|| Path::new(""));
        clean_components_allow_root(&base.join(clean))?
    } else if !allow_script_ext_probe {
        // HTML/CSS bare relative path like `styles.css` or `assets/logo.png`
        let base = importer_rel.parent().unwrap_or_else(|| Path::new(""));
        clean_components_allow_root(&base.join(clean))?
    } else {
        // Bare JS specifier (`react`, `lucide-react`) handled by `[deps]` lockfile
        return None;
    };

    // Guard against excluded dirs/configs (allow empty root only for directory index probe)
    if !candidate_rel.is_empty() && is_excluded_rel(&candidate_rel) {
        return None;
    }

    // Generic external-plugin precompiled siblings take precedence over non-native source files
    // so `potto pack` traces & bundles the compiled `.ts`/`.js`/`.css` outputs instead of raw source.
    if allow_script_ext_probe && !candidate_rel.is_empty() {
        let lower = candidate_rel.to_ascii_lowercase();
        if let Some((_, ext)) = lower.rsplit_once('.') {
            if !matches!(
                ext,
                "js" | "mjs" | "cjs" | "jsx" | "ts" | "mts" | "cts" | "tsx" | "css" | "json"
            ) {
                for out_ext in [".ts", ".js"] {
                    let compiled = format!("{candidate_rel}{out_ext}");
                    if !is_excluded_rel(&compiled) && app_dir.join(&compiled).is_file() {
                        return Some(compiled);
                    }
                }
                let stem = &candidate_rel[..candidate_rel.len() - ext.len() - 1];
                let compiled_css = format!("{stem}.css");
                if !is_excluded_rel(&compiled_css) && app_dir.join(&compiled_css).is_file() {
                    return Some(compiled_css);
                }
            }
        }
    }

    // Exact file match
    if !candidate_rel.is_empty() && app_dir.join(&candidate_rel).is_file() {
        return Some(candidate_rel);
    }

    // Browser document-base fallback: `<img src="./assets/logo.svg" />` inside `src/components/App.tsx`
    // resolves relative to `index.html` (app root) at runtime, not relative to `src/components/`.
    if let Some(root_rel) = clean.strip_prefix("./") {
        if let Some(root_clean) = clean_components(Path::new(root_rel)) {
            let ext_lower = Path::new(&root_clean)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if BARE_ASSET_LITERAL_EXTS.contains(&ext_lower.as_str())
                && !is_excluded_rel(&root_clean)
                && app_dir.join(&root_clean).is_file()
            {
                return Some(root_clean);
            }
        }
    }

    // Extensionless & directory index script resolution, in the order of `transpiler.rs`
    if allow_script_ext_probe {
        const EXTENSIONS: [&str; 6] = ["tsx", "ts", "jsx", "js", "mts", "mjs"];
        if !candidate_rel.is_empty() {
            for ext in EXTENSIONS {
                let with_ext = format!("{candidate_rel}.{ext}");
                if !is_excluded_rel(&with_ext) && app_dir.join(&with_ext).is_file() {
                    return Some(with_ext);
                }
            }
        }
        for ext in EXTENSIONS {
            let with_idx = if candidate_rel.is_empty() {
                format!("index.{ext}")
            } else {
                format!("{candidate_rel}/index.{ext}")
            };
            if !is_excluded_rel(&with_idx) && app_dir.join(&with_idx).is_file() {
                return Some(with_idx);
            }
        }
    }

    None
}

fn strip_query_hash(s: &str) -> &str {
    match s.find(['?', '#']) {
        Some(i) => &s[..i],
        None => s,
    }
}

fn normalize_rel_str(raw: &str) -> String {
    let norm = raw.trim().replace('\\', "/");
    clean_components(Path::new(
        norm.trim_start_matches("./").trim_start_matches('/'),
    ))
    .unwrap_or_default()
}

fn normalize_path_to_posix(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

fn clean_components(p: &Path) -> Option<String> {
    let s = clean_components_allow_root(p)?;
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

fn clean_components_allow_root(p: &Path) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::Normal(s) => parts.push(s.to_string_lossy().into_owned()),
            _ => return None,
        }
    }
    Some(parts.join("/"))
}

fn is_excluded_rel(rel: &str) -> bool {
    if rel.is_empty() {
        return true;
    }
    for seg in rel.split('/') {
        if PACK_HARD_EXCLUDED_DIRS.contains(&seg) {
            return true;
        }
    }
    let base = rel.rsplit('/').next().unwrap_or(rel);
    base.starts_with("._") || EXCLUDED_BASENAMES.contains(&base)
}

fn source_type_for(path: &Path) -> SourceType {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "ts" | "mts" => SourceType::ts(),
        "tsx" => SourceType::tsx(),
        "jsx" | "js" => SourceType::jsx(),
        _ => SourceType::mjs(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn traces_only_reachable_dependencies_and_excludes_docs_and_unused_files() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("potto-graph-{nanos}"));
        fs::create_dir_all(dir.join("src/styles")).unwrap();
        fs::create_dir_all(dir.join("resources")).unwrap();
        fs::create_dir_all(dir.join("docs/assets")).unwrap();
        fs::create_dir_all(dir.join("scripts")).unwrap();

        fs::write(
            dir.join("app.toml"),
            r#"
id = "dev.test.graph"
name = "GraphTest"
entry = "index.html"
icon = "icon.png"

[build]
raw_dirs = ["resources"]
"#,
        )
        .unwrap();
        fs::write(dir.join("icon.png"), b"\x89PNG").unwrap();
        fs::write(dir.join("theme-init.js"), "window.t = 1;").unwrap();
        fs::write(dir.join("CHANGELOG.md"), "# v1.0").unwrap();
        fs::write(dir.join("README.md"), "# unreferenced readme").unwrap();
        fs::write(dir.join("docs/assets/huge-preview.png"), vec![0u8; 4096]).unwrap();
        fs::write(dir.join("scripts/release.sh"), "#!/bin/sh").unwrap();
        fs::write(
            dir.join("resources/helper.mjs"),
            "import fs from 'node:fs';",
        )
        .unwrap();
        fs::write(
            dir.join("index.html"),
            r#"<!doctype html><html><head><script src="/theme-init.js"></script></head><body><script type="module" src="./src/main.tsx"></script></body></html>"#,
        )
        .unwrap();
        fs::write(dir.join("src/styles/tw.css"), ".flex { display: flex; }\n").unwrap();
        fs::write(
            dir.join("src/styles/globals.css"),
            "@import \"./tw.css\";\nbody { margin: 0; }\n",
        )
        .unwrap();
        fs::write(
            dir.join("src/helper.ts"),
            "export const loadLog = () => fetch('/CHANGELOG.md');\n",
        )
        .unwrap();
        fs::write(dir.join("src/unused.ts"), "export const dead = 42;\n").unwrap();
        fs::write(
            dir.join("src/main.tsx"),
            "import './styles/globals.css';\nimport { loadLog } from './helper';\nconsole.log(loadLog);\n",
        )
        .unwrap();

        let manifest = AppManifest::load_from_dir(&dir).unwrap();
        let files = collect_reachable_files(&dir, &manifest).unwrap();

        assert!(files.contains(&"index.html".to_string()));
        assert!(files.contains(&"icon.png".to_string()));
        assert!(files.contains(&"theme-init.js".to_string()));
        assert!(files.contains(&"src/main.tsx".to_string()));
        assert!(files.contains(&"src/helper.ts".to_string()));
        assert!(files.contains(&"src/styles/globals.css".to_string()));
        assert!(files.contains(&"src/styles/tw.css".to_string()));
        assert!(files.contains(&"CHANGELOG.md".to_string()));
        assert!(files.contains(&"resources/helper.mjs".to_string()));

        // Unreferenced repo files MUST NOT be packed!
        assert!(!files.contains(&"docs/assets/huge-preview.png".to_string()));
        assert!(!files.contains(&"README.md".to_string()));
        assert!(!files.contains(&"scripts/release.sh".to_string()));
        assert!(!files.contains(&"src/unused.ts".to_string()));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn traces_referenced_dist_inline_style_urls_bare_asset_literals_and_warns_on_dynamic_import() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("potto-graph-v07-{nanos}"));
        fs::create_dir_all(dir.join("dist")).unwrap();
        fs::create_dir_all(dir.join("fonts")).unwrap();
        fs::write(
            dir.join("app.toml"),
            "id = \"dev.test.v07\"\nname = \"V07\"\nentry = \"index.html\"\n",
        )
        .unwrap();
        fs::write(dir.join("dist/vendor.js"), "console.log('vendor');\n").unwrap();
        fs::write(dir.join("dist/unreferenced.js"), "console.log('dead');\n").unwrap();
        fs::write(dir.join("fonts/display.woff2"), b"wOF2").unwrap();
        fs::write(dir.join("LDR_LLL1_0.png"), b"\x89PNG").unwrap();
        fs::write(dir.join("music.mp3"), b"ID3").unwrap();
        fs::write(
            dir.join("index.html"),
            r#"<!doctype html><html><head><style>@font-face{src:url('fonts/display.woff2');}</style><script src="dist/vendor.js"></script></head><body><script type="module" src="./main.js"></script></body></html>"#,
        )
        .unwrap();
        fs::write(
            dir.join("main.js"),
            "const tex = 'LDR_LLL1_0.png';\nconst bgm = 'music.mp3';\nconst load = (n) => import(`./models/${n}.js`);\nconsole.log(tex, bgm, load);\n",
        )
        .unwrap();

        let manifest = AppManifest::load_from_dir(&dir).unwrap();
        let report = collect_reachable_files_with_warnings(&dir, &manifest).unwrap();
        assert!(
            report.files.contains(&"dist/vendor.js".to_string()),
            "got: {:?}",
            report.files
        );
        assert!(
            !report.files.contains(&"dist/unreferenced.js".to_string()),
            "got: {:?}",
            report.files
        );
        assert!(
            report.files.contains(&"fonts/display.woff2".to_string()),
            "got: {:?}",
            report.files
        );
        assert!(
            report.files.contains(&"LDR_LLL1_0.png".to_string()),
            "got: {:?}",
            report.files
        );
        assert!(
            report.files.contains(&"music.mp3".to_string()),
            "got: {:?}",
            report.files
        );
        assert_eq!(
            report.warnings.len(),
            1,
            "expected dynamic import warning: {:?}",
            report.warnings
        );
        assert!(report.warnings[0].contains("main.js"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn traces_everything_a_page_can_name_a_file_in() {
        let dir = std::env::temp_dir().join(format!("potto-graph-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(dir.join("img")).unwrap();
        let images = [
            "1x.png",
            "2x.png",
            "plain.png",
            "style.png",
            "a b.png",
            "old.svg",
            "dark.avif",
        ];
        for name in images {
            fs::write(dir.join("img").join(name), "x").unwrap();
        }
        fs::write(dir.join("util.ts"), "export const kind = 'ts';").unwrap();
        fs::write(
            dir.join("util.tsx"),
            "new Worker(new URL('./worker', import.meta.url));",
        )
        .unwrap();
        fs::write(dir.join("worker.ts"), "postMessage(1);").unwrap();
        fs::write(
            dir.join("app.toml"),
            "id = \"dev.test.graph\"\nname = \"Graph\"\nentry = \"index.html\"\n",
        )
        .unwrap();
        fs::write(
            dir.join("index.html"),
            r#"<!doctype html><body style="background: url(&quot;img/style.png&quot;)">
<img srcset="img/1x.png 1x, /img/2x.png 2x" src=img/plain.png><img src="img/a%20b.png">
<picture><source srcset="img/dark.avif"></picture><object data="img/old.svg"></object>
<script type="module">import "./util";</script></body>"#,
        )
        .unwrap();

        let manifest = AppManifest::load_from_dir(&dir).unwrap();
        let files = collect_reachable_files(&dir, &manifest).unwrap();
        for name in images {
            assert!(files.contains(&format!("img/{name}")), "{name}: {files:?}");
        }
        assert!(files.contains(&"util.tsx".into()), "{files:?}");
        assert!(files.contains(&"worker.ts".into()), "{files:?}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn traces_root_relative_jsx_assets_and_warns_on_unpacked_template_asset_dir() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("potto-graph-v08-{nanos}"));
        fs::create_dir_all(dir.join("src/components")).unwrap();
        fs::create_dir_all(dir.join("assets/samples")).unwrap();
        fs::write(
            dir.join("app.toml"),
            "id = \"dev.test.v08\"\nname = \"V08\"\nentry = \"index.html\"\n",
        )
        .unwrap();
        fs::write(dir.join("assets/logo.svg"), "<svg/>").unwrap();
        fs::write(dir.join("assets/samples/demo.png"), b"\x89PNG").unwrap();
        fs::write(
            dir.join("index.html"),
            r#"<!doctype html><html><body><script type="module" src="./src/components/App.tsx"></script></body></html>"#,
        )
        .unwrap();
        fs::write(
            dir.join("src/components/App.tsx"),
            r#"export function App({ id }: { id: string }) {
  const sample = `./assets/samples/${id}.png`;
  return <img src="./assets/logo.svg" data-sample={sample} />;
}
"#,
        )
        .unwrap();

        let manifest = AppManifest::load_from_dir(&dir).unwrap();
        let report = collect_reachable_files_with_warnings(&dir, &manifest).unwrap();
        assert!(
            report.files.contains(&"assets/logo.svg".to_string()),
            "root-relative ./assets/logo.svg from nested component must be traced: {:?}",
            report.files
        );
        assert!(
            report.warnings.iter().any(|w| w.contains("assets/samples")),
            "expected unpacked dynamic asset dir warning, got: {:?}",
            report.warnings
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
