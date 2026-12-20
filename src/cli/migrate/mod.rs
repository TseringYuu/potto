mod config;
mod transform;

use crate::core::deps;
use crate::core::manifest::AppManifest;
use crate::core::transpiler::{self, TranspileConfig};
use anyhow::{bail, Context, Result};
use config::{
    classify_package_deps, discover_aliases, extract_html_title, humanize_name,
    read_vite_env_files, sanitize_id_segment, write_potto_env_module,
};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;
use transform::{analyze_and_transform_script, audit_css_file, relative_specifier};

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
    "src-tauri",
    "target",
    "__tests__",
    "tests",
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
pub(super) struct AutoTransformStats {
    pub aliases_rewritten: usize,
    pub json_imports_converted: usize,
    pub asset_url_imports_rewritten: usize,
    pub import_meta_env_rewritten: usize,
    pub public_files_hoisted: usize,
    pub env_vars_captured: usize,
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
    let mut app_name = extract_html_title(&src_dir).unwrap_or_else(|| humanize_name(raw_name));
    let mut app_id = format!("dev.potto.{}", sanitize_id_segment(raw_name));
    let mut app_version = pkg
        .get("version")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("0.1.0")
        .to_string();

    // 1b. Optional Tauri v2 metadata (`src-tauri/tauri.conf.json`, icons, resources)
    let tauri_meta = read_tauri_conf(&src_dir);
    if let Some(ref tm) = tauri_meta {
        if let Some(ref name) = tm.product_name {
            app_name = name.clone();
        }
        if let Some(ref id) = tm.identifier {
            let clean = id.trim().to_ascii_lowercase();
            if !clean.is_empty() && !clean.contains('/') && !clean.contains('\\') {
                app_id = clean;
            }
        }
        if let Some(ref ver) = tm.version {
            app_version = ver.clone();
        }
        todos.push(MigrateTodo {
            severity: "info",
            kind: "TAURI_CONFIG_IMPORTED",
            file: "src-tauri/tauri.conf.json".into(),
            line: 1,
            message: format!(
                "Imported Tauri window/icon/resource metadata (width={}, height={}, titlebar={}).",
                tm.width, tm.height, tm.titlebar
            ),
            hint: "Replace `@tauri-apps/*` IPC calls with `potto:sys` (`fs`, `exec.spawn`, `net`, `dialog`, `clipboard`, `win`, `drop`) and declare required permissions in `app.toml`.".into(),
        });
    }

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

    // 5b. Hoist Tauri icon & resources into app root (marked as [build].raw_dirs so helper scripts aren't transpiled)
    let mut raw_dirs: Vec<String> = Vec::new();
    let mut tauri_icon_copied = false;
    if tauri_meta.is_some() {
        let tauri_icon = src_dir.join("src-tauri/icons/icon.png");
        if tauri_icon.is_file() && !dst_dir.join("icon.png").exists() {
            if !opts.dry_run {
                let _ = fs::copy(&tauri_icon, dst_dir.join("icon.png"));
            }
            tauri_icon_copied = true;
        }
        let tauri_res = src_dir.join("src-tauri/resources");
        if tauri_res.is_dir() {
            let mut copied_res = 0usize;
            hoist_public_files(&tauri_res, &tauri_res, &dst_dir.join("resources"), opts.dry_run, &mut copied_res)?;
            if copied_res > 0 {
                raw_dirs.push("resources".into());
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
    let detected_icon = if tauri_icon_copied {
        Some("icon.png".to_string())
    } else {
        detect_icon_file(scan_root, &mut todos)
    };
    let (win_w, win_h, min_w, min_h, titlebar) = match &tauri_meta {
        Some(tm) => (tm.width, tm.height, tm.min_width, tm.min_height, tm.titlebar.as_str()),
        None => (1280, 800, 640, 480, "native"),
    };
    let app_toml_str = render_app_toml(
        &app_id,
        &app_name,
        &app_version,
        &entry_file,
        detected_icon.as_deref(),
        jsx_source.as_deref(),
        &raw_dirs,
        (win_w, win_h, min_w, min_h, titlebar),
        &deps_map,
    );

    if !opts.dry_run {
        fs::write(dst_dir.join("app.toml"), &app_toml_str)?;
        let _ = crate::core::types_gen::ensure_sys_types(&dst_dir);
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
                let cfg = TranspileConfig::from_manifest(&dst_dir, &manifest);
                if let Ok(diags) = transpiler::check_app_scripts(&dst_dir, &cfg) {
                    syntax_diagnostics = json!(diags);
                }
            }
            Err(e) => sync_error = Some(e.to_string()),
        }
    }

    let blocking_todos = todos.iter().filter(|t| t.severity == "error").count();
    let warning_todos = todos.iter().filter(|t| t.severity == "warn").count();
    let tailwind_detected = todos
        .iter()
        .any(|t| matches!(t.kind, "TAILWIND_BUILD_PLUGIN" | "TAILWIND_DIRECTIVE"));
    let user_decision_required = if tailwind_detected {
        json!({
            "topic": "tailwind_css",
            "prompt_for_user": "This project uses Tailwind CSS. Would you like to refactor the CSS away from Tailwind into clean native CSS (Recommended), or keep Tailwind using the zero-Node `potto-tailwind` companion compiler?",
            "options": [
                {
                    "id": "refactor_native_css",
                    "recommended": true,
                    "summary": "Refactor Tailwind utility classes into clean native CSS + CSS custom properties (zero extra compiler)."
                },
                {
                    "id": "use_potto_tailwind",
                    "recommended": false,
                    "summary": "Keep Tailwind classes via the standalone zero-Node `potto-tailwind` compiler (`[build] tailwind = true` in app.toml)."
                }
            ]
        })
    } else {
        Value::Null
    };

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
        "tailwind_detected": tailwind_detected,
        "user_decision_required": user_decision_required,
        "sync": sync_report,
        "sync_error": sync_error,
        "syntax_diagnostics": syntax_diagnostics,
        "cleanup_candidates": cleanup_candidates,
        "next_steps": if todos.is_empty() && sync_error.is_none() {
            vec![
                "Run `potto verify <dir> --json` (uses `migrated` profile automatically for zero false positives) and optional `--screenshot shot.png`.",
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
                || name_str.contains(".test.")
                || name_str.contains(".spec.")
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
            if COPY_SKIP_DIRS.contains(&name_str.as_ref()) || name_str == "resources" {
                continue;
            }
            collect_source_files(root, &path, scripts, css)?;
        } else if path.is_file() {
            let rel = path.strip_prefix(root)?.to_string_lossy().replace('\\', "/");
            if rel.ends_with(".d.ts")
                || name_str.contains(".test.")
                || name_str.contains(".spec.")
                || COPY_SKIP_FILES.contains(&name_str.as_ref())
            {
                continue;
            }
            if transpiler::is_script_path(&path) {
                scripts.push(rel);
            } else if path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("css"))
                .unwrap_or(false)
            {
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
    for cand in [
        "src/main.tsx",
        "src/main.ts",
        "src/index.tsx",
        "src/index.ts",
        "src/main.jsx",
        "src/main.js",
    ] {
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
    for cand in [
        "icon.png",
        "favicon.png",
        "logo.png",
        "apple-touch-icon.png",
        "src/assets/icon.png",
        "icon.icns",
    ] {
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

struct TauriConfMeta {
    product_name: Option<String>,
    identifier: Option<String>,
    version: Option<String>,
    width: u32,
    height: u32,
    min_width: u32,
    min_height: u32,
    titlebar: String,
}

fn read_tauri_conf(src_dir: &Path) -> Option<TauriConfMeta> {
    let path = src_dir.join("src-tauri/tauri.conf.json");
    let raw = fs::read_to_string(&path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let win0 = val
        .pointer("/app/windows/0")
        .or_else(|| val.pointer("/tauri/windows/0"));
    let width = win0.and_then(|w| w.get("width")).and_then(Value::as_u64).unwrap_or(1280) as u32;
    let height = win0.and_then(|w| w.get("height")).and_then(Value::as_u64).unwrap_or(800) as u32;
    let min_width = win0.and_then(|w| w.get("minWidth")).and_then(Value::as_u64).unwrap_or(640) as u32;
    let min_height = win0.and_then(|w| w.get("minHeight")).and_then(Value::as_u64).unwrap_or(480) as u32;
    let titlebar = match win0.and_then(|w| w.get("titleBarStyle")).and_then(Value::as_str) {
        Some(s) if s.eq_ignore_ascii_case("overlay") => "overlay".to_string(),
        _ => "native".to_string(),
    };
    Some(TauriConfMeta {
        product_name: val.get("productName").and_then(Value::as_str).map(String::from),
        identifier: val.get("identifier").and_then(Value::as_str).map(String::from),
        version: val.get("version").and_then(Value::as_str).map(String::from),
        width,
        height,
        min_width,
        min_height,
        titlebar,
    })
}

#[allow(clippy::too_many_arguments)]
fn render_app_toml(
    id: &str,
    name: &str,
    version: &str,
    entry: &str,
    icon: Option<&str>,
    jsx_source: Option<&str>,
    raw_dirs: &[String],
    win: (u32, u32, u32, u32, &str),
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
    out.push_str(&format!(
        "\n[window]\nwidth = {}\nheight = {}\nmin_width = {}\nmin_height = {}\ntitlebar = {}\n",
        win.0,
        win.1,
        win.2,
        win.3,
        toml_str(win.4)
    ));
    if jsx_source.is_some() || !raw_dirs.is_empty() {
        out.push_str("\n[build]\n");
        if let Some(jsx) = jsx_source {
            out.push_str(&format!("jsx_import_source = {}\n", toml_str(jsx)));
        }
        if !raw_dirs.is_empty() {
            let quoted: Vec<String> = raw_dirs.iter().map(|d| toml_str(d)).collect();
            out.push_str(&format!("raw_dirs = [{}]\n", quoted.join(", ")));
        }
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
         events = true\n\
         \n[verify]\n\
         profile = \"migrated\"\n",
    );
    out
}

fn toml_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| format!("\"{s}\""))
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
