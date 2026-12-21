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
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process;
use std::thread;
use std::time::{Duration, Instant, SystemTime};
use tailwind::rules::{
    compile_class_with_theme, resolve_utility_decls, CompiledRule, ThemeContext, KEYFRAMES_CSS,
    PREFLIGHT_CSS,
};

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
    if args.iter().any(|a| a == "--plugin-manifest") {
        println!(
            "{{\"schema\":1,\"name\":\"tailwind\",\"version\":{},\"hooks\":[\"precompile\"],\"description\":\"Zero-Node Tailwind CSS v3/v4 companion compiler (@theme, @apply, @utility, custom screens & colors)\",\"skill_hint\":\"Automatically compiles Tailwind utilities when declared in app.toml [plugins] or [build] tailwind = true.\"}}",
            json_escape(VERSION)
        );
        return;
    }
    if args.iter().any(|a| a == "--plugin-run") {
        run_plugin_protocol();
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

    // Parse `@theme` / `@theme inline`, `@utility`, and `tailwind.config.*` custom `screens`
    let (theme, custom_utility_css) = load_project_theme(&app_dir, &out_path);

    let mut candidate_tokens: BTreeSet<String> = BTreeSet::new();
    for file in &source_files {
        if let Ok(content) = fs::read_to_string(file) {
            extract_candidate_tokens(&content, &mut candidate_tokens);
        }
    }

    let mut rules: Vec<CompiledRule> = Vec::new();
    for tok in &candidate_tokens {
        if let Some(rule) = compile_class_with_theme(tok, &theme) {
            rules.push(rule);
        }
    }
    rules.sort();
    rules.dedup_by(|a, b| a.raw_class == b.raw_class);

    let base_css = if theme.preflight { PREFLIGHT_CSS } else { KEYFRAMES_CSS };
    let mut css = String::with_capacity(base_css.len() + rules.len() * 64 + 1024);
    css.push_str(base_css);
    css.push('\n');
    if !theme.root_vars.is_empty() {
        css.push_str(":root, .dark, [data-theme=\"dark\"] {\n");
        for (k, v) in &theme.root_vars {
            css.push_str(&format!("  {k}: {v};\n"));
        }
        css.push_str("}\n");
    }
    if !custom_utility_css.is_empty() {
        css.push_str(&custom_utility_css);
        css.push('\n');
    }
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
            if rewrite_css_entry_directives(ep, &out_path, &theme)? {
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
        "src/styles/index.css",
        "src/styles/globals.css",
        "src/index.css",
        "src/globals.css",
        "src/main.css",
        "main.css",
        "src/App.css",
        "src/styles/app.css",
        "styles.css",
    ];
    for rel in candidates {
        let p = app_dir.join(rel);
        if p.is_file() {
            if let Ok(raw) = fs::read_to_string(&p) {
                if has_tailwind_entry_directive(&raw) || raw.contains("tailwind.generated.css") {
                    return Some(p);
                }
            }
        }
    }
    // Fallback: scan project CSS files ONLY for true Tailwind entry directives
    // (`@import "tailwindcss"` / `@tailwind ...`), NEVER picking component CSS that only has `@apply`.
    let mut css_files = Vec::new();
    collect_css_files(app_dir, &mut css_files);
    css_files.sort();
    for p in css_files {
        if let Ok(raw) = fs::read_to_string(&p) {
            if has_tailwind_entry_directive(&raw) {
                return Some(p);
            }
        }
    }
    None
}

/// True only when CSS contains an UNCOMMENTED `@import "tailwindcss"` / `@tailwind ...` entry directive.
fn has_tailwind_entry_directive(css: &str) -> bool {
    let mut in_comment = false;
    for line in css.lines() {
        let clean = strip_css_comment_from_line(line, &mut in_comment);
        let t = clean.trim();
        if t.starts_with("@import \"tailwindcss\"")
            || t.starts_with("@import 'tailwindcss'")
            || t.starts_with("@tailwind ")
        {
            return true;
        }
    }
    false
}

fn has_rewriteable_directive(css: &str) -> bool {
    let mut in_comment = false;
    for line in css.lines() {
        let clean = strip_css_comment_from_line(line, &mut in_comment);
        let t = clean.trim();
        if t.starts_with("@import \"tailwindcss\"")
            || t.starts_with("@import 'tailwindcss'")
            || t.starts_with("@tailwind ")
            || t.starts_with("@import \"tw-animate-css\"")
            || t.starts_with("@import 'tw-animate-css'")
            || t.starts_with("@config ")
            || t.starts_with("@custom-variant ")
            || t.starts_with("@reference ")
            || t.starts_with("@source ")
            || t.starts_with("@apply ")
        {
            return true;
        }
    }
    false
}

/// Strips `/* ... */` block comment spans from a single CSS line while tracking multi-line comment state.
fn strip_css_comment_from_line(line: &str, in_comment: &mut bool) -> String {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0usize;
    while i < len {
        if *in_comment {
            if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                *in_comment = false;
                i += 2;
            } else {
                i += 1;
            }
        } else if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            *in_comment = true;
            i += 2;
        } else {
            let ch = line[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn rewrite_css_entry_directives(
    entry_path: &Path,
    out_path: &Path,
    theme: &ThemeContext,
) -> Result<bool, String> {
    let raw = fs::read_to_string(entry_path)
        .map_err(|e| format!("failed reading {}: {e}", entry_path.display()))?;
    if !has_rewriteable_directive(&raw) {
        return Ok(false);
    }
    let out_name = out_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("tailwind.generated.css");
    let import_line = format!("@import \"./{out_name}\";");

    let mut out_lines = Vec::new();
    let mut inserted = false;
    let mut changed = false;
    let mut in_comment = false;
    let mut skip_custom_variant_braces: i32 = 0;

    for line in raw.lines() {
        let was_in_comment = in_comment;
        let uncommented = strip_css_comment_from_line(line, &mut in_comment);
        let t = uncommented.trim();

        // Preserve commented-out lines verbatim (NEVER swallow a closing `*/`!).
        if was_in_comment || t.is_empty() {
            out_lines.push(line.to_string());
            continue;
        }

        // Handle multi-line `@custom-variant foo { ... }` blocks without breaking brace balance.
        if skip_custom_variant_braces > 0 {
            changed = true;
            for ch in t.chars() {
                if ch == '{' {
                    skip_custom_variant_braces += 1;
                } else if ch == '}' {
                    skip_custom_variant_braces -= 1;
                }
            }
            out_lines.push(format!("/* potto-tailwind: {} */", t.replace("*/", "* /")));
            continue;
        }

        if t.starts_with("@import \"tailwindcss\"")
            || t.starts_with("@import 'tailwindcss'")
            || t.starts_with("@tailwind ")
        {
            changed = true;
            if !inserted {
                out_lines.push(import_line.clone());
                inserted = true;
            }
        } else if t.starts_with("@import \"tw-animate-css\"")
            || t.starts_with("@import 'tw-animate-css'")
            || t.starts_with("@config ")
            || t.starts_with("@reference ")
            || t.starts_with("@source ")
        {
            changed = true;
            out_lines.push(format!("/* potto-tailwind: handled `{}` */", t.replace("*/", "* /")));
        } else if t.starts_with("@custom-variant ") {
            changed = true;
            let mut delta = 0i32;
            for ch in t.chars() {
                if ch == '{' {
                    delta += 1;
                } else if ch == '}' {
                    delta -= 1;
                }
            }
            if delta > 0 {
                skip_custom_variant_braces = delta;
            }
            out_lines.push(format!("/* potto-tailwind: handled `{}` */", t.replace("*/", "* /")));
        } else if let Some(apply_rest) = t.strip_prefix("@apply ") {
            let body = apply_rest.trim_end_matches(';').trim();
            let expanded = expand_apply_tokens(body, theme);
            let indent = &line[..line.len() - line.trim_start().len()];
            if !expanded.is_empty() {
                changed = true;
                out_lines.push(format!("{indent}{expanded}"));
            } else {
                out_lines.push(line.to_string());
            }
        } else {
            out_lines.push(line.to_string());
        }
    }
    if !changed {
        return Ok(false);
    }
    let mut next = out_lines.join("\n");
    if raw.ends_with('\n') {
        next.push('\n');
    }
    fs::write(entry_path, next)
        .map_err(|e| format!("failed rewriting {}: {e}", entry_path.display()))?;
    Ok(true)
}

fn expand_apply_tokens(body: &str, theme: &ThemeContext) -> String {
    let mut decls = Vec::new();
    for tok in body.split_whitespace() {
        if let Some(d) = resolve_utility_decls(tok, theme) {
            decls.push(d);
        }
    }
    decls.join(" ")
}

fn collect_css_files(dir: &Path, out: &mut Vec<PathBuf>) {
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
            collect_css_files(&path, out);
        } else if path.is_file() {
            if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                if ext.eq_ignore_ascii_case("css") {
                    out.push(path);
                }
            }
        }
    }
}

fn load_project_theme(app_dir: &Path, out_path: &Path) -> (ThemeContext, String) {
    let mut theme = ThemeContext::default();
    let mut custom_utilities = String::new();

    // 1. Parse `screens`, `colors`, and `corePlugins.preflight` from `tailwind.config.{js,ts,cjs,mjs}`
    for dir in [app_dir.to_path_buf(), app_dir.join(".potto")] {
        let mut found = false;
        for name in [
            "tailwind.config.js",
            "tailwind.config.ts",
            "tailwind.config.cjs",
            "tailwind.config.mjs",
        ] {
            let p = dir.join(name);
            if p.is_file() {
                if let Ok(raw) = fs::read_to_string(&p) {
                    parse_tailwind_config_screens(&raw, &mut theme.screens);
                    parse_tailwind_config_colors(&raw, &mut theme.colors);
                    if raw.contains("preflight: false")
                        || raw.contains("preflight:false")
                        || raw.contains("'preflight': false")
                        || raw.contains("\"preflight\": false")
                    {
                        theme.preflight = false;
                    }
                }
                found = true;
                break;
            }
        }
        if found {
            break;
        }
    }

    // 2. Parse `@theme` / `@theme inline` blocks across project CSS files AND mirrored `.potto/pkg/*.css`
    let mut css_files = Vec::new();
    collect_css_files(app_dir, &mut css_files);
    css_files.sort();
    let mut css_contents: Vec<String> = Vec::new();
    for p in &css_files {
        if p == out_path {
            continue;
        }
        if let Ok(raw) = fs::read_to_string(p) {
            parse_at_theme_blocks(&raw, &mut theme);
            css_contents.push(raw);
        }
    }
    let pkg_dir = app_dir.join(".potto/pkg");
    if let Ok(rd) = fs::read_dir(&pkg_dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.eq_ignore_ascii_case("css"))
                    .unwrap_or(false)
            {
                if let Ok(raw) = fs::read_to_string(&p) {
                    if raw.contains("@theme") {
                        parse_at_theme_blocks(&raw, &mut theme);
                    }
                }
            }
        }
    }

    // 3. Emit `@utility <name> { ... }` blocks (after theme is loaded so `@apply` can resolve theme colors)
    for raw in &css_contents {
        parse_at_utility_blocks(raw, &theme, &mut custom_utilities);
    }

    (theme, custom_utilities)
}

fn parse_at_theme_blocks(css: &str, theme: &mut ThemeContext) {
    let bytes = css.as_bytes();
    let mut pos = 0usize;
    while let Some(rel) = css[pos..].find("@theme") {
        let start = pos + rel;
        let after_kw = start + "@theme".len();
        let Some(open_rel) = css[after_kw..].find('{') else {
            break;
        };
        let header = css[after_kw..after_kw + open_rel].trim();
        if !header.is_empty() && header != "inline" && header != "reference" {
            pos = after_kw;
            continue;
        }
        let body_start = after_kw + open_rel + 1;
        let Some(close) = find_matching_brace(bytes, body_start) else {
            break;
        };
        let body = &css[body_start..close];
        for stmt in body.split(';') {
            let t = stmt.trim();
            if let Some((k, v)) = t.split_once(':') {
                let key = k.trim();
                let val = v.trim();
                // Skip Tailwind v4 wildcard reset syntax (`--color-*: initial;`, `--shadow-*: initial;`)
                if key.starts_with("--") && !key.contains('*') && !val.is_empty() {
                    theme.root_vars.push((key.to_string(), val.to_string()));
                    if let Some(color_name) = key.strip_prefix("--color-") {
                        theme.colors.insert(color_name.to_string(), val.to_string());
                    } else if let Some(font_name) = key.strip_prefix("--font-") {
                        theme.fonts.insert(font_name.to_string(), val.to_string());
                    } else if let Some(rad_name) = key.strip_prefix("--radius-") {
                        theme.radii.insert(rad_name.to_string(), val.to_string());
                    }
                }
            }
        }
        pos = close + 1;
    }
}

fn parse_at_utility_blocks(css: &str, theme: &ThemeContext, out: &mut String) {
    let bytes = css.as_bytes();
    let mut pos = 0usize;
    while let Some(rel) = css[pos..].find("@utility ") {
        let start = pos + rel;
        let after_kw = start + "@utility ".len();
        let Some(open_rel) = css[after_kw..].find('{') else {
            break;
        };
        let name = css[after_kw..after_kw + open_rel].trim();
        let body_start = after_kw + open_rel + 1;
        let Some(close) = find_matching_brace(bytes, body_start) else {
            break;
        };
        if !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
            let body = &css[body_start..close];
            let mut rendered = String::new();
            for line in body.lines() {
                let t = line.trim();
                if let Some(apply_rest) = t.strip_prefix("@apply ") {
                    let expanded = expand_apply_tokens(apply_rest.trim_end_matches(';').trim(), theme);
                    if !expanded.is_empty() {
                        rendered.push_str("  ");
                        rendered.push_str(&expanded);
                        rendered.push('\n');
                    }
                } else {
                    rendered.push_str(line);
                    rendered.push('\n');
                }
            }
            out.push_str(&format!(".{name} {{\n{rendered}}}\n"));
        }
        pos = close + 1;
    }
}

fn parse_tailwind_config_colors(js: &str, colors: &mut BTreeMap<String, String>) {
    let bytes = js.as_bytes();
    let mut search = 0usize;
    while let Some(rel) = js[search..].find("colors") {
        let idx = search + rel;
        let after = idx + "colors".len();
        let rest = &js[after..];
        let trimmed = rest.trim_start();
        if let Some(after_colon) = trimmed.strip_prefix(':') {
            let after_colon = after_colon.trim_start();
            if after_colon.starts_with('{') {
                let open_offset = js.len() - after_colon.len();
                if let Some(close) = find_matching_brace(bytes, open_offset + 1) {
                    parse_nested_js_color_object(&js[open_offset + 1..close], "", colors);
                    search = close + 1;
                    continue;
                }
            }
        }
        search = after;
    }
}

fn parse_nested_js_color_object(block: &str, prefix: &str, out: &mut BTreeMap<String, String>) {
    let b = block.as_bytes();
    let mut pos = 0usize;
    while pos < b.len() {
        while pos < b.len() && (b[pos].is_ascii_whitespace() || b[pos] == b',') {
            pos += 1;
        }
        if pos >= b.len() {
            break;
        }
        // Skip JS line comments
        if pos + 1 < b.len() && b[pos] == b'/' && b[pos + 1] == b'/' {
            while pos < b.len() && b[pos] != b'\n' {
                pos += 1;
            }
            continue;
        }
        let key = if b[pos] == b'\'' || b[pos] == b'"' {
            let q = b[pos];
            pos += 1;
            let s = pos;
            while pos < b.len() && b[pos] != q {
                pos += 1;
            }
            let k = block[s..pos].trim().to_string();
            pos = (pos + 1).min(b.len());
            k
        } else {
            let s = pos;
            while pos < b.len() && (b[pos].is_ascii_alphanumeric() || b[pos] == b'-' || b[pos] == b'_') {
                pos += 1;
            }
            block[s..pos].trim().to_string()
        };
        while pos < b.len() && b[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos >= b.len() || b[pos] != b':' {
            pos += 1;
            continue;
        }
        pos += 1;
        while pos < b.len() && b[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos >= b.len() || key.is_empty() {
            break;
        }
        let full_key = if prefix.is_empty() {
            key.clone()
        } else if key == "DEFAULT" {
            prefix.to_string()
        } else {
            format!("{prefix}-{key}")
        };
        if b[pos] == b'{' {
            let Some(close) = find_matching_brace(b, pos + 1) else {
                break;
            };
            parse_nested_js_color_object(&block[pos + 1..close], &full_key, out);
            pos = close + 1;
        } else if b[pos] == b'\'' || b[pos] == b'"' {
            let q = b[pos];
            pos += 1;
            let s = pos;
            while pos < b.len() && b[pos] != q {
                pos += 1;
            }
            let val = block[s..pos].trim();
            if !val.is_empty() && !val.contains("${") {
                out.insert(full_key, val.to_string());
            }
            pos = (pos + 1).min(b.len());
        } else {
            while pos < b.len() && b[pos] != b',' && b[pos] != b'\n' {
                pos += 1;
            }
        }
    }
}

/// Standardized `potto plugin` JSON stdin/stdout protocol runner (`--plugin-run`).
fn run_plugin_protocol() {
    let mut input = String::new();
    let _ = std::io::stdin().read_to_string(&mut input);
    let app_dir = extract_json_str(&input, "app_dir").unwrap_or_else(|| ".".into());
    let entry = extract_json_str(&input, "entry").map(PathBuf::from);
    let out = extract_json_str(&input, "out").map(PathBuf::from);
    let rewrite_entry = !input.contains("\"rewrite_entry\":false") && !input.contains("\"rewrite_entry\": false");

    let args = CliArgs {
        app_dir: PathBuf::from(app_dir),
        entry,
        out,
        rewrite_entry,
        watch: false,
        json: true,
    };
    match compile_once(&args) {
        Ok(s) => {
            println!(
                "{{\"ok\":true,\"plugin\":\"tailwind\",\"hook\":\"precompile\",\"duration_ms\":{},\"generated_files\":[{}],\"rules_generated\":{},\"diagnostics\":[]}}",
                s.duration_ms,
                json_escape(&s.output.to_string_lossy()),
                s.rules_generated
            );
        }
        Err(e) => {
            println!(
                "{{\"ok\":false,\"plugin\":\"tailwind\",\"hook\":\"precompile\",\"error\":{},\"generated_files\":[],\"diagnostics\":[]}}",
                json_escape(&e)
            );
            process::exit(1);
        }
    }
}

fn extract_json_str(json: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\"");
    let idx = json.find(&pat)?;
    let rest = json[idx + pat.len()..].trim_start().strip_prefix(':')?.trim_start();
    let after_q = rest.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = after_q.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => {
                if let Some(esc) = chars.next() {
                    match esc {
                        'n' => out.push('\n'),
                        't' => out.push('\t'),
                        'r' => out.push('\r'),
                        other => out.push(other),
                    }
                }
            }
            other => out.push(other),
        }
    }
    None
}

fn parse_tailwind_config_screens(js: &str, screens: &mut BTreeMap<String, String>) {
    let bytes = js.as_bytes();
    let Some(idx) = js.find("screens") else {
        return;
    };
    let rest = &js[idx + "screens".len()..];
    let Some(open_rel) = rest.find('{') else {
        return;
    };
    let body_start = idx + "screens".len() + open_rel + 1;
    let Some(close) = find_matching_brace(bytes, body_start) else {
        return;
    };
    let block = &js[body_start..close];
    let mut pos = 0usize;
    let b = block.as_bytes();
    while pos < b.len() {
        // Find key (quoted or bare identifier) followed by `:`
        while pos < b.len() && (b[pos].is_ascii_whitespace() || b[pos] == b',') {
            pos += 1;
        }
        if pos >= b.len() {
            break;
        }
        let key = if b[pos] == b'\'' || b[pos] == b'"' {
            let q = b[pos];
            pos += 1;
            let s = pos;
            while pos < b.len() && b[pos] != q {
                pos += 1;
            }
            let k = block[s..pos].trim().to_string();
            pos = (pos + 1).min(b.len());
            k
        } else {
            let s = pos;
            while pos < b.len() && (b[pos].is_ascii_alphanumeric() || b[pos] == b'-' || b[pos] == b'_') {
                pos += 1;
            }
            block[s..pos].trim().to_string()
        };
        while pos < b.len() && b[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos >= b.len() || b[pos] != b':' {
            pos += 1;
            continue;
        }
        pos += 1;
        while pos < b.len() && b[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos >= b.len() {
            break;
        }
        if b[pos] == b'{' {
            let obj_start = pos + 1;
            let Some(obj_end) = find_matching_brace(b, obj_start) else {
                break;
            };
            let obj = &block[obj_start..obj_end];
            let min_v = extract_js_prop_str(obj, "min");
            let max_v = extract_js_prop_str(obj, "max");
            let raw_v = extract_js_prop_str(obj, "raw");
            if !key.is_empty() {
                if let Some(r) = raw_v {
                    screens.insert(key, r);
                } else {
                    match (min_v, max_v) {
                        (Some(mn), Some(mx)) => {
                            screens.insert(key, format!("(min-width: {mn}) and (max-width: {mx})"));
                        }
                        (Some(mn), None) => {
                            screens.insert(key, format!("(min-width: {mn})"));
                        }
                        (None, Some(mx)) => {
                            screens.insert(key, format!("(max-width: {mx})"));
                        }
                        (None, None) => {}
                    }
                }
            }
            pos = obj_end + 1;
        } else if b[pos] == b'\'' || b[pos] == b'"' {
            let q = b[pos];
            pos += 1;
            let s = pos;
            while pos < b.len() && b[pos] != q {
                pos += 1;
            }
            let val = block[s..pos].trim();
            if !key.is_empty() && !val.is_empty() {
                screens.insert(key, format!("(min-width: {val})"));
            }
            pos = (pos + 1).min(b.len());
        } else {
            pos += 1;
        }
    }
}

fn extract_js_prop_str(obj: &str, prop: &str) -> Option<String> {
    for pat in [format!("'{prop}'"), format!("\"{prop}\""), prop.to_string()] {
        if let Some(idx) = obj.find(&pat) {
            let after = obj[idx + pat.len()..].trim_start();
            if let Some(rhs) = after.strip_prefix(':') {
                let rhs = rhs.trim_start();
                if let Some(q) = rhs.bytes().next().filter(|&b| b == b'\'' || b == b'"') {
                    let rest = &rhs[1..];
                    if let Some(end) = rest.find(q as char) {
                        return Some(rest[..end].trim().to_string());
                    }
                }
            }
        }
    }
    None
}

fn find_matching_brace(bytes: &[u8], start_after_open: usize) -> Option<usize> {
    let mut depth = 1i32;
    let mut i = start_after_open;
    while i < bytes.len() {
        match bytes[i] {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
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
/// preserving bracket expressions (`max-h-[calc(100vh-88px)]`, `[&_svg:not([class*='size-'])]:size-4`)
/// and Tailwind v4 CSS var parentheses (`w-(--sidebar-width)`).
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
        let mut paren_depth = 0i32;
        let mut inner_quote: Option<u8> = None;
        while i < len {
            let b = bytes[i];
            if let Some(q) = inner_quote {
                if b == b'\n' || b == b'\r' || b == b' ' || b == b'\t' {
                    break;
                }
                i += 1;
                if b == q {
                    inner_quote = None;
                }
                continue;
            }
            if b == b'[' {
                bracket_depth += 1;
                i += 1;
            } else if b == b']' && bracket_depth > 0 {
                bracket_depth -= 1;
                i += 1;
            } else if bracket_depth > 0 {
                if b == b' ' || b == b'\t' || b == b'\n' || b == b'\r' || b == b'`' {
                    break;
                }
                if b == b'\'' || b == b'"' {
                    // Allow balanced quotes inside arbitrary variants like `[&_svg:not([class*='size-'])]:size-4`
                    let mut look = i + 1;
                    let mut paired = false;
                    while look < len {
                        let lb = bytes[look];
                        if lb == b' ' || lb == b'\t' || lb == b'\n' || lb == b'\r' {
                            break;
                        }
                        if lb == b {
                            paired = true;
                            break;
                        }
                        look += 1;
                    }
                    if paired {
                        inner_quote = Some(b);
                        i += 1;
                    } else {
                        break;
                    }
                } else {
                    i += 1;
                }
            } else if paren_depth > 0 {
                if b == b')' {
                    paren_depth -= 1;
                    i += 1;
                } else if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_') {
                    i += 1;
                } else {
                    break;
                }
            } else if b == b'(' && i > start && bytes[i - 1] == b'-' && bytes.get(i + 1) == Some(&b'-') {
                paren_depth += 1;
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
        if bracket_depth == 0 && paren_depth == 0 && inner_quote.is_none() {
            let tok = &source[start..i];
            // Strip leading/trailing punctuation not part of Tailwind tokens (keep trailing `)` for `-(--var)`)
            let cleaned = if tok.contains("-(--") && tok.ends_with(')') {
                tok.trim_matches(|c| matches!(c, '.' | ',' | ';' | ':'))
            } else {
                tok.trim_matches(|c| matches!(c, '.' | ',' | ';' | ':' | '(' | ')'))
            };
            if !cleaned.is_empty() && cleaned.len() <= 200 && !cleaned.contains("://") {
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
    use tailwind::rules::compile_class;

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
    fn compiles_shadcn_v4_theme_tokens_logical_props_rings_gradients_and_custom_screens() {
        let mut theme = ThemeContext::default();
        parse_at_theme_blocks(
            r#"
            @theme inline {
              --font-inter: 'Inter', 'sans-serif';
              --radius-lg: var(--radius);
              --color-background: var(--background);
              --color-primary: var(--primary);
              --color-ring: var(--ring);
              --color-sidebar: var(--sidebar);
            }
            "#,
            &mut theme,
        );
        parse_tailwind_config_screens(
            r#"export default { theme: { screens: { 'md': {'max': '820px'}, 'xl': {'min': '1024px'} } } }"#,
            &mut theme.screens,
        );

        let cases = [
            ("bg-background", "background-color: var(--background);"),
            ("bg-primary/90", "background-color: color-mix(in srgb, var(--primary) 90%, transparent);"),
            ("focus-visible:ring-[3px]", "0 0 0 3px var(--tw-ring-color, currentColor)"),
            ("focus-visible:ring-ring/50", "--tw-ring-color: color-mix(in srgb, var(--ring) 50%, transparent);"),
            ("w-(--sidebar-width)", "width: var(--sidebar-width);"),
            ("h-[calc(100svh---spacing(16))]", "height: calc(100svh - 4rem);"),
            ("ps-4", "padding-inline-start: 1rem;"),
            ("pe-2", "padding-inline-end: 0.5rem;"),
            ("ms-auto", "margin-inline-start: auto;"),
            ("inset-e-0", "inset-inline-end: 0px;"),
            ("border-s", "border-inline-start-width: 1px;"),
            ("rounded-lg", "border-radius: var(--radius);"),
            ("font-inter", "font-family: 'Inter', 'sans-serif';"),
            ("bg-linear-to-r", "background-image: linear-gradient(to right, var(--tw-gradient-stops));"),
            ("from-primary", "--tw-gradient-from: var(--primary);"),
            ("bg-clip-text", "background-clip: text;"),
            ("outline-hidden", "outline: 2px solid transparent;"),
            ("field-sizing-content", "field-sizing: content;"),
            ("flex-shrink-0", "flex-shrink: 0;"),
            ("flex-1/3", "flex: 0 0 33.3333%;"),
            ("animate-in", "animation-name: tw-enter;"),
            ("fade-in-0", "--tw-enter-opacity: 0;"),
            ("zoom-in-95", "--tw-enter-scale: 0.95;"),
            ("has-data-[slot=card-action]:grid-cols-2", ":has([data-slot=card-action])"),
            ("aria-invalid:border-primary", "[aria-invalid=\"true\"]"),
            ("@container/main", "container-type: inline-size; container-name: main;"),
            ("@xl/main:grid-cols-2", "@container main (min-width: 36rem)"),
            ("md:hidden", "@media (max-width: 820px)"),
            ("xl:flex", "@media (min-width: 1024px)"),
            ("[&_svg:not([class*='size-'])]:size-4", "svg:not([class*='size-'])"),
        ];
        for (cls, expected_substr) in cases {
            let compiled = compile_class_with_theme(cls, &theme)
                .unwrap_or_else(|| panic!("failed to compile `{cls}`"));
            assert!(
                compiled.css.contains(expected_substr),
                "for `{cls}` expected `{expected_substr}`, got: {}",
                compiled.css
            );
        }
    }

    #[test]
    fn extracts_bracketed_tokens_var_parens_and_nested_quotes_from_jsx() {
        let jsx = r#"<div className={`fixed w-(--sidebar-width) [&_svg:not([class*='size-'])]:size-4 max-h-[calc(100vh-88px)] group-hover/ws:opacity-100 ${ok ? "bg-[var(--bg-elevated)]" : "-mt-1"}`} />"#;
        let mut toks = BTreeSet::new();
        extract_candidate_tokens(jsx, &mut toks);
        assert!(toks.contains("fixed"));
        assert!(toks.contains("w-(--sidebar-width)"));
        assert!(toks.contains("[&_svg:not([class*='size-'])]:size-4"));
        assert!(toks.contains("max-h-[calc(100vh-88px)]"));
        assert!(toks.contains("group-hover/ws:opacity-100"));
        assert!(toks.contains("bg-[var(--bg-elevated)]"));
        assert!(toks.contains("-mt-1"));
    }

    #[test]
    fn preserves_commented_tailwind_handles_multiline_custom_variant_skips_wildcards_and_reads_config_colors() {
        let mut theme = ThemeContext::default();
        parse_at_theme_blocks(
            r#"@theme inline { --color-*: initial; --shadow-*: initial; --color-brand: #ff6600; }"#,
            &mut theme,
        );
        assert!(theme.root_vars.iter().all(|(k, _)| !k.contains('*')));
        assert_eq!(theme.colors.get("brand").map(String::as_str), Some("#ff6600"));

        parse_tailwind_config_colors(
            r#"export default { theme: { extend: { colors: { 'chatbox-background-primary': 'var(--cb-bg)', chatbox: { tint: { tertiary: '#888' } } } } } }"#,
            &mut theme.colors,
        );
        assert_eq!(theme.colors.get("chatbox-background-primary").map(String::as_str), Some("var(--cb-bg)"));
        assert_eq!(theme.colors.get("chatbox-tint-tertiary").map(String::as_str), Some("#888"));

        // Ensure commented `@tailwind` block is NOT rewritten and `*/` is NEVER swallowed!
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("potto-tw-comment-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        let css_path = dir.join("index.css");
        let original = "/* @tailwind base;\n@tailwind components;\n@tailwind utilities; */\n@import \"tailwindcss\";\n@custom-variant opaque {\n  @media (forced-colors: active) {\n    @slot;\n  }\n}\nhtml { height: 100%; }\n";
        fs::write(&css_path, original).unwrap();
        let changed = rewrite_css_entry_directives(&css_path, &dir.join("tailwind.generated.css"), &theme).unwrap();
        assert!(changed);
        let rewritten = fs::read_to_string(&css_path).unwrap();
        assert!(rewritten.contains("/* @tailwind base;\n@tailwind components;\n@tailwind utilities; */"), "comment was corrupted: {rewritten}");
        assert!(rewritten.contains("@import \"./tailwind.generated.css\";"), "got: {rewritten}");
        assert!(rewritten.contains("html { height: 100%; }"), "got: {rewritten}");
        // Brace balance check after stripping comments
        let mut in_c = false;
        let mut opens = 0usize;
        let mut closes = 0usize;
        for l in rewritten.lines() {
            let clean = strip_css_comment_from_line(l, &mut in_c);
            opens += clean.matches('{').count();
            closes += clean.matches('}').count();
        }
        assert_eq!(opens, closes, "unbalanced braces in rewritten CSS: {rewritten}");
        let _ = fs::remove_dir_all(&dir);
    }
}
