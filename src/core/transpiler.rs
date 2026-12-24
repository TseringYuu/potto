use crate::core::import_scan;
use oxc_allocator::Allocator;
use oxc_ast::ast::{ImportDeclarationSpecifier, Statement};
use oxc_codegen::Codegen;
use oxc_parser::Parser;
use oxc_semantic::SemanticBuilder;
use oxc_span::SourceType;
use oxc_transformer::{JsxRuntime, TransformOptions, Transformer};
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::core::IGNORED_DIRS;

const STATIC_ASSET_IMPORT_EXTS: &[&str] = &[
    ".png", ".jpg", ".jpeg", ".gif", ".webp", ".svg", ".ico", ".avif", ".bmp", ".webm", ".mp4",
    ".m4v", ".mp3", ".wav", ".ogg", ".oga", ".flac", ".m4a", ".aac", ".woff2", ".woff", ".ttf",
    ".otf", ".eot", ".wasm", ".glb", ".gltf",
];

#[derive(Debug, Clone, Default)]
pub struct TranspileConfig {
    pub jsx_import_source: Option<String>,
    pub app_dir: Option<PathBuf>,
    pub raw_dirs: Vec<String>,
    pub import_map: BTreeMap<String, String>,
}

impl TranspileConfig {
    pub fn from_manifest(app_dir: &Path, manifest: &crate::core::manifest::AppManifest) -> Self {
        Self {
            jsx_import_source: manifest.effective_jsx_import_source(),
            app_dir: Some(app_dir.to_path_buf()),
            raw_dirs: manifest.build.raw_dirs.clone(),
            import_map: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyntaxDiagnostic {
    pub file: String,
    pub line: usize,
    pub col: usize,
    pub message: String,
}

pub fn is_script_path(path: &Path) -> bool {
    matches!(
        ext_lower(path).as_str(),
        "js" | "mjs" | "jsx" | "ts" | "mts" | "tsx"
    )
}

pub fn needs_transform(path: &Path) -> bool {
    matches!(ext_lower(path).as_str(), "jsx" | "ts" | "mts" | "tsx")
}

/// Validates JS/JSX/TS/TSX syntax with `oxc_parser`, strips TS types & lowers JSX via
/// `oxc_transformer`, and rewrites side-effect CSS imports (`import "./x.css"`) to `/__potto__/css`.
pub fn transpile_source(
    rel_path: &Path,
    source: &str,
    cfg: &TranspileConfig,
) -> Result<String, Vec<SyntaxDiagnostic>> {
    let file_label = rel_path.to_string_lossy().replace('\\', "/");
    let mut source_type = source_type_for(rel_path);
    let allocator = Allocator::default();

    let mut parsed = Parser::new(&allocator, source, source_type).parse();
    // Gracefully support JSX inside `.js` files (common in React/CRA/Rsbuild repos) without
    // penalizing valid plain `.js`: only retry with `SourceType::jsx()` if plain `.mjs` fails.
    let mut inferred_jsx = false;
    if !parsed.errors.is_empty() && ext_lower(rel_path) == "js" {
        let jsx_parsed = Parser::new(&allocator, source, SourceType::jsx()).parse();
        if jsx_parsed.errors.is_empty() {
            parsed = jsx_parsed;
            source_type = SourceType::jsx();
            inferred_jsx = true;
        }
    }
    if !parsed.errors.is_empty() {
        let diags = parsed
            .errors
            .iter()
            .map(|err| diag_from_oxc(&file_label, source, err))
            .collect();
        return Err(diags);
    }

    let js_code = if needs_transform(rel_path) || inferred_jsx {
        let mut program = parsed.program;
        let scoping = SemanticBuilder::new()
            .with_excess_capacity(2.0)
            .build(&program)
            .semantic
            .into_scoping();

        let mut options = TransformOptions::default();
        if source_type.is_jsx() {
            options.jsx.jsx_plugin = true;
            options.jsx.runtime = JsxRuntime::Automatic;
            options.jsx.development = false;
            options.jsx.import_source = cfg
                .jsx_import_source
                .clone()
                .or_else(|| Some("react".to_string()));
        }
        let ret = Transformer::new(&allocator, rel_path, &options)
            .build_with_scoping(scoping, &mut program);
        if !ret.errors.is_empty() {
            let diags = ret
                .errors
                .iter()
                .map(|err| diag_from_oxc(&file_label, source, err))
                .collect();
            return Err(diags);
        }
        Codegen::new().build(&program).code
    } else {
        source.to_string()
    };

    // Rewrite relative imports (extensionless, directory index, or external plugin siblings),
    // lower static asset default imports (`import logo from "./logo.png"`),
    // rewrite `.css` side-effect imports to `/__potto__/css?href=...`,
    // and rewrite bare npm specifiers via `import_map` so Dedicated Module Web Workers work too.
    let after_rel = if let Some(ref app_dir) = cfg.app_dir {
        rewrite_extensionless_relative_imports(app_dir, rel_path, &js_code)
    } else {
        js_code
    };
    let after_assets = rewrite_static_asset_imports(&after_rel);
    let after_css = rewrite_css_imports(rel_path, &after_assets);
    if cfg.import_map.is_empty() {
        Ok(after_css)
    } else {
        Ok(rewrite_bare_specifiers_from_import_map(
            &after_css,
            &cfg.import_map,
        ))
    }
}

/// Rewrites Vite/ESM static asset default imports (`import logo from "./logo.png"`) into
/// browser-native `const logo = new URL("./logo.png", import.meta.url).href;`.
fn rewrite_static_asset_imports(js_code: &str) -> String {
    if !js_code.contains("import") {
        return js_code.to_string();
    }
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, js_code, SourceType::mjs()).parse();
    let mut edits: Vec<(usize, usize, String)> = Vec::new();

    for stmt in &parsed.program.body {
        if let Statement::ImportDeclaration(decl) = stmt {
            let spec = decl.source.value.as_str();
            if !(spec.starts_with("./") || spec.starts_with("../") || spec.starts_with('/')) {
                continue;
            }
            let clean_lower = spec
                .split(['?', '#'])
                .next()
                .unwrap_or(spec)
                .to_ascii_lowercase();
            if !STATIC_ASSET_IMPORT_EXTS
                .iter()
                .any(|ext| clean_lower.ends_with(ext))
            {
                continue;
            }
            if let Some(specs) = &decl.specifiers {
                if specs.len() == 1 {
                    if let ImportDeclarationSpecifier::ImportDefaultSpecifier(def_spec) = &specs[0]
                    {
                        let local = def_spec.local.name.as_str();
                        let spec_q =
                            serde_json::to_string(spec).unwrap_or_else(|_| format!("\"{spec}\""));
                        let repl =
                            format!("const {local} = new URL({spec_q}, import.meta.url).href;");
                        let start = decl.span.start as usize;
                        let end = decl.span.end as usize;
                        if end <= js_code.len() && start < end {
                            edits.push((start, end, repl));
                        }
                    }
                }
            }
        }
    }

    if edits.is_empty() {
        return js_code.to_string();
    }
    edits.sort_by_key(|a| std::cmp::Reverse(a.0));
    let mut out = js_code.to_string();
    for (s, e, rep) in edits {
        out.replace_range(s..e, &rep);
    }
    out
}

/// Rewrites bare JS specifiers present in `potto.lock`'s import map (e.g. `"svgo"` ->
/// `"/__pkg__/abc-svgo.mjs"`) so Dedicated Module Web Workers (which do not inherit document
/// `<script type="importmap">`) resolve npm dependencies seamlessly alongside the main thread.
fn rewrite_bare_specifiers_from_import_map(
    js_code: &str,
    import_map: &BTreeMap<String, String>,
) -> String {
    let spans = import_scan::extract_all_js_specifiers(js_code);
    if spans.is_empty() {
        return js_code.to_string();
    }
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    for (start, end, spec) in spans {
        if !import_scan::is_bare_specifier(&spec) {
            continue;
        }
        let mapped = import_map.get(&spec).cloned().or_else(|| {
            import_map
                .iter()
                .filter(|(k, _)| k.ends_with('/') && spec.starts_with(k.as_str()))
                .max_by_key(|(k, _)| k.len())
                .map(|(k, v)| format!("{v}{}", &spec[k.len()..]))
        });
        if let Some(target) = mapped {
            if target.to_ascii_lowercase().ends_with(".css") {
                continue;
            }
            if end > start + 2 && end <= js_code.len() {
                edits.push((start + 1, end - 1, target));
            }
        }
    }
    if edits.is_empty() {
        return js_code.to_string();
    }
    edits.sort_by_key(|a| std::cmp::Reverse(a.0));
    let mut out = js_code.to_string();
    for (s, e, rep) in edits {
        out.replace_range(s..e, &rep);
    }
    out
}

/// Resolves extensionless relative TS/TSX/JS/JSX imports (`import App from "./App"`,
/// `import { x } from "./components"`) against `app_dir` using AST specifier spans so
/// browsers and WebViews receive exact module paths with accurate `import.meta.url`.
fn rewrite_extensionless_relative_imports(
    app_dir: &Path,
    importer_rel: &Path,
    js_code: &str,
) -> String {
    let spans = import_scan::extract_all_js_specifiers(js_code);
    if spans.is_empty() {
        return js_code.to_string();
    }
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    for (start, end, spec) in spans {
        if !(spec == "." || spec == ".." || spec.starts_with("./") || spec.starts_with("../")) {
            continue;
        }
        if let Some(resolved_spec) = resolve_relative_spec_on_disk(app_dir, importer_rel, &spec) {
            if end > start + 2 && end <= js_code.len() {
                edits.push((start + 1, end - 1, resolved_spec));
            }
        }
    }
    if edits.is_empty() {
        return js_code.to_string();
    }
    edits.sort_by_key(|a| std::cmp::Reverse(a.0));
    let mut out = js_code.to_string();
    for (s, e, rep) in edits {
        out.replace_range(s..e, &rep);
    }
    out
}

fn resolve_relative_spec_on_disk(
    app_dir: &Path,
    importer_rel: &Path,
    spec: &str,
) -> Option<String> {
    let (raw_clean, suffix_qs) = match spec.find(['?', '#']) {
        Some(idx) => (&spec[..idx], &spec[idx..]),
        None => (spec, ""),
    };
    // Collapse consecutive slashes (`../..//shortcut` -> `../../shortcut`) so browsers
    // never mis-resolve empty path segments per RFC 3986.
    let collapsed_owned = collapse_consecutive_slashes(raw_clean);
    let clean_spec = collapsed_owned.as_str();
    let slashes_changed = clean_spec != raw_clean;

    let base_dir = importer_rel.parent().unwrap_or_else(|| Path::new(""));
    let norm = normalize_rel_path(&base_dir.join(clean_spec))?;
    // Generic external-plugin precompiled sibling resolution: if an import targets a
    // non-native source extension (not JS/TS/CSS/JSON) and an external plugin emitted a
    // compiled `<file>.ts`, `<file>.js`, or `<stem>.css` sibling on disk, resolve to it.
    let lower = clean_spec.to_ascii_lowercase();
    if let Some((_, ext)) = lower.rsplit_once('.') {
        if !matches!(
            ext,
            "js" | "mjs" | "cjs" | "jsx" | "ts" | "mts" | "cts" | "tsx" | "css" | "json"
        ) && !norm.is_empty()
        {
            for out_ext in [".ts", ".js"] {
                let compiled_cand = format!("{norm}{out_ext}");
                if app_dir.join(&compiled_cand).is_file() {
                    return Some(format!("{clean_spec}{out_ext}{suffix_qs}"));
                }
            }
            if let Some(norm_stem) = norm.strip_suffix(&format!(".{ext}")) {
                let css_cand = format!("{norm_stem}.css");
                if app_dir.join(&css_cand).is_file() {
                    let spec_stem = &clean_spec[..clean_spec.len() - ext.len() - 1];
                    return Some(format!("{spec_stem}.css{suffix_qs}"));
                }
            }
        }
    }
    if !norm.is_empty() && app_dir.join(&norm).is_file() {
        return if slashes_changed {
            Some(format!("{clean_spec}{suffix_qs}"))
        } else {
            None
        };
    }
    // Never double-append `.ts` onto an already-explicit TS module path (e.g. `foo.json.ts`).
    if lower.ends_with(".ts")
        || lower.ends_with(".tsx")
        || lower.ends_with(".mts")
        || lower.ends_with(".cts")
    {
        return if slashes_changed {
            Some(format!("{clean_spec}{suffix_qs}"))
        } else {
            None
        };
    }
    // Support TypeScript NodeNext `.js`/`.mjs`/`.jsx` specifiers resolving to `.ts`/`.tsx`/`.mts` on disk.
    for (js_ext, ts_cands) in [
        (".js", &[".ts", ".tsx"][..]),
        (".jsx", &[".tsx", ".ts"][..]),
        (".mjs", &[".mts", ".ts"][..]),
    ] {
        if let Some(stem) = clean_spec.strip_suffix(js_ext) {
            let norm_stem = norm.strip_suffix(js_ext).unwrap_or(&norm);
            for ts_ext in ts_cands {
                let cand = format!("{norm_stem}{ts_ext}");
                if app_dir.join(&cand).is_file() {
                    return Some(format!("{stem}{ts_ext}{suffix_qs}"));
                }
            }
            return if slashes_changed {
                Some(format!("{clean_spec}{suffix_qs}"))
            } else {
                None
            };
        }
    }
    const EXTS: &[&str] = &[".tsx", ".ts", ".jsx", ".js", ".mts", ".mjs"];
    if clean_spec != "." && clean_spec != ".." {
        for ext in EXTS {
            let cand = format!("{norm}{ext}");
            if app_dir.join(&cand).is_file() {
                return Some(format!("{clean_spec}{ext}{suffix_qs}"));
            }
        }
    }
    let trimmed = clean_spec.trim_end_matches('/');
    let norm_trimmed = norm.trim_end_matches('/');
    for ext in EXTS {
        let cand = if norm_trimmed.is_empty() {
            format!("index{ext}")
        } else {
            format!("{norm_trimmed}/index{ext}")
        };
        if app_dir.join(&cand).is_file() {
            return Some(format!("{trimmed}/index{ext}{suffix_qs}"));
        }
    }
    if slashes_changed {
        Some(format!("{clean_spec}{suffix_qs}"))
    } else {
        None
    }
}

fn collapse_consecutive_slashes(s: &str) -> String {
    if !s.contains("//") {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut prev_slash = false;
    for ch in s.chars() {
        if ch == '/' {
            if !prev_slash {
                out.push(ch);
            }
            prev_slash = true;
        } else {
            prev_slash = false;
            out.push(ch);
        }
    }
    out
}

fn normalize_rel_path(path: &Path) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for comp in path.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                parts.pop()?;
            }
            std::path::Component::Normal(seg) => {
                parts.push(seg.to_string_lossy().into_owned());
            }
            _ => return None,
        }
    }
    Some(parts.join("/"))
}

/// Stage 1 static check across all user JS/JSX/TS/TSX files in `app_dir`.
pub fn check_app_scripts(
    app_dir: &Path,
    cfg: &TranspileConfig,
) -> anyhow::Result<Vec<SyntaxDiagnostic>> {
    let mut files = Vec::new();
    collect_scripts(app_dir, app_dir, &cfg.raw_dirs, &mut files)?;
    files.sort();

    let mut diagnostics = Vec::new();
    for rel in files {
        let full = app_dir.join(&rel);
        let source = fs::read_to_string(&full)?;
        if let Err(mut errs) = transpile_source(Path::new(&rel), &source, cfg) {
            diagnostics.append(&mut errs);
        }
    }
    Ok(diagnostics)
}

fn rewrite_css_imports(rel_path: &Path, js_code: &str) -> String {
    if !js_code.contains(".css") {
        return js_code.to_string();
    }
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, js_code, SourceType::mjs()).parse();
    let mut edits: Vec<(usize, usize, String)> = Vec::new();

    for stmt in &parsed.program.body {
        if let Statement::ImportDeclaration(decl) = stmt {
            let spec = decl.source.value.as_str();
            if spec.ends_with(".css") && decl.specifiers.is_none() {
                let resolved = resolve_css_href(rel_path, spec);
                let encoded = utf8_percent_encode(&resolved, NON_ALPHANUMERIC).to_string();
                let start = decl.source.span.start as usize;
                let end = decl.source.span.end as usize;
                if end > start + 2 && end <= js_code.len() {
                    edits.push((start + 1, end - 1, format!("/__potto__/css?href={encoded}")));
                }
            }
        }
    }

    if edits.is_empty() {
        return js_code.to_string();
    }
    edits.sort_by_key(|a| std::cmp::Reverse(a.0));
    let mut out = js_code.to_string();
    for (s, e, rep) in edits {
        out.replace_range(s..e, &rep);
    }
    out
}

fn resolve_css_href(importer_rel: &Path, spec: &str) -> String {
    if spec.starts_with('/') {
        return spec.to_string();
    }
    if spec.starts_with("./") || spec.starts_with("../") {
        let base_dir = importer_rel.parent().unwrap_or_else(|| Path::new(""));
        let joined = base_dir.join(spec);
        let mut parts: Vec<String> = Vec::new();
        for comp in joined.components() {
            match comp {
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir => {
                    parts.pop();
                }
                std::path::Component::Normal(seg) => {
                    parts.push(seg.to_string_lossy().into_owned());
                }
                _ => {}
            }
        }
        return format!("/{}", parts.join("/"));
    }
    // Bare package CSS specifier — keep as-is so protocol resolves via lockfile importmap.
    spec.to_string()
}

fn collect_scripts(
    root: &Path,
    dir: &Path,
    raw_dirs: &[String],
    out: &mut Vec<String>,
) -> anyhow::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if let Ok(rel) = path.strip_prefix(root) {
            let norm = rel.to_string_lossy().replace('\\', "/");
            if raw_dirs.iter().any(|d| {
                let clean = d.trim().replace('\\', "/");
                let p = clean
                    .trim_start_matches("./")
                    .trim_start_matches('/')
                    .trim_end_matches('/');
                !p.is_empty() && (norm == p || norm.starts_with(&format!("{p}/")))
            }) {
                continue;
            }
        }
        if path.is_dir() {
            if IGNORED_DIRS.contains(&name_str.as_ref()) {
                continue;
            }
            collect_scripts(root, &path, raw_dirs, out)?;
        } else if path.is_file() && !name_str.starts_with("._") && is_script_path(&path) {
            if let Ok(rel) = path.strip_prefix(root) {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    Ok(())
}

fn source_type_for(path: &Path) -> SourceType {
    match ext_lower(path).as_str() {
        "ts" | "mts" => SourceType::ts(),
        "tsx" => SourceType::tsx(),
        "jsx" => SourceType::jsx(),
        _ => SourceType::mjs(),
    }
}

fn ext_lower(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
}

fn diag_from_oxc(
    file: &str,
    source: &str,
    err: &oxc_diagnostics::OxcDiagnostic,
) -> SyntaxDiagnostic {
    let offset = err
        .labels
        .as_ref()
        .and_then(|labels| labels.first())
        .map(|l| l.offset())
        .unwrap_or(0);
    let (line, col) = byte_offset_to_line_col(source, offset);
    SyntaxDiagnostic {
        file: file.to_string(),
        line,
        col,
        message: err.message.to_string(),
    }
}

fn byte_offset_to_line_col(source: &str, offset: usize) -> (usize, usize) {
    let clamped = offset.min(source.len());
    let mut line = 1usize;
    let mut col = 1usize;
    for (idx, ch) in source.char_indices() {
        if idx >= clamped {
            break;
        }
        if ch == '\n' {
            line += 1;
            col = 1;
        } else {
            col += 1;
        }
    }
    (line, col)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_typescript_types_enums_and_generics() {
        let src = r#"
import type { Foo } from "./types.ts";
interface Row { id: number; name: string; }
enum Mode { Fast = "fast", Safe = "safe" }
const pick = <T,>(items: T[]): T | undefined => items[0];
const row: Row = { id: 1, name: Mode.Fast as string };
export const out = pick([row]);
"#;
        let js = transpile_source(Path::new("app.ts"), src, &TranspileConfig::default()).unwrap();
        assert!(!js.contains("interface Row"));
        assert!(!js.contains("import type"));
        assert!(js.contains("export const out = pick([row])"));
    }

    #[test]
    fn compiles_tsx_with_automatic_jsx_runtime_and_rewrites_css_import() {
        let src = r#"
import "./styles/main.css";
interface Props { title: string; }
export function App({ title }: Props) {
  return <div className="box">{title}</div>;
}
"#;
        let cfg = TranspileConfig {
            jsx_import_source: Some("preact".into()),
            ..Default::default()
        };
        let js = transpile_source(Path::new("src/App.tsx"), src, &cfg).unwrap();
        assert!(js.contains("preact/jsx-runtime"));
        assert!(js.contains("/__potto__/css?href="));
        assert!(!js.contains("<div"));
    }

    #[test]
    fn reports_exact_line_and_col_for_syntax_errors() {
        let src = "const a: number = 1;\nconst broken: string = ;\n";
        let errs =
            transpile_source(Path::new("broken.ts"), src, &TranspileConfig::default()).unwrap_err();
        assert!(!errs.is_empty());
        assert_eq!(errs[0].file, "broken.ts");
        assert_eq!(errs[0].line, 2);
    }

    #[test]
    fn passes_valid_plain_js_through_unchanged() {
        let src = "export const x = 42;\n";
        let out =
            transpile_source(Path::new("plain.js"), src, &TranspileConfig::default()).unwrap();
        assert_eq!(out, src);
    }

    #[test]
    fn resolves_extensionless_relative_ts_and_directory_index_imports() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("potto-extless-{nanos}"));
        fs::create_dir_all(dir.join("src/components")).unwrap();
        fs::write(
            dir.join("src/App.tsx"),
            "export default function App(){return null;}\n",
        )
        .unwrap();
        fs::write(dir.join("src/utils.ts"), "export const v = 1;\n").unwrap();
        fs::write(
            dir.join("src/components/index.tsx"),
            "export const Btn = () => null;\n",
        )
        .unwrap();
        let main_src = r#"
import App from "./App";
import { v } from "./utils";
import { Btn } from "./components";
const lazy = () => import("./utils");
console.log(App, v, Btn, lazy);
"#;
        let cfg = TranspileConfig {
            jsx_import_source: Some("react".into()),
            app_dir: Some(dir.clone()),
            ..Default::default()
        };
        let js = transpile_source(Path::new("src/main.tsx"), main_src, &cfg).unwrap();
        assert!(js.contains("\"./App.tsx\""), "got: {js}");
        assert!(js.contains("\"./utils.ts\""), "got: {js}");
        assert!(js.contains("\"./components/index.tsx\""), "got: {js}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn maps_nodenext_js_to_ts_and_never_doubles_explicit_ts_suffix() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("potto-ts-ext-{nanos}"));
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("src/util.ts"), "export const u = 1;\n").unwrap();
        let main_src = r#"
import { u } from "./util.js";
import missing from "./missing.json.ts";
console.log(u, missing);
"#;
        let cfg = TranspileConfig {
            app_dir: Some(dir.clone()),
            ..Default::default()
        };
        let js = transpile_source(Path::new("src/main.ts"), main_src, &cfg).unwrap();
        assert!(
            js.contains("\"./util.ts\""),
            "expected .js -> .ts rewrite, got: {js}"
        );
        assert!(
            js.contains("\"./missing.json.ts\""),
            "must not become .json.ts.ts, got: {js}"
        );
        assert!(!js.contains(".ts.ts"), "got: {js}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolves_bare_dot_directory_import_and_collapses_double_slashes() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("potto-dot-slash-{nanos}"));
        fs::create_dir_all(dir.join("src/a/b")).unwrap();
        fs::write(dir.join("src/shortcut.ts"), "export const key = 'K';\n").unwrap();
        fs::write(dir.join("src/a/index.ts"), "export const parentVal = 2;\n").unwrap();
        fs::write(dir.join("src/a/b/index.ts"), "export const selfVal = 1;\n").unwrap();
        let main_src = r#"
import { selfVal } from ".";
import { parentVal } from "..";
import { key } from "../..//shortcut";
console.log(selfVal, parentVal, key);
"#;
        let cfg = TranspileConfig {
            app_dir: Some(dir.clone()),
            ..Default::default()
        };
        let js = transpile_source(Path::new("src/a/b/widget.ts"), main_src, &cfg).unwrap();
        assert!(
            js.contains("\"./index.ts\""),
            "bare '.' should resolve to ./index.ts: {js}"
        );
        assert!(
            js.contains("\"../index.ts\""),
            "bare '..' should resolve to ../index.ts: {js}"
        );
        assert!(
            js.contains("\"../../shortcut.ts\""),
            "double slash should collapse: {js}"
        );
        assert!(!js.contains("//shortcut"), "got: {js}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn falls_back_to_jsx_transform_for_js_files_containing_jsx() {
        let src =
            "export function Badge({ label }) { return <span className=\"b\">{label}</span>; }\n";
        let js =
            transpile_source(Path::new("src/Badge.js"), src, &TranspileConfig::default()).unwrap();
        assert!(
            js.contains("jsx(") || js.contains("_jsx("),
            "expected JSX lowered: {js}"
        );
        assert!(
            js.contains("react/jsx-runtime"),
            "expected automatic JSX runtime: {js}"
        );
    }

    #[test]
    fn lowers_static_asset_default_imports_and_rewrites_worker_bare_specifiers() {
        let src = r#"
import logo from "./assets/logo.png";
import ping from "../sfx/ping.mp3";
import { optimize } from "svgo";
console.log(logo, ping, optimize);
"#;
        let mut imap = BTreeMap::new();
        imap.insert("svgo".into(), "/__pkg__/abc123-svgo.mjs".into());
        let cfg = TranspileConfig {
            import_map: imap,
            ..Default::default()
        };
        let js = transpile_source(Path::new("src/worker.ts"), src, &cfg).unwrap();
        assert!(
            js.contains("const logo = new URL(\"./assets/logo.png\", import.meta.url).href;"),
            "got: {js}"
        );
        assert!(
            js.contains("const ping = new URL(\"../sfx/ping.mp3\", import.meta.url).href;"),
            "got: {js}"
        );
        assert!(
            js.contains("\"/__pkg__/abc123-svgo.mjs\""),
            "expected worker bare specifier rewrite: {js}"
        );
    }

    #[test]
    fn ignores_macos_appledouble_metadata_files() {
        let dir = std::env::temp_dir().join(format!(
            "potto-appledouble-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("app.ts"), "export const x: number = 1;\n").unwrap();
        // macOS AppleDouble resource-fork metadata with non-UTF-8 binary header
        fs::write(dir.join("._app.ts"), [0x00u8, 0x05, 0x16, 0x07, 0xFF, 0xFE]).unwrap();
        let diags = check_app_scripts(&dir, &TranspileConfig::default()).unwrap();
        assert!(diags.is_empty(), "unexpected diagnostics: {diags:?}");
        let _ = fs::remove_dir_all(&dir);
    }
}
