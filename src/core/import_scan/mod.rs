pub mod barrel;
mod cjs_bridge;

pub use barrel::{analyze_and_prune_barrel, extract_css_asset_spans, BarrelAction};
pub use cjs_bridge::patch_missing_cjs_named_exports;

use crate::core::IGNORED_DIRS;
use anyhow::Result;
use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Expression, ImportDeclarationSpecifier, ModuleExportName, Statement, StaticMemberExpression,
};
use oxc_ast_visit::Visit;
use oxc_parser::Parser;
use oxc_span::SourceType;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportUsage {
    pub named: BTreeSet<String>,
    pub ns_members: BTreeSet<String>,
    pub needs_full: bool,
    pub is_css: bool,
}

#[derive(Debug, Clone, Default)]
pub struct AppImportScan {
    pub imports: BTreeMap<String, ImportUsage>,
    pub has_jsx: bool,
}

/// Scans all user JS/TS/JSX/TSX files and inline `<script type="module">` HTML blocks
/// via `oxc_parser` to discover exact bare specifiers, subpath imports, dynamic `import()`,
/// and named import bindings (ignoring TS type-only imports).
#[allow(dead_code)]
pub fn scan_app_imports(app_dir: &Path) -> Result<AppImportScan> {
    scan_app_imports_excluding(app_dir, &[])
}

pub fn scan_app_imports_excluding(app_dir: &Path, raw_dirs: &[String]) -> Result<AppImportScan> {
    let mut scan = AppImportScan::default();
    if !app_dir.is_dir() {
        return Ok(scan);
    }
    walk_dir(app_dir, app_dir, raw_dirs, &mut scan)?;
    Ok(scan)
}

/// Scans ONLY an explicit list of app-relative files (e.g. reachable files from `pack_graph`)
/// so static audits never flag dead/unreachable files in the repository.
pub fn scan_specific_files(
    app_dir: &Path,
    rel_files: &[String],
    raw_dirs: &[String],
) -> Result<AppImportScan> {
    let mut scan = AppImportScan::default();
    for rel in rel_files {
        let path = app_dir.join(rel);
        if !path.is_file() {
            continue;
        }
        let name_str = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if is_excluded_rel(app_dir, &path, raw_dirs)
            || name_str.contains(".test.")
            || name_str.contains(".spec.")
            || name_str.contains(".stories.")
            || name_str.ends_with(".d.ts")
        {
            continue;
        }
        scan_single_file(app_dir, &path, &mut scan);
    }
    Ok(scan)
}

fn is_excluded_rel(root: &Path, path: &Path, raw_dirs: &[String]) -> bool {
    if raw_dirs.is_empty() {
        return false;
    }
    let Ok(rel) = path.strip_prefix(root) else {
        return false;
    };
    let norm = rel.to_string_lossy().replace('\\', "/");
    raw_dirs.iter().any(|d| {
        let clean = d.trim().replace('\\', "/");
        let p = clean
            .trim_start_matches("./")
            .trim_start_matches('/')
            .trim_end_matches('/');
        !p.is_empty() && (norm == p || norm.starts_with(&format!("{p}/")))
    })
}

fn walk_dir(root: &Path, dir: &Path, raw_dirs: &[String], scan: &mut AppImportScan) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if path.is_dir() {
            if IGNORED_DIRS.contains(&name_str.as_ref()) || is_excluded_rel(root, &path, raw_dirs) {
                continue;
            }
            walk_dir(root, &path, raw_dirs, scan)?;
        } else if path.is_file() {
            if is_excluded_rel(root, &path, raw_dirs)
                || name_str.starts_with("._")
                || name_str.contains(".test.")
                || name_str.contains(".spec.")
                || name_str.contains(".stories.")
                || name_str.ends_with(".d.ts")
            {
                continue;
            }
            scan_single_file(root, &path, scan);
        }
    }
    Ok(())
}

fn scan_single_file(root: &Path, path: &Path, scan: &mut AppImportScan) {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "js" | "mjs" => {
            if let Ok(src) = fs::read_to_string(path) {
                if !scan_script(&src, SourceType::mjs(), scan)
                    && ext == "js"
                    && scan_script(&src, SourceType::jsx(), scan)
                {
                    scan.has_jsx = true;
                }
            }
        }
        "ts" | "mts" => {
            if let Ok(src) = fs::read_to_string(path) {
                scan_script(&src, SourceType::ts(), scan);
            }
        }
        "jsx" => {
            scan.has_jsx = true;
            if let Ok(src) = fs::read_to_string(path) {
                scan_script(&src, SourceType::jsx(), scan);
            }
        }
        "tsx" => {
            scan.has_jsx = true;
            if let Ok(src) = fs::read_to_string(path) {
                scan_script(&src, SourceType::tsx(), scan);
            }
        }
        "html" | "htm" => {
            if let Ok(html) = fs::read_to_string(path) {
                for block in extract_html_module_scripts(&html) {
                    scan_script(&block, SourceType::mjs(), scan);
                }
            }
        }
        "css" => {
            if let Ok(css) = fs::read_to_string(path) {
                let css_dir = path.parent().unwrap_or(root);
                for (_, _, raw_ref) in extract_css_asset_spans(&css) {
                    let clean_ref = raw_ref.split(['?', '#']).next().unwrap_or(&raw_ref);
                    if is_bare_specifier(clean_ref)
                        && clean_ref.to_ascii_lowercase().ends_with(".css")
                    {
                        // In CSS, `@import url(fonts/clear-sans.css)` and `@import "darcula.css"`
                        // are valid relative file paths without `./` — skip if they exist on disk.
                        if css_dir.join(clean_ref).is_file() || root.join(clean_ref).is_file() {
                            continue;
                        }
                        let entry = scan.imports.entry(raw_ref).or_default();
                        entry.is_css = true;
                    }
                }
            }
        }
        _ => {}
    }
}

pub fn scan_script(source: &str, source_type: SourceType, scan: &mut AppImportScan) -> bool {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, source_type).parse();
    if !parsed.errors.is_empty() && !source_type.is_jsx() {
        return false;
    }

    let mut ns_local_to_spec: HashMap<String, String> = HashMap::new();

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
                                ImportDeclarationSpecifier::ImportDefaultSpecifier(_) => {
                                    any_runtime = true;
                                    entry.needs_full = true;
                                }
                                ImportDeclarationSpecifier::ImportNamespaceSpecifier(ns) => {
                                    any_runtime = true;
                                    entry.needs_full = true;
                                    ns_local_to_spec
                                        .insert(ns.local.name.to_string(), spec.to_string());
                                }
                            }
                        }
                        if !any_runtime
                            && entry.named.is_empty()
                            && !entry.needs_full
                            && !entry.is_css
                        {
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

    if !ns_local_to_spec.is_empty() {
        let mut ns_visitor = UserNsMemberCollector {
            ns_specs: &ns_local_to_spec,
            imports: &mut scan.imports,
        };
        ns_visitor.visit_program(&parsed.program);
    }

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
    true
}

struct UserNsMemberCollector<'a> {
    ns_specs: &'a HashMap<String, String>,
    imports: &'a mut BTreeMap<String, ImportUsage>,
}

impl<'a, 'b> Visit<'b> for UserNsMemberCollector<'a> {
    fn visit_static_member_expression(&mut self, expr: &StaticMemberExpression<'b>) {
        if let Expression::Identifier(id) = expr.object.without_parentheses() {
            if let Some(spec) = self.ns_specs.get(id.name.as_str()) {
                let prop = expr.property.name.as_str();
                if prop != "default" && prop != "__esModule" && prop != "then" {
                    self.imports
                        .entry(spec.clone())
                        .or_default()
                        .ns_members
                        .insert(prop.to_string());
                }
            }
        }
        oxc_ast_visit::walk::walk_static_member_expression(self, expr);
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

/// Checks if a bare specifier belongs to a declared `[deps]` package (exact or subpath).
pub fn match_dep_for_specifier<'a>(
    spec: &str,
    deps: &'a BTreeMap<String, String>,
) -> Option<(&'a str, &'a str)> {
    if let Some((k, v)) = deps.get_key_value(spec) {
        return Some((k.as_str(), v.as_str()));
    }
    deps.iter()
        .filter(|(k, _)| spec.starts_with(&format!("{k}/")))
        .max_by_key(|(k, _)| k.len())
        .map(|(k, v)| (k.as_str(), v.as_str()))
}

pub fn is_bare_specifier(spec: &str) -> bool {
    !spec.is_empty()
        && spec != "."
        && spec != ".."
        && !spec.starts_with("./")
        && !spec.starts_with("../")
        && !spec.starts_with('/')
        && !spec.starts_with("http://")
        && !spec.starts_with("https://")
        && !spec.starts_with("data:")
        && !spec.starts_with("blob:")
        && !spec.starts_with("potto:")
}

pub(super) fn export_name_str(name: &ModuleExportName<'_>) -> String {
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
        assert!(!scan.imports.contains_key("echarts"));
        assert_eq!(
            scan.imports["antd"].named,
            BTreeSet::from(["Button".into()])
        );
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
    fn collects_user_namespace_members_and_ignores_local_relative_css_imports() {
        let code = r#"
import * as formulajs from "@formulajs/formulajs";
export const total = formulajs.SUM(1, 2) + formulajs.AVERAGE(3, 5);
"#;
        let mut scan = AppImportScan::default();
        scan_script(code, SourceType::ts(), &mut scan);
        assert!(scan.imports["@formulajs/formulajs"].needs_full);
        assert_eq!(
            scan.imports["@formulajs/formulajs"].ns_members,
            BTreeSet::from(["AVERAGE".into(), "SUM".into()])
        );

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("potto-css-rel-scan-{nanos}"));
        fs::create_dir_all(dir.join("style/fonts")).unwrap();
        fs::write(dir.join("style/fonts/clear-sans.css"), "@font-face{}\n").unwrap();
        fs::write(dir.join("style/darcula.css"), ".cm {}\n").unwrap();
        fs::write(
            dir.join("style/main.css"),
            "@import url(fonts/clear-sans.css);\n@import \"darcula.css\";\n@import \"katex/dist/katex.min.css\";\n",
        )
        .unwrap();
        let app_scan = scan_app_imports(&dir).unwrap();
        assert!(!app_scan.imports.contains_key("fonts/clear-sans.css"));
        assert!(!app_scan.imports.contains_key("darcula.css"));
        assert!(app_scan.imports.contains_key("katex/dist/katex.min.css"));
        let _ = fs::remove_dir_all(&dir);
    }
}
