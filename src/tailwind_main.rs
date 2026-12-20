//! `potto-tailwind` — zero-Node standalone companion Tailwind CSS utility compiler.
//!
//! Intended ONLY for migrated legacy Tailwind projects whose owner declined refactoring
//! CSS to native stylesheets. New `potto` apps should write clean native CSS directly.

mod tailwind {
    pub mod colors;
    pub mod rules;
}

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process;
use std::thread;
use std::time::{Duration, Instant, SystemTime};
use tailwind::rules::{compile_class, CompiledRule, PREFLIGHT_CSS};

const VERSION: &str = env!("CARGO_PKG_VERSION");

const SKIP_DIRS: &[&str] = &[
    ".git",
    ".potto",
    "node_modules",
    "dist",
    "build",
    "target",
    "screenshots",
    "__tests__",
];

const SCAN_EXTS: &[&str] = &["html", "htm", "tsx", "jsx", "ts", "js", "mjs", "vue", "svelte"];

struct CliArgs {
    app_dir: PathBuf,
    entry: Option<PathBuf>,
    out: Option<PathBuf>,
    rewrite_entry: bool,
    watch: bool,
    json: bool,
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print_help();
        return;
    }
    if args.iter().any(|a| a == "-V" || a == "--version") {
        println!("potto-tailwind {VERSION}");
        return;
    }

    let parsed = match parse_args(&args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("potto-tailwind error: {e}");
            process::exit(1);
        }
    };

    if parsed.watch {
        run_watch(&parsed);
    } else {
        match compile_once(&parsed) {
            Ok(summary) => {
                if parsed.json {
                    println!("{}", summary.to_json());
                } else {
                    println!(
                        "potto-tailwind: {} utilities compiled from {} files in {}ms -> {}",
                        summary.rules_generated,
                        summary.files_scanned,
                        summary.duration_ms,
                        summary.output.display()
                    );
                }
            }
            Err(e) => {
                if parsed.json {
                    println!("{{\"ok\":false,\"error\":{}}}", json_escape(&e));
                } else {
                    eprintln!("potto-tailwind error: {e}");
                }
                process::exit(1);
            }
        }
    }
}

fn print_help() {
    println!(
        "potto-tailwind {VERSION} — Zero-Node companion Tailwind utility compiler for migrated potto apps\n\n\
         USAGE:\n  \
           potto-tailwind [dir] [--entry <css>] [--out <css>] [--rewrite-entry] [--watch] [--json]\n\n\
         OPTIONS:\n  \
           --entry <path>     CSS entry containing `@import \"tailwindcss\"` or `@tailwind` directives\n  \
           --out <path>       Output stylesheet path (default: sibling `tailwind.generated.css`)\n  \
           --rewrite-entry    Replace `@import \"tailwindcss\"` / `@tailwind` in entry with `@import \"./<out>\"`\n  \
           --watch            Recompile automatically on source file changes\n  \
           --json             Emit structured JSON output\n"
    );
}

fn parse_args(args: &[String]) -> Result<CliArgs, String> {
    let mut app_dir: Option<PathBuf> = None;
    let mut entry: Option<PathBuf> = None;
    let mut out: Option<PathBuf> = None;
    let mut rewrite_entry = false;
    let mut watch = false;
    let mut json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--entry" => {
                i += 1;
                entry = Some(PathBuf::from(args.get(i).ok_or("--entry requires a path")?));
            }
            "--out" => {
                i += 1;
                out = Some(PathBuf::from(args.get(i).ok_or("--out requires a path")?));
            }
            "--rewrite-entry" => rewrite_entry = true,
            "--watch" => watch = true,
            "--json" => json = true,
            flag if flag.starts_with('-') => return Err(format!("unknown flag '{flag}'")),
            pos => {
                if app_dir.is_none() {
                    app_dir = Some(PathBuf::from(pos));
                } else {
                    return Err(format!("unexpected positional argument '{pos}'"));
                }
            }
        }
        i += 1;
    }

    Ok(CliArgs {
        app_dir: app_dir.unwrap_or_else(|| PathBuf::from(".")),
        entry,
        out,
        rewrite_entry,
        watch,
        json,
    })
}

struct CompileSummary {
    duration_ms: u128,
    files_scanned: usize,
    tokens_scanned: usize,
    rules_generated: usize,
    output: PathBuf,
    entry_rewritten: Option<PathBuf>,
    bytes: usize,
}

impl CompileSummary {
    fn to_json(&self) -> String {
        let rew = match &self.entry_rewritten {
            Some(p) => json_escape(&p.to_string_lossy()),
            None => "null".into(),
        };
        format!(
            "{{\"ok\":true,\"duration_ms\":{},\"files_scanned\":{},\"tokens_scanned\":{},\"rules_generated\":{},\"output\":{},\"entry_rewritten\":{},\"bytes\":{}}}",
            self.duration_ms,
            self.files_scanned,
            self.tokens_scanned,
            self.rules_generated,
            json_escape(&self.output.to_string_lossy()),
            rew,
            self.bytes
        )
    }
}

fn compile_once(args: &CliArgs) -> Result<CompileSummary, String> {
    let started = Instant::now();
    let app_dir = args
        .app_dir
        .canonicalize()
        .map_err(|e| format!("app dir not found ({}): {e}", args.app_dir.display()))?;

    let (toml_entry, toml_out) = read_app_toml_tailwind_paths(&app_dir);

    let entry_path = args
        .entry
        .clone()
        .or(toml_entry)
        .map(|p| if p.is_absolute() { p } else { app_dir.join(p) })
        .or_else(|| discover_tailwind_entry(&app_dir));

    let out_path = if let Some(explicit) = args.out.clone().or(toml_out) {
        if explicit.is_absolute() {
            explicit
        } else {
            app_dir.join(explicit)
        }
    } else if let Some(ref ep) = entry_path {
        ep.parent()
            .unwrap_or(&app_dir)
            .join("tailwind.generated.css")
    } else if app_dir.join("src/styles").is_dir() {
        app_dir.join("src/styles/tailwind.generated.css")
    } else if app_dir.join("src").is_dir() {
        app_dir.join("src/tailwind.generated.css")
    } else {
        app_dir.join("tailwind.generated.css")
    };

    let mut source_files = Vec::new();
    collect_scan_files(&app_dir, &mut source_files);
    source_files.sort();

    let mut candidate_tokens: BTreeSet<String> = BTreeSet::new();
    for file in &source_files {
        if let Ok(content) = fs::read_to_string(file) {
            extract_candidate_tokens(&content, &mut candidate_tokens);
        }
    }

    let mut rules: Vec<CompiledRule> = Vec::new();
    for tok in &candidate_tokens {
        if let Some(rule) = compile_class(tok) {
            rules.push(rule);
        }
    }
    rules.sort();
    rules.dedup_by(|a, b| a.raw_class == b.raw_class);

    let mut css = String::with_capacity(PREFLIGHT_CSS.len() + rules.len() * 64);
    css.push_str(PREFLIGHT_CSS);
    css.push('\n');
    for r in &rules {
        css.push_str(&r.css);
        css.push('\n');
    }

    if let Some(parent) = out_path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("failed creating output dir: {e}"))?;
    }
    let unchanged = fs::read_to_string(&out_path)
        .map(|existing| existing == css)
        .unwrap_or(false);
    if !unchanged {
        fs::write(&out_path, &css).map_err(|e| format!("failed writing {}: {e}", out_path.display()))?;
    }

    let mut entry_rewritten = None;
    if args.rewrite_entry {
        if let Some(ref ep) = entry_path {
            if rewrite_css_entry_directives(ep, &out_path)? {
                entry_rewritten = Some(ep.clone());
            }
        }
    }

    Ok(CompileSummary {
        duration_ms: started.elapsed().as_millis(),
        files_scanned: source_files.len(),
        tokens_scanned: candidate_tokens.len(),
        rules_generated: rules.len(),
        output: out_path,
        entry_rewritten,
        bytes: css.len(),
    })
}

fn run_watch(args: &CliArgs) {
    let mut last_sig = BTreeMap::new();
    loop {
        let mut files = Vec::new();
        if let Ok(root) = args.app_dir.canonicalize() {
            collect_scan_files(&root, &mut files);
        }
        let mut sig: BTreeMap<PathBuf, Option<SystemTime>> = BTreeMap::new();
        for f in files {
            let mtime = fs::metadata(&f).ok().and_then(|m| m.modified().ok());
            sig.insert(f, mtime);
        }
        if sig != last_sig {
            last_sig = sig;
            match compile_once(args) {
                Ok(s) => {
                    if args.json {
                        println!("{}", s.to_json());
                    } else {
                        println!(
                            "potto-tailwind: compiled {} rules in {}ms -> {}",
                            s.rules_generated,
                            s.duration_ms,
                            s.output.display()
                        );
                    }
                }
                Err(e) => eprintln!("potto-tailwind watch error: {e}"),
            }
        }
        thread::sleep(Duration::from_millis(200));
    }
}

fn read_app_toml_tailwind_paths(app_dir: &Path) -> (Option<PathBuf>, Option<PathBuf>) {
    let Ok(raw) = fs::read_to_string(app_dir.join("app.toml")) else {
        return (None, None);
    };
    let mut entry = None;
    let mut out = None;
    for line in raw.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("tailwind_entry") {
            if let Some(val) = parse_toml_string_rhs(rest) {
                entry = Some(PathBuf::from(val));
            }
        } else if let Some(rest) = t.strip_prefix("tailwind_out") {
            if let Some(val) = parse_toml_string_rhs(rest) {
                out = Some(PathBuf::from(val));
            }
        }
    }
    (entry, out)
}

fn parse_toml_string_rhs(rest: &str) -> Option<String> {
    let rhs = rest.trim().strip_prefix('=')?.trim();
    let unquoted = rhs
        .strip_prefix('"')
        .and_then(|s| s.split('"').next())
        .or_else(|| rhs.strip_prefix('\'').and_then(|s| s.split('\'').next()))?;
    if unquoted.trim().is_empty() {
        None
    } else {
        Some(unquoted.to_string())
    }
}

fn discover_tailwind_entry(app_dir: &Path) -> Option<PathBuf> {
    let candidates = [
        "src/styles/globals.css",
        "src/index.css",
        "src/globals.css",
        "src/App.css",
        "src/styles/app.css",
        "styles.css",
    ];
    for rel in candidates {
        let p = app_dir.join(rel);
        if p.is_file() {
            if let Ok(raw) = fs::read_to_string(&p) {
                if has_tailwind_directive(&raw) || raw.contains("tailwind.generated.css") {
                    return Some(p);
                }
            }
        }
    }
    None
}

fn has_tailwind_directive(css: &str) -> bool {
    css.lines().any(|l| {
        let t = l.trim();
        t.starts_with("@import \"tailwindcss\"")
            || t.starts_with("@import 'tailwindcss'")
            || t.starts_with("@tailwind ")
    })
}

fn rewrite_css_entry_directives(entry_path: &Path, out_path: &Path) -> Result<bool, String> {
    let raw = fs::read_to_string(entry_path)
        .map_err(|e| format!("failed reading {}: {e}", entry_path.display()))?;
    if !has_tailwind_directive(&raw) {
        return Ok(false);
    }
    let out_name = out_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("tailwind.generated.css");
    let import_line = format!("@import \"./{out_name}\";");

    let mut out_lines = Vec::new();
    let mut inserted = false;
    for line in raw.lines() {
        let t = line.trim();
        if t.starts_with("@import \"tailwindcss\"")
            || t.starts_with("@import 'tailwindcss'")
            || t.starts_with("@tailwind ")
        {
            if !inserted {
                out_lines.push(import_line.clone());
                inserted = true;
            }
        } else {
            out_lines.push(line.to_string());
        }
    }
    let mut next = out_lines.join("\n");
    if raw.ends_with('\n') {
        next.push('\n');
    }
    fs::write(entry_path, next)
        .map_err(|e| format!("failed rewriting {}: {e}", entry_path.display()))?;
    Ok(true)
}

fn collect_scan_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if path.is_dir() {
            if SKIP_DIRS.contains(&name_str.as_ref()) {
                continue;
            }
            collect_scan_files(&path, out);
        } else if path.is_file() {
            if name_str.contains(".test.") || name_str.contains(".spec.") || name_str.ends_with(".d.ts") {
                continue;
            }
            if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                if SCAN_EXTS.iter().any(|x| x.eq_ignore_ascii_case(ext)) {
                    out.push(path);
                }
            }
        }
    }
}

/// Tokenizes arbitrary HTML/JSX/TSX/JS source into candidate Tailwind class tokens,
/// preserving bracket expressions like `max-h-[calc(100vh-88px)]` and `transition-[width,opacity]`.
fn extract_candidate_tokens(source: &str, out: &mut BTreeSet<String>) {
    let bytes = source.as_bytes();
    let mut i = 0usize;
    let len = bytes.len();

    while i < len {
        // Skip non-token characters
        if !is_token_start(bytes[i]) {
            i += 1;
            continue;
        }
        let start = i;
        let mut bracket_depth = 0i32;
        while i < len {
            let b = bytes[i];
            if b == b'[' {
                bracket_depth += 1;
                i += 1;
            } else if b == b']' && bracket_depth > 0 {
                bracket_depth -= 1;
                i += 1;
            } else if bracket_depth > 0 {
                if b == b'"' || b == b'\'' || b == b'`' || b == b'\n' || b == b'\r' {
                    break;
                }
                i += 1;
            } else if is_token_char(b) {
                i += 1;
            } else {
                break;
            }
        }
        if i == start {
            i += 1;
            continue;
        }
        if bracket_depth == 0 {
            let tok = &source[start..i];
            // Strip leading/trailing punctuation not part of Tailwind tokens
            let cleaned = tok.trim_matches(|c| matches!(c, '.' | ',' | ';' | ':' | '(' | ')'));
            if !cleaned.is_empty() && cleaned.len() <= 160 && !cleaned.contains("://") {
                out.insert(cleaned.to_string());
            }
        }
    }
}

fn is_token_start(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'!' | b'[' | b'@')
}

fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(b, b'-' | b'_' | b':' | b'/' | b'.' | b'!' | b'%' | b'#' | b'+' | b'@')
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compiles_real_world_tailwind_v4_utilities_and_variants() {
        let cases = [
            ("flex", "display: flex;"),
            ("px-3.5", "padding-left: 0.875rem; padding-right: 0.875rem;"),
            ("text-[12.5px]", "font-size: 12.5px;"),
            ("bg-[var(--bg-canvas)]", "background-color: var(--bg-canvas);"),
            ("text-[var(--text-primary)]", "color: var(--text-primary);"),
            ("border-[var(--border-subtle)]", "border-color: var(--border-subtle);"),
            ("max-h-[calc(100vh-88px)]", "max-height: calc(100vh - 88px);"),
            ("bottom-[calc(100%+10px)]", "bottom: calc(100% + 10px);"),
            ("hover:bg-[var(--bg-surface-hover)]", ":hover { background-color: var(--bg-surface-hover); }"),
            ("group-hover/ws:opacity-100", ".group\\/ws:hover .group-hover\\/ws\\:opacity-100 { opacity: 1; }"),
            ("-translate-x-1/2", "transform: translateX(-50%);"),
            ("-my-[4px]", "margin-top: -4px; margin-bottom: -4px;"),
            ("sm:grid-cols-2", "@media (min-width: 640px)"),
            ("transition-[width,opacity]", "transition-property: width,opacity;"),
            ("disabled:opacity-40", ":disabled { opacity: 0.4; }"),
            ("space-y-2", "> :not([hidden]) ~ :not([hidden]) { margin-top: 0.5rem; }"),
            ("bg-black/50", "color-mix(in srgb, #000000 50%, transparent)"),
            ("rounded-2xl", "border-radius: 1rem;"),
            ("z-[140]", "z-index: 140;"),
        ];
        for (cls, expected_substr) in cases {
            let compiled = compile_class(cls).unwrap_or_else(|| panic!("failed to compile `{cls}`"));
            assert!(
                compiled.css.contains(expected_substr),
                "for `{cls}` expected `{expected_substr}`, got: {}",
                compiled.css
            );
        }
    }

    #[test]
    fn extracts_bracketed_tokens_from_jsx() {
        let jsx = r#"<div className={`fixed inset-0 max-h-[calc(100vh-88px)] group-hover/ws:opacity-100 ${ok ? "bg-[var(--bg-elevated)]" : "-mt-1"}`} />"#;
        let mut toks = BTreeSet::new();
        extract_candidate_tokens(jsx, &mut toks);
        assert!(toks.contains("fixed"));
        assert!(toks.contains("inset-0"));
        assert!(toks.contains("max-h-[calc(100vh-88px)]"));
        assert!(toks.contains("group-hover/ws:opacity-100"));
        assert!(toks.contains("bg-[var(--bg-elevated)]"));
        assert!(toks.contains("-mt-1"));
    }
}
