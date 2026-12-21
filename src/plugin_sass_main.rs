//! `potto-plugin-sass`: zero-Node pure-Rust Dart Sass (`.scss` / `.sass` -> `.css`)
//! companion precompiler plugin for Potto.
//!
//! Speaks the standard Potto plugin protocol (`--plugin-manifest` / `--plugin-run`),
//! plus standalone CLI (`potto-plugin-sass [app_dir] [--expanded] [--json]`).
//! Powered by `grass` (pure-Rust Dart Sass implementation) behind an optional Cargo
//! feature (`plugin-sass`) so `potto` and `potto-runtime` carry 0 bytes of Sass overhead.

use serde_json::{json, Value};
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

struct SassOptions {
    compressed: bool,
    extra_load_paths: Vec<String>,
    include_partials: bool,
}

impl Default for SassOptions {
    fn default() -> Self {
        Self {
            compressed: true,
            extra_load_paths: Vec::new(),
            include_partials: false,
        }
    }
}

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
        println!("potto-plugin-sass {VERSION}");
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

    // Standalone CLI mode: `potto-plugin-sass [app_dir] [--expanded] [--json]`
    let mut app_dir = PathBuf::from(".");
    let mut json_out = false;
    let mut opts = SassOptions::default();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => json_out = true,
            "--expanded" => opts.compressed = false,
            "--compressed" => opts.compressed = true,
            "--load-path" => {
                if let Some(p) = args.get(i + 1) {
                    opts.extra_load_paths.push(p.clone());
                    i += 1;
                }
            }
            arg if !arg.starts_with('-') => {
                app_dir = PathBuf::from(arg);
            }
            other => {
                eprintln!("potto-plugin-sass: unknown argument '{other}'");
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    match compile_project(&app_dir, &opts) {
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
                        "plugin": "sass",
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
                    "potto-plugin-sass: compiled {} file(s) ({} unchanged) in {}ms",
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
                        "plugin": "sass",
                        "hook": "precompile",
                        "error": err,
                    })
                );
            } else {
                eprintln!("potto-plugin-sass error: {err}");
            }
            ExitCode::from(1)
        }
    }
}

fn print_help() {
    println!(
        "potto-plugin-sass {VERSION} — zero-Node Dart Sass precompiler plugin for Potto\n\
         \n\
         USAGE:\n\
           potto-plugin-sass [app_dir] [--expanded] [--load-path <dir>] [--json]\n\
           potto-plugin-sass --plugin-manifest\n\
           potto-plugin-sass --plugin-run < input.json\n"
    );
}

fn plugin_manifest_json() -> String {
    json!({
        "schema": 1,
        "name": "sass",
        "version": VERSION,
        "format": "native",
        "hooks": ["precompile"],
        "extensions": [".scss", ".sass"],
        "description": "Zero-Node pure-Rust Dart Sass (.scss / .sass -> .css) precompiler powered by grass"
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
                "plugin": "sass",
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
                    "plugin": "sass",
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
    let cfg = req.get("config");

    let mut opts = SassOptions::default();
    if let Some(style) = cfg.and_then(|c| c.get("style")).and_then(|v| v.as_str()) {
        if style.eq_ignore_ascii_case("expanded") {
            opts.compressed = false;
        }
    }
    if let Some(arr) = cfg
        .and_then(|c| c.get("load_paths"))
        .and_then(|v| v.as_array())
    {
        for item in arr {
            if let Some(s) = item.as_str() {
                opts.extra_load_paths.push(s.to_string());
            }
        }
    }
    if let Some(inc) = cfg
        .and_then(|c| c.get("include_partials"))
        .and_then(|v| v.as_bool())
    {
        opts.include_partials = inc;
    }

    match compile_project(&app_dir, &opts) {
        Ok(summary) => {
            let has_errors = summary
                .diagnostics
                .iter()
                .any(|d| d.get("severity").and_then(|v| v.as_str()) == Some("error"));
            println!(
                "{}",
                json!({
                    "ok": !has_errors,
                    "plugin": "sass",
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
                    "plugin": "sass",
                    "hook": hook,
                    "error": err,
                })
            );
            ExitCode::from(1)
        }
    }
}

/// Custom `grass::Fs` working around `grass 0.13`'s `Path::with_extension("scss")` quirk
/// where dotted basenames like `@use "../css/variables.module" as *;` lose `.module` unless
/// `.scss` / `.sass` is appended explicitly when the sibling file exists on disk.
#[derive(Debug)]
struct ModuleAwareFs {
    load_paths: Vec<PathBuf>,
}

impl grass::Fs for ModuleAwareFs {
    fn is_dir(&self, path: &Path) -> bool {
        path.is_dir()
    }

    fn is_file(&self, path: &Path) -> bool {
        path.is_file()
    }

    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        let bytes = fs::read(path)?;
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if ext == "scss" || ext == "sass" {
            if let Ok(text) = std::str::from_utf8(&bytes) {
                let rewritten = resolve_dotted_sass_imports(text, path, &self.load_paths);
                return Ok(rewritten.into_bytes());
            }
        }
        Ok(bytes)
    }

    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        fs::canonicalize(path)
    }
}

fn resolve_dotted_sass_imports(src: &str, file_path: &Path, load_paths: &[PathBuf]) -> String {
    if !src.contains("@use") && !src.contains("@forward") && !src.contains("@import") {
        return src.to_string();
    }
    let parent = file_path.parent().unwrap_or_else(|| Path::new("."));
    let mut out = String::with_capacity(src.len() + 32);
    for line in src.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if trimmed.starts_with("@use ")
            || trimmed.starts_with("@forward ")
            || trimmed.starts_with("@import ")
        {
            out.push_str(&rewrite_sass_directive_line(line, parent, load_paths));
        } else {
            out.push_str(line);
        }
    }
    out
}

fn rewrite_sass_directive_line(line: &str, parent: &Path, load_paths: &[PathBuf]) -> String {
    let bytes = line.as_bytes();
    let Some(q_idx) = bytes.iter().position(|&b| b == b'"' || b == b'\'') else {
        return line.to_string();
    };
    let quote = bytes[q_idx] as char;
    let rest = &line[q_idx + 1..];
    let Some(end_rel) = rest.find(quote) else {
        return line.to_string();
    };
    let spec = &rest[..end_rel];
    let lower = spec.to_ascii_lowercase();
    if spec.is_empty()
        || lower.starts_with("sass:")
        || lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.ends_with(".scss")
        || lower.ends_with(".sass")
        || lower.ends_with(".css")
    {
        return line.to_string();
    }
    // Only needed when filename stem contains a `.` (e.g. `variables.module`, `theme.dark`)
    let fname = spec.rsplit('/').next().unwrap_or(spec);
    if !fname.contains('.') {
        return line.to_string();
    }
    let mut bases: Vec<&Path> = vec![parent];
    for lp in load_paths {
        bases.push(lp.as_path());
    }
    for base in bases {
        for ext in [".scss", ".sass"] {
            let direct = base.join(format!("{spec}{ext}"));
            if direct.is_file() {
                return format!(
                    "{}{}{}{}",
                    &line[..q_idx + 1],
                    spec,
                    ext,
                    &rest[end_rel..]
                );
            }
            if let Some((dir_part, leaf)) = spec.rsplit_once('/') {
                let partial = base.join(format!("{dir_part}/_{leaf}{ext}"));
                if partial.is_file() {
                    return format!(
                        "{}{dir_part}/_{leaf}{ext}{}",
                        &line[..q_idx + 1],
                        &rest[end_rel..]
                    );
                }
            } else {
                let partial = base.join(format!("_{spec}{ext}"));
                if partial.is_file() {
                    return format!(
                        "{}_{spec}{ext}{}",
                        &line[..q_idx + 1],
                        &rest[end_rel..]
                    );
                }
            }
        }
    }
    line.to_string()
}

fn compile_project(app_dir: &Path, opts: &SassOptions) -> Result<CompileSummary, String> {
    let start = Instant::now();
    let root = app_dir
        .canonicalize()
        .unwrap_or_else(|_| app_dir.to_path_buf());
    if !root.is_dir() {
        return Err(format!("app directory does not exist: {}", root.display()));
    }

    let mut sources = Vec::new();
    collect_sass_files(&root, opts.include_partials, &mut sources);
    sources.sort();

    let mut common_load_paths: Vec<PathBuf> = vec![root.clone()];
    for sub in ["src", "src/styles", "src/css", "styles", "css", ".potto/pkg"] {
        let p = root.join(sub);
        if p.is_dir() {
            common_load_paths.push(p);
        }
    }
    for extra in &opts.extra_load_paths {
        let p = Path::new(extra);
        let resolved = if p.is_absolute() {
            p.to_path_buf()
        } else {
            root.join(p)
        };
        if resolved.is_dir() {
            common_load_paths.push(resolved);
        }
    }

    let mut generated_files = Vec::new();
    let mut compiled_count = 0usize;
    let mut skipped_unchanged = 0usize;
    let mut diagnostics = Vec::new();
    let custom_fs = ModuleAwareFs {
        load_paths: common_load_paths.clone(),
    };

    for src_path in &sources {
        let rel_src = src_path
            .strip_prefix(&root)
            .unwrap_or(src_path)
            .to_string_lossy()
            .replace('\\', "/");

        let mut grass_opts = grass::Options::default()
            .fs(&custom_fs)
            .style(if opts.compressed {
                grass::OutputStyle::Compressed
            } else {
                grass::OutputStyle::Expanded
            });
        if let Some(parent) = src_path.parent() {
            grass_opts = grass_opts.load_path(parent);
        }
        for lp in &common_load_paths {
            grass_opts = grass_opts.load_path(lp);
        }

        match grass::from_path(src_path, &grass_opts) {
            Ok(css) => {
                let out_path = src_path.with_extension("css");
                let rel_out = out_path
                    .strip_prefix(&root)
                    .unwrap_or(&out_path)
                    .to_string_lossy()
                    .replace('\\', "/");

                // Only rewrite disk file when content changed so mtimes/watchers stay calm
                let unchanged = fs::read_to_string(&out_path)
                    .map(|prev| prev == css)
                    .unwrap_or(false);
                if unchanged {
                    skipped_unchanged += 1;
                } else if let Err(err) = fs::write(&out_path, css.as_bytes()) {
                    diagnostics.push(json!({
                        "severity": "error",
                        "file": rel_src,
                        "message": format!("failed to write {}: {err}", rel_out),
                    }));
                    continue;
                } else {
                    compiled_count += 1;
                }
                generated_files.push(rel_out);
            }
            Err(err) => {
                diagnostics.push(json!({
                    "severity": "error",
                    "file": rel_src,
                    "message": err.to_string(),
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

fn collect_sass_files(dir: &Path, include_partials: bool, out: &mut Vec<PathBuf>) {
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
            collect_sass_files(&path, include_partials, out);
            continue;
        }
        if !path.is_file() {
            continue;
        }
        let lower = name.to_ascii_lowercase();
        if !(lower.ends_with(".scss") || lower.ends_with(".sass")) {
            continue;
        }
        // Standard Sass convention: `_partial.scss` is imported via `@use`/`@import`, not compiled standalone
        if !include_partials && name.starts_with('_') {
            continue;
        }
        // Skip test/story fixtures
        if lower.contains(".test.") || lower.contains(".spec.") || lower.contains(".stories.") {
            continue;
        }
        out.push(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn compiles_dart_sass_with_modules_mixins_partials_and_at_root() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("potto-plugin-sass-{nanos}"));
        fs::create_dir_all(dir.join("src/styles")).unwrap();

        fs::write(
            dir.join("src/styles/_tokens.scss"),
            "$brand: #3b82f6;\n@mixin pill($bg) { background: $bg; border-radius: 999px; }\n",
        )
        .unwrap();
        fs::write(
            dir.join("src/styles/app.scss"),
            r#"@use "sass:color";
@use "tokens";

.toolbar {
  @include tokens.pill(color.adjust(tokens.$brand, $lightness: -8%));
  &__btn {
    padding: 4px 10px;
    @at-root .dark #{&} {
      color: #fff;
    }
  }
}
"#,
        )
        .unwrap();

        let summary = compile_project(&dir, &SassOptions::default()).unwrap();
        assert!(
            summary.diagnostics.is_empty(),
            "unexpected sass diagnostics: {:?}",
            summary.diagnostics
        );
        assert_eq!(summary.compiled_count, 1);
        assert_eq!(summary.generated_files, vec!["src/styles/app.css"]);
        // Partial `_tokens.scss` MUST NOT produce `_tokens.css`
        assert!(!dir.join("src/styles/_tokens.css").exists());

        let css = fs::read_to_string(dir.join("src/styles/app.css")).unwrap();
        assert!(css.contains(".toolbar{") && css.contains("border-radius:999px"), "{css}");
        assert!(css.contains(".dark .toolbar__btn{color:#fff}"), "{css}");

        // Second run with unchanged inputs skips disk writes cleanly
        let summary2 = compile_project(&dir, &SassOptions::default()).unwrap();
        assert_eq!(summary2.compiled_count, 0);
        assert_eq!(summary2.skipped_unchanged, 1);

        let _ = fs::remove_dir_all(&dir);
    }
}
