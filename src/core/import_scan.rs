use anyhow::Result;
use oxc_allocator::Allocator;
use oxc_ast::ast::{
    BindingPattern, Declaration, Expression, ImportDeclarationSpecifier, LogicalOperator,
    ModuleExportName, Statement,
};
use oxc_ast_visit::Visit;
use oxc_parser::Parser;
use oxc_span::SourceType;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::Path;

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

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportUsage {
    pub named: BTreeSet<String>,
    pub needs_full: bool,
    pub is_css: bool,
}

#[derive(Debug, Clone, Default)]
pub struct AppImportScan {
    pub imports: BTreeMap<String, ImportUsage>,
    pub has_jsx: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BarrelAction {
    None,
    Passthrough(String),
    StripPreloadsAndPassthrough { target: String, stripped_js: String },
    MassiveStarBarrel,
    Pruned(String),
}

/// Scans all user JS/TS/JSX/TSX files and inline `<script type="module">` HTML blocks
/// via `oxc_parser` to discover exact bare specifiers, subpath imports, dynamic `import()`,
/// and named import bindings (ignoring TS type-only imports).
pub fn scan_app_imports(app_dir: &Path) -> Result<AppImportScan> {
    let mut scan = AppImportScan::default();
    if !app_dir.is_dir() {
        return Ok(scan);
    }
    walk_dir(app_dir, &mut scan)?;
    Ok(scan)
}

fn walk_dir(dir: &Path, scan: &mut AppImportScan) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if path.is_dir() {
            if IGNORED_DIRS.contains(&name_str.as_ref()) {
                continue;
            }
            walk_dir(&path, scan)?;
        } else if path.is_file() {
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            match ext.as_str() {
                "js" | "mjs" => {
                    if let Ok(src) = fs::read_to_string(&path) {
                        scan_script(&src, SourceType::mjs(), scan);
                    }
                }
                "ts" | "mts" => {
                    if let Ok(src) = fs::read_to_string(&path) {
                        scan_script(&src, SourceType::ts(), scan);
                    }
                }
                "jsx" => {
                    scan.has_jsx = true;
                    if let Ok(src) = fs::read_to_string(&path) {
                        scan_script(&src, SourceType::jsx(), scan);
                    }
                }
                "tsx" => {
                    scan.has_jsx = true;
                    if let Ok(src) = fs::read_to_string(&path) {
                        scan_script(&src, SourceType::tsx(), scan);
                    }
                }
                "html" | "htm" => {
                    if let Ok(html) = fs::read_to_string(&path) {
                        for block in extract_html_module_scripts(&html) {
                            scan_script(&block, SourceType::mjs(), scan);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    Ok(())
}

pub fn scan_script(source: &str, source_type: SourceType, scan: &mut AppImportScan) {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, source_type).parse();

    for stmt in &parsed.program.body {
        match stmt {
            Statement::ImportDeclaration(decl) => {
                if decl.import_kind.is_type() {
                    continue;
                }
                let spec = decl.source.value.as_str();
                if !is_bare_specifier(spec) {
                    continue;
                }
                let entry = scan.imports.entry(spec.to_string()).or_default();
                if spec.ends_with(".css") {
                    entry.is_css = true;
                }
                match &decl.specifiers {
                    None => {
                        if !entry.is_css {
                            entry.needs_full = true;
                        }
                    }
                    Some(specs) => {
                        let mut any_runtime = false;
                        for s in specs {
                            match s {
                                ImportDeclarationSpecifier::ImportSpecifier(named) => {
                                    if named.import_kind.is_type() {
                                        continue;
                                    }
                                    any_runtime = true;
                                    entry.named.insert(export_name_str(&named.imported));
                                }
                                ImportDeclarationSpecifier::ImportDefaultSpecifier(_)
                                | ImportDeclarationSpecifier::ImportNamespaceSpecifier(_) => {
                                    any_runtime = true;
                                    entry.needs_full = true;
                                }
                            }
                        }
                        // If all specifiers were inline `type` imports, clean up empty entry.
                        if !any_runtime && entry.named.is_empty() && !entry.needs_full && !entry.is_css {
                            scan.imports.remove(spec);
                        }
                    }
                }
            }
            Statement::ExportNamedDeclaration(decl) => {
                if decl.export_kind.is_type() {
                    continue;
                }
                if let Some(ref src) = decl.source {
                    let spec = src.value.as_str();
                    if !is_bare_specifier(spec) {
                        continue;
                    }
                    let entry = scan.imports.entry(spec.to_string()).or_default();
                    for s in &decl.specifiers {
                        if !s.export_kind.is_type() {
                            entry.named.insert(export_name_str(&s.local));
                        }
                    }
                }
            }
            Statement::ExportAllDeclaration(decl) => {
                if decl.export_kind.is_type() {
                    continue;
                }
                let spec = decl.source.value.as_str();
                if is_bare_specifier(spec) {
                    scan.imports.entry(spec.to_string()).or_default().needs_full = true;
                }
            }
            _ => {}
        }
    }

    // Visit nested dynamic `import("...")` anywhere in the AST (functions, handlers, etc.).
    let mut dyn_visitor = DynamicImportVisitor::default();
    dyn_visitor.visit_program(&parsed.program);
    for (_, _, spec) in dyn_visitor.specs {
        if is_bare_specifier(&spec) {
            let entry = scan.imports.entry(spec.clone()).or_default();
            if spec.ends_with(".css") {
                entry.is_css = true;
            } else {
                entry.needs_full = true;
            }
        }
    }
}

/// Extracts all static + nested dynamic JS module specifier spans `(start, end, spec)`
/// using `oxc_parser` + `oxc_ast_visit`.
pub fn extract_all_js_specifiers(source: &str) -> Vec<(usize, usize, String)> {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, SourceType::mjs()).parse();
    let mut spans = Vec::new();
    for stmt in &parsed.program.body {
        match stmt {
            Statement::ImportDeclaration(decl) => {
                spans.push((
                    decl.source.span.start as usize,
                    decl.source.span.end as usize,
                    decl.source.value.to_string(),
                ));
            }
            Statement::ExportNamedDeclaration(decl) => {
                if let Some(ref src) = decl.source {
                    spans.push((
                        src.span.start as usize,
                        src.span.end as usize,
                        src.value.to_string(),
                    ));
                }
            }
            Statement::ExportAllDeclaration(decl) => {
                spans.push((
                    decl.source.span.start as usize,
                    decl.source.span.end as usize,
                    decl.source.value.to_string(),
                ));
            }
            _ => {}
        }
    }
    let mut dyn_visitor = DynamicImportVisitor::default();
    dyn_visitor.visit_program(&parsed.program);
    spans.extend(dyn_visitor.specs);
    spans
}

#[derive(Default)]
struct DynamicImportVisitor {
    specs: Vec<(usize, usize, String)>,
}

impl<'a> Visit<'a> for DynamicImportVisitor {
    fn visit_import_expression(&mut self, expr: &oxc_ast::ast::ImportExpression<'a>) {
        if let Expression::StringLiteral(lit) = &expr.source {
            self.specs.push((
                lit.span.start as usize,
                lit.span.end as usize,
                lit.value.to_string(),
            ));
        }
        oxc_ast_visit::walk::walk_import_expression(self, expr);
    }
}

/// Local AST barrel tree-shaker:
/// 1. Single `export * from "./target"` → `Passthrough(target)` to forward `wanted` downstream.
/// 2. Large `export * from ...` star-barrel (≥15 re-exports, e.g. `date-fns`) → `MassiveStarBarrel`.
/// 3. Pure `import { ... } from ...; export { ... };` barrel (e.g. `echarts/lib/export/charts.mjs`)
///    with zero executable code → `Pruned(minimal_esm)` keeping ONLY `wanted` exports!
pub fn analyze_and_prune_barrel(source: &str, wanted: &BTreeSet<String>) -> BarrelAction {
    if wanted.is_empty() {
        return BarrelAction::None;
    }
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, SourceType::mjs()).parse();
    if !parsed.errors.is_empty() || parsed.program.body.is_empty() {
        return BarrelAction::None;
    }

    // 1. Single-statement `export * from "..."` redirect stub
    if parsed.program.body.len() == 1 {
        if let Statement::ExportAllDeclaration(decl) = &parsed.program.body[0] {
            if decl.exported.is_none() {
                return BarrelAction::Passthrough(decl.source.value.to_string());
            }
        }
    }

    // 1b. esm.sh HTTP/2 preload stub: `/* esm.sh ... */` with bare `import "/..."` hints
    //     followed by a single `export * from "<target>"` (+ optional `export { default } from "<target>"`).
    if source.trim_start().starts_with("/* esm.sh") {
        let mut star_target: Option<String> = None;
        let mut has_default_reexport = false;
        let mut preload_count = 0usize;
        let mut is_preload_stub = true;

        for stmt in &parsed.program.body {
            match stmt {
                Statement::ImportDeclaration(decl) if decl.specifiers.is_none() => {
                    preload_count += 1;
                }
                Statement::ExportAllDeclaration(decl) if decl.exported.is_none() => {
                    if star_target.is_some() {
                        is_preload_stub = false;
                        break;
                    }
                    star_target = Some(decl.source.value.to_string());
                }
                Statement::ExportNamedDeclaration(decl)
                    if decl.declaration.is_none()
                        && decl.source.is_some()
                        && decl.specifiers.len() == 1
                        && export_name_str(&decl.specifiers[0].exported) == "default" =>
                {
                    has_default_reexport = true;
                }
                _ => {
                    is_preload_stub = false;
                    break;
                }
            }
        }
        if is_preload_stub && preload_count > 0 {
            if let Some(target) = star_target {
                let tq = serde_json::to_string(&target).unwrap_or_else(|_| format!("\"{target}\""));
                let mut stripped = format!("/* potto stripped {preload_count} preload hint(s) */\nexport * from {tq};\n");
                if has_default_reexport {
                    stripped.push_str(&format!("export {{ default }} from {tq};\n"));
                }
                return BarrelAction::StripPreloadsAndPassthrough {
                    target,
                    stripped_js: stripped,
                };
            }
        }
    }

    // 2. Massive star-barrel (`export * from "./a.mjs"; ...`, e.g. `date-fns`)
    if parsed.program.body.len() >= 15
        && parsed
            .program
            .body
            .iter()
            .all(|s| matches!(s, Statement::ExportAllDeclaration(_)))
    {
        // Fast local AST pruning: if every wanted symbol matches a stem `./<name>.mjs`,
        // keep ONLY those matching `export * from ...` lines (drops 200+ unused files locally!).
        let mut stem_to_src: HashMap<String, String> = HashMap::new();
        for stmt in &parsed.program.body {
            if let Statement::ExportAllDeclaration(decl) = stmt {
                let raw_src = decl.source.value.as_str();
                if let Some(stem) = export_star_stem(raw_src) {
                    stem_to_src.insert(stem, raw_src.to_string());
                }
            }
        }
        if wanted.iter().all(|w| stem_to_src.contains_key(w)) {
            let mut out = format!(
                "/* potto pruned star-barrel ({} -> {}) */\n",
                parsed.program.body.len(),
                wanted.len()
            );
            for w in wanted {
                let src = &stem_to_src[w];
                let q = serde_json::to_string(src).unwrap_or_else(|_| format!("\"{src}\""));
                out.push_str(&format!("export * from {q};\n"));
            }
            return BarrelAction::Pruned(out);
        }
        return BarrelAction::MassiveStarBarrel;
    }

    // 3. Pure import + re-export barrel (zero side-effect imports, zero executable statements)
    #[derive(Clone)]
    enum LocalOrigin {
        Named { src: String, imported: String },
        Default { src: String },
        Namespace { src: String },
    }
    enum ExportOrigin {
        Local(String),
        Direct { src: String, orig: String },
    }

    let mut locals: HashMap<String, LocalOrigin> = HashMap::new();
    let mut exports: HashMap<String, ExportOrigin> = HashMap::new();
    let mut total_import_stmts = 0usize;

    for stmt in &parsed.program.body {
        match stmt {
            Statement::ImportDeclaration(decl) => {
                let Some(specs) = &decl.specifiers else {
                    return BarrelAction::None; // side-effect import present -> unsafe to prune
                };
                if specs.is_empty() {
                    return BarrelAction::None;
                }
                total_import_stmts += 1;
                let src = decl.source.value.to_string();
                for s in specs {
                    match s {
                        ImportDeclarationSpecifier::ImportSpecifier(n) => {
                            locals.insert(
                                n.local.name.to_string(),
                                LocalOrigin::Named {
                                    src: src.clone(),
                                    imported: export_name_str(&n.imported),
                                },
                            );
                        }
                        ImportDeclarationSpecifier::ImportDefaultSpecifier(d) => {
                            locals.insert(d.local.name.to_string(), LocalOrigin::Default { src: src.clone() });
                        }
                        ImportDeclarationSpecifier::ImportNamespaceSpecifier(ns) => {
                            locals.insert(ns.local.name.to_string(), LocalOrigin::Namespace { src: src.clone() });
                        }
                    }
                }
            }
            Statement::ExportNamedDeclaration(decl) => {
                if decl.declaration.is_some() {
                    return BarrelAction::None;
                }
                if let Some(ref src) = decl.source {
                    let src_s = src.value.to_string();
                    for s in &decl.specifiers {
                        exports.insert(
                            export_name_str(&s.exported),
                            ExportOrigin::Direct {
                                src: src_s.clone(),
                                orig: export_name_str(&s.local),
                            },
                        );
                    }
                } else {
                    for s in &decl.specifiers {
                        exports.insert(
                            export_name_str(&s.exported),
                            ExportOrigin::Local(export_name_str(&s.local)),
                        );
                    }
                }
            }
            _ => return BarrelAction::None,
        }
    }

    // Only prune if we actually drop unused exports/imports and every wanted symbol is found.
    if exports.len() <= wanted.len() || (total_import_stmts == 0 && exports.is_empty()) {
        return BarrelAction::None;
    }
    if !wanted.iter().all(|w| exports.contains_key(w)) {
        return BarrelAction::None;
    }

    let mut out = String::from("/* potto pruned barrel */\n");
    let mut emitted_locals: BTreeSet<String> = BTreeSet::new();
    let mut local_reexports: Vec<String> = Vec::new();
    let mut direct_reexports: Vec<String> = Vec::new();

    for name in wanted {
        match &exports[name] {
            ExportOrigin::Direct { src, orig } => {
                let src_q = serde_json::to_string(src).unwrap_or_else(|_| format!("\"{src}\""));
                if orig == name {
                    direct_reexports.push(format!("export {{ {name} }} from {src_q};\n"));
                } else {
                    direct_reexports.push(format!("export {{ {orig} as {name} }} from {src_q};\n"));
                }
            }
            ExportOrigin::Local(local) => {
                let Some(origin) = locals.get(local) else {
                    return BarrelAction::None;
                };
                if emitted_locals.insert(local.clone()) {
                    match origin {
                        LocalOrigin::Named { src, imported } => {
                            let src_q = serde_json::to_string(src).unwrap_or_else(|_| format!("\"{src}\""));
                            if imported == local {
                                out.push_str(&format!("import {{ {local} }} from {src_q};\n"));
                            } else {
                                out.push_str(&format!("import {{ {imported} as {local} }} from {src_q};\n"));
                            }
                        }
                        LocalOrigin::Default { src } => {
                            let src_q = serde_json::to_string(src).unwrap_or_else(|_| format!("\"{src}\""));
                            out.push_str(&format!("import {local} from {src_q};\n"));
                        }
                        LocalOrigin::Namespace { src } => {
                            let src_q = serde_json::to_string(src).unwrap_or_else(|_| format!("\"{src}\""));
                            out.push_str(&format!("import * as {local} from {src_q};\n"));
                        }
                    }
                }
                if local == name {
                    local_reexports.push(name.clone());
                } else {
                    local_reexports.push(format!("{local} as {name}"));
                }
            }
        }
    }

    if !local_reexports.is_empty() {
        out.push_str(&format!("export {{ {} }};\n", local_reexports.join(", ")));
    }
    for line in direct_reexports {
        out.push_str(&line);
    }
    BarrelAction::Pruned(out)
}

/// Extracts mirrorable CSS `url(...)` and `@import "..."` spans `(start, end, raw_url)`.
/// Skips `data:`, `blob:`, `#`, and redundant legacy `.woff`/`.ttf`/`.eot` font fallbacks
/// when a `.woff2` source already exists in the same CSS rule block.
pub fn extract_css_asset_spans(css: &str) -> Vec<(usize, usize, String)> {
    let mut out = Vec::new();
    let bytes = css.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    while i < len {
        // Match `@import "..."` or `@import '...'`
        if css[i..].starts_with("@import") {
            let mut j = i + 7;
            while j < len && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < len && (bytes[j] == b'"' || bytes[j] == b'\'') {
                let q = bytes[j];
                let start = j + 1;
                if let Some(rel_end) = css[start..].find(q as char) {
                    let end = start + rel_end;
                    let raw = css[start..end].trim();
                    if is_mirrorable_css_url(raw) {
                        out.push((start, end, raw.to_string()));
                    }
                    i = end + 1;
                    continue;
                }
            }
        }

        // Match `url(...)`
        if bytes[i] == b'u' && css[i..].starts_with("url(") {
            let mut j = i + 4;
            while j < len && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            let (start, end, next_i) = if j < len && (bytes[j] == b'"' || bytes[j] == b'\'') {
                let q = bytes[j];
                let s = j + 1;
                if let Some(rel_end) = css[s..].find(q as char) {
                    let e = s + rel_end;
                    (s, e, e + 1)
                } else {
                    i += 4;
                    continue;
                }
            } else if let Some(rel_end) = css[j..].find(')') {
                let raw_slice = &css[j..j + rel_end];
                let trimmed_len = raw_slice.trim_end().len();
                (j, j + trimmed_len, j + rel_end + 1)
            } else {
                i += 4;
                continue;
            };

            let raw = css[start..end].trim();
            if is_mirrorable_css_url(raw) && !is_redundant_legacy_font(css, i, raw) {
                out.push((start, end, raw.to_string()));
            }
            i = next_i;
            continue;
        }
        i += 1;
    }
    out
}

fn is_mirrorable_css_url(raw: &str) -> bool {
    if raw.is_empty() {
        return false;
    }
    let lower = raw.to_ascii_lowercase();
    !(lower.starts_with("data:")
        || lower.starts_with("blob:")
        || lower.starts_with('#')
        || lower.starts_with("about:"))
}

fn is_redundant_legacy_font(css: &str, pos: usize, raw: &str) -> bool {
    let base = raw.split(['?', '#']).next().unwrap_or(raw).to_ascii_lowercase();
    if !(base.ends_with(".woff") || base.ends_with(".ttf") || base.ends_with(".eot")) {
        return false;
    }
    // Check if the enclosing CSS declaration/block already contains a `.woff2` source.
    let block_start = css[..pos].rfind('{').unwrap_or(0);
    let block_end = css[pos..].find('}').map(|r| pos + r).unwrap_or(css.len());
    css[block_start..block_end].to_ascii_lowercase().contains(".woff2")
}

/// Checks if a bare specifier belongs to a declared `[deps]` package (exact or subpath).
pub fn match_dep_for_specifier<'a>(
    spec: &str,
    deps: &'a BTreeMap<String, String>,
) -> Option<(&'a str, &'a str)> {
    if let Some((k, v)) = deps.get_key_value(spec) {
        return Some((k.as_str(), v.as_str()));
    }
    // Longest matching prefix `pkg/` so scoped packages like `@radix-ui/react-dialog/sub` work.
    deps.iter()
        .filter(|(k, _)| spec.starts_with(&format!("{k}/")))
        .max_by_key(|(k, _)| k.len())
        .map(|(k, v)| (k.as_str(), v.as_str()))
}

pub fn is_bare_specifier(spec: &str) -> bool {
    !spec.is_empty()
        && !spec.starts_with("./")
        && !spec.starts_with("../")
        && !spec.starts_with('/')
        && !spec.starts_with("http://")
        && !spec.starts_with("https://")
        && !spec.starts_with("data:")
        && !spec.starts_with("blob:")
        && !spec.starts_with("potto:")
}

fn export_name_str(name: &ModuleExportName<'_>) -> String {
    match name {
        ModuleExportName::IdentifierName(id) => id.name.to_string(),
        ModuleExportName::IdentifierReference(id) => id.name.to_string(),
        ModuleExportName::StringLiteral(lit) => lit.value.to_string(),
    }
}

fn extract_html_module_scripts(html: &str) -> Vec<String> {
    let lower = html.to_ascii_lowercase();
    let mut blocks = Vec::new();
    let mut pos = 0usize;
    while let Some(rel) = lower[pos..].find("<script") {
        let start = pos + rel;
        let Some(rel_open_end) = lower[start..].find('>') else {
            break;
        };
        let open_end = start + rel_open_end + 1;
        let open_tag = &lower[start..open_end];
        let Some(rel_close) = lower[open_end..].find("</script>") else {
            break;
        };
        let close_start = open_end + rel_close;
        if open_tag.contains("module") && !open_tag.contains("src=") {
            blocks.push(html[open_end..close_start].to_string());
        }
        pos = close_start + 9;
    }
    blocks
}

/// Generic CJS-to-ESM named export bridge across mirrored `/__pkg__/*.mjs` modules.
/// Detects any `import { X } from "/__pkg__/target.mjs"` where `target.mjs` (and its
/// `export *` chain) omits static export `X` due to dynamic CJS `Object.keys().forEach(...)`
/// re-exports while still exporting `default`, and synthesizes `export const X = def?.X;`.
pub fn patch_missing_cjs_named_exports(js_modules: &mut HashMap<String, String>) -> usize {
    #[derive(Default)]
    struct ModExports {
        named: HashSet<String>,
        star_targets: Vec<String>,
        has_default: bool,
        default_reexport_from: Option<String>,
        default_local_ident: Option<String>,
        default_cjs_ns_ident: Option<String>,
    }

    let mut info: HashMap<String, ModExports> = HashMap::new();
    let mut demanded: HashMap<String, BTreeSet<String>> = HashMap::new();

    for (fname, src) in js_modules.iter() {
        let allocator = Allocator::default();
        let parsed = Parser::new(&allocator, src, SourceType::mjs()).parse();
        let mut me = ModExports::default();
        let mut default_ns_map: HashMap<String, String> = HashMap::new();

        for stmt in &parsed.program.body {
            match stmt {
                Statement::VariableDeclaration(var_decl) => {
                    // Detect esm.sh CJS tail pattern: `var G = Te(qe()), ..., Kt = G.default ?? G;`
                    // where `G` holds the full CJS `exports` object (including dynamic properties
                    // omitted from static exports when `G.default` is a function like `getMiniDecimal`).
                    for d in &var_decl.declarations {
                        if let BindingPattern::BindingIdentifier(id) = &d.id {
                            if let Some(ns) = extract_cjs_default_ns(d.init.as_ref()) {
                                default_ns_map.insert(id.name.to_string(), ns);
                            }
                        }
                    }
                }
                Statement::ImportDeclaration(decl) => {
                    if let Some(target) = decl.source.value.as_str().strip_prefix("/__pkg__/") {
                        if let Some(specs) = &decl.specifiers {
                            for s in specs {
                                if let ImportDeclarationSpecifier::ImportSpecifier(named) = s {
                                    let imp = export_name_str(&named.imported);
                                    if imp != "default" {
                                        demanded
                                            .entry(target.to_string())
                                            .or_default()
                                            .insert(imp);
                                    }
                                }
                            }
                        }
                    }
                }
                Statement::ExportAllDeclaration(decl) => {
                    if let Some(exported) = &decl.exported {
                        me.named.insert(export_name_str(exported));
                    } else if let Some(target) = decl.source.value.as_str().strip_prefix("/__pkg__/") {
                        me.star_targets.push(target.to_string());
                    }
                }
                Statement::ExportDefaultDeclaration(_) => {
                    me.has_default = true;
                }
                Statement::ExportNamedDeclaration(decl) => {
                    if let Some(ref d) = decl.declaration {
                        collect_decl_names(d, &mut me.named);
                    }
                    let src_target = decl
                        .source
                        .as_ref()
                        .and_then(|s| s.value.as_str().strip_prefix("/__pkg__/"))
                        .map(String::from);
                    for s in &decl.specifiers {
                        let exp = export_name_str(&s.exported);
                        if exp == "default" {
                            me.has_default = true;
                            if let Some(ref t) = src_target {
                                me.default_reexport_from = Some(t.clone());
                            } else {
                                me.default_local_ident = Some(export_name_str(&s.local));
                            }
                        } else {
                            me.named.insert(exp);
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some(ref local_def) = me.default_local_ident {
            if let Some(ns) = default_ns_map.get(local_def) {
                me.default_cjs_ns_ident = Some(ns.clone());
            }
        }
        info.insert(fname.clone(), me);
    }

    fn has_named_export(
        fname: &str,
        name: &str,
        info: &HashMap<String, ModExports>,
        visited: &mut HashSet<String>,
    ) -> bool {
        if !visited.insert(fname.to_string()) {
            return false;
        }
        let Some(me) = info.get(fname) else {
            return false;
        };
        if me.named.contains(name) {
            return true;
        }
        for star in &me.star_targets {
            if has_named_export(star, name, info, visited) {
                return true;
            }
        }
        false
    }

    let mut patched_count = 0usize;

    // 0. Fix esm.sh CJS require() namespace helper so dynamically attached CJS exports
    //    on `m.default` (e.g. `Object.keys().forEach(...)` in @ant-design/fast-color)
    //    are visible on `require(pkg)` alongside static ESM exports.
    const ESM_CJS_HELPER: &str = "c=m=>Object.assign({__esModule:true},m)";
    const ESM_CJS_HELPER_FIXED: &str = "c=m=>Object.assign({__esModule:true},m&&m.default&&(typeof m.default===\"object\"||typeof m.default===\"function\")?m.default:{},m)";
    for code in js_modules.values_mut() {
        if code.contains(ESM_CJS_HELPER) {
            *code = code.replace(ESM_CJS_HELPER, ESM_CJS_HELPER_FIXED);
            patched_count += 1;
        }
    }

    let mut patched_inner_exports: HashMap<String, HashSet<String>> = HashMap::new();

    for (target, names) in demanded {
        let Some(me) = info.get(&target) else { continue };
        if !me.has_default {
            continue;
        }
        let missing: Vec<String> = names
            .into_iter()
            .filter(|n| is_valid_js_ident(n) && !has_named_export(&target, n, &info, &mut HashSet::new()))
            .collect();
        if missing.is_empty() {
            continue;
        }

        if let Some(ref inner) = me.default_reexport_from {
            let inner_ns_info = if me.star_targets.iter().any(|s| s == inner) {
                info.get(inner).and_then(|im| {
                    im.default_cjs_ns_ident
                        .as_ref()
                        .map(|ns| (ns.clone(), im.default_local_ident.clone()))
                })
            } else {
                None
            };
            if let Some((ns, local_def)) = inner_ns_info {
                // Patch the inner CJS module directly using the true CJS namespace `G` (before
                // `G.default ?? G` unwraps a function default!), so `export *` re-exports it cleanly.
                let already = patched_inner_exports.entry(inner.clone()).or_default();
                let to_add: Vec<String> = missing
                    .into_iter()
                    .filter(|n| already.insert(n.clone()))
                    .collect();
                if !to_add.is_empty() {
                    if let Some(code) = js_modules.get_mut(inner) {
                        let mut bridge = String::from("\n/* potto CJS named-export bridge (ns) */\n");
                        for name in &to_add {
                            if let Some(ref ld) = local_def {
                                bridge.push_str(&format!(
                                    "const __potto_cjs_exp_{name} = {ns}?.{name} ?? {ld}?.{name};\nexport {{ __potto_cjs_exp_{name} as {name} }};\n"
                                ));
                            } else {
                                bridge.push_str(&format!(
                                    "const __potto_cjs_exp_{name} = {ns}?.{name};\nexport {{ __potto_cjs_exp_{name} as {name} }};\n"
                                ));
                            }
                        }
                        code.push_str(&bridge);
                        patched_count += to_add.len();
                    }
                }
            } else if let Some(code) = js_modules.get_mut(&target) {
                let mut bridge = format!("\n/* potto CJS named-export bridge */\nimport __potto_cjs_def from \"/__pkg__/{inner}\";\n");
                for name in &missing {
                    bridge.push_str(&format!(
                        "const __potto_cjs_exp_{name} = __potto_cjs_def?.{name};\nexport {{ __potto_cjs_exp_{name} as {name} }};\n"
                    ));
                }
                code.push_str(&bridge);
                patched_count += missing.len();
            }
        } else if let Some(ref local_def) = me.default_local_ident {
            let already = patched_inner_exports.entry(target.clone()).or_default();
            let to_add: Vec<String> = missing
                .into_iter()
                .filter(|n| already.insert(n.clone()))
                .collect();
            if !to_add.is_empty() {
                if let Some(code) = js_modules.get_mut(&target) {
                    let mut bridge = String::from("\n/* potto CJS named-export bridge */\n");
                    for name in &to_add {
                        if let Some(ref ns) = me.default_cjs_ns_ident {
                            bridge.push_str(&format!(
                                "const __potto_cjs_exp_{name} = {ns}?.{name} ?? {local_def}?.{name};\nexport {{ __potto_cjs_exp_{name} as {name} }};\n"
                            ));
                        } else {
                            bridge.push_str(&format!(
                                "const __potto_cjs_exp_{name} = {local_def}?.{name};\nexport {{ __potto_cjs_exp_{name} as {name} }};\n"
                            ));
                        }
                    }
                    code.push_str(&bridge);
                    patched_count += to_add.len();
                }
            }
        }
    }
    patched_count
}

fn extract_cjs_default_ns(init: Option<&Expression<'_>>) -> Option<String> {
    let expr = init?.without_parentheses();
    if let Expression::LogicalExpression(log) = expr {
        if matches!(log.operator, LogicalOperator::Coalesce | LogicalOperator::Or) {
            if let (Expression::StaticMemberExpression(mem), Expression::Identifier(rhs)) =
                (log.left.without_parentheses(), log.right.without_parentheses())
            {
                if mem.property.name == "default" {
                    if let Expression::Identifier(lhs) = mem.object.without_parentheses() {
                        if lhs.name == rhs.name {
                            return Some(lhs.name.to_string());
                        }
                    }
                }
            }
        }
    }
    None
}

fn collect_decl_names(decl: &Declaration<'_>, out: &mut HashSet<String>) {
    match decl {
        Declaration::VariableDeclaration(v) => {
            for d in &v.declarations {
                if let oxc_ast::ast::BindingPattern::BindingIdentifier(id) = &d.id {
                    out.insert(id.name.to_string());
                }
            }
        }
        Declaration::FunctionDeclaration(f) => {
            if let Some(id) = &f.id {
                out.insert(id.name.to_string());
            }
        }
        Declaration::ClassDeclaration(c) => {
            if let Some(id) = &c.id {
                out.insert(id.name.to_string());
            }
        }
        _ => {}
    }
}

fn export_star_stem(raw_src: &str) -> Option<String> {
    let trimmed = raw_src.strip_prefix("./")?;
    let trimmed = trimmed.strip_suffix("/index.mjs").or_else(|| trimmed.strip_suffix("/index.js")).unwrap_or(trimmed);
    let stem = trimmed
        .strip_suffix(".mjs")
        .or_else(|| trimmed.strip_suffix(".js"))?;
    if !stem.is_empty() && !stem.contains('/') {
        Some(stem.to_string())
    } else {
        None
    }
}

fn is_valid_js_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else { return false };
    (first.is_ascii_alphabetic() || first == '_' || first == '$')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_subpaths_named_dynamic_and_ignores_ts_types() {
        let code = r#"
import type { ChartOption } from "echarts";
import { type TooltipProps, Button } from "antd";
import "antd/dist/reset.css";
import * as echarts from "echarts/core";
import { BarChart, LineChart as LC } from "echarts/charts";
import { OrbitControls } from "three/addons/controls/OrbitControls.js";
async function celebrate() {
  const m = await import("canvas-confetti");
  return m;
}
"#;
        let mut scan = AppImportScan::default();
        scan_script(code, SourceType::tsx(), &mut scan);
        assert!(!scan.imports.contains_key("echarts")); // type-only ignored!
        assert_eq!(scan.imports["antd"].named, BTreeSet::from(["Button".into()]));
        assert!(!scan.imports["antd"].needs_full);
        assert!(scan.imports["antd/dist/reset.css"].is_css);
        assert!(scan.imports["echarts/core"].needs_full);
        assert_eq!(
            scan.imports["echarts/charts"].named,
            BTreeSet::from(["BarChart".into(), "LineChart".into()])
        );
        assert_eq!(
            scan.imports["three/addons/controls/OrbitControls.js"].named,
            BTreeSet::from(["OrbitControls".into()])
        );
        assert!(scan.imports["canvas-confetti"].needs_full);
    }

    #[test]
    fn prunes_pure_echarts_charts_barrel_to_only_requested_charts() {
        let barrel = r#"
import { install as t } from "../chart/line/install.mjs";
import { install as o } from "../chart/bar/install.mjs";
import { install as e } from "../chart/pie/install.mjs";
import { install as m } from "../chart/map/install.mjs";
export { o as BarChart, t as LineChart, e as PieChart, m as MapChart };
"#;
        let wanted = BTreeSet::from(["BarChart".into(), "LineChart".into()]);
        let BarrelAction::Pruned(out) = analyze_and_prune_barrel(barrel, &wanted) else {
            panic!("expected Pruned barrel");
        };
        assert!(out.contains("../chart/bar/install.mjs"));
        assert!(out.contains("../chart/line/install.mjs"));
        assert!(!out.contains("pie"));
        assert!(!out.contains("map"));
        assert!(out.contains("BarChart"));
        assert!(out.contains("LineChart"));
    }

    #[test]
    fn extracts_css_woff2_while_skipping_redundant_legacy_fonts() {
        let css = r#"@font-face{font-family:KaTeX;src:url(fonts/KaTeX.woff2) format("woff2"),url(fonts/KaTeX.woff) format("woff"),url(fonts/KaTeX.ttf) format("truetype")} .x{background:url(img/bg.png)}"#;
        let spans = extract_css_asset_spans(css);
        let urls: Vec<&str> = spans.iter().map(|(_, _, u)| u.as_str()).collect();
        assert_eq!(urls, vec!["fonts/KaTeX.woff2", "img/bg.png"]);
    }

    #[test]
    fn strips_esm_sh_preload_hints_and_forwards_wanted_exports() {
        let stub = "/* esm.sh - echarts@5.6.0/charts */\nimport \"/echarts@5.6.0/es2022/lib/export/charts.mjs\";\nexport * from \"/echarts@5.6.0/es2022/charts.mjs\";\n";
        let wanted = BTreeSet::from(["BarChart".into()]);
        match analyze_and_prune_barrel(stub, &wanted) {
            BarrelAction::StripPreloadsAndPassthrough { target, stripped_js } => {
                assert_eq!(target, "/echarts@5.6.0/es2022/charts.mjs");
                assert!(!stripped_js.contains("lib/export/charts.mjs"));
                assert!(stripped_js.contains("export * from \"/echarts@5.6.0/es2022/charts.mjs\";"));
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }

    #[test]
    fn bridges_missing_cjs_dynamic_named_exports_automatically() {
        let mut mods = HashMap::new();
        mods.insert(
            "consumer.mjs".into(),
            "import { generate, presetPalettes } from \"/__pkg__/colors-wrap.mjs\";\nconsole.log(generate, presetPalettes);\n".into(),
        );
        mods.insert(
            "colors-wrap.mjs".into(),
            "export * from \"/__pkg__/colors-inner.mjs\";\nexport { default } from \"/__pkg__/colors-inner.mjs\";\n".into(),
        );
        mods.insert(
            "colors-inner.mjs".into(),
            "const def = { generate: () => {}, presetPalettes: { blue: [] } };\nexport const generate = def.generate;\nexport { def as default };\n".into(),
        );
        let patched = patch_missing_cjs_named_exports(&mut mods);
        assert_eq!(patched, 1);
        assert!(mods["colors-wrap.mjs"].contains("__potto_cjs_def?.presetPalettes"));
        assert!(mods["colors-wrap.mjs"].contains("as presetPalettes"));
        assert!(!mods["colors-wrap.mjs"].contains("as generate"));
    }

    #[test]
    fn bridges_cjs_named_exports_via_full_namespace_when_default_is_function() {
        // Models @rc-component/mini-decimal@1.1.4 (antd/es/input-number):
        // `G` holds `{ default: fn, toFixed: fn }`, while `Kt = G.default ?? G` is just `fn`.
        let mut mods = HashMap::new();
        mods.insert(
            "rc-input-number.mjs".into(),
            "import getDec, { toFixed } from \"/__pkg__/mini-wrap.mjs\";\nconsole.log(getDec, toFixed);\n".into(),
        );
        mods.insert(
            "mini-wrap.mjs".into(),
            "export * from \"/__pkg__/mini-inner.mjs\";\nexport { default } from \"/__pkg__/mini-inner.mjs\";\n".into(),
        );
        mods.insert(
            "mini-inner.mjs".into(),
            "var G = { default: () => 1, toFixed: () => '1.0' }, Kt = G.default ?? G;\nexport { Kt as default };\n".into(),
        );
        let patched = patch_missing_cjs_named_exports(&mut mods);
        assert_eq!(patched, 1);
        assert!(
            mods["mini-inner.mjs"].contains("G?.toFixed ?? Kt?.toFixed"),
            "expected inner CJS namespace bridge, got: {}",
            mods["mini-inner.mjs"]
        );
        assert!(mods["mini-inner.mjs"].contains("export { __potto_cjs_exp_toFixed as toFixed };"));
    }
}
