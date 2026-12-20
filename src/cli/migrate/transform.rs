use super::{AutoTransformStats, MigrateTodo};
use anyhow::Result;
use oxc_allocator::Allocator;
use oxc_ast::ast::{Expression, ImportDeclarationSpecifier, Statement};
use oxc_ast_visit::Visit;
use oxc_parser::Parser;
use oxc_span::SourceType;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path};

const ASSET_URL_EXTS: &[&str] = &[
    ".svg", ".png", ".jpg", ".jpeg", ".webp", ".gif", ".ico", ".avif", ".mp3", ".wav", ".ogg",
];

const NODE_BUILTINS: &[&str] = &[
    "fs",
    "fs/promises",
    "path",
    "os",
    "crypto",
    "child_process",
    "http",
    "https",
    "net",
    "tls",
    "url",
    "stream",
    "buffer",
    "util",
    "events",
    "zlib",
    "worker_threads",
    "readline",
    "process",
];

pub(super) struct ScriptTransformOutcome {
    pub code: String,
    pub changed: bool,
    pub used_env: bool,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn analyze_and_transform_script(
    root: &Path,
    rel_path: &Path,
    raw: &str,
    aliases: &[(String, String)],
    dry_run: bool,
    generated_json_mods: &mut BTreeSet<String>,
    stats: &mut AutoTransformStats,
    todos: &mut Vec<MigrateTodo>,
) -> Result<ScriptTransformOutcome> {
    let file_label = rel_path.to_string_lossy().replace('\\', "/");
    let source_type = source_type_for_path(rel_path);
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, raw, source_type).parse();

    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    let mut used_env = false;

    for stmt in &parsed.program.body {
        match stmt {
            Statement::ImportDeclaration(decl) => {
                let raw_spec = decl.source.value.as_str();
                let line = byte_offset_to_line(raw, decl.span.start as usize);

                if raw_spec.contains('?') {
                    todos.push(MigrateTodo {
                        severity: "error",
                        kind: "VITE_QUERY_IMPORT",
                        file: file_label.clone(),
                        line,
                        message: format!("Vite query import `{raw_spec}` is not natively supported by browsers."),
                        hint: "For `?raw`, inline as a TS string export or load via `fetch(new URL(..., import.meta.url))`; for `?url`, use `new URL(\"./asset\", import.meta.url).href`; for `?react` SVG, convert to an inline JSX component.".into(),
                    });
                    continue;
                }

                if is_node_builtin(raw_spec) {
                    todos.push(MigrateTodo {
                        severity: "error",
                        kind: "NODE_BUILTIN",
                        file: file_label.clone(),
                        line,
                        message: format!("Node.js built-in module `{raw_spec}` cannot be imported in WebViews."),
                        hint: "Replace with `potto:sys` (`fs`, `db`, `exec`, `net`, `dialog`, `clipboard`) or standard Web APIs.".into(),
                    });
                    continue;
                }

                if matches!(raw_spec, "react-router-dom" | "react-router") {
                    if let Some(specs) = &decl.specifiers {
                        for s in specs {
                            if let ImportDeclarationSpecifier::ImportSpecifier(named) = s {
                                if named.imported.name() == "BrowserRouter" {
                                    todos.push(MigrateTodo {
                                        severity: "warn",
                                        kind: "BROWSER_ROUTER",
                                        file: file_label.clone(),
                                        line,
                                        message: "`BrowserRouter` detected in React Router import.".into(),
                                        hint: "Switch to `HashRouter` so navigation works inside `potto://localhost` and static Web subpaths without server rewrites.".into(),
                                    });
                                }
                            }
                        }
                    }
                }

                let resolved_spec = apply_alias(rel_path, raw_spec, aliases);
                let alias_applied = resolved_spec.is_some();
                let eff_spec = resolved_spec.as_deref().unwrap_or(raw_spec);

                let eff_lower = eff_spec.to_ascii_lowercase();
                if eff_lower.ends_with(".module.css")
                    || eff_lower.ends_with(".module.scss")
                    || eff_lower.ends_with(".module.less")
                {
                    todos.push(MigrateTodo {
                        severity: "error",
                        kind: "CSS_MODULE",
                        file: file_label.clone(),
                        line,
                        message: format!("CSS Module import `{raw_spec}` requires a bundler to map scoped class hashes."),
                        hint: "Rename to plain `.css`, prefix class names cleanly (e.g. `.card-root`), replace `import styles from \"./X.module.css\"` with side-effect `import \"./X.css\"`, and replace `styles.foo` with string class names.".into(),
                    });
                    continue;
                }
                if eff_lower.ends_with(".scss")
                    || eff_lower.ends_with(".sass")
                    || eff_lower.ends_with(".less")
                    || eff_lower.ends_with(".styl")
                {
                    todos.push(MigrateTodo {
                        severity: "error",
                        kind: "PREPROCESSOR_CSS",
                        file: file_label.clone(),
                        line,
                        message: format!("CSS preprocessor import `{raw_spec}` requires compilation."),
                        hint: "Convert to native `.css` (using native CSS variables and nesting) and update the import path.".into(),
                    });
                    continue;
                }

                if eff_lower.ends_with(".json") && (eff_spec.starts_with("./") || eff_spec.starts_with("../")) {
                    if let Some(json_rel) = resolve_rel_from(rel_path, eff_spec) {
                        let json_full = root.join(&json_rel);
                        if json_full.is_file() {
                            let wrapper_rel = format!("{json_rel}.ts");
                            if !dry_run && generated_json_mods.insert(wrapper_rel.clone()) {
                                let json_content = fs::read_to_string(&json_full)?;
                                let trimmed = json_content.trim();
                                let ts_wrapper = format!(
                                    "// Auto-generated by `potto migrate` from {json_rel}\nexport default {trimmed} as const;\n"
                                );
                                fs::write(root.join(&wrapper_rel), ts_wrapper)?;
                                let _ = fs::remove_file(&json_full);
                            }
                            let new_spec = format!("{eff_spec}.ts");
                            let s = decl.source.span.start as usize;
                            let e = decl.source.span.end as usize;
                            edits.push((s + 1, e - 1, new_spec));
                            stats.json_imports_converted += 1;
                            if alias_applied {
                                stats.aliases_rewritten += 1;
                            }
                            continue;
                        }
                    }
                }

                if is_asset_url_ext(&eff_lower) && (eff_spec.starts_with("./") || eff_spec.starts_with("../")) {
                    if let Some(specs) = &decl.specifiers {
                        if specs.len() == 1 {
                            if let ImportDeclarationSpecifier::ImportDefaultSpecifier(def_spec) = &specs[0] {
                                let local = def_spec.local.name.as_str();
                                let spec_q = serde_json::to_string(eff_spec).unwrap_or_else(|_| format!("\"{eff_spec}\""));
                                let repl = format!("const {local} = new URL({spec_q}, import.meta.url).href;");
                                edits.push((decl.span.start as usize, decl.span.end as usize, repl));
                                stats.asset_url_imports_rewritten += 1;
                                if alias_applied {
                                    stats.aliases_rewritten += 1;
                                }
                                continue;
                            }
                        }
                        todos.push(MigrateTodo {
                            severity: "error",
                            kind: "NAMED_ASSET_IMPORT",
                            file: file_label.clone(),
                            line,
                            message: format!("Named asset import `{raw_spec}` (e.g. SVGR `ReactComponent`) requires a Vite plugin."),
                            hint: "Convert the SVG into a small TSX component returning `<svg>...</svg>` or use a default `<img src={new URL(..., import.meta.url).href} />`.".into(),
                        });
                        continue;
                    }
                }

                if let Some(rewritten) = resolved_spec {
                    let s = decl.source.span.start as usize;
                    let e = decl.source.span.end as usize;
                    edits.push((s + 1, e - 1, rewritten));
                    stats.aliases_rewritten += 1;
                }
            }
            Statement::ExportNamedDeclaration(decl) => {
                if let Some(ref src) = decl.source {
                    if let Some(rewritten) = apply_alias(rel_path, src.value.as_str(), aliases) {
                        edits.push((src.span.start as usize + 1, src.span.end as usize - 1, rewritten));
                        stats.aliases_rewritten += 1;
                    }
                }
            }
            Statement::ExportAllDeclaration(decl) => {
                if let Some(rewritten) = apply_alias(rel_path, decl.source.value.as_str(), aliases) {
                    edits.push((decl.source.span.start as usize + 1, decl.source.span.end as usize - 1, rewritten));
                    stats.aliases_rewritten += 1;
                }
            }
            _ => {}
        }
    }

    let mut visitor = MigrateExprVisitor {
        rel_path,
        aliases,
        env_spans: Vec::new(),
        glob_offsets: Vec::new(),
        process_env_offsets: Vec::new(),
        dyn_alias_edits: Vec::new(),
    };
    visitor.visit_program(&parsed.program);

    for (s, e) in visitor.env_spans {
        used_env = true;
        edits.push((s, e, "globalThis.__POTTO_ENV__".into()));
        stats.import_meta_env_rewritten += 1;
    }
    for (s, e, rep) in visitor.dyn_alias_edits {
        edits.push((s, e, rep));
        stats.aliases_rewritten += 1;
    }
    for off in visitor.glob_offsets {
        todos.push(MigrateTodo {
            severity: "error",
            kind: "VITE_GLOB",
            file: file_label.clone(),
            line: byte_offset_to_line(raw, off),
            message: "`import.meta.glob(...)` is a Vite compile-time macro.".into(),
            hint: "Replace with explicit static `import` statements or a small barrel file listing the modules.".into(),
        });
    }
    for off in visitor.process_env_offsets {
        todos.push(MigrateTodo {
            severity: "warn",
            kind: "PROCESS_ENV",
            file: file_label.clone(),
            line: byte_offset_to_line(raw, off),
            message: "`process.env` is undefined in zero-Node WebView / browser environments.".into(),
            hint: "Replace with `globalThis.__POTTO_ENV__` or explicit configuration constants.".into(),
        });
    }

    if edits.is_empty() {
        return Ok(ScriptTransformOutcome {
            code: raw.to_string(),
            changed: false,
            used_env,
        });
    }

    edits.sort_by_key(|a| std::cmp::Reverse(a.0));
    let mut out = raw.to_string();
    let mut last_start = usize::MAX;
    for (s, e, rep) in edits {
        if e <= last_start && e <= out.len() && s <= e {
            out.replace_range(s..e, &rep);
            last_start = s;
        }
    }

    Ok(ScriptTransformOutcome {
        code: out,
        changed: true,
        used_env,
    })
}

struct MigrateExprVisitor<'a> {
    rel_path: &'a Path,
    aliases: &'a [(String, String)],
    env_spans: Vec<(usize, usize)>,
    glob_offsets: Vec<usize>,
    process_env_offsets: Vec<usize>,
    dyn_alias_edits: Vec<(usize, usize, String)>,
}

impl<'a, 'b> Visit<'b> for MigrateExprVisitor<'a> {
    fn visit_static_member_expression(&mut self, expr: &oxc_ast::ast::StaticMemberExpression<'b>) {
        match &expr.object {
            Expression::MetaProperty(mp)
                if mp.meta.name == "import" && mp.property.name == "meta" =>
            {
                if expr.property.name == "env" {
                    self.env_spans.push((expr.span.start as usize, expr.span.end as usize));
                    return;
                } else if expr.property.name == "glob" {
                    self.glob_offsets.push(expr.span.start as usize);
                }
            }
            Expression::Identifier(id) if id.name == "process" && expr.property.name == "env" => {
                self.process_env_offsets.push(expr.span.start as usize);
            }
            _ => {}
        }
        oxc_ast_visit::walk::walk_static_member_expression(self, expr);
    }

    fn visit_import_expression(&mut self, expr: &oxc_ast::ast::ImportExpression<'b>) {
        if let Expression::StringLiteral(lit) = &expr.source {
            if let Some(rewritten) = apply_alias(self.rel_path, lit.value.as_str(), self.aliases) {
                self.dyn_alias_edits.push((
                    lit.span.start as usize + 1,
                    lit.span.end as usize - 1,
                    rewritten,
                ));
            }
        }
        oxc_ast_visit::walk::walk_import_expression(self, expr);
    }
}

pub(super) fn audit_css_file(rel: &str, raw: &str, todos: &mut Vec<MigrateTodo>) {
    for (idx, line) in raw.lines().enumerate() {
        let t = line.trim();
        if t.starts_with("@tailwind ")
            || t.contains("@import \"tailwindcss\"")
            || t.contains("@import 'tailwindcss'")
        {
            todos.push(MigrateTodo {
                severity: "error",
                kind: "TAILWIND_DIRECTIVE",
                file: rel.to_string(),
                line: idx + 1,
                message: format!("Tailwind build directive `{t}` will not be processed without Node/PostCSS."),
                hint: "ASK THE USER FIRST: (1, Recommended) Refactor CSS away from Tailwind into native CSS + custom properties; (2) If the user declines refactoring, enable `[build] tailwind = true` in `app.toml` and run `potto-tailwind <dir> --rewrite-entry` to compile Tailwind with zero Node.js.".into(),
            });
            break;
        }
    }
}

fn apply_alias(importer_rel: &Path, spec: &str, aliases: &[(String, String)]) -> Option<String> {
    for (prefix, target_dir) in aliases {
        if let Some(rest) = spec.strip_prefix(prefix.as_str()) {
            let target_rel = format!(
                "{}{}",
                target_dir.trim_end_matches('/'),
                if rest.is_empty() {
                    String::new()
                } else {
                    format!("/{}", rest.trim_start_matches('/'))
                }
            );
            return Some(relative_specifier(importer_rel, Path::new(&target_rel)));
        }
    }
    None
}

pub(super) fn relative_specifier(from_file: &Path, to_file: &Path) -> String {
    let from_parts: Vec<String> = from_file
        .parent()
        .unwrap_or_else(|| Path::new(""))
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    let to_parts: Vec<String> = to_file
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();

    let mut common = 0usize;
    while common < from_parts.len() && common < to_parts.len() && from_parts[common] == to_parts[common] {
        common += 1;
    }
    let ups = from_parts.len() - common;
    let mut segs: Vec<String> = Vec::new();
    if ups == 0 {
        segs.push(".".into());
    } else {
        for _ in 0..ups {
            segs.push("..".into());
        }
    }
    for p in &to_parts[common..] {
        segs.push(p.clone());
    }
    segs.join("/")
}

fn resolve_rel_from(importer_rel: &Path, spec: &str) -> Option<String> {
    let base = importer_rel.parent().unwrap_or_else(|| Path::new(""));
    let joined = base.join(spec);
    let mut parts: Vec<String> = Vec::new();
    for c in joined.components() {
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

fn is_asset_url_ext(lower: &str) -> bool {
    ASSET_URL_EXTS.iter().any(|ext| lower.ends_with(ext))
}

fn is_node_builtin(spec: &str) -> bool {
    spec.starts_with("node:") || NODE_BUILTINS.contains(&spec)
}

fn source_type_for_path(path: &Path) -> SourceType {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "ts" | "mts" => SourceType::ts(),
        "tsx" => SourceType::tsx(),
        "jsx" => SourceType::jsx(),
        _ => SourceType::mjs(),
    }
}

fn byte_offset_to_line(src: &str, offset: usize) -> usize {
    src[..offset.min(src.len())].bytes().filter(|&b| b == b'\n').count() + 1
}
