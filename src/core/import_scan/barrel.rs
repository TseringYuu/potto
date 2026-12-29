use super::export_name_str;
use oxc_allocator::Allocator;
use oxc_ast::ast::{ImportDeclarationSpecifier, Statement};
use oxc_parser::Parser;
use oxc_span::SourceType;
use std::collections::{BTreeSet, HashMap};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BarrelAction {
    None,
    Passthrough(String),
    StripPreloadsAndPassthrough { target: String, stripped_js: String },
    MassiveStarBarrel,
    Pruned(String),
}

/// Local AST barrel tree-shaker:
/// 1. Single `export * from "./target"` → `Passthrough(target)` to forward `wanted` downstream.
/// 2. `esm.sh` HTTP/2 preload stub → strips bare preload hints and forwards `wanted`.
/// 3. Large `export * from ...` star-barrel (≥15 re-exports, e.g. `date-fns`) → local prune or `MassiveStarBarrel`.
/// 4. Pure `import { ... } from ...; export { ... };` barrel (e.g. `echarts/lib/export/charts.mjs`) → `Pruned`.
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

    // 1b. esm.sh HTTP/2 preload stub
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
                let mut stripped = format!(
                    "/* potto stripped {preload_count} preload hint(s) */\nexport * from {tq};\n"
                );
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
                    return BarrelAction::None;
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
                            locals.insert(
                                d.local.name.to_string(),
                                LocalOrigin::Default { src: src.clone() },
                            );
                        }
                        ImportDeclarationSpecifier::ImportNamespaceSpecifier(ns) => {
                            locals.insert(
                                ns.local.name.to_string(),
                                LocalOrigin::Namespace { src: src.clone() },
                            );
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
                            let src_q =
                                serde_json::to_string(src).unwrap_or_else(|_| format!("\"{src}\""));
                            if imported == local {
                                out.push_str(&format!("import {{ {local} }} from {src_q};\n"));
                            } else {
                                out.push_str(&format!(
                                    "import {{ {imported} as {local} }} from {src_q};\n"
                                ));
                            }
                        }
                        LocalOrigin::Default { src } => {
                            let src_q =
                                serde_json::to_string(src).unwrap_or_else(|_| format!("\"{src}\""));
                            out.push_str(&format!("import {local} from {src_q};\n"));
                        }
                        LocalOrigin::Namespace { src } => {
                            let src_q =
                                serde_json::to_string(src).unwrap_or_else(|_| format!("\"{src}\""));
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
    let mut spans = css_url_spans(css);
    spans.retain(|(start, _, url)| {
        is_mirrorable_css_url(url) && !is_redundant_legacy_font(css, *start, url)
    });
    spans
}

/// Finds all CSS `url(...)` and `@import "..."` spans `(start, end, raw_url)` outside of comments.
pub fn css_url_spans(css: &str) -> Vec<(usize, usize, String)> {
    let mut out = Vec::new();
    let bytes = css.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    while i < len {
        // Skip CSS /* ... */ block comments so commented @import or url(...) examples are ignored.
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(len);
            continue;
        }
        // Pure ASCII byte matching guarantees we never slice inside a multi-byte UTF-8 sequence.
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
                    if let Some(slice) = css.get(start..end) {
                        out.push((start, end, slice.trim().to_string()));
                    }
                    i = end + 1;
                    continue;
                }
            }
        }

        if bytes[i] == b'u' && bytes[i..].starts_with(b"url(") {
            let mut j = i + 4;
            while j < len && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            let (start, end, next_i) = if j < len && (bytes[j] == b'"' || bytes[j] == b'\'') {
                let q = bytes[j];
                let s = j + 1;
                if let Some(rel_end) = bytes[s..].iter().position(|&b| b == q) {
                    let e = s + rel_end;
                    (s, e, e + 1)
                } else {
                    i += 4;
                    continue;
                }
            } else if let Some(rel_end) = bytes[j..].iter().position(|&b| b == b')') {
                let raw_slice = css.get(j..j + rel_end).unwrap_or("");
                let trimmed_len = raw_slice.trim_end().len();
                (j, j + trimmed_len, j + rel_end + 1)
            } else {
                i += 4;
                continue;
            };

            if let Some(slice) = css.get(start..end) {
                out.push((start, end, slice.trim().to_string()));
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
    let base = raw
        .split(['?', '#'])
        .next()
        .unwrap_or(raw)
        .to_ascii_lowercase();
    if !(base.ends_with(".woff") || base.ends_with(".ttf") || base.ends_with(".eot")) {
        return false;
    }
    let block_start = css[..pos].rfind('{').unwrap_or(0);
    let block_end = css[pos..].find('}').map(|r| pos + r).unwrap_or(css.len());
    css[block_start..block_end]
        .to_ascii_lowercase()
        .contains(".woff2")
}

fn export_star_stem(raw_src: &str) -> Option<String> {
    let trimmed = raw_src.strip_prefix("./")?;
    let trimmed = trimmed
        .strip_suffix("/index.mjs")
        .or_else(|| trimmed.strip_suffix("/index.js"))
        .unwrap_or(trimmed);
    let stem = trimmed
        .strip_suffix(".mjs")
        .or_else(|| trimmed.strip_suffix(".js"))?;
    if !stem.is_empty() && !stem.contains('/') {
        Some(stem.to_string())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            BarrelAction::StripPreloadsAndPassthrough {
                target,
                stripped_js,
            } => {
                assert_eq!(target, "/echarts@5.6.0/es2022/charts.mjs");
                assert!(!stripped_js.contains("lib/export/charts.mjs"));
                assert!(stripped_js.contains("export * from \"/echarts@5.6.0/es2022/charts.mjs\";"));
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }

    #[test]
    fn extracts_css_spans_safely_around_multibyte_utf8_and_zwj() {
        let css = "/* Header、Footer-Common @import \"@fake/commented.css\"; url(ignored.png) */\n.rt-DataListValue::before { content: '\u{200d}'; }\n@import \"./base.css\";\n.icon { background: url(\"fonts/中文.woff2\"); }\n";
        let spans = extract_css_asset_spans(css);
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].2, "./base.css");
        assert_eq!(spans[1].2, "fonts/中文.woff2");
    }
}
