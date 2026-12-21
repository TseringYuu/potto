//! `potto-plugin-vue`: zero-Node, CSP-strict Vue 3 SFC (`.vue` -> `.vue.ts` + `.vue.css`)
//! companion precompiler plugin for Potto.
//!
//! Speaks the standard Potto plugin protocol (`--plugin-manifest` / `--plugin-run`),
//! plus standalone CLI (`potto-plugin-vue [app_dir] [--json]`).
//!
//! Powered by `oxc_parser` for AST-accurate `<script setup lang="ts">` macro & binding
//! extraction AND template JS expression scoping — compiling `<template>` into pure
//! CSP-strict Vue 3 `render(_ctx)` functions (ZERO `new Function` / `unsafe-eval`).

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    BindingPattern, Declaration, Expression, ImportDeclarationSpecifier, PropertyKey,
    SimpleAssignmentTarget, Statement, TSSignature, TSType,
};
use oxc_ast_visit::Visit;
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

const VERSION: &str = env!("CARGO_PKG_VERSION");

const IGNORED_DIRS: &[&str] = &[
    ".git",
    ".potto",
    "node_modules",
    "dist",
    "build",
    "target",
    "screenshots",
    ".next",
    ".nuxt",
    ".output",
];

struct CompileSummary {
    generated_files: Vec<String>,
    compiled_count: usize,
    skipped_unchanged: usize,
    diagnostics: Vec<Value>,
    duration_ms: u64,
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();

    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("potto-plugin-vue {VERSION}");
        return ExitCode::SUCCESS;
    }

    if args.iter().any(|a| a == "--help" || a == "-h") {
        print_help();
        return ExitCode::SUCCESS;
    }

    if args.iter().any(|a| a == "--plugin-manifest") {
        println!("{}", plugin_manifest_json());
        return ExitCode::SUCCESS;
    }

    if args.iter().any(|a| a == "--plugin-run") {
        return run_plugin_protocol();
    }

    let mut app_dir = PathBuf::from(".");
    let mut json_out = false;
    for arg in &args {
        if arg == "--json" {
            json_out = true;
        } else if !arg.starts_with('-') {
            app_dir = PathBuf::from(arg);
        } else {
            eprintln!("potto-plugin-vue: unknown argument '{arg}'");
            return ExitCode::from(2);
        }
    }

    match compile_project(&app_dir) {
        Ok(summary) => {
            let has_errors = summary
                .diagnostics
                .iter()
                .any(|d| d.get("severity").and_then(|v| v.as_str()) == Some("error"));
            if json_out {
                println!(
                    "{}",
                    json!({
                        "ok": !has_errors,
                        "plugin": "vue",
                        "hook": "precompile",
                        "generated_files": summary.generated_files,
                        "compiled_count": summary.compiled_count,
                        "skipped_unchanged": summary.skipped_unchanged,
                        "duration_ms": summary.duration_ms,
                        "diagnostics": summary.diagnostics,
                    })
                );
            } else {
                println!(
                    "potto-plugin-vue: compiled {} SFC(s) ({} unchanged) in {}ms",
                    summary.compiled_count, summary.skipped_unchanged, summary.duration_ms
                );
                for diag in &summary.diagnostics {
                    let sev = diag
                        .get("severity")
                        .and_then(|v| v.as_str())
                        .unwrap_or("info");
                    let file = diag.get("file").and_then(|v| v.as_str()).unwrap_or("");
                    let msg = diag.get("message").and_then(|v| v.as_str()).unwrap_or("");
                    eprintln!("  [{sev}] {file}: {msg}");
                }
            }
            if has_errors {
                ExitCode::from(1)
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(err) => {
            if json_out {
                println!(
                    "{}",
                    json!({
                        "ok": false,
                        "plugin": "vue",
                        "hook": "precompile",
                        "error": err,
                    })
                );
            } else {
                eprintln!("potto-plugin-vue error: {err}");
            }
            ExitCode::from(1)
        }
    }
}

fn print_help() {
    println!(
        "potto-plugin-vue {VERSION} — zero-Node Vue 3 SFC (.vue) precompiler plugin for Potto\n\
         \n\
         USAGE:\n\
           potto-plugin-vue [app_dir] [--json]\n\
           potto-plugin-vue --plugin-manifest\n\
           potto-plugin-vue --plugin-run < input.json\n"
    );
}

fn plugin_manifest_json() -> String {
    json!({
        "schema": 1,
        "name": "vue",
        "version": VERSION,
        "format": "native",
        "hooks": ["precompile"],
        "extensions": [".vue"],
        "description": "Zero-Node CSP-strict Vue 3 SFC (.vue -> .vue.ts + .vue.css) precompiler powered by OXC"
    })
    .to_string()
}

fn run_plugin_protocol() -> ExitCode {
    let mut stdin_buf = String::new();
    if let Err(err) = io::stdin().read_to_string(&mut stdin_buf) {
        println!(
            "{}",
            json!({
                "ok": false,
                "plugin": "vue",
                "hook": "precompile",
                "error": format!("failed to read stdin: {err}"),
            })
        );
        return ExitCode::from(1);
    }

    let req: Value = match serde_json::from_str(&stdin_buf) {
        Ok(v) => v,
        Err(err) => {
            println!(
                "{}",
                json!({
                    "ok": false,
                    "plugin": "vue",
                    "hook": "precompile",
                    "error": format!("invalid plugin JSON request: {err}"),
                })
            );
            return ExitCode::from(1);
        }
    };

    let app_dir = req
        .get("app_dir")
        .and_then(|v| v.as_str())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let hook = req
        .get("hook")
        .and_then(|v| v.as_str())
        .unwrap_or("precompile");

    match compile_project(&app_dir) {
        Ok(summary) => {
            let has_errors = summary
                .diagnostics
                .iter()
                .any(|d| d.get("severity").and_then(|v| v.as_str()) == Some("error"));
            println!(
                "{}",
                json!({
                    "ok": !has_errors,
                    "plugin": "vue",
                    "hook": hook,
                    "generated_files": summary.generated_files,
                    "compiled_count": summary.compiled_count,
                    "skipped_unchanged": summary.skipped_unchanged,
                    "duration_ms": summary.duration_ms,
                    "diagnostics": summary.diagnostics,
                })
            );
            if has_errors {
                ExitCode::from(1)
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(err) => {
            println!(
                "{}",
                json!({
                    "ok": false,
                    "plugin": "vue",
                    "hook": hook,
                    "error": err,
                })
            );
            ExitCode::from(1)
        }
    }
}

fn compile_project(app_dir: &Path) -> Result<CompileSummary, String> {
    let start = Instant::now();
    let root = app_dir
        .canonicalize()
        .unwrap_or_else(|_| app_dir.to_path_buf());
    if !root.is_dir() {
        return Err(format!("app directory does not exist: {}", root.display()));
    }

    let mut vue_files = Vec::new();
    collect_vue_files(&root, &mut vue_files);
    vue_files.sort();

    let mut generated_files = Vec::new();
    let mut compiled_count = 0usize;
    let mut skipped_unchanged = 0usize;
    let mut diagnostics = Vec::new();

    for path in &vue_files {
        let rel = path
            .strip_prefix(&root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        let src = match fs::read_to_string(path) {
            Ok(s) => s,
            Err(err) => {
                diagnostics.push(json!({
                    "severity": "error",
                    "file": rel,
                    "message": format!("failed to read file: {err}"),
                }));
                continue;
            }
        };

        let file_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("Component.vue");

        match compile_sfc(&src, &rel, file_name) {
            Ok(out) => {
                let mut wrote_any = false;
                let ts_path = PathBuf::from(format!("{}.ts", path.display()));
                let ts_rel = format!("{rel}.ts");
                if write_if_changed(&ts_path, &out.ts_code)
                    .map_err(|e| format!("failed to write {ts_rel}: {e}"))?
                {
                    wrote_any = true;
                }
                generated_files.push(ts_rel);

                if let Some(css) = &out.css_code {
                    let css_path = PathBuf::from(format!("{}.css", path.display()));
                    let css_rel = format!("{rel}.css");
                    if write_if_changed(&css_path, css)
                        .map_err(|e| format!("failed to write {css_rel}: {e}"))?
                    {
                        wrote_any = true;
                    }
                    generated_files.push(css_rel);
                }

                if let Some(scss) = &out.scss_code {
                    let scss_path = PathBuf::from(format!("{}.scss", path.display()));
                    let scss_rel = format!("{rel}.scss");
                    if write_if_changed(&scss_path, scss)
                        .map_err(|e| format!("failed to write {scss_rel}: {e}"))?
                    {
                        wrote_any = true;
                    }
                    generated_files.push(scss_rel);
                }

                if wrote_any {
                    compiled_count += 1;
                } else {
                    skipped_unchanged += 1;
                }
            }
            Err(msg) => {
                diagnostics.push(json!({
                    "severity": "error",
                    "file": rel,
                    "message": msg,
                }));
            }
        }
    }

    Ok(CompileSummary {
        generated_files,
        compiled_count,
        skipped_unchanged,
        diagnostics,
        duration_ms: start.elapsed().as_millis() as u64,
    })
}

fn write_if_changed(path: &Path, content: &str) -> io::Result<bool> {
    if let Ok(prev) = fs::read_to_string(path) {
        if prev == content {
            return Ok(false);
        }
    }
    fs::write(path, content.as_bytes())?;
    Ok(true)
}

fn collect_vue_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if path.is_dir() {
            if IGNORED_DIRS.contains(&name.as_str()) {
                continue;
            }
            collect_vue_files(&path, out);
            continue;
        }
        if path.is_file() && name.to_ascii_lowercase().ends_with(".vue") {
            out.push(path);
        }
    }
}

// ---------------------------------------------------------------------------
// 1. SFC Block Extraction
// ---------------------------------------------------------------------------

struct SfcBlocks {
    template: Option<String>,
    script_normal: Option<ScriptBlock>,
    script_setup: Option<ScriptBlock>,
    styles: Vec<StyleBlock>,
}

struct ScriptBlock {
    content: String,
    is_ts: bool,
}

struct StyleBlock {
    content: String,
    scoped: bool,
    lang: String,
}

struct CompiledSfc {
    ts_code: String,
    css_code: Option<String>,
    scss_code: Option<String>,
}

fn parse_sfc_blocks(src: &str) -> Result<SfcBlocks, String> {
    let mut blocks = SfcBlocks {
        template: None,
        script_normal: None,
        script_setup: None,
        styles: Vec::new(),
    };

    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    while i < len {
        // Skip HTML comments outside blocks
        if src[i..].starts_with("<!--") {
            if let Some(end) = src[i + 4..].find("-->") {
                i += 4 + end + 3;
                continue;
            } else {
                break;
            }
        }
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        let Some((tag_name, attrs_raw, open_end, self_closing)) = parse_open_tag(src, i) else {
            i += 1;
            continue;
        };
        let lower_tag = tag_name.to_ascii_lowercase();
        if !matches!(lower_tag.as_str(), "template" | "script" | "style") {
            i = open_end;
            continue;
        }
        if self_closing {
            i = open_end;
            continue;
        }

        let (body, close_end) = if lower_tag == "template" {
            find_balanced_close_tag(src, open_end, "template")?
        } else {
            find_raw_close_tag(src, open_end, &lower_tag)?
        };

        let attrs = parse_tag_attrs(&attrs_raw);
        match lower_tag.as_str() {
            "template" => {
                blocks.template = Some(body.to_string());
            }
            "script" => {
                let lang = attrs
                    .get("lang")
                    .map(|s| s.to_ascii_lowercase())
                    .unwrap_or_default();
                let is_ts = lang == "ts" || lang == "tsx";
                let is_setup = attrs.contains_key("setup");
                let blk = ScriptBlock {
                    content: body.to_string(),
                    is_ts,
                };
                if is_setup {
                    blocks.script_setup = Some(blk);
                } else {
                    blocks.script_normal = Some(blk);
                }
            }
            "style" => {
                let scoped = attrs.contains_key("scoped");
                let lang = attrs
                    .get("lang")
                    .map(|s| s.to_ascii_lowercase())
                    .unwrap_or_else(|| "css".to_string());
                blocks.styles.push(StyleBlock {
                    content: body.to_string(),
                    scoped,
                    lang,
                });
            }
            _ => {}
        }
        i = close_end;
    }

    Ok(blocks)
}

fn parse_open_tag(src: &str, start: usize) -> Option<(String, String, usize, bool)> {
    let bytes = src.as_bytes();
    if bytes.get(start) != Some(&b'<') {
        return None;
    }
    let mut i = start + 1;
    if i >= bytes.len() || !bytes[i].is_ascii_alphabetic() {
        return None;
    }
    let name_start = i;
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-' || bytes[i] == b':') {
        i += 1;
    }
    let tag_name = src[name_start..i].to_string();
    let attr_start = i;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
            i += 1;
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
            i += 1;
        } else if b == b'>' {
            let raw_attrs = &src[attr_start..i];
            let trimmed = raw_attrs.trim_end();
            let (self_closing, clean_attrs) = if let Some(stripped) = trimmed.strip_suffix('/') {
                (true, stripped.trim().to_string())
            } else {
                (false, trimmed.to_string())
            };
            return Some((tag_name, clean_attrs, i + 1, self_closing));
        } else {
            i += 1;
        }
    }
    None
}

fn find_raw_close_tag<'a>(src: &'a str, from: usize, tag: &str) -> Result<(&'a str, usize), String> {
    let needle = format!("</{tag}");
    let lower = src[from..].to_ascii_lowercase();
    let mut search = 0usize;
    while let Some(rel) = lower[search..].find(&needle) {
        let pos = from + search + rel;
        let after = pos + needle.len();
        if let Some(gt_rel) = src[after..].find('>') {
            let between = src[after..after + gt_rel].trim();
            if between.is_empty() {
                return Ok((&src[from..pos], after + gt_rel + 1));
            }
        }
        search += rel + needle.len();
    }
    Err(format!("unclosed <{tag}> block in .vue file"))
}

fn find_balanced_close_tag<'a>(
    src: &'a str,
    from: usize,
    tag: &str,
) -> Result<(&'a str, usize), String> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut depth = 1usize;
    let mut i = from;
    while i < len {
        if src[i..].starts_with("<!--") {
            if let Some(end) = src[i + 4..].find("-->") {
                i += 4 + end + 3;
                continue;
            } else {
                break;
            }
        }
        if bytes[i] == b'<' {
            if src[i..].starts_with("</") {
                let mut j = i + 2;
                while j < len && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                let name_start = j;
                while j < len && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'-') {
                    j += 1;
                }
                let name = &src[name_start..j];
                if name.eq_ignore_ascii_case(tag) {
                    if let Some(gt) = src[j..].find('>') {
                        depth -= 1;
                        if depth == 0 {
                            return Ok((&src[from..i], j + gt + 1));
                        }
                        i = j + gt + 1;
                        continue;
                    }
                }
            } else if let Some((open_name, _, open_end, self_closing)) = parse_open_tag(src, i) {
                if open_name.eq_ignore_ascii_case(tag) && !self_closing {
                    depth += 1;
                }
                i = open_end;
                continue;
            }
        }
        i += 1;
    }
    Err(format!("unclosed <{tag}> block in .vue file"))
}

fn parse_tag_attrs(raw: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let bytes = raw.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    while i < len {
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len {
            break;
        }
        let name_start = i;
        while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' {
            i += 1;
        }
        let name = raw[name_start..i].to_string();
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < len && bytes[i] == b'=' {
            i += 1;
            while i < len && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < len && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let q = bytes[i];
                i += 1;
                let v_start = i;
                while i < len && bytes[i] != q {
                    i += 1;
                }
                let val = raw[v_start..i].to_string();
                if i < len {
                    i += 1;
                }
                map.insert(name, val);
            } else {
                let v_start = i;
                while i < len && !bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                map.insert(name, raw[v_start..i].to_string());
            }
        } else if !name.is_empty() {
            map.insert(name, String::new());
        }
    }
    map
}

// ---------------------------------------------------------------------------
// 2. Main SFC Compiler
// ---------------------------------------------------------------------------

fn compile_sfc(src: &str, rel_path: &str, file_name: &str) -> Result<CompiledSfc, String> {
    let blocks = parse_sfc_blocks(src)?;

    let has_scoped_style = blocks.styles.iter().any(|s| s.scoped);
    let scope_id = if has_scoped_style {
        Some(format!("data-v-{:08x}", fnv1a_32(rel_path.as_bytes())))
    } else {
        None
    };

    // Compile styles
    let mut plain_css_parts: Vec<String> = Vec::new();
    let mut scss_parts: Vec<String> = Vec::new();
    for st in &blocks.styles {
        let trimmed = st.content.trim();
        if trimmed.is_empty() {
            continue;
        }
        let is_sass = st.lang == "scss" || st.lang == "sass";
        if is_sass {
            if st.scoped {
                if let Some(ref sid) = scope_id {
                    // Wrap SCSS rules so scoped descendants & root match the scope attr
                    scss_parts.push(format!("[{sid}] {{\n{trimmed}\n}}"));
                } else {
                    scss_parts.push(trimmed.to_string());
                }
            } else {
                scss_parts.push(trimmed.to_string());
            }
        } else if st.scoped {
            if let Some(ref sid) = scope_id {
                plain_css_parts.push(scope_css(trimmed, sid));
            } else {
                plain_css_parts.push(trimmed.to_string());
            }
        } else {
            plain_css_parts.push(trimmed.to_string());
        }
    }

    let css_code = if plain_css_parts.is_empty() {
        None
    } else {
        Some(plain_css_parts.join("\n\n") + "\n")
    };
    let scss_code = if scss_parts.is_empty() {
        None
    } else {
        Some(scss_parts.join("\n\n") + "\n")
    };

    let has_any_style = css_code.is_some() || scss_code.is_some();

    // Compile `<template>` -> `function __potto_render(_ctx, _cache) { ... }`
    let render_fn_code = if let Some(ref tpl) = blocks.template {
        let nodes = parse_template_nodes(tpl);
        let body = emit_template_root(&nodes, scope_id.as_deref());
        Some(format!(
            "function __potto_render(_ctx: any, _cache: any) {{\n  return {body};\n}}\n"
        ))
    } else {
        None
    };

    let mut out = String::new();
    out.push_str("// Generated by potto-plugin-vue (zero-Node CSP-strict Vue 3 SFC precompiler)\n");
    out.push_str(
        "import {\n  \
         h as __vh,\n  \
         Fragment as __vFragment,\n  \
         Text as __vText,\n  \
         Comment as __vComment,\n  \
         vShow as __vShow,\n  \
         withDirectives as __vWithDirectives,\n  \
         withModifiers as __vWithModifiers,\n  \
         withKeys as __vWithKeys,\n  \
         resolveComponent as __vResolveComponent,\n  \
         resolveDynamicComponent as __vResolveDynamicComponent,\n  \
         renderSlot as __vRenderSlot,\n  \
         renderList as __vRenderList,\n  \
         normalizeClass as __vNormalizeClass,\n  \
         normalizeStyle as __vNormalizeStyle,\n  \
         mergeProps as __vMergeProps,\n  \
         toDisplayString as __vToDisplayString,\n  \
         computed as __vComputed,\n  \
         Transition as __vTransition,\n  \
         TransitionGroup as __vTransitionGroup,\n  \
         KeepAlive as __vKeepAlive,\n  \
         Teleport as __vTeleport,\n  \
         Suspense as __vSuspense,\n\
         } from \"vue\";\n",
    );

    if has_any_style {
        // Both plain `.vue.css` and Sass-compiled `.vue.scss` -> `.vue.css` resolve to `./<file>.css`
        out.push_str(&format!("import \"./{file_name}.css\";\n"));
    }

    // Helper for resolving local `<script setup>` components & global/registered components
    out.push_str(
        "function __vResolveComp(ctx: any, name: string) {\n  \
         if (ctx && ctx[name] != null) return ctx[name];\n  \
         const camel = name.replace(/-([a-z])/g, (_: string, c: string) => c.toUpperCase());\n  \
         if (ctx && ctx[camel] != null) return ctx[camel];\n  \
         const pascal = camel.charAt(0).toUpperCase() + camel.slice(1);\n  \
         if (ctx && ctx[pascal] != null) return ctx[pascal];\n  \
         return __vResolveComponent(name);\n\
         }\n",
    );

    let comp_name = file_name.strip_suffix(".vue").unwrap_or(file_name);

    // Handle optional normal `<script>` block
    let mut has_default_opts_var = false;
    if let Some(ref normal) = blocks.script_normal {
        let (rewritten, had_default) = rewrite_normal_script(&normal.content, normal.is_ts);
        if had_default {
            has_default_opts_var = true;
        }
        out.push_str(&rewritten);
        out.push('\n');
    }

    if let Some(ref setup_blk) = blocks.script_setup {
        let compiled_setup = compile_script_setup(&setup_blk.content, setup_blk.is_ts)?;
        for imp in &compiled_setup.hoisted_stmts {
            out.push_str(imp);
            out.push('\n');
        }

        out.push_str("const __sfc__: any = {\n");
        if has_default_opts_var {
            out.push_str("  ...__potto_default_opts__,\n");
        } else {
            out.push_str(&format!("  name: {},\n", serde_json::to_string(comp_name).unwrap()));
        }

        if let Some(ref props_code) = compiled_setup.props_option {
            out.push_str(&format!("  props: {props_code},\n"));
        }
        if let Some(ref emits_code) = compiled_setup.emits_option {
            out.push_str(&format!("  emits: {emits_code},\n"));
        }

        out.push_str(
            "  setup(__props: any, { emit: __emit, expose: __expose, slots: __slots, attrs: __attrs }: any) {\n",
        );
        out.push_str(&compiled_setup.setup_body);
        out.push('\n');

        // Return all top-level bindings + imported values directly (WITHOUT `__isScriptSetup: true`)
        // so Vue 3's PublicInstanceProxy (`_ctx`) exposes & auto-unwraps every ref/computed/prop/method.
        out.push_str("    return { ");
        for (idx, name) in compiled_setup.returned_bindings.iter().enumerate() {
            if idx > 0 {
                out.push_str(", ");
            }
            out.push_str(name);
        }
        out.push_str(" };\n  },\n};\n");

        if let Some(ref opts_expr) = compiled_setup.define_options_expr {
            out.push_str(&format!("Object.assign(__sfc__, {opts_expr});\n"));
        }
    } else if has_default_opts_var {
        out.push_str("const __sfc__: any = __potto_default_opts__;\n");
    } else {
        out.push_str(&format!(
            "const __sfc__: any = {{ name: {} }};\n",
            serde_json::to_string(comp_name).unwrap()
        ));
    }

    if let Some(render_code) = render_fn_code {
        out.push_str(&render_code);
        out.push_str("__sfc__.render = __potto_render;\n");
    }
    if let Some(ref sid) = scope_id {
        out.push_str(&format!(
            "__sfc__.__scopeId = {};\n",
            serde_json::to_string(sid).unwrap()
        ));
    }
    out.push_str("export default __sfc__;\n");

    Ok(CompiledSfc {
        ts_code: out,
        css_code,
        scss_code,
    })
}

fn fnv1a_32(bytes: &[u8]) -> u32 {
    let mut hash: u32 = 0x811c9dc5;
    for &b in bytes {
        hash ^= b as u32;
        hash = hash.wrapping_mul(0x01000193);
    }
    hash
}

// ---------------------------------------------------------------------------
// 3. `<script>` & `<script setup>` Compiler (OXC AST-Powered)
// ---------------------------------------------------------------------------

fn rewrite_normal_script(src: &str, is_ts: bool) -> (String, bool) {
    let allocator = Allocator::default();
    let st = if is_ts {
        SourceType::ts()
    } else {
        SourceType::mjs()
    };
    let parsed = Parser::new(&allocator, src, st).parse();

    for stmt in &parsed.program.body {
        if let Statement::ExportDefaultDeclaration(decl) = stmt {
            let decl_start = decl.span.start as usize;
            let inner_start = decl.declaration.span().start as usize;
            if decl_start <= inner_start && inner_start <= src.len() {
                let mut out = String::with_capacity(src.len() + 32);
                out.push_str(&src[..decl_start]);
                out.push_str("const __potto_default_opts__: any = ");
                out.push_str(&src[inner_start..]);
                return (out, true);
            }
        }
    }
    (src.to_string(), false)
}

struct CompiledScriptSetup {
    hoisted_stmts: Vec<String>,
    setup_body: String,
    returned_bindings: BTreeSet<String>,
    props_option: Option<String>,
    emits_option: Option<String>,
    define_options_expr: Option<String>,
}

fn compile_script_setup(src: &str, is_ts: bool) -> Result<CompiledScriptSetup, String> {
    let allocator = Allocator::default();
    let st = if is_ts {
        SourceType::ts()
    } else {
        SourceType::mjs()
    };
    let parsed = Parser::new(&allocator, src, st).parse();
    if parsed.panicked {
        return Err("failed to parse <script setup> block".to_string());
    }

    let mut hoisted_stmts: Vec<String> = Vec::new();
    let mut returned_bindings: BTreeSet<String> = BTreeSet::new();
    let mut remove_ranges: Vec<(usize, usize)> = Vec::new();
    let mut type_props_map: HashMap<String, Vec<String>> = HashMap::new();

    // Pass 1: collect local interface / type-literal prop keys for `defineProps<Props>()`
    for stmt in &parsed.program.body {
        match stmt {
            Statement::TSInterfaceDeclaration(iface) => {
                let keys = extract_ts_signatures_keys(&iface.body.body);
                type_props_map.insert(iface.id.name.to_string(), keys);
            }
            Statement::TSTypeAliasDeclaration(alias) => {
                let keys = extract_ts_type_keys(&alias.type_annotation, &type_props_map);
                type_props_map.insert(alias.id.name.to_string(), keys);
            }
            Statement::ExportNamedDeclaration(exp) => {
                if let Some(ref d) = exp.declaration {
                    match d {
                        Declaration::TSInterfaceDeclaration(iface) => {
                            let keys = extract_ts_signatures_keys(&iface.body.body);
                            type_props_map.insert(iface.id.name.to_string(), keys);
                        }
                        Declaration::TSTypeAliasDeclaration(alias) => {
                            let keys =
                                extract_ts_type_keys(&alias.type_annotation, &type_props_map);
                            type_props_map.insert(alias.id.name.to_string(), keys);
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    // Pass 2: hoist imports + TS type declarations, collect top-level value bindings
    for stmt in &parsed.program.body {
        match stmt {
            Statement::ImportDeclaration(decl) => {
                let s = decl.span.start as usize;
                let e = decl.span.end as usize;
                hoisted_stmts.push(src[s..e].to_string());
                remove_ranges.push((s, e));
                if decl.import_kind.is_value() {
                    if let Some(specs) = &decl.specifiers {
                        for spec in specs {
                            match spec {
                                ImportDeclarationSpecifier::ImportSpecifier(named) => {
                                    if named.import_kind.is_value() {
                                        returned_bindings.insert(named.local.name.to_string());
                                    }
                                }
                                ImportDeclarationSpecifier::ImportDefaultSpecifier(def) => {
                                    returned_bindings.insert(def.local.name.to_string());
                                }
                                ImportDeclarationSpecifier::ImportNamespaceSpecifier(ns) => {
                                    returned_bindings.insert(ns.local.name.to_string());
                                }
                            }
                        }
                    }
                }
            }
            Statement::TSInterfaceDeclaration(d) => {
                let s = d.span.start as usize;
                let e = d.span.end as usize;
                hoisted_stmts.push(src[s..e].to_string());
                remove_ranges.push((s, e));
            }
            Statement::TSTypeAliasDeclaration(d) => {
                let s = d.span.start as usize;
                let e = d.span.end as usize;
                hoisted_stmts.push(src[s..e].to_string());
                remove_ranges.push((s, e));
            }
            Statement::ExportNamedDeclaration(exp) => {
                if matches!(
                    exp.declaration,
                    Some(
                        Declaration::TSInterfaceDeclaration(_)
                            | Declaration::TSTypeAliasDeclaration(_)
                    )
                ) {
                    let s = exp.span.start as usize;
                    let e = exp.span.end as usize;
                    hoisted_stmts.push(src[s..e].to_string());
                    remove_ranges.push((s, e));
                }
            }
            Statement::VariableDeclaration(var) => {
                for decl in &var.declarations {
                    collect_binding_pattern_names(&decl.id, &mut returned_bindings);
                }
            }
            Statement::FunctionDeclaration(f) => {
                if let Some(ref id) = f.id {
                    returned_bindings.insert(id.name.to_string());
                }
            }
            Statement::ClassDeclaration(c) => {
                if let Some(ref id) = c.id {
                    returned_bindings.insert(id.name.to_string());
                }
            }
            Statement::TSEnumDeclaration(en) => {
                returned_bindings.insert(en.id.name.to_string());
            }
            _ => {}
        }
    }

    // Pass 3: visit compiler macro calls (`defineProps`, `withDefaults`, `defineEmits`, `defineExpose`, `defineModel`, `defineOptions`)
    let mut macro_visitor = MacroVisitor {
        src,
        type_props_map: &type_props_map,
        replacements: Vec::new(),
        runtime_props_expr: None,
        prop_names: BTreeSet::new(),
        runtime_emits_expr: None,
        emit_names: BTreeSet::new(),
        define_options_expr: None,
    };
    macro_visitor.visit_program(&parsed.program);

    // Combine removals + macro replacements into non-overlapping edits
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    for (s, e) in remove_ranges {
        edits.push((s, e, String::new()));
    }
    for (s, e, rep) in macro_visitor.replacements {
        let overlaps_removed = edits.iter().any(|(rs, re, _)| s >= *rs && e <= *re);
        if !overlaps_removed {
            edits.push((s, e, rep));
        }
    }
    edits.sort_by_key(|(s, e, _)| (*s, std::cmp::Reverse(*e)));

    // Drop nested edits (e.g., `defineProps` inside `withDefaults`)
    let mut filtered_edits: Vec<(usize, usize, String)> = Vec::new();
    let mut last_end = 0usize;
    for (s, e, rep) in edits {
        if s >= last_end {
            last_end = e;
            filtered_edits.push((s, e, rep));
        }
    }

    let setup_body = apply_edits(src, &filtered_edits);

    let props_option = if let Some(expr) = macro_visitor.runtime_props_expr {
        if macro_visitor.prop_names.is_empty() {
            Some(expr)
        } else {
            let extra = serde_json::to_string(&macro_visitor.prop_names).unwrap();
            Some(format!(
                "Array.isArray({expr}) ? [...({expr}), ...{extra}] : Object.assign({{}}, {expr}, Object.fromEntries({extra}.map((k: string) => [k, {{}}])))"
            ))
        }
    } else if !macro_visitor.prop_names.is_empty() {
        Some(serde_json::to_string(&macro_visitor.prop_names).unwrap())
    } else {
        None
    };

    let emits_option = if let Some(expr) = macro_visitor.runtime_emits_expr {
        if macro_visitor.emit_names.is_empty() {
            Some(expr)
        } else {
            let extra = serde_json::to_string(&macro_visitor.emit_names).unwrap();
            Some(format!(
                "Array.isArray({expr}) ? [...({expr}), ...{extra}] : {expr}"
            ))
        }
    } else if !macro_visitor.emit_names.is_empty() {
        Some(serde_json::to_string(&macro_visitor.emit_names).unwrap())
    } else {
        None
    };

    Ok(CompiledScriptSetup {
        hoisted_stmts,
        setup_body,
        returned_bindings,
        props_option,
        emits_option,
        define_options_expr: macro_visitor.define_options_expr,
    })
}

struct MacroVisitor<'a> {
    src: &'a str,
    type_props_map: &'a HashMap<String, Vec<String>>,
    replacements: Vec<(usize, usize, String)>,
    runtime_props_expr: Option<String>,
    prop_names: BTreeSet<String>,
    runtime_emits_expr: Option<String>,
    emit_names: BTreeSet<String>,
    define_options_expr: Option<String>,
}

impl<'a, 'b> Visit<'b> for MacroVisitor<'a> {
    fn visit_call_expression(&mut self, call: &oxc_ast::ast::CallExpression<'b>) {
        let callee_name = match &call.callee {
            Expression::Identifier(id) => Some(id.name.as_str()),
            _ => None,
        };

        match callee_name {
            Some("withDefaults") => {
                // `withDefaults(defineProps<T>(), defaultsObj)`
                if let Some(first_arg) = call.arguments.first() {
                    if let Some(Expression::CallExpression(inner_call)) = first_arg.as_expression() {
                        self.record_define_props(inner_call);
                    }
                }
                let defaults_src = call
                    .arguments
                    .get(1)
                    .map(|a| {
                        let sp = a.span();
                        self.src[sp.start as usize..sp.end as usize].to_string()
                    })
                    .unwrap_or_else(|| "{}".to_string());
                self.replacements.push((
                    call.span.start as usize,
                    call.span.end as usize,
                    format!(
                        "Object.assign({{}}, {defaults_src}, Object.fromEntries(Object.entries(__props).filter(([, __v]) => __v !== undefined)))"
                    ),
                ));
                return;
            }
            Some("defineProps") => {
                self.record_define_props(call);
                self.replacements.push((
                    call.span.start as usize,
                    call.span.end as usize,
                    "__props".to_string(),
                ));
                return;
            }
            Some("defineEmits") => {
                if let Some(arg) = call.arguments.first() {
                    let sp = arg.span();
                    self.runtime_emits_expr =
                        Some(self.src[sp.start as usize..sp.end as usize].to_string());
                }
                self.replacements.push((
                    call.span.start as usize,
                    call.span.end as usize,
                    "__emit".to_string(),
                ));
                return;
            }
            Some("defineExpose") => {
                let sp = call.callee.span();
                self.replacements.push((
                    sp.start as usize,
                    sp.end as usize,
                    "__expose".to_string(),
                ));
            }
            Some("defineModel") => {
                let mut model_name = "modelValue".to_string();
                if let Some(first) = call.arguments.first() {
                    if let Some(Expression::StringLiteral(lit)) = first.as_expression() {
                        model_name = lit.value.to_string();
                    }
                }
                self.prop_names.insert(model_name.clone());
                self.emit_names.insert(format!("update:{model_name}"));
                let name_json = serde_json::to_string(&model_name).unwrap();
                let ev_json = serde_json::to_string(&format!("update:{model_name}")).unwrap();
                self.replacements.push((
                    call.span.start as usize,
                    call.span.end as usize,
                    format!(
                        "__vComputed({{ get: () => __props[{name_json}], set: (__v: any) => __emit({ev_json}, __v) }})"
                    ),
                ));
                return;
            }
            Some("defineOptions") => {
                if let Some(arg) = call.arguments.first() {
                    let sp = arg.span();
                    self.define_options_expr =
                        Some(self.src[sp.start as usize..sp.end as usize].to_string());
                }
                self.replacements.push((
                    call.span.start as usize,
                    call.span.end as usize,
                    "void 0".to_string(),
                ));
                return;
            }
            _ => {}
        }
        oxc_ast_visit::walk::walk_call_expression(self, call);
    }
}

impl<'a> MacroVisitor<'a> {
    fn record_define_props(&mut self, call: &oxc_ast::ast::CallExpression<'_>) {
        if let Some(arg) = call.arguments.first() {
            let sp = arg.span();
            self.runtime_props_expr = Some(self.src[sp.start as usize..sp.end as usize].to_string());
        } else if let Some(tp) = &call.type_arguments {
            if let Some(first_ty) = tp.params.first() {
                for key in extract_ts_type_keys(first_ty, self.type_props_map) {
                    self.prop_names.insert(key);
                }
            }
        }
    }
}

fn extract_ts_signatures_keys(sigs: &[TSSignature<'_>]) -> Vec<String> {
    let mut keys = Vec::new();
    for sig in sigs {
        if let TSSignature::TSPropertySignature(prop) = sig {
            if let Some(name) = property_key_name(&prop.key) {
                keys.push(name);
            }
        }
    }
    keys
}

fn extract_ts_type_keys(ty: &TSType<'_>, map: &HashMap<String, Vec<String>>) -> Vec<String> {
    match ty {
        TSType::TSTypeLiteral(lit) => extract_ts_signatures_keys(&lit.members),
        TSType::TSTypeReference(tr) => {
            if let oxc_ast::ast::TSTypeName::IdentifierReference(id) = &tr.type_name {
                if let Some(found) = map.get(id.name.as_str()) {
                    return found.clone();
                }
            }
            Vec::new()
        }
        TSType::TSIntersectionType(inter) => {
            let mut out = Vec::new();
            for t in &inter.types {
                out.extend(extract_ts_type_keys(t, map));
            }
            out
        }
        _ => Vec::new(),
    }
}

fn property_key_name(key: &PropertyKey<'_>) -> Option<String> {
    match key {
        PropertyKey::StaticIdentifier(id) => Some(id.name.to_string()),
        PropertyKey::StringLiteral(lit) => Some(lit.value.to_string()),
        _ => None,
    }
}

fn collect_binding_pattern_names(pat: &BindingPattern<'_>, out: &mut BTreeSet<String>) {
    match pat {
        BindingPattern::BindingIdentifier(id) => {
            out.insert(id.name.to_string());
        }
        BindingPattern::ObjectPattern(obj) => {
            for prop in &obj.properties {
                collect_binding_pattern_names(&prop.value, out);
            }
            if let Some(rest) = &obj.rest {
                collect_binding_pattern_names(&rest.argument, out);
            }
        }
        BindingPattern::ArrayPattern(arr) => {
            for el in arr.elements.iter().flatten() {
                collect_binding_pattern_names(el, out);
            }
            if let Some(rest) = &arr.rest {
                collect_binding_pattern_names(&rest.argument, out);
            }
        }
        BindingPattern::AssignmentPattern(assign) => {
            collect_binding_pattern_names(&assign.left, out);
        }
    }
}

// ---------------------------------------------------------------------------
// 4. Template AST Parser
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum TplNode {
    Element(TplElement),
    Text(String),
}

#[derive(Debug, Clone)]
struct TplElement {
    tag: String,
    attrs: Vec<(String, Option<String>)>,
    children: Vec<TplNode>,
}

fn is_void_html_tag(tag: &str) -> bool {
    matches!(
        tag.to_ascii_lowercase().as_str(),
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

fn is_native_tag(tag: &str) -> bool {
    if tag.contains('-') {
        return false;
    }
    if tag
        .chars()
        .next()
        .map(|c| c.is_ascii_uppercase())
        .unwrap_or(false)
    {
        return false;
    }
    !matches!(
        tag,
        "transition"
            | "transition-group"
            | "keep-alive"
            | "teleport"
            | "suspense"
            | "component"
            | "slot"
            | "template"
    )
}

fn parse_template_nodes(input: &str) -> Vec<TplNode> {
    let mut pos = 0usize;
    parse_children(input, &mut pos, None)
}

fn parse_children(src: &str, pos: &mut usize, stop_tag: Option<&str>) -> Vec<TplNode> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut nodes = Vec::new();

    while *pos < len {
        // HTML comment
        if src[*pos..].starts_with("<!--") {
            if let Some(end) = src[*pos + 4..].find("-->") {
                *pos += 4 + end + 3;
                continue;
            } else {
                *pos = len;
                break;
            }
        }

        if bytes[*pos] == b'<' {
            // Closing tag?
            if src[*pos..].starts_with("</") {
                let mut j = *pos + 2;
                while j < len && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                let ns = j;
                while j < len && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'-' || bytes[j] == b':') {
                    j += 1;
                }
                let close_name = &src[ns..j];
                let gt = src[j..].find('>').map(|r| j + r + 1).unwrap_or(len);
                if let Some(expected) = stop_tag {
                    if close_name.eq_ignore_ascii_case(expected) {
                        *pos = gt;
                        return nodes;
                    }
                    // Mismatched close tag — stop if we don't match, let outer handle
                    if close_name.is_empty() {
                        *pos = gt;
                        continue;
                    }
                    return nodes;
                } else {
                    *pos = gt;
                    continue;
                }
            }

            // Opening tag?
            if let Some((tag_name, attrs, next_pos, self_closing)) =
                parse_tpl_open_tag(src, *pos)
            {
                *pos = next_pos;
                let children = if self_closing || is_void_html_tag(&tag_name) {
                    Vec::new()
                } else {
                    parse_children(src, pos, Some(&tag_name))
                };
                nodes.push(TplNode::Element(TplElement {
                    tag: tag_name,
                    attrs,
                    children,
                }));
                continue;
            }
        }

        // Text node until next `<`
        let start = *pos;
        *pos += 1;
        while *pos < len && bytes[*pos] != b'<' {
            *pos += 1;
        }
        let text = &src[start..*pos];
        if !text.is_empty() {
            nodes.push(TplNode::Text(text.to_string()));
        }
    }

    nodes
}

type ParsedOpenTag = (String, Vec<(String, Option<String>)>, usize, bool);

fn parse_tpl_open_tag(src: &str, start: usize) -> Option<ParsedOpenTag> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    if bytes.get(start) != Some(&b'<') {
        return None;
    }
    let mut i = start + 1;
    if i >= len || !bytes[i].is_ascii_alphabetic() {
        return None;
    }
    let ns = i;
    while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-' || bytes[i] == b':') {
        i += 1;
    }
    let tag_name = src[ns..i].to_string();
    let mut attrs = Vec::new();
    let mut self_closing = false;

    while i < len {
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len {
            return None;
        }
        if bytes[i] == b'>' {
            i += 1;
            return Some((tag_name, attrs, i, self_closing));
        }
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'>') {
            self_closing = true;
            i += 2;
            return Some((tag_name, attrs, i, self_closing));
        }
        let as_start = i;
        while i < len
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'>'
            && !(bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'>'))
        {
            i += 1;
        }
        let attr_name = src[as_start..i].to_string();
        if attr_name.is_empty() {
            i += 1;
            continue;
        }
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < len && bytes[i] == b'=' {
            i += 1;
            while i < len && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < len && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let q = bytes[i];
                i += 1;
                let vs = i;
                while i < len && bytes[i] != q {
                    i += 1;
                }
                let val = decode_html_entities(&src[vs..i]);
                if i < len {
                    i += 1;
                }
                attrs.push((attr_name, Some(val)));
            } else {
                let vs = i;
                while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                    i += 1;
                }
                attrs.push((attr_name, Some(decode_html_entities(&src[vs..i]))));
            }
        } else {
            attrs.push((attr_name, None));
        }
    }
    None
}

fn decode_html_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    s.replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

// ---------------------------------------------------------------------------
// 5. Template -> CSP-Strict Vue 3 Render Codegen
// ---------------------------------------------------------------------------

fn emit_template_root(nodes: &[TplNode], scope_id: Option<&str>) -> String {
    let locals = HashSet::new();
    let exprs = emit_node_list(nodes, &locals, scope_id);
    if exprs.is_empty() {
        "__vh(__vComment, \"empty\")".to_string()
    } else if exprs.len() == 1 {
        exprs.into_iter().next().unwrap()
    } else {
        format!("__vh(__vFragment, null, [{}])", exprs.join(", "))
    }
}

fn emit_node_list(
    nodes: &[TplNode],
    locals: &HashSet<String>,
    scope_id: Option<&str>,
) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0usize;

    while i < nodes.len() {
        match &nodes[i] {
            TplNode::Text(raw) => {
                if raw.trim().is_empty() {
                    if raw.contains('\n') {
                        i += 1;
                        continue;
                    }
                    out.push(serde_json::to_string(raw).unwrap());
                } else {
                    out.extend(emit_interpolated_text(raw, locals));
                }
                i += 1;
            }
            TplNode::Element(el) => {
                // Handle `v-if` / `v-else-if` / `v-else` chain across sibling elements
                if let Some(cond_raw) = find_attr(&el.attrs, "v-if") {
                    let mut branches: Vec<(Option<String>, &TplElement)> =
                        vec![(Some(cond_raw), el)];
                    i += 1;
                    while i < nodes.len() {
                        // Skip whitespace-only text between v-if and v-else-if/v-else
                        let mut peek = i;
                        while peek < nodes.len() {
                            if let TplNode::Text(t) = &nodes[peek] {
                                if t.trim().is_empty() {
                                    peek += 1;
                                    continue;
                                }
                            }
                            break;
                        }
                        if let Some(TplNode::Element(next_el)) = nodes.get(peek) {
                            if let Some(ec) = find_attr(&next_el.attrs, "v-else-if") {
                                branches.push((Some(ec), next_el));
                                i = peek + 1;
                                continue;
                            }
                            if has_attr(&next_el.attrs, "v-else") {
                                branches.push((None, next_el));
                                i = peek + 1;
                                break;
                            }
                        }
                        break;
                    }
                    out.push(emit_if_chain(&branches, locals, scope_id));
                } else {
                    out.push(emit_element(el, locals, scope_id, false));
                    i += 1;
                }
            }
        }
    }
    out
}

fn emit_if_chain(
    branches: &[(Option<String>, &TplElement)],
    locals: &HashSet<String>,
    scope_id: Option<&str>,
) -> String {
    let mut acc = "__vh(__vComment, \"v-if\")".to_string();
    for (cond_opt, el) in branches.iter().rev() {
        let branch_expr = emit_element(el, locals, scope_id, true);
        if let Some(cond_raw) = cond_opt {
            let cond_js = scope_vue_expr(cond_raw, locals);
            acc = format!("(({cond_js}) ? ({branch_expr}) : ({acc}))");
        } else {
            acc = branch_expr;
        }
    }
    acc
}

fn emit_element(
    el: &TplElement,
    locals: &HashSet<String>,
    scope_id: Option<&str>,
    strip_if: bool,
) -> String {
    // Handle `v-for` first (wrapping element or `<template v-for>`)
    if let Some(for_raw) = find_attr(&el.attrs, "v-for") {
        if let Some((params_src, iter_raw, bound_names)) = parse_v_for(&for_raw) {
            let iter_js = scope_vue_expr(&iter_raw, locals);
            let mut inner_locals = locals.clone();
            for name in bound_names {
                inner_locals.insert(name);
            }
            let mut cloned = el.clone();
            cloned.attrs.retain(|(k, _)| {
                k != "v-for" && (!strip_if || !matches!(k.as_str(), "v-if" | "v-else-if" | "v-else"))
            });
            let inner = emit_element_no_for(&cloned, &inner_locals, scope_id);
            return format!(
                "__vh(__vFragment, null, __vRenderList(({iter_js}), ({params_src}) => ({inner})))"
            );
        }
    }

    if strip_if {
        let mut cloned = el.clone();
        cloned
            .attrs
            .retain(|(k, _)| !matches!(k.as_str(), "v-if" | "v-else-if" | "v-else"));
        emit_element_no_for(&cloned, locals, scope_id)
    } else {
        emit_element_no_for(el, locals, scope_id)
    }
}

fn emit_element_no_for(
    el: &TplElement,
    locals: &HashSet<String>,
    scope_id: Option<&str>,
) -> String {
    let tag = el.tag.as_str();

    // `<template>` fragment wrapper
    if tag.eq_ignore_ascii_case("template") {
        let children = emit_node_list(&el.children, locals, scope_id);
        return format!("__vh(__vFragment, null, [{}])", children.join(", "));
    }

    // `<slot name="foo" :bar="val">fallback</slot>`
    if tag.eq_ignore_ascii_case("slot") {
        let mut slot_name = serde_json::to_string("default").unwrap();
        let mut slot_props = Vec::new();
        for (k, v) in &el.attrs {
            if k == "name" {
                slot_name = serde_json::to_string(v.as_deref().unwrap_or("default")).unwrap();
            } else if k == ":name" || k == "v-bind:name" {
                slot_name = scope_vue_expr(v.as_deref().unwrap_or("'default'"), locals);
            } else if let Some(prop) = k.strip_prefix(':').or_else(|| k.strip_prefix("v-bind:")) {
                let expr = scope_vue_expr(v.as_deref().unwrap_or("undefined"), locals);
                slot_props.push(format!("{}: {}", serde_json::to_string(prop).unwrap(), expr));
            } else if !k.starts_with("v-") {
                slot_props.push(format!(
                    "{}: {}",
                    serde_json::to_string(k).unwrap(),
                    serde_json::to_string(v.as_deref().unwrap_or("")).unwrap()
                ));
            }
        }
        let fallback = emit_node_list(&el.children, locals, scope_id);
        let props_obj = format!("{{ {} }}", slot_props.join(", "));
        if fallback.is_empty() {
            return format!("__vRenderSlot(_ctx.$slots, {slot_name}, {props_obj})");
        }
        return format!(
            "__vRenderSlot(_ctx.$slots, {slot_name}, {props_obj}, () => [{}])",
            fallback.join(", ")
        );
    }

    let is_component = !is_native_tag(tag);
    let tag_expr = resolve_tag_expr(el, locals);

    let mut static_classes: Vec<String> = Vec::new();
    let mut dynamic_classes: Vec<String> = Vec::new();
    let mut static_styles: Vec<String> = Vec::new();
    let mut dynamic_styles: Vec<String> = Vec::new();
    let mut prop_entries: Vec<String> = Vec::new();
    let mut merge_spreads: Vec<String> = Vec::new();
    let mut v_show_expr: Option<String> = None;
    let mut has_v_html_or_text = false;

    let input_type = el
        .attrs
        .iter()
        .find(|(k, _)| k == "type")
        .and_then(|(_, v)| v.as_deref())
        .unwrap_or("text")
        .to_ascii_lowercase();

    for (k, v_opt) in &el.attrs {
        let val = v_opt.as_deref().unwrap_or("");
        if k == "v-if" || k == "v-else-if" || k == "v-else" || k == "v-for" {
            continue;
        }
        if (k == "is" || k == ":is" || k == "v-bind:is") && tag.eq_ignore_ascii_case("component") {
            continue;
        }
        if k == "v-show" {
            v_show_expr = Some(scope_vue_expr(val, locals));
            continue;
        }
        if k == "v-html" {
            has_v_html_or_text = true;
            prop_entries.push(format!("\"innerHTML\": ({})", scope_vue_expr(val, locals)));
            continue;
        }
        if k == "v-text" {
            has_v_html_or_text = true;
            prop_entries.push(format!(
                "\"textContent\": __vToDisplayString({})",
                scope_vue_expr(val, locals)
            ));
            continue;
        }
        if k == "v-bind" {
            merge_spreads.push(scope_vue_expr(val, locals));
            continue;
        }
        if k == "v-model" || k.starts_with("v-model.") || k.starts_with("v-model:") {
            emit_v_model_props(
                k,
                val,
                tag,
                &input_type,
                is_component,
                locals,
                &mut prop_entries,
            );
            continue;
        }
        if k == "class" {
            static_classes.push(serde_json::to_string(val).unwrap());
            continue;
        }
        if k == ":class" || k == "v-bind:class" {
            dynamic_classes.push(scope_vue_expr(val, locals));
            continue;
        }
        if k == "style" {
            static_styles.push(serde_json::to_string(val).unwrap());
            continue;
        }
        if k == ":style" || k == "v-bind:style" {
            dynamic_styles.push(scope_vue_expr(val, locals));
            continue;
        }
        if let Some(ev_spec) = k.strip_prefix('@').or_else(|| k.strip_prefix("v-on:")) {
            let (prop_key, handler_js) = emit_event_handler(ev_spec, val, locals);
            prop_entries.push(format!(
                "{}: {}",
                serde_json::to_string(&prop_key).unwrap(),
                handler_js
            ));
            continue;
        }
        if let Some(bind_spec) = k.strip_prefix(':').or_else(|| k.strip_prefix("v-bind:")) {
            let prop_name = bind_spec.split('.').next().unwrap_or(bind_spec);
            let expr_js = scope_vue_expr(val, locals);
            prop_entries.push(format!(
                "{}: ({})",
                serde_json::to_string(prop_name).unwrap(),
                expr_js
            ));
            continue;
        }
        if k.starts_with('#') || k.starts_with("v-slot") {
            continue;
        }
        // Static attribute
        if v_opt.is_none() {
            // Boolean HTML attribute (e.g. `disabled`, `checked`, `readonly`) -> ""
            prop_entries.push(format!("{}: \"\"", serde_json::to_string(k).unwrap()));
        } else {
            prop_entries.push(format!(
                "{}: {}",
                serde_json::to_string(k).unwrap(),
                serde_json::to_string(val).unwrap()
            ));
        }
    }

    if !static_classes.is_empty() || !dynamic_classes.is_empty() {
        let mut all = static_classes;
        all.extend(dynamic_classes);
        if all.len() == 1 {
            prop_entries.push(format!("\"class\": __vNormalizeClass({})", all[0]));
        } else {
            prop_entries.push(format!(
                "\"class\": __vNormalizeClass([{}])",
                all.join(", ")
            ));
        }
    }

    if !static_styles.is_empty() || !dynamic_styles.is_empty() {
        let mut all = static_styles;
        all.extend(dynamic_styles);
        if all.len() == 1 {
            prop_entries.push(format!("\"style\": __vNormalizeStyle({})", all[0]));
        } else {
            prop_entries.push(format!(
                "\"style\": __vNormalizeStyle([{}])",
                all.join(", ")
            ));
        }
    }

    // Add scoped CSS attribute on every native element inside this SFC
    if !is_component {
        if let Some(sid) = scope_id {
            prop_entries.push(format!("{}: \"\"", serde_json::to_string(sid).unwrap()));
        }
    }

    let props_expr = if prop_entries.is_empty() && merge_spreads.is_empty() {
        "null".to_string()
    } else if merge_spreads.is_empty() {
        format!("{{ {} }}", prop_entries.join(", "))
    } else {
        let mut args = vec![format!("{{ {} }}", prop_entries.join(", "))];
        args.extend(merge_spreads);
        format!("__vMergeProps({})", args.join(", "))
    };

    let children_expr = if has_v_html_or_text || el.children.is_empty() {
        None
    } else if is_component {
        Some(emit_component_slots(&el.children, locals, scope_id))
    } else {
        let kids = emit_node_list(&el.children, locals, scope_id);
        if kids.is_empty() {
            None
        } else {
            Some(format!("[{}]", kids.join(", ")))
        }
    };

    let vnode = match children_expr {
        Some(ch) => format!("__vh({tag_expr}, {props_expr}, {ch})"),
        None if props_expr == "null" => format!("__vh({tag_expr})"),
        None => format!("__vh({tag_expr}, {props_expr})"),
    };

    if let Some(show_cond) = v_show_expr {
        format!("__vWithDirectives({vnode}, [[__vShow, ({show_cond})]])")
    } else {
        vnode
    }
}

fn resolve_tag_expr(el: &TplElement, locals: &HashSet<String>) -> String {
    let tag = el.tag.as_str();
    match tag {
        "Transition" | "transition" => "__vTransition".to_string(),
        "TransitionGroup" | "transition-group" => "__vTransitionGroup".to_string(),
        "KeepAlive" | "keep-alive" => "__vKeepAlive".to_string(),
        "Teleport" | "teleport" => "__vTeleport".to_string(),
        "Suspense" | "suspense" => "__vSuspense".to_string(),
        "component" => {
            if let Some(dyn_is) = find_attr(&el.attrs, ":is").or_else(|| find_attr(&el.attrs, "v-bind:is")) {
                format!("__vResolveDynamicComponent({})", scope_vue_expr(&dyn_is, locals))
            } else if let Some(stat_is) = find_attr(&el.attrs, "is") {
                format!(
                    "__vResolveDynamicComponent({})",
                    serde_json::to_string(&stat_is).unwrap()
                )
            } else {
                "\"div\"".to_string()
            }
        }
        _ if is_native_tag(tag) => serde_json::to_string(tag).unwrap(),
        _ => format!("__vResolveComp(_ctx, {})", serde_json::to_string(tag).unwrap()),
    }
}

fn emit_component_slots(
    children: &[TplNode],
    locals: &HashSet<String>,
    scope_id: Option<&str>,
) -> String {
    let mut named_slots: Vec<(String, String, Vec<TplNode>)> = Vec::new();
    let mut default_nodes: Vec<TplNode> = Vec::new();

    for child in children {
        if let TplNode::Element(el) = child {
            if el.tag.eq_ignore_ascii_case("template") {
                if let Some((slot_name, slot_param)) = extract_slot_directive(&el.attrs) {
                    named_slots.push((slot_name, slot_param, el.children.clone()));
                    continue;
                }
            }
        }
        default_nodes.push(child.clone());
    }

    let mut entries = Vec::new();
    let default_emitted = emit_node_list(&default_nodes, locals, scope_id);
    if !default_emitted.is_empty() {
        entries.push(format!("default: () => [{}]", default_emitted.join(", ")));
    }
    for (name, param, slot_children) in named_slots {
        let mut slot_locals = locals.clone();
        if !param.is_empty() {
            for ident in extract_param_idents(&param) {
                slot_locals.insert(ident);
            }
        }
        let body = emit_node_list(&slot_children, &slot_locals, scope_id);
        let sig = if param.is_empty() {
            "()".to_string()
        } else {
            format!("({param}: any)")
        };
        entries.push(format!(
            "{}: {sig} => [{}]",
            serde_json::to_string(&name).unwrap(),
            body.join(", ")
        ));
    }

    if entries.is_empty() {
        "null".to_string()
    } else {
        format!("{{ {} }}", entries.join(", "))
    }
}

fn extract_slot_directive(attrs: &[(String, Option<String>)]) -> Option<(String, String)> {
    for (k, v) in attrs {
        if let Some(name) = k.strip_prefix('#') {
            return Some((
                if name.is_empty() {
                    "default".to_string()
                } else {
                    name.to_string()
                },
                v.clone().unwrap_or_default(),
            ));
        }
        if let Some(name) = k.strip_prefix("v-slot:") {
            return Some((name.to_string(), v.clone().unwrap_or_default()));
        }
        if k == "v-slot" {
            return Some(("default".to_string(), v.clone().unwrap_or_default()));
        }
    }
    None
}

fn emit_v_model_props(
    attr_key: &str,
    expr_raw: &str,
    tag: &str,
    input_type: &str,
    is_component: bool,
    locals: &HashSet<String>,
    out: &mut Vec<String>,
) {
    let mut rest = attr_key.strip_prefix("v-model").unwrap_or("");
    let mut prop_name = "modelValue".to_string();
    if let Some(after_colon) = rest.strip_prefix(':') {
        let mut parts = after_colon.split('.');
        if let Some(p) = parts.next() {
            if !p.is_empty() {
                prop_name = p.to_string();
            }
        }
        rest = after_colon;
    }
    let mods: Vec<&str> = rest.split('.').skip(1).collect();
    let mod_trim = mods.contains(&"trim");
    let mod_number = mods.contains(&"number");
    let mod_lazy = mods.contains(&"lazy");

    let target_js = scope_vue_expr(expr_raw, locals);

    if is_component {
        out.push(format!(
            "{}: ({})",
            serde_json::to_string(&prop_name).unwrap(),
            target_js
        ));
        out.push(format!(
            "{}: ($event: any) => {{ {target_js} = $event; }}",
            serde_json::to_string(&format!("onUpdate:{prop_name}")).unwrap()
        ));
        return;
    }

    if tag.eq_ignore_ascii_case("input") && input_type == "checkbox" {
        out.push(format!("\"checked\": Boolean({target_js})"));
        out.push(format!(
            "\"onChange\": ($event: any) => {{ {target_js} = $event.target.checked; }}"
        ));
    } else if tag.eq_ignore_ascii_case("input") && input_type == "radio" {
        out.push(format!(
            "\"onChange\": ($event: any) => {{ if ($event.target.checked) {{ {target_js} = $event.target.value; }} }}"
        ));
    } else if tag.eq_ignore_ascii_case("select") {
        out.push(format!("\"value\": ({target_js})"));
        out.push(format!(
            "\"onChange\": ($event: any) => {{ {target_js} = $event.target.value; }}"
        ));
    } else {
        out.push(format!("\"value\": ({target_js})"));
        let mut rhs = "$event.target.value".to_string();
        if mod_trim {
            rhs = format!("String({rhs}).trim()");
        }
        if mod_number {
            rhs = format!("(Number.isNaN(Number({rhs})) ? ({rhs}) : Number({rhs}))");
        }
        let ev_key = if mod_lazy { "onChange" } else { "onInput" };
        out.push(format!(
            "\"{ev_key}\": ($event: any) => {{ {target_js} = {rhs}; }}"
        ));
    }
}

fn emit_event_handler(
    ev_spec: &str,
    raw_handler: &str,
    locals: &HashSet<String>,
) -> (String, String) {
    let mut parts = ev_spec.split('.');
    let raw_name = parts.next().unwrap_or("click");
    let mods: Vec<&str> = parts.collect();

    // Build Vue prop name: `click` -> `onClick`, `update:modelValue` -> `onUpdate:modelValue`
    let mut prop_key = String::from("on");
    let mut chars = raw_name.chars();
    if let Some(first) = chars.next() {
        prop_key.push(first.to_ascii_uppercase());
        prop_key.extend(chars);
    }

    let mut ev_mods: Vec<&str> = Vec::new();
    let mut key_mods: Vec<&str> = Vec::new();
    let is_key_ev = raw_name.to_ascii_lowercase().starts_with("key");

    for m in mods {
        match m {
            "once" => prop_key.push_str("Once"),
            "capture" => prop_key.push_str("Capture"),
            "passive" => prop_key.push_str("Passive"),
            "stop" | "prevent" | "self" | "ctrl" | "shift" | "alt" | "meta" | "exact" => {
                ev_mods.push(m);
            }
            "middle" => ev_mods.push(m),
            "left" | "right" => {
                if is_key_ev {
                    key_mods.push(m);
                } else {
                    ev_mods.push(m);
                }
            }
            other if is_key_ev => key_mods.push(other),
            other => ev_mods.push(other),
        }
    }

    let trimmed = raw_handler.trim();
    let mut handler_js = if trimmed.is_empty() {
        "() => {}".to_string()
    } else if is_simple_handler_ref(trimmed) {
        let scoped = scope_vue_expr(trimmed, locals);
        format!(
            "(...$args: any[]) => {{ const __fn = {scoped}; return typeof __fn === \"function\" ? __fn(...$args) : undefined; }}"
        )
    } else {
        let scoped_stmt = scope_vue_statement(trimmed, locals);
        format!("($event: any) => {{ {scoped_stmt} }}")
    };

    if !key_mods.is_empty() {
        let km = serde_json::to_string(&key_mods).unwrap();
        handler_js = format!("__vWithKeys(({handler_js}), {km})");
    }
    if !ev_mods.is_empty() {
        let em = serde_json::to_string(&ev_mods).unwrap();
        handler_js = format!("__vWithModifiers(({handler_js}), {em})");
    }

    (prop_key, handler_js)
}

fn is_simple_handler_ref(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    // Identifier or dotted member path (`inc`, `store.reset`, `handlers['save']`) — NOT a call/assignment/arrow
    if s.contains('(') || s.contains('=') || s.contains(';') || s.contains("++") || s.contains("--") {
        return false;
    }
    s.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '$' | '.'))
}

fn emit_interpolated_text(raw: &str, locals: &HashSet<String>) -> Vec<String> {
    let mut parts = Vec::new();
    let mut rest = raw;

    while let Some(open) = rest.find("{{") {
        let before = &rest[..open];
        if !before.is_empty() {
            parts.push(serde_json::to_string(&decode_html_entities(before)).unwrap());
        }
        let after_open = &rest[open + 2..];
        if let Some(close) = after_open.find("}}") {
            let expr_raw = after_open[..close].trim();
            if !expr_raw.is_empty() {
                let expr_js = scope_vue_expr(expr_raw, locals);
                parts.push(format!("__vToDisplayString({expr_js})"));
            }
            rest = &after_open[close + 2..];
        } else {
            parts.push(serde_json::to_string(&decode_html_entities(rest)).unwrap());
            rest = "";
            break;
        }
    }
    if !rest.is_empty() {
        parts.push(serde_json::to_string(&decode_html_entities(rest)).unwrap());
    }
    parts
}

fn parse_v_for(raw: &str) -> Option<(String, String, Vec<String>)> {
    let trimmed = raw.trim();
    // Split on ` in ` or ` of ` (last top-level occurrence outside parens)
    let mut depth = 0i32;
    let bytes = trimmed.as_bytes();
    let mut split_at = None;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'(' | b'{' | b'[' => depth += 1,
            b')' | b'}' | b']' => depth -= 1,
            _ => {}
        }
        if depth == 0 && (trimmed[i..].starts_with(" in ") || trimmed[i..].starts_with(" of ")) {
            split_at = Some(i);
            break;
        }
        i += 1;
    }
    let idx = split_at?;
    let lhs = trimmed[..idx].trim();
    let rhs = trimmed[idx + 4..].trim();
    let params_clean = lhs
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .unwrap_or(lhs)
        .trim();
    let bound = extract_param_idents(params_clean);
    let typed_params = if params_clean.is_empty() {
        String::new()
    } else {
        // Annotate each top-level param with `: any` only for simple identifiers so TS is happy
        let params_out: Vec<String> = split_top_level_commas(params_clean)
            .into_iter()
            .map(|p| {
                let pt = p.trim();
                if pt.contains(':') {
                    pt.to_string()
                } else {
                    format!("{pt}: any")
                }
            })
            .collect();
        params_out.join(", ")
    };
    Some((typed_params, rhs.to_string(), bound))
}

fn split_top_level_commas(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut start = 0usize;
    for (i, ch) in s.char_indices() {
        match ch {
            '(' | '{' | '[' => depth += 1,
            ')' | '}' | ']' => depth -= 1,
            ',' if depth == 0 => {
                out.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    if start < s.len() {
        out.push(&s[start..]);
    }
    out
}

fn extract_param_idents(params_src: &str) -> Vec<String> {
    let wrapped = format!("(({params_src}) => {{}})");
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, &wrapped, SourceType::ts()).parse();
    let mut out = BTreeSet::new();
    if let Some(Statement::ExpressionStatement(es)) = parsed.program.body.first() {
        if let Expression::ParenthesizedExpression(pe) = &es.expression {
            if let Expression::ArrowFunctionExpression(arrow) = &pe.expression {
                for p in &arrow.params.items {
                    collect_binding_pattern_names(&p.pattern, &mut out);
                }
                if let Some(rest) = &arrow.params.rest {
                    collect_binding_pattern_names(&rest.rest.argument, &mut out);
                }
            }
        }
    }
    out.into_iter().collect()
}

fn find_attr(attrs: &[(String, Option<String>)], name: &str) -> Option<String> {
    attrs
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.clone().unwrap_or_default())
}

fn has_attr(attrs: &[(String, Option<String>)], name: &str) -> bool {
    attrs.iter().any(|(k, _)| k == name)
}

// ---------------------------------------------------------------------------
// 6. AST-Accurate Template JS Expression Scoper (`count` -> `_ctx.count`)
// ---------------------------------------------------------------------------

fn scope_vue_expr(expr: &str, locals: &HashSet<String>) -> String {
    let wrapped = format!("({expr})");
    let rewritten = scope_js_with_oxc(&wrapped, locals);
    rewritten
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .unwrap_or(&rewritten)
        .to_string()
}

fn scope_vue_statement(stmt: &str, locals: &HashSet<String>) -> String {
    let wrapped = format!("(() => {{\n{stmt}\n}})");
    let rewritten = scope_js_with_oxc(&wrapped, locals);
    rewritten
        .strip_prefix("(() => {\n")
        .and_then(|s| s.strip_suffix("\n})"))
        .unwrap_or(&rewritten)
        .to_string()
}

fn scope_js_with_oxc(code: &str, outer_locals: &HashSet<String>) -> String {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, code, SourceType::ts()).parse();
    if parsed.panicked {
        return code.to_string();
    }

    let mut rewriter = ExprScopeRewriter {
        scopes: vec![outer_locals.clone()],
        edits: Vec::new(),
    };
    rewriter.visit_program(&parsed.program);

    // Deduplicate and sort edits
    rewriter
        .edits
        .sort_by_key(|(s, e, _)| (*s, std::cmp::Reverse(*e)));
    let mut filtered = Vec::new();
    let mut last_end = 0usize;
    for (s, e, rep) in rewriter.edits {
        if s >= last_end && e <= code.len() {
            last_end = e;
            filtered.push((s, e, rep));
        }
    }
    apply_edits(code, &filtered)
}

struct ExprScopeRewriter {
    scopes: Vec<HashSet<String>>,
    edits: Vec<(usize, usize, String)>,
}

impl ExprScopeRewriter {
    fn is_bound_or_global(&self, name: &str) -> bool {
        if is_js_global(name) {
            return true;
        }
        self.scopes.iter().rev().any(|s| s.contains(name))
    }

    fn push_scope(&mut self, names: BTreeSet<String>) {
        self.scopes.push(names.into_iter().collect());
    }

    fn pop_scope(&mut self) {
        if self.scopes.len() > 1 {
            self.scopes.pop();
        }
    }
}

impl<'a> Visit<'a> for ExprScopeRewriter {
    fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
        let name = id.name.as_str();
        if !self.is_bound_or_global(name) {
            self.edits.push((
                id.span.start as usize,
                id.span.end as usize,
                format!("_ctx.{name}"),
            ));
        }
    }

    fn visit_simple_assignment_target(&mut self, target: &SimpleAssignmentTarget<'a>) {
        if let SimpleAssignmentTarget::AssignmentTargetIdentifier(id) = target {
            let name = id.name.as_str();
            if !self.is_bound_or_global(name) {
                self.edits.push((
                    id.span.start as usize,
                    id.span.end as usize,
                    format!("_ctx.{name}"),
                ));
            }
            return;
        }
        oxc_ast_visit::walk::walk_simple_assignment_target(self, target);
    }

    fn visit_object_property(&mut self, prop: &oxc_ast::ast::ObjectProperty<'a>) {
        // `{ count }` shorthand MUST become `{ count: _ctx.count }`, NOT `{ _ctx.count }`!
        if prop.shorthand {
            if let Expression::Identifier(id) = &prop.value {
                let name = id.name.as_str();
                if !self.is_bound_or_global(name) {
                    self.edits.push((
                        prop.span.start as usize,
                        prop.span.end as usize,
                        format!("{name}: _ctx.{name}"),
                    ));
                }
                return;
            }
        }
        oxc_ast_visit::walk::walk_object_property(self, prop);
    }

    fn visit_arrow_function_expression(
        &mut self,
        arrow: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
        let mut names = BTreeSet::new();
        for p in &arrow.params.items {
            collect_binding_pattern_names(&p.pattern, &mut names);
        }
        if let Some(rest) = &arrow.params.rest {
            collect_binding_pattern_names(&rest.rest.argument, &mut names);
        }
        self.push_scope(names);
        oxc_ast_visit::walk::walk_arrow_function_expression(self, arrow);
        self.pop_scope();
    }

    fn visit_function(&mut self, func: &oxc_ast::ast::Function<'a>, flags: oxc_semantic::ScopeFlags) {
        let mut names = BTreeSet::new();
        if let Some(ref id) = func.id {
            names.insert(id.name.to_string());
        }
        for p in &func.params.items {
            collect_binding_pattern_names(&p.pattern, &mut names);
        }
        if let Some(rest) = &func.params.rest {
            collect_binding_pattern_names(&rest.rest.argument, &mut names);
        }
        self.push_scope(names);
        oxc_ast_visit::walk::walk_function(self, func, flags);
        self.pop_scope();
    }

    fn visit_variable_declaration(&mut self, decl: &oxc_ast::ast::VariableDeclaration<'a>) {
        // Visit initializers first, then register local names in the active scope
        oxc_ast_visit::walk::walk_variable_declaration(self, decl);
        let mut names = BTreeSet::new();
        for d in &decl.declarations {
            collect_binding_pattern_names(&d.id, &mut names);
        }
        if let Some(top) = self.scopes.last_mut() {
            for n in names {
                top.insert(n);
            }
        }
    }
}

fn is_js_global(name: &str) -> bool {
    matches!(
        name,
        "true"
            | "false"
            | "null"
            | "undefined"
            | "NaN"
            | "Infinity"
            | "globalThis"
            | "window"
            | "document"
            | "console"
            | "Math"
            | "Number"
            | "String"
            | "Boolean"
            | "Object"
            | "Array"
            | "JSON"
            | "Date"
            | "RegExp"
            | "Map"
            | "Set"
            | "WeakMap"
            | "WeakSet"
            | "Promise"
            | "Symbol"
            | "BigInt"
            | "Error"
            | "TypeError"
            | "RangeError"
            | "Intl"
            | "URL"
            | "URLSearchParams"
            | "FormData"
            | "Blob"
            | "File"
            | "FileReader"
            | "Headers"
            | "Request"
            | "Response"
            | "fetch"
            | "setTimeout"
            | "clearTimeout"
            | "setInterval"
            | "clearInterval"
            | "requestAnimationFrame"
            | "cancelAnimationFrame"
            | "parseInt"
            | "parseFloat"
            | "isNaN"
            | "isFinite"
            | "encodeURI"
            | "decodeURI"
            | "encodeURIComponent"
            | "decodeURIComponent"
            | "atob"
            | "btoa"
            | "structuredClone"
            | "navigator"
            | "location"
            | "history"
            | "localStorage"
            | "sessionStorage"
            | "performance"
            | "crypto"
            | "Event"
            | "CustomEvent"
            | "HTMLElement"
            | "Node"
            | "Element"
            | "$event"
            | "_ctx"
            | "_cache"
            | "arguments"
    )
}

fn apply_edits(src: &str, edits: &[(usize, usize, String)]) -> String {
    if edits.is_empty() {
        return src.to_string();
    }
    let mut out = String::with_capacity(src.len() + 64);
    let mut cursor = 0usize;
    for (start, end, replacement) in edits {
        if *start >= cursor && *end <= src.len() {
            out.push_str(&src[cursor..*start]);
            out.push_str(replacement);
            cursor = *end;
        }
    }
    out.push_str(&src[cursor..]);
    out
}

// ---------------------------------------------------------------------------
// 7. Scoped CSS Transformer (`button:hover` -> `button[data-v-xxxx]:hover`)
// ---------------------------------------------------------------------------

fn scope_css(css: &str, scope_id: &str) -> String {
    let bytes = css.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(css.len() + 128);
    let mut i = 0usize;

    while i < len {
        // Preserve comments
        if css[i..].starts_with("/*") {
            let end = css[i + 2..]
                .find("*/")
                .map(|r| i + 2 + r + 2)
                .unwrap_or(len);
            out.push_str(&css[i..end]);
            i = end;
            continue;
        }
        // Preserve whitespace
        if bytes[i].is_ascii_whitespace() {
            out.push(bytes[i] as char);
            i += 1;
            continue;
        }

        // Read rule prelude up to `{` or `;`
        let prelude_start = i;
        while i < len && bytes[i] != b'{' && bytes[i] != b';' {
            if css[i..].starts_with("/*") {
                if let Some(r) = css[i + 2..].find("*/") {
                    i += 2 + r + 2;
                    continue;
                }
            }
            i += 1;
        }
        let prelude = css[prelude_start..i].trim();
        if i >= len || bytes[i] == b';' {
            out.push_str(prelude);
            if i < len {
                out.push(';');
                i += 1;
            }
            continue;
        }

        // Match balanced `{ ... }` block
        let block_open = i;
        let block_close = find_matching_brace(css, block_open);
        let inner = &css[block_open + 1..block_close];

        let lower_pre = prelude.to_ascii_lowercase();
        if lower_pre.starts_with("@media")
            || lower_pre.starts_with("@supports")
            || lower_pre.starts_with("@container")
            || lower_pre.starts_with("@layer")
        {
            out.push_str(prelude);
            out.push_str(" {\n");
            out.push_str(&scope_css(inner, scope_id));
            out.push_str("\n}");
        } else if lower_pre.starts_with('@') {
            // `@keyframes`, `@font-face`, `@property` stay untouched
            out.push_str(prelude);
            out.push_str(" {");
            out.push_str(inner);
            out.push('}');
        } else {
            let scoped_sel = scope_selector_list(prelude, scope_id);
            out.push_str(&scoped_sel);
            out.push_str(" {");
            out.push_str(inner);
            out.push('}');
        }

        i = (block_close + 1).min(len);
    }

    out
}

fn find_matching_brace(src: &str, open_idx: usize) -> usize {
    let bytes = src.as_bytes();
    let mut depth = 0i32;
    let mut i = open_idx;
    while i < bytes.len() {
        match bytes[i] {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return i;
                }
            }
            _ => {}
        }
        i += 1;
    }
    bytes.len()
}

fn scope_selector_list(prelude: &str, scope_id: &str) -> String {
    let attr = format!("[{scope_id}]");
    prelude
        .split(',')
        .map(|sel| {
            let s = sel.trim();
            if s.is_empty() || s.contains(&attr) {
                return s.to_string();
            }
            // Handle Vue `:deep(inner)` combinator
            if let Some(deep_idx) = s.find(":deep(") {
                let before = s[..deep_idx].trim_end();
                let after = &s[deep_idx + 6..];
                if let Some(close) = after.rfind(')') {
                    let inner = after[..close].trim();
                    let tail = &after[close + 1..];
                    return if before.is_empty() {
                        format!("{attr} {inner}{tail}")
                    } else {
                        format!("{before}{attr} {inner}{tail}")
                    };
                }
            }
            // Insert `[data-v-xxxx]` before trailing pseudo-class/element (`:hover`, `::before`)
            // of the rightmost compound selector segment.
            let split_at = s
                .rfind(|c: char| c.is_ascii_whitespace() || matches!(c, '>' | '+' | '~'))
                .map(|p| p + 1)
                .unwrap_or(0);
            let last = &s[split_at..];
            if let Some(colon) = last.find(':') {
                let ins = split_at + colon;
                format!("{}{attr}{}", &s[..ins], &s[ins..])
            } else {
                format!("{s}{attr}")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

// ---------------------------------------------------------------------------
// 8. Unit Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compiles_vue3_script_setup_ts_with_props_v_if_v_for_v_model_and_scoped_css() {
        let sfc = r#"<template>
  <section class="card" :class="{ active: count > 0 }">
    <h2>{{ title }}</h2>
    <input v-model.trim="note" placeholder="Note" />
    <button @click.prevent="inc" :disabled="count >= limit">+1 ({{ count }})</button>
    <template v-if="items.length > 0">
      <ul>
        <li v-for="(item, idx) in items" :key="item.id">
          {{ idx + 1 }}. {{ item.label }}
        </li>
      </ul>
    </template>
    <p v-else>Empty</p>
    <ChildBadge :label="note" />
  </section>
</template>

<script setup lang="ts">
import { ref, computed } from "vue";
import ChildBadge from "./ChildBadge.vue";

interface Props {
  title: string;
  limit?: number;
}

const props = withDefaults(defineProps<Props>(), { limit: 10 });
const emit = defineEmits(["changed"]);
const count = ref(0);
const note = ref("hello");
const items = computed(() => [{ id: 1, label: `${props.title}: ${count.value}` }]);

function inc() {
  count.value++;
  emit("changed", count.value);
}
</script>

<style scoped>
.card { padding: 12px; }
button:hover { opacity: 0.9; }
</style>
"#;

        let compiled = compile_sfc(sfc, "src/App.vue", "App.vue").unwrap();
        let ts = &compiled.ts_code;

        // Imports hoisted, props extracted from TS interface, withDefaults applied
        assert!(ts.contains("import { ref, computed } from \"vue\";"), "{ts}");
        assert!(ts.contains("import ChildBadge from \"./ChildBadge.vue\";"), "{ts}");
        assert!(ts.contains("import \"./App.vue.css\";"), "{ts}");
        assert!(ts.contains("\"title\"") && ts.contains("\"limit\""), "{ts}");
        assert!(ts.contains("emits: [\"changed\"]"), "{ts}");
        assert!(ts.contains("ChildBadge") && ts.contains("count") && ts.contains("inc"), "{ts}");

        // Template render uses CSP-strict h(...) with AST-scoped `_ctx.` and local `item`/`idx` untouched
        assert!(ts.contains("__vRenderList((_ctx.items), (item: any, idx: any) =>"), "{ts}");
        assert!(ts.contains("__vToDisplayString(idx + 1)"), "{ts}");
        assert!(ts.contains("__vToDisplayString(item.label)"), "{ts}");
        assert!(ts.contains("__vWithModifiers(") && ts.contains("[\"prevent\"]"), "{ts}");
        assert!(ts.contains("__vResolveComp(_ctx, \"ChildBadge\")"), "{ts}");
        assert!(!ts.contains("new Function"), "must be 100% CSP-strict");

        // Scoped CSS properly scopes selector & pseudo-class
        let css = compiled.css_code.as_deref().unwrap();
        assert!(css.contains(".card[data-v-"), "{css}");
        assert!(css.contains("button[data-v-") && css.contains("]:hover"), "{css}");
    }

    #[test]
    fn scopes_shorthand_object_and_assignment_expressions_without_syntax_errors() {
        let locals = HashSet::new();
        assert_eq!(
            scope_vue_expr("{ active, count: count + 1 }", &locals),
            "{ active: _ctx.active, count: _ctx.count + 1 }"
        );
        assert_eq!(
            scope_vue_expr("items.filter(x => x.ok && x.score > minScore)", &locals),
            "_ctx.items.filter(x => x.ok && x.score > _ctx.minScore)"
        );
        assert_eq!(
            scope_vue_statement("count = count + 1", &locals),
            "_ctx.count = _ctx.count + 1"
        );
    }
}
