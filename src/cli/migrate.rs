use crate::core::deps;
use crate::core::manifest::AppManifest;
use crate::core::transpiler::{self, TranspileConfig};
use anyhow::{bail, Context, Result};
use oxc_allocator::Allocator;
use oxc_ast::ast::{Expression, ImportDeclarationSpecifier, Statement};
use oxc_ast_visit::Visit;
use oxc_parser::Parser;
use oxc_span::SourceType;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::Instant;

const COPY_SKIP_DIRS: &[&str] = &[
    "node_modules",
    ".git",
    ".potto",
    "dist",
    "build",
    ".vite",
    "coverage",
    ".next",
    ".nuxt",
    ".turbo",
    "screenshots",
];

const COPY_SKIP_FILES: &[&str] = &[
    ".DS_Store",
    "package.json",
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "bun.lock",
    "bun.lockb",
    "tsconfig.json",
    "tsconfig.app.json",
    "tsconfig.node.json",
    "vite.config.ts",
    "vite.config.js",
    "vite.config.mjs",
    "vite.config.mts",
    "vitest.config.ts",
    "vitest.config.js",
    "postcss.config.js",
    "postcss.config.cjs",
    "postcss.config.mjs",
    "tailwind.config.js",
    "tailwind.config.ts",
    "tailwind.config.cjs",
    "eslint.config.js",
    "eslint.config.mjs",
    ".eslintrc",
    ".eslintrc.js",
    ".eslintrc.cjs",
    ".eslintrc.json",
    ".prettierrc",
    ".prettierrc.json",
    "vite-env.d.ts",
];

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

#[derive(Debug, Clone)]
pub struct MigrateOptions {
    pub src_dir: PathBuf,
    pub out_dir: Option<PathBuf>,
    pub dry_run: bool,
    pub no_sync: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct MigrateTodo {
    pub severity: &'static str, // "error" | "warn" | "info"
    pub kind: &'static str,
    pub file: String,
    pub line: usize,
    pub message: String,
    pub hint: String,
}

#[derive(Debug, Clone, Default, Serialize)]
struct AutoTransformStats {
    aliases_rewritten: usize,
    json_imports_converted: usize,
    asset_url_imports_rewritten: usize,
    import_meta_env_rewritten: usize,
    public_files_hoisted: usize,
    env_vars_captured: usize,
}

pub fn run_migrate(opts: MigrateOptions) -> Result<Value> {
    let started = Instant::now();
    let src_dir = opts
        .src_dir
        .canonicalize()
        .with_context(|| format!("source directory not found: {}", opts.src_dir.display()))?;
    let pkg_path = src_dir.join("package.json");
    if !pkg_path.is_file() {
        bail!(
            "No package.json found in {}. `potto migrate` expects a Node.js / Vite project.",
            src_dir.display()
        );
    }

    let pkg_raw = fs::read_to_string(&pkg_path).context("failed to read package.json")?;
    let pkg: Value = serde_json::from_str(&pkg_raw).context("invalid JSON in package.json")?;

    let mut todos: Vec<MigrateTodo> = Vec::new();
    let mut stats = AutoTransformStats::default();

    // 1. Parse package.json metadata & classify dependencies
    let raw_name = pkg
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            src_dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("potto-app")
        });
    let app_name = extract_html_title(&src_dir).unwrap_or_else(|| humanize_name(raw_name));
    let app_id = format!("dev.potto.{}", sanitize_id_segment(raw_name));
    let app_version = pkg
        .get("version")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("0.1.0")
        .to_string();

    let (deps_map, dropped_dev, pkg_todos) = classify_package_deps(&pkg);
    todos.extend(pkg_todos);

    let jsx_source = if deps_map.contains_key("preact") {
        Some("preact".to_string())
    } else if deps_map.contains_key("react") {
        Some("react".to_string())
    } else {
        None
    };

    // 2. Discover path aliases from tsconfig*.json + vite.config.*
    let aliases = discover_aliases(&src_dir, &mut todos);

    // 3. Read VITE_* env vars from .env*
    let vite_envs = read_vite_env_files(&src_dir);
    stats.env_vars_captured = vite_envs.len();

    // 4. Determine target working directory (copy if --out, else in-place)
    let in_place = opts.out_dir.is_none();
    let dst_dir = match &opts.out_dir {
        Some(out) => out.clone(),
        None => src_dir.clone(),
    };

    if !opts.dry_run {
        if let Some(ref out) = opts.out_dir {
            if out.exists() && fs::read_dir(out)?.next().is_some() {
                bail!(
                    "output directory {} already exists and is not empty; choose a fresh --out path",
                    out.display()
                );
            }
            fs::create_dir_all(out)?;
            copy_project_tree(&src_dir, &src_dir, out)?;
        } else {
            // In-place safety backup of package.json and index.html
            let backup = dst_dir.join(".potto/migrate-backup");
            fs::create_dir_all(&backup)?;
            let _ = fs::copy(&pkg_path, backup.join("package.json"));
            if dst_dir.join("index.html").is_file() {
                let _ = fs::copy(dst_dir.join("index.html"), backup.join("index.html"));
            }
        }
    }

    // 5. Hoist `public/` files into app root
    let public_dir = src_dir.join("public");
    if public_dir.is_dir() {
        let mut hoisted = 0usize;
        hoist_public_files(&public_dir, &public_dir, &dst_dir, opts.dry_run, &mut hoisted)?;
        stats.public_files_hoisted = hoisted;
        if !opts.dry_run && !in_place {
            let dst_public = dst_dir.join("public");
            if dst_public.is_dir() {
                let _ = fs::remove_dir_all(&dst_public);
            }
        }
    }

    // 6. Audit & transform all source files via oxc_parser
    let scan_root = if opts.dry_run { &src_dir } else { &dst_dir };
    let mut script_files = Vec::new();
    let mut css_files = Vec::new();
    collect_source_files(scan_root, scan_root, &mut script_files, &mut css_files)?;
    script_files.sort();
    css_files.sort();

    let mut generated_json_mods = BTreeSet::new();
    let mut uses_env_shim = !vite_envs.is_empty();

    for rel in &script_files {
        let full = scan_root.join(rel);
        let raw = fs::read_to_string(&full)?;
        let outcome = analyze_and_transform_script(
            scan_root,
            Path::new(rel),
            &raw,
            &aliases,
            opts.dry_run,
            &mut generated_json_mods,
            &mut stats,
            &mut todos,
        )?;
        if outcome.used_env {
            uses_env_shim = true;
        }
        if !opts.dry_run && outcome.changed {
            fs::write(&full, outcome.code)?;
        }
    }

    for rel in &css_files {
        let full = scan_root.join(rel);
        if let Ok(raw) = fs::read_to_string(&full) {
            audit_css_file(rel, &raw, &mut todos);
        }
    }

    // 7. Determine HTML/JS entry, inject __potto_env__.ts if needed, normalize index.html
    let entry_file = detect_entry_file(scan_root);
    let entry_script_rel = detect_entry_script_rel(scan_root, &entry_file);

    if uses_env_shim && !opts.dry_run {
        let env_rel = if scan_root.join("src").is_dir() {
            "src/__potto_env__.ts"
        } else {
            "__potto_env__.ts"
        };
        write_potto_env_module(&dst_dir.join(env_rel), &vite_envs)?;
        if let Some(ref entry_script) = entry_script_rel {
            let entry_full = dst_dir.join(entry_script);
            if entry_full.is_file() {
                let raw = fs::read_to_string(&entry_full)?;
                let rel_import = relative_specifier(Path::new(entry_script), Path::new(env_rel));
                if !raw.contains("__potto_env__.ts") {
                    let injected = format!("import \"{rel_import}\";\n{raw}");
                    fs::write(&entry_full, injected)?;
                }
            }
        }
    }

    if entry_file == "index.html" && !opts.dry_run {
        let idx_path = dst_dir.join("index.html");
        if idx_path.is_file() {
            let raw = fs::read_to_string(&idx_path)?;
            let normalized = normalize_index_html(&raw);
            if normalized != raw {
                fs::write(&idx_path, normalized)?;
            }
        }
    }

    // 8. Detect icon & generate app.toml
    let detected_icon = detect_icon_file(scan_root, &mut todos);
    let app_toml_str = render_app_toml(
        &app_id,
        &app_name,
        &app_version,
        &entry_file,
        detected_icon.as_deref(),
        jsx_source.as_deref(),
        &deps_map,
    );

    if !opts.dry_run {
        fs::write(dst_dir.join("app.toml"), &app_toml_str)?;
    }

    // 9. Optional automatic `potto sync` + `potto check`
    let mut sync_report: Value = Value::Null;
    let mut sync_error: Option<String> = None;
    let mut syntax_diagnostics: Value = json!([]);

    if !opts.dry_run && !opts.no_sync {
        match AppManifest::load_from_dir(&dst_dir) {
            Ok(manifest) => {
                match deps::ensure_synced(&dst_dir, &manifest, false) {
                    Ok((_, report)) => sync_report = json!(report),
                    Err(e) => sync_error = Some(e.to_string()),
                }
                let cfg = TranspileConfig {
                    jsx_import_source: manifest.effective_jsx_import_source(),
                    app_dir: Some(dst_dir.clone()),
                };
                if let Ok(diags) = transpiler::check_app_scripts(&dst_dir, &cfg) {
                    syntax_diagnostics = json!(diags);
                }
            }
            Err(e) => sync_error = Some(e.to_string()),
        }
    }

    let blocking_todos = todos.iter().filter(|t| t.severity == "error").count();
    let warning_todos = todos.iter().filter(|t| t.severity == "warn").count();

    let cleanup_candidates: Vec<&str> = if in_place {
        vec![
            "node_modules/",
            "package.json",
            "package-lock.json",
            "vite.config.ts",
            "tsconfig.json",
        ]
    } else {
        vec![]
    };

    Ok(json!({
        "ok": sync_error.is_none(),
        "dry_run": opts.dry_run,
        "in_place": in_place,
        "source_dir": src_dir.to_string_lossy(),
        "output_dir": dst_dir.to_string_lossy(),
        "duration_ms": started.elapsed().as_millis(),
        "app": {
            "id": app_id,
            "name": app_name,
            "version": app_version,
            "entry": entry_file,
            "icon": detected_icon,
            "jsx_import_source": jsx_source,
        },
        "migrated_deps": deps_map,
        "dropped_dev_deps": dropped_dev,
        "aliases_detected": aliases,
        "env_shim_generated": uses_env_shim,
        "transforms": stats,
        "todos": todos,
        "todo_counts": {
            "error": blocking_todos,
            "warn": warning_todos,
            "total": todos.len(),
        },
        "sync": sync_report,
        "sync_error": sync_error,
        "syntax_diagnostics": syntax_diagnostics,
        "cleanup_candidates": cleanup_candidates,
        "next_steps": if todos.is_empty() && sync_error.is_none() {
            vec![
                "Run `potto eval <dir> --headless --json` and `potto inspect <dir> --screenshot shot.png --json` to verify runtime rendering.",
                "Run `potto pack <dir> --target macos -o dist --json` and `potto pack <dir> --target web -o dist --json`.",
            ]
        } else {
            vec![
                "Resolve each item in `todos` (and any `syntax_diagnostics`) using the `potto-migrate` skill runbook.",
                "Run `potto sync <dir> --json` and `potto check <dir> --json`.",
                "Run `potto eval <dir> --headless --json`, `potto inspect`, and `potto act` to verify zero runtime/layout errors.",
                "Run `potto pack <dir> --target macos|web|windows`.",
            ]
        }
    }))
}

fn classify_package_deps(pkg: &Value) -> (BTreeMap<String, String>, Vec<String>, Vec<MigrateTodo>) {
    let mut deps_map = BTreeMap::new();
    let mut dropped = Vec::new();
    let mut todos = Vec::new();

    if let Some(dev_obj) = pkg.get("devDependencies").and_then(Value::as_object) {
        for (name, _) in dev_obj {
            dropped.push(name.clone());
            check_special_package(name, true, &mut todos);
        }
    }

    if let Some(dep_obj) = pkg.get("dependencies").and_then(Value::as_object) {
        for (name, ver_val) in dep_obj {
            if is_build_or_dev_only_pkg(name) {
                dropped.push(name.clone());
                check_special_package(name, true, &mut todos);
                continue;
            }
            if is_incompatible_node_pkg(name) {
                dropped.push(name.clone());
                check_special_package(name, false, &mut todos);
                continue;
            }
            check_special_package(name, false, &mut todos);
            let raw_ver = ver_val.as_str().unwrap_or("latest");
            deps_map.insert(name.clone(), normalize_semver(raw_ver));
        }
    }

    dropped.sort();
    dropped.dedup();
    (deps_map, dropped, todos)
}

fn is_build_or_dev_only_pkg(name: &str) -> bool {
    matches!(
        name,
        "vite"
            | "typescript"
            | "eslint"
            | "prettier"
            | "tailwindcss"
            | "postcss"
            | "autoprefixer"
            | "sass"
            | "sass-embedded"
            | "less"
            | "stylus"
            | "vitest"
            | "jest"
            | "esbuild"
            | "rollup"
            | "webpack"
            | "webpack-cli"
            | "terser"
            | "dotenv"
            | "cross-env"
            | "rimraf"
            | "concurrently"
            | "nodemon"
            | "ts-node"
            | "tsx"
            | "globals"
            | "typescript-eslint"
            | "tw-animate-css"
    ) || name.starts_with("@vitejs/")
        || name.starts_with("@types/")
        || name.starts_with("@eslint/")
        || name.starts_with("eslint-")
        || name.starts_with("@tailwindcss/")
        || name.starts_with("@testing-library/")
        || name.starts_with("@babel/")
        || name.starts_with("vite-plugin-")
}

fn is_incompatible_node_pkg(name: &str) -> bool {
    matches!(
        name,
        "better-sqlite3"
            | "sqlite3"
            | "electron"
            | "electron-builder"
            | "sharp"
            | "canvas"
            | "node-pty"
            | "bcrypt"
            | "argon2"
            | "fs-extra"
            | "chokidar"
            | "express"
            | "fastify"
            | "koa"
            | "next"
            | "nuxt"
    ) || name.starts_with("@tauri-apps/")
}

fn check_special_package(name: &str, _is_dev: bool, todos: &mut Vec<MigrateTodo>) {
    match name {
        "tailwindcss" | "@tailwindcss/vite" => todos.push(MigrateTodo {
            severity: "warn",
            kind: "TAILWIND_BUILD_PLUGIN",
            file: "package.json".into(),
            line: 1,
            message: format!("'{name}' requires a Node.js build pipeline and was not added to [deps]."),
            hint: "Replace Tailwind utility classes / `@tailwind` directives with self-contained native CSS (or compile once into a static stylesheet) so the app runs offline with zero Node.js.".into(),
        }),
        "sass" | "sass-embedded" | "less" | "stylus" => todos.push(MigrateTodo {
            severity: "warn",
            kind: "CSS_PREPROCESSOR",
            file: "package.json".into(),
            line: 1,
            message: format!("CSS preprocessor '{name}' was dropped."),
            hint: "Convert .scss/.less files to native CSS (modern WKWebView and Chromium support native CSS nesting and CSS custom properties).".into(),
        }),
        "better-sqlite3" | "sqlite3" => todos.push(MigrateTodo {
            severity: "error",
            kind: "NODE_NATIVE_DB",
            file: "package.json".into(),
            line: 1,
            message: format!("Native Node addon '{name}' cannot run inside WebViews."),
            hint: "Enable `db = true` in `app.toml [permissions]` and use `import { db, env } from \"potto:sys\"` (`db.exec`/`db.query` on Desktop, `fs`/LocalStorage fallback when `env === \"web\"`).".into(),
        }),
        "electron" | "electron-builder" => todos.push(MigrateTodo {
            severity: "error",
            kind: "ELECTRON_API",
            file: "package.json".into(),
            line: 1,
            message: format!("'{name}' was dropped; potto replaces Electron natively."),
            hint: "Replace Electron IPC (`ipcRenderer`, `dialog`, `clipboard`, `fs`) with `import { fs, dialog, clipboard, win, db, net, exec } from \"potto:sys\"`.".into(),
        }),
        n if n.starts_with("@tauri-apps/") => todos.push(MigrateTodo {
            severity: "error",
            kind: "TAURI_API",
            file: "package.json".into(),
            line: 1,
            message: format!("'{name}' was dropped; replace Tauri invoke/plugin calls with `potto:sys`."),
            hint: "Import `{ fs, db, dialog, clipboard, win, net, exec, events }` from `\"potto:sys\"` and declare permissions in `app.toml`.".into(),
        }),
        "react-router-dom" | "react-router" => todos.push(MigrateTodo {
            severity: "info",
            kind: "ROUTER_MODE",
            file: "package.json".into(),
            line: 1,
            message: format!("Detected '{name}'."),
            hint: "Prefer `HashRouter` (or memory/state routing) over `BrowserRouter` so routes work reliably inside `potto://localhost` and static Web subpath hosts.".into(),
        }),
        n if is_incompatible_node_pkg(n) => todos.push(MigrateTodo {
            severity: "error",
            kind: "NODE_ONLY_DEP",
            file: "package.json".into(),
            line: 1,
            message: format!("Node-only or native C++ package '{n}' cannot run in potto's zero-Node WebView runtime."),
            hint: "Replace with Web APIs, pure ESM browser packages, or `potto:sys` capabilities (`fs`, `db`, `net`, `exec`).".into(),
        }),
        _ => {}
    }
}

fn normalize_semver(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() || s == "*" || s.eq_ignore_ascii_case("latest") || s.starts_with("workspace:") {
        return "latest".into();
    }
    let cleaned = s.trim_start_matches(|c: char| matches!(c, '^' | '~' | '>' | '<' | '=' | ' '));
    let first = cleaned.split_whitespace().next().unwrap_or(cleaned);
    if first.is_empty() {
        "latest".into()
    } else {
        first.to_string()
    }
}

fn discover_aliases(src_dir: &Path, todos: &mut Vec<MigrateTodo>) -> Vec<(String, String)> {
    let mut map: BTreeMap<String, String> = BTreeMap::new();

    for cfg_name in ["tsconfig.json", "tsconfig.app.json"] {
        let p = src_dir.join(cfg_name);
        if let Ok(raw) = fs::read_to_string(&p) {
            let stripped = strip_jsonc(&raw);
            if let Ok(val) = serde_json::from_str::<Value>(&stripped) {
                let base_url = val
                    .pointer("/compilerOptions/baseUrl")
                    .and_then(Value::as_str)
                    .unwrap_or(".")
                    .trim_start_matches("./")
                    .trim_end_matches('/');
                if let Some(paths) = val.pointer("/compilerOptions/paths").and_then(Value::as_object) {
                    for (k, v) in paths {
                        let Some(target) = v.as_array().and_then(|a| a.first()).and_then(Value::as_str) else {
                            continue;
                        };
                        let prefix = k.trim_end_matches('*');
                        let target_clean = target
                            .trim_end_matches('*')
                            .trim_start_matches("./")
                            .trim_start_matches('/');
                        let full_target = if base_url.is_empty() || base_url == "." {
                            target_clean.to_string()
                        } else {
                            format!("{base_url}/{target_clean}")
                        };
                        if !prefix.is_empty() {
                            map.insert(prefix.to_string(), full_target);
                        }
                    }
                }
            }
        }
    }

    for vite_cfg in ["vite.config.ts", "vite.config.js", "vite.config.mjs", "vite.config.mts"] {
        let p = src_dir.join(vite_cfg);
        if let Ok(raw) = fs::read_to_string(&p) {
            if raw.contains("proxy") && raw.contains("server") {
                todos.push(MigrateTodo {
                    severity: "warn",
                    kind: "VITE_PROXY",
                    file: vite_cfg.into(),
                    line: 1,
                    message: "Detected `server.proxy` configuration in Vite config.".into(),
                    hint: "potto has no Node dev proxy; use full API URLs with `[permissions].net = [\"api.example.com\"]` + `potto:sys` `net.fetch` (desktop) or CORS-enabled endpoints (web).".into(),
                });
            }
            // Fallback regex-free heuristic for `'@': path.resolve(__dirname, 'src')` or `./src`
            if !map.contains_key("@/") && (raw.contains("'@'") || raw.contains("\"@\"")) && raw.contains("src") {
                map.insert("@/".into(), "src/".into());
            }
        }
    }

    let mut list: Vec<(String, String)> = map.into_iter().collect();
    // Longest prefix first so `@components/` matches before `@/`.
    list.sort_by(|a, b| b.0.len().cmp(&a.0.len()));
    list
}

fn read_vite_env_files(src_dir: &Path) -> BTreeMap<String, String> {
    let mut vars = BTreeMap::new();
    for fname in [".env", ".env.production", ".env.local", ".env.production.local"] {
        let p = src_dir.join(fname);
        if let Ok(raw) = fs::read_to_string(&p) {
            for line in raw.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                if let Some((k, v)) = trimmed.split_once('=') {
                    let key = k.trim();
                    if key.starts_with("VITE_") {
                        let val = unquote_env_value(v.trim());
                        vars.insert(key.to_string(), val);
                    }
                }
            }
        }
    }
    vars
}

fn unquote_env_value(v: &str) -> String {
    if v.len() >= 2 && ((v.starts_with('"') && v.ends_with('"')) || (v.starts_with('\'') && v.ends_with('\''))) {
        v[1..v.len() - 1].to_string()
    } else {
        v.to_string()
    }
}

fn write_potto_env_module(dst: &Path, vite_envs: &BTreeMap<String, String>) -> Result<()> {
    let mut obj = serde_json::Map::new();
    obj.insert("MODE".into(), json!("production"));
    obj.insert("DEV".into(), json!(false));
    obj.insert("PROD".into(), json!(true));
    obj.insert("SSR".into(), json!(false));
    obj.insert("BASE_URL".into(), json!("./"));
    for (k, v) in vite_envs {
        obj.insert(k.clone(), json!(v));
    }
    let body = serde_json::to_string_pretty(&Value::Object(obj))?;
    let code = format!(
        "// Auto-generated by `potto migrate` to replace Vite's `import.meta.env`.\n\
         const __pottoEnv = Object.freeze({body});\n\
         Object.defineProperty(globalThis, \"__POTTO_ENV__\", {{ value: __pottoEnv, configurable: true }});\n\
         export default __pottoEnv;\n"
    );
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(dst, code)?;
    Ok(())
}

struct ScriptTransformOutcome {
    code: String,
    changed: bool,
    used_env: bool,
}

#[allow(clippy::too_many_arguments)]
fn analyze_and_transform_script(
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

                // Audit Vite query imports (?raw, ?url, ?inline, ?worker, ?react)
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

                // Audit Node built-ins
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

                // Audit react-router BrowserRouter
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

                // Resolve alias if matched
                let resolved_spec = apply_alias(rel_path, raw_spec, aliases);
                let alias_applied = resolved_spec.is_some();
                let eff_spec = resolved_spec.as_deref().unwrap_or(raw_spec);

                // Audit CSS Modules & SCSS/Less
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

                // Auto-transform default JSON import: `import cfg from "./cfg.json"` -> `./cfg.json.ts`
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

                // Auto-transform default static asset URL import:
                // `import logoUrl from "./assets/logo.svg";` -> `const logoUrl = new URL("./assets/logo.svg", import.meta.url).href;`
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

                // Plain alias rewrite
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

    // Visit nested expressions: `import.meta.env`, `import.meta.glob`, `process.env`, dynamic `import("@/...")`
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

    // Sort descending and skip overlapping edits defensively
    edits.sort_by(|a, b| b.0.cmp(&a.0));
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

fn audit_css_file(rel: &str, raw: &str, todos: &mut Vec<MigrateTodo>) {
    for (idx, line) in raw.lines().enumerate() {
        let t = line.trim();
        if t.starts_with("@tailwind ") || t.contains("@import \"tailwindcss\"") || t.contains("@import 'tailwindcss'") {
            todos.push(MigrateTodo {
                severity: "error",
                kind: "TAILWIND_DIRECTIVE",
                file: rel.to_string(),
                line: idx + 1,
                message: format!("Tailwind build directive `{t}` will not be processed without Node/PostCSS."),
                hint: "Replace with self-contained standard CSS rules/variables so styling renders identically offline on macOS, Windows, and static Web.".into(),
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

fn relative_specifier(from_file: &Path, to_file: &Path) -> String {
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

fn copy_project_tree(root: &Path, dir: &Path, out_root: &Path) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if path.is_dir() {
            if COPY_SKIP_DIRS.contains(&name_str.as_ref()) || (dir == root && name_str == "public") {
                continue;
            }
            copy_project_tree(root, &path, out_root)?;
        } else if path.is_file() {
            let rel = path.strip_prefix(root)?;
            if rel.components().count() == 1 && COPY_SKIP_FILES.contains(&name_str.as_ref()) {
                continue;
            }
            if name_str == ".DS_Store"
                || name_str.starts_with(".env")
                || name_str.ends_with(".d.ts")
                || name_str.ends_with(".tsbuildinfo")
            {
                continue;
            }
            let dst = out_root.join(rel);
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(&path, &dst)?;
        }
    }
    Ok(())
}

fn hoist_public_files(
    pub_root: &Path,
    dir: &Path,
    dst_root: &Path,
    dry_run: bool,
    count: &mut usize,
) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            hoist_public_files(pub_root, &path, dst_root, dry_run, count)?;
        } else if path.is_file() {
            let rel = path.strip_prefix(pub_root)?;
            let dst = dst_root.join(rel);
            if !dst.exists() {
                if !dry_run {
                    if let Some(parent) = dst.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    fs::copy(&path, &dst)?;
                }
                *count += 1;
            }
        }
    }
    Ok(())
}

fn collect_source_files(
    root: &Path,
    dir: &Path,
    scripts: &mut Vec<String>,
    css: &mut Vec<String>,
) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if path.is_dir() {
            if COPY_SKIP_DIRS.contains(&name_str.as_ref()) {
                continue;
            }
            collect_source_files(root, &path, scripts, css)?;
        } else if path.is_file() {
            let rel = path.strip_prefix(root)?.to_string_lossy().replace('\\', "/");
            if rel.ends_with(".d.ts") || COPY_SKIP_FILES.contains(&name_str.as_ref()) {
                continue;
            }
            if transpiler::is_script_path(&path) {
                scripts.push(rel);
            } else if path.extension().and_then(|e| e.to_str()).map(|e| e.eq_ignore_ascii_case("css")).unwrap_or(false) {
                css.push(rel);
            }
        }
    }
    Ok(())
}

fn detect_entry_file(root: &Path) -> String {
    if root.join("index.html").is_file() {
        return "index.html".into();
    }
    for cand in ["src/main.tsx", "src/main.ts", "src/index.tsx", "src/index.ts", "src/main.jsx", "src/main.js"] {
        if root.join(cand).is_file() {
            return cand.into();
        }
    }
    "index.html".into()
}

fn detect_entry_script_rel(root: &Path, entry_file: &str) -> Option<String> {
    if entry_file != "index.html" {
        return Some(entry_file.to_string());
    }
    let html = fs::read_to_string(root.join("index.html")).ok()?;
    for pat in ["src=\"", "src='"] {
        let mut rest = html.as_str();
        while let Some(idx) = rest.find(pat) {
            let after = &rest[idx + pat.len()..];
            let quote = pat.chars().last().unwrap();
            if let Some(end) = after.find(quote) {
                let candidate = after[..end].trim_start_matches("./").trim_start_matches('/');
                if transpiler::is_script_path(Path::new(candidate)) && root.join(candidate).is_file() {
                    return Some(candidate.to_string());
                }
            }
            rest = after;
        }
    }
    for cand in ["src/main.tsx", "src/main.ts", "src/index.tsx", "src/main.jsx"] {
        if root.join(cand).is_file() {
            return Some(cand.into());
        }
    }
    None
}

fn normalize_index_html(html: &str) -> String {
    html.replace("src=\"/src/", "src=\"./src/")
        .replace("src='/src/", "src='./src/")
        .replace("href=\"/", "href=\"./")
        .replace("href='/", "href='./")
}

fn detect_icon_file(root: &Path, todos: &mut Vec<MigrateTodo>) -> Option<String> {
    for cand in ["icon.png", "favicon.png", "logo.png", "apple-touch-icon.png", "src/assets/icon.png", "icon.icns"] {
        if root.join(cand).is_file() {
            return Some(cand.into());
        }
    }
    if root.join("vite.svg").is_file() || root.join("favicon.svg").is_file() {
        todos.push(MigrateTodo {
            severity: "info",
            kind: "ICON_PNG_OPTIONAL",
            file: "app.toml".into(),
            line: 1,
            message: "No `.png` icon found for macOS `.icns` embedding (only SVG favicon found).".into(),
            hint: "Optionally generate a 512x512 `icon.png` and set `icon = \"icon.png\"` in `app.toml` for a custom macOS `.app` icon and Web favicon.".into(),
        });
    }
    None
}

fn render_app_toml(
    id: &str,
    name: &str,
    version: &str,
    entry: &str,
    icon: Option<&str>,
    jsx_source: Option<&str>,
    deps: &BTreeMap<String, String>,
) -> String {
    let mut out = format!(
        "schema = 1\n\
         id = {}\n\
         name = {}\n\
         version = {}\n\
         entry = {}\n",
        toml_str(id),
        toml_str(name),
        toml_str(version),
        toml_str(entry),
    );
    if let Some(ic) = icon {
        out.push_str(&format!("icon = {}\n", toml_str(ic)));
    }
    out.push_str("\n[window]\nwidth = 1280\nheight = 800\ntitlebar = \"native\"\n");
    if let Some(jsx) = jsx_source {
        out.push_str(&format!("\n[build]\njsx_import_source = {}\n", toml_str(jsx)));
    }
    out.push_str("\n[deps]\n");
    for (k, v) in deps {
        let key = if k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
            k.clone()
        } else {
            toml_str(k)
        };
        out.push_str(&format!("{key} = {}\n", toml_str(v)));
    }
    out.push_str(
        "\n[permissions]\n\
         fs_read = [\"./data\", \"$DIALOG\"]\n\
         fs_write = [\"./data\", \"$DIALOG\"]\n\
         clipboard = \"write\"\n\
         events = true\n",
    );
    out
}

fn toml_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| format!("\"{s}\""))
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

fn sanitize_id_segment(raw: &str) -> String {
    let cleaned: String = raw
        .trim_start_matches('@')
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' })
        .collect();
    let trimmed = cleaned.trim_matches('-').to_string();
    if trimmed.is_empty() { "app".into() } else { trimmed }
}

fn extract_html_title(src_dir: &Path) -> Option<String> {
    let html = fs::read_to_string(src_dir.join("index.html")).ok()?;
    let lower = html.to_ascii_lowercase();
    let start = lower.find("<title>")? + 7;
    let end = start + lower[start..].find("</title>")?;
    let title = html[start..end].trim();
    if title.is_empty()
        || title.eq_ignore_ascii_case("vite + react")
        || title.eq_ignore_ascii_case("vite + react + ts")
        || title.eq_ignore_ascii_case("vite app")
    {
        None
    } else {
        Some(title.to_string())
    }
}

fn humanize_name(raw: &str) -> String {
    let base = raw.rsplit('/').next().unwrap_or(raw);
    let words: Vec<String> = base
        .split(['-', '_'])
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut ch = w.chars();
            match ch.next() {
                Some(first) => format!("{}{}", first.to_uppercase(), ch.as_str()),
                None => String::new(),
            }
        })
        .collect();
    if words.is_empty() { "Potto App".into() } else { words.join(" ") }
}

/// Strips `//` line comments, `/* */` block comments, and trailing commas from JSONC (`tsconfig.json`).
fn strip_jsonc(input: &str) -> String {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0usize;
    let mut in_str = false;
    while i < len {
        if in_str {
            let ch = bytes[i] as char;
            out.push(ch);
            if ch == '\\' && i + 1 < len {
                i += 1;
                out.push(bytes[i] as char);
            } else if ch == '"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if bytes[i] == b'"' {
            in_str = true;
            out.push('"');
            i += 1;
        } else if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
        } else if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(len);
        } else {
            out.push(bytes[i] as char);
            i += 1;
        }
    }
    // Strip trailing commas before `}` or `]`
    let chars: Vec<char> = out.chars().collect();
    let mut clean = String::with_capacity(out.len());
    let mut idx = 0usize;
    let mut in_s = false;
    while idx < chars.len() {
        let c = chars[idx];
        if in_s {
            clean.push(c);
            if c == '\\' && idx + 1 < chars.len() {
                idx += 1;
                clean.push(chars[idx]);
            } else if c == '"' {
                in_s = false;
            }
            idx += 1;
            continue;
        }
        if c == '"' {
            in_s = true;
            clean.push(c);
            idx += 1;
            continue;
        }
        if c == ',' {
            let mut look = idx + 1;
            while look < chars.len() && chars[look].is_whitespace() {
                look += 1;
            }
            if look < chars.len() && matches!(chars[look], '}' | ']') {
                idx += 1;
                continue;
            }
        }
        clean.push(c);
        idx += 1;
    }
    clean
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn migrates_vite_react_project_aliases_env_json_assets_and_reports_css_modules() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("potto-mig-test-{nanos}"));
        let src = root.join("vite-src");
        let out = root.join("potto-out");
        fs::create_dir_all(src.join("src/components")).unwrap();
        fs::create_dir_all(src.join("src/assets")).unwrap();
        fs::create_dir_all(src.join("public")).unwrap();

        fs::write(
            src.join("package.json"),
            r#"{
              "name": "acme-pulse-desk",
              "version": "1.2.0",
              "dependencies": {
                "react": "^19.0.0",
                "react-dom": "^19.0.0",
                "lucide-react": "~0.468.0",
                "better-sqlite3": "^11.0.0"
              },
              "devDependencies": {
                "vite": "^6.0.0",
                "@vitejs/plugin-react": "^4.3.0",
                "typescript": "^5.7.0",
                "tailwindcss": "^4.0.0"
              }
            }"#,
        )
        .unwrap();
        fs::write(
            src.join("tsconfig.app.json"),
            r#"{
              /* Vite JSONC comment */
              "compilerOptions": {
                "paths": {
                  "@/*": ["./src/*"],
                },
              }
            }"#,
        )
        .unwrap();
        fs::write(src.join(".env"), "VITE_APP_TAG=\"Pulse Pro\"\nSECRET_KEY=ignored\n").unwrap();
        fs::write(src.join("public/favicon.png"), b"\x89PNG\r\n\x1a\n").unwrap();
        fs::write(src.join("index.html"), "<!doctype html><html><body><div id=\"root\"></div><script type=\"module\" src=\"/src/main.tsx\"></script></body></html>").unwrap();
        fs::write(src.join("src/data.json"), "{\"items\":[1,2,3]}\n").unwrap();
        fs::write(src.join("src/assets/logo.svg"), "<svg></svg>").unwrap();
        fs::write(src.join("src/components/Card.module.css"), ".box { color: red; }\n").unwrap();
        fs::write(
            src.join("src/components/Card.tsx"),
            r#"
import styles from "./Card.module.css";
import data from "@/data.json";
import logo from "@/assets/logo.svg";
export function Card() {
  const tag = import.meta.env.VITE_APP_TAG;
  return <div className={styles.box}><img src={logo} />{tag}:{data.items.length}</div>;
}
"#,
        )
        .unwrap();
        fs::write(
            src.join("src/main.tsx"),
            "import { Card } from \"@/components/Card\";\nconsole.log(Card);\n",
        )
        .unwrap();

        let report = run_migrate(MigrateOptions {
            src_dir: src.clone(),
            out_dir: Some(out.clone()),
            dry_run: false,
            no_sync: true,
        })
        .unwrap();

        assert_eq!(report["ok"], true);
        assert_eq!(report["app"]["name"], "Acme Pulse Desk");
        assert_eq!(report["app"]["icon"], "favicon.png");
        assert_eq!(report["migrated_deps"]["react"], "19.0.0");
        assert_eq!(report["migrated_deps"]["lucide-react"], "0.468.0");
        assert!(report["migrated_deps"].get("better-sqlite3").is_none());
        assert!(report["migrated_deps"].get("vite").is_none());
        assert_eq!(report["transforms"]["json_imports_converted"], 1);
        assert_eq!(report["transforms"]["asset_url_imports_rewritten"], 1);
        assert_eq!(report["transforms"]["import_meta_env_rewritten"], 1);
        assert_eq!(report["transforms"]["public_files_hoisted"], 1);
        assert!(out.join("app.toml").is_file());
        assert!(out.join("src/__potto_env__.ts").is_file());
        assert!(out.join("src/data.json.ts").is_file());
        let data_ts = fs::read_to_string(out.join("src/data.json.ts")).unwrap();
        assert!(data_ts.contains("} as const;"), "trailing newline must be trimmed: {data_ts}");
        assert!(!out.join("src/data.json").exists(), "replaced json should be cleaned up");
        assert!(out.join("favicon.png").is_file());
        assert!(!out.join("package.json").exists());

        let card = fs::read_to_string(out.join("src/components/Card.tsx")).unwrap();
        assert!(card.contains("\"../data.json.ts\""), "got: {card}");
        assert!(card.contains("new URL(\"../assets/logo.svg\", import.meta.url).href"), "got: {card}");
        assert!(card.contains("__POTTO_ENV__.VITE_APP_TAG"), "got: {card}");

        let main_ts = fs::read_to_string(out.join("src/main.tsx")).unwrap();
        assert!(main_ts.starts_with("import \"./__potto_env__.ts\";"));
        assert!(main_ts.contains("\"./components/Card\""));

        let env_ts = fs::read_to_string(out.join("src/__potto_env__.ts")).unwrap();
        assert!(env_ts.contains("\"VITE_APP_TAG\": \"Pulse Pro\""));
        assert!(!env_ts.contains("SECRET_KEY"));

        let todo_kinds: Vec<&str> = report["todos"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["kind"].as_str())
            .collect();
        assert!(todo_kinds.contains(&"CSS_MODULE"));
        assert!(todo_kinds.contains(&"NODE_NATIVE_DB"));
        assert!(todo_kinds.contains(&"TAILWIND_BUILD_PLUGIN"));

        let _ = fs::remove_dir_all(&root);
    }
}
