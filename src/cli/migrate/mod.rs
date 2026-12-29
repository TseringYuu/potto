mod backup;
mod config;
mod transform;

use crate::core::deps;
use crate::core::html_inject::strip_csp_metas;
use crate::core::import_scan;
use crate::core::manifest::AppManifest;
use crate::core::transpiler::{self, TranspileConfig};
use anyhow::{bail, Context, Result};
use backup::Backup;
use config::{
    classify_package_deps, discover_aliases, extract_html_title, humanize_name,
    read_package_lock_versions, read_pnpm_workspace_catalog, read_vite_env_files, rescue_used_deps,
    sanitize_id_segment, write_potto_env_module,
};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;
use transform::{analyze_and_transform_script, audit_css_file, relative_specifier};

const COPY_SKIP_ANYWHERE_DIRS: &[&str] = &[
    "node_modules",
    ".git",
    ".potto",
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
    ".github",
    ".vscode",
    ".githooks",
    ".devcontainer",
    ".erb",
    ".storybook",
];

/// Directories skipped ONLY at the repository root (so nested source modules like `dev/src/docs/`
/// or `src/scripts/` are preserved intact).
const COPY_SKIP_ROOT_ONLY_DIRS: &[&str] = &[
    "dist",
    "build",
    "crates",
    "scripts",
    "script",
    "scripts-workflow",
    "docs",
    "website",
    "makefiles",
    "test-manual",
    "versions",
    "store-release-notes",
    "test-utils",
    "playwright",
    "cypress",
    "e2e",
    "vite",
    "native",
    "patches",
    "release",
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
    "vitest.config.mjs",
    "vitest.config.mts",
    "next.config.js",
    "next.config.mjs",
    "next.config.ts",
    "next-sitemap.config.js",
    "Dockerfile",
    "docker-compose.yml",
    "nginx.conf",
    "postcss.config.js",
    "postcss.config.cjs",
    "postcss.config.mjs",
    "postcss.config.ts",
    "tailwind.config.js",
    "tailwind.config.ts",
    "tailwind.config.cjs",
    "tailwind.config.mjs",
    "eslint.config.js",
    "eslint.config.mjs",
    ".eslintrc",
    ".eslintrc.js",
    ".eslintrc.cjs",
    ".eslintrc.json",
    ".prettierrc",
    ".prettierrc.json",
    "vite-env.d.ts",
    "playwright.config.ts",
    "playwright.config.js",
    "knip.config.ts",
    "knip.config.js",
    "electron.vite.config.ts",
    "electron.vite.config.js",
    "uno.config.ts",
    "uno.config.js",
    "uno.config.mjs",
    "babel.config.js",
    "babel.config.cjs",
    "jest.config.js",
    "jest.config.ts",
    "commitlint.config.js",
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
    let orig_src_dir = opts
        .src_dir
        .canonicalize()
        .with_context(|| format!("source directory not found: {}", opts.src_dir.display()))?;
    let mut src_dir = orig_src_dir.clone();
    let mut monorepo_subdir: Option<String> = None;
    let mut pkg_path = src_dir.join("package.json");
    let mut has_pkg_json = pkg_path.is_file();
    let mut has_static_html = [
        "index.html",
        "src/index.html",
        "public/index.html",
        "src/renderer/index.html",
    ]
    .iter()
    .any(|p| src_dir.join(p).is_file());
    if !has_pkg_json && !has_static_html {
        for sub in [
            "apps/web",
            "apps/desktop",
            "apps/client",
            "apps/app",
            "packages/web",
            "packages/app",
            "packages/client",
            "frontend",
            "web",
            "client",
            "app",
            "renderer",
        ] {
            let cand = orig_src_dir.join(sub);
            if cand.join("package.json").is_file() || cand.join("index.html").is_file() {
                src_dir = cand;
                pkg_path = src_dir.join("package.json");
                has_pkg_json = pkg_path.is_file();
                has_static_html = ["index.html", "src/index.html", "public/index.html"]
                    .iter()
                    .any(|p| src_dir.join(p).is_file());
                monorepo_subdir = Some(sub.to_string());
                break;
            }
        }
    }
    if !has_pkg_json && !has_static_html {
        bail!(
            "No package.json or index.html found in {}. `potto migrate` expects a Web/Vite/Electron/Tauri or static HTML project.",
            orig_src_dir.display()
        );
    }

    let pkg: Value = if has_pkg_json {
        let pkg_raw = fs::read_to_string(&pkg_path).context("failed to read package.json")?;
        serde_json::from_str(&pkg_raw).context("invalid JSON in package.json")?
    } else {
        json!({})
    };

    let mut todos: Vec<MigrateTodo> = Vec::new();
    let mut stats = AutoTransformStats::default();
    if let Some(ref sub) = monorepo_subdir {
        todos.push(MigrateTodo {
            severity: "info",
            kind: "MONOREPO_FRONTEND_SUBDIR",
            file: format!("{sub}/package.json"),
            line: 1,
            message: format!(
                "No root package.json found; automatically inspected monorepo frontend subdir `{sub}`."
            ),
            hint: format!("Pass `<repo>/{sub}` directly when running a full migration."),
        });
    }
    if !has_pkg_json {
        todos.push(MigrateTodo {
            severity: "info",
            kind: "STATIC_HTML_PROJECT",
            file: "index.html".into(),
            line: 1,
            message: "No package.json found; migrated as a zero-dependency static HTML/JS project.".into(),
            hint: "Run `potto verify <dir> --json` and `potto pack <dir> --target macos|web` directly.".into(),
        });
    }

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

    let lock_versions = read_package_lock_versions(&src_dir);
    let catalog_versions = read_pnpm_workspace_catalog(&src_dir);
    let (mut deps_map, mut dropped_dev, pkg_todos) =
        classify_package_deps(&pkg, &lock_versions, &catalog_versions);
    todos.extend(pkg_todos);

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

    // In place, every file is saved before it is changed or removed.
    let mut backup = Backup::new((in_place && !opts.dry_run).then_some(&dst_dir));
    if !opts.dry_run {
        if let Some(ref out) = opts.out_dir {
            if out.exists() && fs::read_dir(out)?.next().is_some() {
                bail!(
                    "output directory {} already exists and is not empty; choose a fresh --out path",
                    out.display()
                );
            }
            fs::create_dir_all(out)?;
            let keep_root_dist = html_references_root_dir(&src_dir, "dist");
            let keep_root_build = html_references_root_dir(&src_dir, "build");
            copy_project_tree(&src_dir, &src_dir, out, keep_root_dist, keep_root_build)?;
        } else {
            backup.save("package.json")?;
            backup.save("index.html")?;
        }
    }

    // 5. Hoist `public/` files into app root
    let public_dir = src_dir.join("public");
    if public_dir.is_dir() {
        let mut hoisted = 0usize;
        hoist_public_files(
            &public_dir,
            &public_dir,
            &dst_dir,
            opts.dry_run,
            &mut hoisted,
        )?;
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
            hoist_public_files(
                &tauri_res,
                &tauri_res,
                &dst_dir.join("resources"),
                opts.dry_run,
                &mut copied_res,
            )?;
            if copied_res > 0 {
                raw_dirs.push("resources".into());
            }
        }
    }

    // 6. Audit & transform all source files via oxc_parser
    let scan_root = if opts.dry_run { &src_dir } else { &dst_dir };
    let mut script_files = Vec::new();
    let mut css_files = Vec::new();
    let mut vue_files = Vec::new();
    collect_source_files(
        scan_root,
        scan_root,
        &mut script_files,
        &mut css_files,
        &mut vue_files,
    )?;
    script_files.sort();
    css_files.sort();
    vue_files.sort();

    if !vue_files.is_empty() {
        todos.push(MigrateTodo {
            severity: "error",
            kind: "VUE_SFC_FILES",
            file: vue_files[0].clone(),
            line: 1,
            message: format!(
                "Found {} Vue Single File Component (`.vue`) file(s); potto does not include a `.vue` SFC compiler.",
                vue_files.len()
            ),
            hint: "Compile `.vue` SFCs ahead of time, or rewrite components using Vue 3 `h()` render functions / runtime templates or React/Preact TSX.".into(),
        });
    }

    let mut generated_json_mods = BTreeSet::new();
    let mut converted_json_originals = BTreeSet::new();
    let mut uses_env_shim = !vite_envs.is_empty();

    for rel in &script_files {
        let full = scan_root.join(rel);
        let raw = fs::read_to_string(&full)?;
        let outcome = analyze_and_transform_script(
            scan_root,
            Path::new(rel),
            &raw,
            &aliases,
            &pkg,
            opts.dry_run,
            &mut generated_json_mods,
            &mut converted_json_originals,
            &mut stats,
            &mut todos,
            &mut backup,
        )?;
        if outcome.used_env {
            uses_env_shim = true;
        }
        if !opts.dry_run && outcome.changed {
            backup.save(rel)?;
            fs::write(&full, outcome.code)?;
        }
    }

    // Remove converted raw `.json` files AFTER all scripts have been transformed so multiple
    // importers of the same `.json` file all rewrite cleanly to `.json.ts`.
    if !opts.dry_run {
        for json_rel in &converted_json_originals {
            backup.save(json_rel)?;
            let _ = fs::remove_file(dst_dir.join(json_rel));
        }
    }

    // Rescue runtime-imported `devDependencies` (e.g. `@faker-js/faker`, Electron-Vite UI deps)
    // and transitive lockfile packages (e.g. `@douyinfe/semi-icons`, `@lexical/*`).
    let rescued_deps =
        if let Ok(scan) = import_scan::scan_app_imports_excluding(scan_root, &raw_dirs) {
            rescue_used_deps(&pkg, &lock_versions, &scan, &mut deps_map, &mut dropped_dev)
        } else {
            0
        };

    // Determine JSX import source AFTER rescuing runtime-imported devDependencies (Electron-Vite!).
    let jsx_source = if deps_map.contains_key("preact") {
        Some("preact".to_string())
    } else if deps_map.contains_key("react") {
        Some("react".to_string())
    } else {
        None
    };

    for rel in &css_files {
        let full = scan_root.join(rel);
        if let Ok(raw) = fs::read_to_string(&full) {
            audit_css_file(rel, &raw, &mut todos);
        }
    }

    // 7. Determine HTML/JS entry, inject __potto_env__.ts if needed, normalize entry HTML
    let entry_file = detect_entry_file(scan_root);
    let entry_script_rel = detect_entry_script_rel(scan_root, &entry_file);

    if uses_env_shim && !opts.dry_run {
        let env_rel = if scan_root.join("src").is_dir() {
            "src/__potto_env__.ts"
        } else {
            "__potto_env__.ts"
        };
        backup.save(env_rel)?;
        write_potto_env_module(&dst_dir.join(env_rel), &vite_envs)?;
        if let Some(ref entry_script) = entry_script_rel {
            let entry_full = dst_dir.join(entry_script);
            if entry_full.is_file() {
                let raw = fs::read_to_string(&entry_full)?;
                let rel_import = relative_specifier(Path::new(entry_script), Path::new(env_rel));
                if !raw.contains("__potto_env__.ts") {
                    let injected = format!("import \"{rel_import}\";\n{raw}");
                    backup.save(entry_script)?;
                    fs::write(&entry_full, injected)?;
                }
            }
        }
    }

    if entry_file.ends_with(".html") || entry_file.ends_with(".htm") {
        let idx_path = scan_root.join(&entry_file);
        if idx_path.is_file() {
            let raw = fs::read_to_string(&idx_path)?;
            if raw.contains("<%") && raw.contains("%>") {
                todos.push(MigrateTodo {
                    severity: "warn",
                    kind: "HTML_EJS_TEMPLATE",
                    file: entry_file.clone(),
                    line: 1,
                    message:
                        "Detected `<% ... %>` template tags (e.g. vite-plugin-ejs) in HTML entry."
                            .into(),
                    hint:
                        "Replace EJS template tags with static HTML markup before running in potto."
                            .into(),
                });
            }
            let without_csp = strip_csp_metas(&raw);
            if without_csp != raw {
                todos.push(MigrateTodo {
                    severity: "info",
                    kind: "HTML_CSP_REMOVED",
                    file: entry_file.clone(),
                    line: 1,
                    message: "The Content-Security-Policy of the page was written for its previous platform and is left out: potto applies the policy of a page on top of its own, so it would block parts of the app.".into(),
                    hint: "Potto limits network access by `[permissions].net` in app.toml. For stricter rules, add a `<meta http-equiv=\"Content-Security-Policy\">` again and run `potto verify`.".into(),
                });
            }
            if !opts.dry_run {
                let normalized = normalize_index_html(&without_csp);
                if normalized != raw {
                    backup.save(&entry_file)?;
                    fs::write(dst_dir.join(&entry_file), normalized)?;
                }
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
        Some(tm) => (
            tm.width,
            tm.height,
            tm.min_width,
            tm.min_height,
            tm.titlebar.as_str(),
        ),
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
        backup.save("app.toml")?;
        backup.save(deps::LOCK_FILE)?;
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
    let sass_detected = todos
        .iter()
        .any(|t| t.kind.contains("SASS") || t.kind.contains("SCSS"));
    let has_next_or_ssr = pkg
        .get("dependencies")
        .and_then(Value::as_object)
        .map(|d| {
            d.contains_key("next")
                || d.contains_key("nuxt")
                || d.contains_key("@sveltejs/kit")
                || d.contains_key("@tanstack/react-start")
        })
        .unwrap_or(false);
    let pty_detected = todos.iter().any(|t| t.kind == "MIGRATE_PTY");
    let watcher_detected = todos.iter().any(|t| t.kind == "MIGRATE_FS_WATCH");
    let node_only_count = todos
        .iter()
        .filter(|t| matches!(t.kind, "NODE_ONLY_DEP" | "NODE_BUILTIN"))
        .count();
    let has_electron = todos.iter().any(|t| t.kind == "ELECTRON_API");
    let heavy_native_backend = (has_electron
        && (node_only_count >= 3 || pty_detected || watcher_detected))
        || node_only_count >= 5;

    let (rec_strategy, rec_reason) = if heavy_native_backend {
        (
            "SIDECAR_HOSTING",
            "Heavy Electron/Node native backend or extension host detected. Preserve real upstream functionality without faking a simplified clone: map terminal/watcher/FS/SQLite to `potto:sys` (`pty`, `fs.watch`, `fs`, `db`), or build & bundle the real upstream backend/server runtime under `[sidecars.<name>]` (`protocol = \"jsonl\"` or `\"http\"`, single binary or `bundle_dir`; potto automatically enables 127.0.0.1 HTTP/WS CSP and bundles/signs macOS & Windows outputs).",
        )
    } else if !vue_files.is_empty() || has_next_or_ssr {
        (
            "REBUILD",
            if !vue_files.is_empty() {
                "Vue SFC (.vue) files detected; zero-Node potto ships no Vue compiler. Prefer a clean React/TS + native CSS rebuild or attach a community precompile plugin."
            } else {
                "SSR meta-framework (Next.js/Nuxt/SvelteKit) detected; reuse pure domain modules/packages (`HYBRID`), host a bundled API backend via `[sidecars.<name>]`, or rebuild UI shell in zero-Node React/TS + native CSS (`REBUILD`)."
            },
        )
    } else if tailwind_detected || sass_detected || blocking_todos > 0 {
        (
            "HYBRID",
            "Core TS/JS logic and npm runtime packages can be reused directly while replacing bundler-coupled CSS/UI shell (Tailwind/Sass/MUI/Semi-UI) with native CSS, or attaching a BYO precompile hook under `[plugins]`.",
        )
    } else {
        (
            "MIGRATE",
            "Pure ESM/TS/React/HTML project with zero bundler lock-in — ready for direct zero-Node migration.",
        )
    };
    let strategy_recommendation = json!({
        "strategy": rec_strategy,
        "reason": rec_reason,
        "signals": {
            "vue_sfc_files": vue_files.len(),
            "tailwind_detected": tailwind_detected,
            "sass_detected": sass_detected,
            "ssr_framework_detected": has_next_or_ssr,
            "pty_detected": pty_detected,
            "watcher_detected": watcher_detected,
            "heavy_native_backend": heavy_native_backend,
            "blocking_todos": blocking_todos,
        },
        "agent_guidance": {
            "autonomous_execution": "Choose the right potto primitive autonomously based on what the target app actually needs; do NOT burden the user with low-level plumbing details (CSP, sidecar layout, PTY/watcher wiring).",
            "preserve_upstream_fidelity": "When asked to migrate a real app, preserve its real upstream code and capabilities rather than silently substituting a simplified mock rewrite.",
            "capability_routing": {
                "standard_desktop": "potto:sys (fs, db, net, exec, dialog, clipboard, win, menu, tray, shortcut, notify)",
                "interactive_terminal": "app.toml [permissions].pty = true + potto:sys pty",
                "file_watching": "potto:sys fs.watch / unwatch / onWatch (reuses fs_read)",
                "heavy_custom_backend_or_extension_host": "app.toml [sidecars.<name>] (protocol = jsonl | http | raw; single binary or bundle_dir; loopback HTTP/WS CSP and macOS/Windows bundling are automatic)"
            }
        }
    });
    let user_decision_required = if tailwind_detected {
        json!({
            "topic": "tailwind_css",
            "prompt_for_user": "This project uses Tailwind CSS. Would you like to refactor the CSS into clean native CSS (Recommended for zero-Node potto apps), or attach an optional external precompile plugin?",
            "options": [
                {
                    "id": "refactor_native_css",
                    "recommended": true,
                    "summary": "Refactor Tailwind utility classes into clean native CSS + CSS custom properties (100% zero-Node, zero extra compiler)."
                },
                {
                    "id": "use_external_plugin",
                    "recommended": false,
                    "summary": "Attach a user/community external precompile plugin under `[plugins]` in app.toml (reference demo: examples/plugins/potto-plugin-tailwind)."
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
        "backup_dir": backup.dir(),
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
        "rescued_deps_count": rescued_deps,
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
        "strategy_recommendation": strategy_recommendation,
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

fn html_references_root_dir(src_dir: &Path, dir_name: &str) -> bool {
    let Ok(html) = fs::read_to_string(src_dir.join("index.html")) else {
        return false;
    };
    let lower = html.to_ascii_lowercase();
    let needle1 = format!("{dir_name}/");
    let needle2 = format!("/{dir_name}/");
    let needle3 = format!("./{dir_name}/");
    lower.contains(&format!("\"{needle1}"))
        || lower.contains(&format!("'{needle1}"))
        || lower.contains(&needle2)
        || lower.contains(&needle3)
}

fn should_skip_dir(
    root: &Path,
    parent_dir: &Path,
    name_str: &str,
    keep_root_dist: bool,
    keep_root_build: bool,
) -> bool {
    if COPY_SKIP_ANYWHERE_DIRS.contains(&name_str) {
        return true;
    }
    if parent_dir == root {
        if name_str == "dist" && keep_root_dist {
            return false;
        }
        if name_str == "build" && keep_root_build {
            return false;
        }
        if COPY_SKIP_ROOT_ONLY_DIRS.contains(&name_str) {
            return true;
        }
    }
    false
}

fn copy_project_tree(
    root: &Path,
    dir: &Path,
    out_root: &Path,
    keep_root_dist: bool,
    keep_root_build: bool,
) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if path.is_dir() {
            if should_skip_dir(root, dir, &name_str, keep_root_dist, keep_root_build)
                || (dir == root && name_str == "public")
            {
                continue;
            }
            copy_project_tree(root, &path, out_root, keep_root_dist, keep_root_build)?;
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
                || name_str.contains(".stories.")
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
    vue: &mut Vec<String>,
) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if path.is_dir() {
            if COPY_SKIP_ANYWHERE_DIRS.contains(&name_str.as_ref())
                || name_str == "resources"
                || (dir == root
                    && COPY_SKIP_ROOT_ONLY_DIRS.contains(&name_str.as_ref())
                    && !((name_str == "dist" && html_references_root_dir(root, "dist"))
                        || (name_str == "build" && html_references_root_dir(root, "build"))))
            {
                continue;
            }
            collect_source_files(root, &path, scripts, css, vue)?;
        } else if path.is_file() {
            let rel = path
                .strip_prefix(root)?
                .to_string_lossy()
                .replace('\\', "/");
            if rel.ends_with(".d.ts")
                || name_str.contains(".test.")
                || name_str.contains(".spec.")
                || name_str.contains(".stories.")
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
            } else if path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("vue"))
                .unwrap_or(false)
            {
                vue.push(rel);
            }
        }
    }
    Ok(())
}

fn detect_entry_file(root: &Path) -> String {
    for html_cand in [
        "index.html",
        "src/renderer/index.html",
        "src/index.html",
        "renderer/index.html",
    ] {
        if root.join(html_cand).is_file() {
            return html_cand.into();
        }
    }
    for cand in [
        "src/main.tsx",
        "src/main.ts",
        "src/index.tsx",
        "src/index.ts",
        "src/main.jsx",
        "src/main.js",
        "src/renderer/src/main.tsx",
        "src/renderer/src/index.tsx",
    ] {
        if root.join(cand).is_file() {
            return cand.into();
        }
    }
    "index.html".into()
}

fn detect_entry_script_rel(root: &Path, entry_file: &str) -> Option<String> {
    if !entry_file.ends_with(".html") && !entry_file.ends_with(".htm") {
        return Some(entry_file.to_string());
    }
    let html_path = root.join(entry_file);
    let html = fs::read_to_string(&html_path).ok()?;
    let html_dir = Path::new(entry_file)
        .parent()
        .unwrap_or_else(|| Path::new(""));
    let lower = html.to_ascii_lowercase();
    let mut pos = 0usize;
    while let Some(rel_idx) = lower[pos..].find("<script") {
        let start = pos + rel_idx;
        let Some(end_rel) = lower[start..].find('>') else {
            break;
        };
        let open_end = start + end_rel + 1;
        let open_lower = &lower[start..open_end];
        let open_raw = &html[start..open_end];
        pos = open_end;

        // ONLY inject ES `import` statements into `<script type="module">` tags — never into
        // classic non-module scripts like `<script src="/config.js">`!
        if !open_lower.contains("type=\"module\"") && !open_lower.contains("type='module'") {
            continue;
        }
        for pat in ["src=\"", "src='"] {
            if let Some(s_idx) = open_raw.find(pat) {
                let after = &open_raw[s_idx + pat.len()..];
                let quote = pat.chars().last().unwrap();
                if let Some(q_end) = after.find(quote) {
                    let raw_src = after[..q_end].trim();
                    let resolved = if let Some(stripped) = raw_src.strip_prefix('/') {
                        PathBuf::from(stripped)
                    } else {
                        html_dir.join(raw_src.trim_start_matches("./"))
                    };
                    let norm = resolved.to_string_lossy().replace('\\', "/");
                    if transpiler::is_script_path(Path::new(&norm)) && root.join(&norm).is_file() {
                        return Some(norm);
                    }
                }
            }
        }
    }
    for cand in [
        "src/main.tsx",
        "src/main.ts",
        "src/index.tsx",
        "src/main.jsx",
        "src/renderer/src/main.tsx",
        "src/renderer/src/index.tsx",
    ] {
        if root.join(cand).is_file() {
            return Some(cand.into());
        }
    }
    None
}

fn normalize_index_html(html: &str) -> String {
    let mut out = html.to_string();
    // Rewrite root-relative `src="/..."` and `href="/..."` (preserving protocol-relative `//`)
    for attr in ["src=\"/", "src='/", "href=\"/", "href='/"] {
        let prefix = &attr[..attr.len() - 1];
        let mut rebuilt = String::with_capacity(out.len() + 16);
        let mut rest = out.as_str();
        while let Some(idx) = rest.find(attr) {
            rebuilt.push_str(&rest[..idx]);
            let after = &rest[idx + attr.len()..];
            if after.starts_with('/') {
                // Keep protocol-relative `//...` untouched
                rebuilt.push_str(attr);
            } else {
                rebuilt.push_str(prefix);
                rebuilt.push_str("./");
            }
            rest = after;
        }
        rebuilt.push_str(rest);
        out = rebuilt;
    }
    out
}

fn detect_icon_file(root: &Path, todos: &mut Vec<MigrateTodo>) -> Option<String> {
    for cand in [
        "icon.png",
        "favicon.png",
        "logo.png",
        "apple-touch-icon.png",
        "src/assets/icon.png",
        "src/renderer/static/icon.png",
        "assets/512.png",
        "assets/icon.png",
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
    let mut candidates = vec![src_dir.join("src-tauri/tauri.conf.json")];
    // Also detect Cargo-workspace Tauri layouts like `crates-tauri/<app>/tauri.conf.json` (e.g. Yaak)
    for root in [
        Some(src_dir),
        src_dir.parent(),
        src_dir.parent().and_then(Path::parent),
    ]
    .into_iter()
    .flatten()
    {
        for sub in ["src-tauri", "crates-tauri"] {
            let d = root.join(sub);
            if d.is_dir() {
                if d.join("tauri.conf.json").is_file() {
                    candidates.push(d.join("tauri.conf.json"));
                }
                if let Ok(rd) = fs::read_dir(&d) {
                    for ent in rd.flatten() {
                        let p = ent.path().join("tauri.conf.json");
                        if p.is_file() {
                            candidates.push(p);
                        }
                    }
                }
            }
        }
    }
    let path = candidates.into_iter().find(|p| p.is_file())?;
    let raw = fs::read_to_string(&path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let win0 = val
        .pointer("/app/windows/0")
        .or_else(|| val.pointer("/tauri/windows/0"));
    let width = win0
        .and_then(|w| w.get("width"))
        .and_then(Value::as_u64)
        .unwrap_or(1280) as u32;
    let height = win0
        .and_then(|w| w.get("height"))
        .and_then(Value::as_u64)
        .unwrap_or(800) as u32;
    let min_width = win0
        .and_then(|w| w.get("minWidth"))
        .and_then(Value::as_u64)
        .unwrap_or(640) as u32;
    let min_height = win0
        .and_then(|w| w.get("minHeight"))
        .and_then(Value::as_u64)
        .unwrap_or(480) as u32;
    let titlebar = match win0
        .and_then(|w| w.get("titleBarStyle"))
        .and_then(Value::as_str)
    {
        Some(s) if s.eq_ignore_ascii_case("overlay") => "overlay".to_string(),
        _ => "native".to_string(),
    };
    Some(TauriConfMeta {
        product_name: val
            .get("productName")
            .and_then(Value::as_str)
            .map(String::from),
        identifier: val
            .get("identifier")
            .and_then(Value::as_str)
            .map(String::from),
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
        let key = if k
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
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
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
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
        fs::write(
            src.join(".env"),
            "VITE_APP_TAG=\"Pulse Pro\"\nSECRET_KEY=ignored\n",
        )
        .unwrap();
        fs::write(src.join("public/favicon.png"), b"\x89PNG\r\n\x1a\n").unwrap();
        fs::write(src.join("index.html"), "<!doctype html><html><body><div id=\"root\"></div><script type=\"module\" src=\"/src/main.tsx\"></script></body></html>").unwrap();
        fs::write(src.join("src/data.json"), "{\"items\":[1,2,3]}\n").unwrap();
        fs::write(src.join("src/assets/logo.svg"), "<svg></svg>").unwrap();
        fs::write(
            src.join("src/components/Card.module.css"),
            ".box { color: red; }\n",
        )
        .unwrap();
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
        assert!(
            data_ts.contains("} as const;"),
            "trailing newline must be trimmed: {data_ts}"
        );
        assert!(
            !out.join("src/data.json").exists(),
            "replaced json should be cleaned up"
        );
        assert!(out.join("favicon.png").is_file());
        assert!(!out.join("package.json").exists());

        let card = fs::read_to_string(out.join("src/components/Card.tsx")).unwrap();
        assert!(card.contains("\"../data.json.ts\""), "got: {card}");
        assert!(
            card.contains("new URL(\"../assets/logo.svg\", import.meta.url).href"),
            "got: {card}"
        );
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

    #[test]
    fn rescues_dev_deps_handles_multi_json_classic_script_yarn_patch_and_vue() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("potto-mig-v05-{nanos}"));
        let src = root.join("src-repo");
        let out = root.join("potto-out");
        fs::create_dir_all(src.join("src")).unwrap();
        fs::create_dir_all(src.join("scripts")).unwrap();

        fs::write(
            src.join("package.json"),
            r#"{
              "name": "v05-stress",
              "version": "2.3.4",
              "dependencies": {
                "mitt": "patch:mitt@npm%3A3.0.1#~/.yarn/patches/mitt.patch",
                "custom-git": "github:acme/custom#main"
              },
              "devDependencies": {
                "react": "^19.1.0",
                "@faker-js/faker": "^9.0.0",
                "vite": "^6.0.0"
              }
            }"#,
        )
        .unwrap();
        fs::write(
            src.join("index.html"),
            r#"<!doctype html><html><head><script src="/config.js"></script></head><body><div id="root"></div><script type="module" src="/src/main.tsx"></script></body></html>"#,
        )
        .unwrap();
        fs::write(src.join("config.js"), "window.__CFG__ = { ok: true };\n").unwrap();
        fs::write(
            src.join("src/shared.json"),
            "{\"items\":[1,2],\"title\":\"Hi\"}\n",
        )
        .unwrap();
        fs::write(
            src.join("scripts/build-only.ts"),
            "import fs from 'node:fs';\nconsole.log(fs);\n",
        )
        .unwrap();
        fs::write(
            src.join("src/a.ts"),
            "import { items } from './shared.json';\nimport { version } from '../package.json';\nimport type { ParsedPath } from 'node:path';\nexport const x: ParsedPath | null = null;\nexport { items, version };\n",
        )
        .unwrap();
        fs::write(
            src.join("src/main.tsx"),
            "import React from 'react';\nimport { faker } from '@faker-js/faker';\nimport shared from './shared.json';\nimport { items, version } from './a';\nconsole.log(React, faker, shared, items, version, import.meta.env.MODE);\n",
        )
        .unwrap();

        let report = run_migrate(MigrateOptions {
            src_dir: src.clone(),
            out_dir: Some(out.clone()),
            dry_run: false,
            no_sync: true,
        })
        .unwrap();

        assert_eq!(report["migrated_deps"]["mitt"], "3.0.1");
        assert!(report["migrated_deps"].get("custom-git").is_none());
        assert_eq!(report["migrated_deps"]["react"], "19.1.0");
        assert_eq!(report["migrated_deps"]["@faker-js/faker"], "9.0.0");
        assert_eq!(report["app"]["jsx_import_source"], "react");
        assert_eq!(report["transforms"]["json_imports_converted"], 3);
        assert!(!out.join("scripts").exists(), "scripts/ must be skipped");

        // Classic `<script src="/config.js">` must NOT be polluted with ESM `import`
        let cfg = fs::read_to_string(out.join("config.js")).unwrap();
        assert!(
            !cfg.contains("__potto_env__"),
            "config.js must stay classic script: {cfg}"
        );
        let main = fs::read_to_string(out.join("src/main.tsx")).unwrap();
        assert!(
            main.starts_with("import \"./__potto_env__.ts\";"),
            "main.tsx must get env shim: {main}"
        );
        assert!(
            main.contains("./shared.json.ts"),
            "second importer must rewrite .json: {main}"
        );

        // Named JSON export + root package.json wrapper
        let shared_ts = fs::read_to_string(out.join("src/shared.json.ts")).unwrap();
        assert!(
            shared_ts.contains("export const items = __data[\"items\"];"),
            "got: {shared_ts}"
        );
        let pkg_ts = fs::read_to_string(out.join("package.json.ts")).unwrap();
        assert!(pkg_ts.contains("\"version\": \"2.3.4\""), "got: {pkg_ts}");
        assert!(
            pkg_ts.contains("export const version = __data[\"version\"];"),
            "got: {pkg_ts}"
        );

        // `import type` from `node:path` must NOT emit NODE_BUILTIN error
        let todo_kinds: Vec<&str> = report["todos"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["kind"].as_str())
            .collect();
        assert!(todo_kinds.contains(&"NON_NPM_DEP"));
        assert!(
            !todo_kinds.contains(&"NODE_BUILTIN"),
            "import type node:path must not flag NODE_BUILTIN"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn supports_static_html_nested_docs_lockfiles_with_json_entities_and_electron_vite_aliases() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("potto-mig-v07-{nanos}"));

        // 1. Static HTML project without package.json (e.g. game-2048 / audiomass)
        let static_src = root.join("static-html");
        let static_out = root.join("static-out");
        fs::create_dir_all(static_src.join("dist")).unwrap();
        fs::write(
            static_src.join("index.html"),
            "<!doctype html><html><head><title>Audio &amp; Visuals</title><script src=\"dist/engine.js\"></script></head><body></body></html>",
        )
        .unwrap();
        fs::write(static_src.join("dist/engine.js"), "console.log('ok');\n").unwrap();
        let static_rep = run_migrate(MigrateOptions {
            src_dir: static_src,
            out_dir: Some(static_out.clone()),
            dry_run: false,
            no_sync: true,
        })
        .unwrap();
        assert_eq!(static_rep["ok"], true);
        assert_eq!(static_rep["app"]["name"], "Audio & Visuals");
        assert!(
            static_out.join("dist/engine.js").is_file(),
            "referenced root dist/ must be kept"
        );

        // 2. Nested `dev/src/docs/`, devDeps-only Node pkg, yarn.lock exact ver, `with { type: "json" }`, tsconfig references & electron.vite.config
        let repo_src = root.join("complex-src");
        let repo_out = root.join("complex-out");
        fs::create_dir_all(repo_src.join("docs")).unwrap();
        fs::create_dir_all(repo_src.join("dev/src/docs")).unwrap();
        fs::create_dir_all(repo_src.join("src/renderer/src/utils")).unwrap();
        fs::write(repo_src.join("docs/README.md"), "# root docs skipped").unwrap();
        fs::write(
            repo_src.join("dev/src/docs/reference.ts"),
            "export const DOCS = ['regex'];\n",
        )
        .unwrap();
        fs::write(
            repo_src.join("src/renderer/src/utils/fmt.ts"),
            "export const fmt = (s: string) => s;\n",
        )
        .unwrap();
        fs::write(
            repo_src.join("src/renderer/src/cfg.json"),
            "{\"ok\":true}\n",
        )
        .unwrap();
        fs::write(
            repo_src.join("package.json"),
            r#"{
              "name": "regexr-pro",
              "dependencies": {
                "react": "^18.0.0",
                "react-window-v2": "npm:react-window@^2.5.3"
              },
              "devDependencies": {
                "fs-extra": "^11.0.0",
                "express": "^4.19.0"
              }
            }"#,
        )
        .unwrap();
        fs::write(
            repo_src.join("yarn.lock"),
            "# yarn lockfile v1\n\nreact@^18.0.0:\n  version \"18.3.1\"\n  resolved \"https://registry.yarnpkg.com/react/-/react-18.3.1.tgz\"\n",
        )
        .unwrap();
        fs::write(
            repo_src.join("tsconfig.json"),
            r#"{ "references": [{ "path": "./tsconfig.web.json" }] }"#,
        )
        .unwrap();
        fs::write(
            repo_src.join("tsconfig.web.json"),
            r#"{ "compilerOptions": { "paths": { "@renderer/*": ["./src/renderer/src/*"] } } }"#,
        )
        .unwrap();
        fs::write(
            repo_src.join("src/renderer/index.html"),
            "<!doctype html><html><head><title>RegExr &amp; More</title></head><body><script type=\"module\" src=\"./src/main.ts\"></script></body></html>",
        )
        .unwrap();
        fs::write(
            repo_src.join("src/renderer/src/main.ts"),
            "import cfg from './cfg.json' with { type: 'json' };\nimport { fmt } from '@renderer/utils/fmt';\nconsole.log(cfg, fmt('hi'));\n",
        )
        .unwrap();

        let rep = run_migrate(MigrateOptions {
            src_dir: repo_src,
            out_dir: Some(repo_out.clone()),
            dry_run: false,
            no_sync: true,
        })
        .unwrap();

        assert_eq!(rep["app"]["name"], "RegExr & More");
        assert_eq!(
            rep["migrated_deps"]["react"], "18.3.1",
            "expected exact yarn.lock version"
        );
        assert_eq!(
            rep["migrated_deps"]["react-window-v2"],
            "npm:react-window@^2.5.3"
        );
        assert!(
            !repo_out.join("docs").exists(),
            "root docs/ should be skipped"
        );
        assert!(
            repo_out.join("dev/src/docs/reference.ts").is_file(),
            "nested dev/src/docs/ must be kept"
        );

        let main_ts = fs::read_to_string(repo_out.join("src/renderer/src/main.ts")).unwrap();
        assert!(main_ts.contains("\"./cfg.json.ts\""), "got: {main_ts}");
        assert!(
            !main_ts.contains("with {"),
            "ES2025 with clause must be stripped: {main_ts}"
        );
        assert!(
            main_ts.contains("'./utils/fmt'"),
            "tsconfig reference alias must rewrite: {main_ts}"
        );

        // Also verify pnpm-lock.yaml + electron.vite.config.ts alias extraction directly
        let ev_src = root.join("ev-src");
        fs::create_dir_all(&ev_src).unwrap();
        fs::write(
            ev_src.join("pnpm-lock.yaml"),
            "lockfileVersion: '9.0'\n\npackages:\n\n  zustand@4.5.5(react@18.3.1):\n    resolution: {}\n  '@mantine/core@7.15.1':\n    resolution: {}\n",
        )
        .unwrap();
        fs::write(
            ev_src.join("electron.vite.config.ts"),
            "export default { renderer: { resolve: { alias: { '@shared': resolve('src/shared') } } } };\n",
        )
        .unwrap();
        let pnpm_vers = read_package_lock_versions(&ev_src);
        assert_eq!(pnpm_vers.get("zustand").map(String::as_str), Some("4.5.5"));
        assert_eq!(
            pnpm_vers.get("@mantine/core").map(String::as_str),
            Some("7.15.1")
        );
        let mut ev_todos = Vec::new();
        let ev_aliases = discover_aliases(&ev_src, &mut ev_todos);
        assert!(
            ev_aliases
                .iter()
                .any(|(k, v)| k == "@shared/" && v == "src/shared/"),
            "expected electron.vite.config.ts alias: {ev_aliases:?}"
        );

        let node_only_errors: Vec<_> = rep["todos"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| t["kind"] == "NODE_ONLY_DEP" && t["severity"] == "error")
            .collect();
        assert!(
            node_only_errors.is_empty(),
            "devDependencies-only packages must not emit NODE_ONLY_DEP error: {node_only_errors:?}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_migration_in_place_keeps_every_original() {
        let project = std::env::temp_dir().join(format!("potto-mig-{}", uuid::Uuid::new_v4()));
        let html = r#"<!doctype html><html><head><meta http-equiv="Content-Security-Policy" content="script-src 'self'"></head><body><div id="root"></div><script type="module" src="/src/main.ts"></script></body></html>"#;
        let files = [
            ("package.json", "{\"name\":\"in-place\",\"version\":\"1.0.0\"}\n"),
            ("index.html", html),
            ("tsconfig.json", "{\"compilerOptions\":{\"paths\":{\"@/*\":[\"./src/*\"]}}}"),
            (".env", "VITE_TAG=\"x\"\n"),
            ("src/config.json", "{\"port\":1}\n"),
            ("src/a.ts", "import config from \"@/config.json\";\nexport const a = config.port;\n"),
            ("src/plain.ts", "export const plain = 1;\n"),
            (
                "src/main.ts",
                "import { a } from \"@/a\";\nimport { version } from \"../package.json\";\nconsole.log(a, version, import.meta.env.VITE_TAG);\n",
            ),
            ("src/__potto_env__.ts", "export {};\n"),
            ("public/robots.txt", "*\n"),
            ("app.toml", "id = \"dev.mine\"\n"),
            ("potto.lock", "{}\n"),
        ];
        for (path, content) in files {
            let path = project.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        let migrate = |dry_run| {
            run_migrate(MigrateOptions {
                src_dir: project.clone(),
                out_dir: None,
                dry_run,
                no_sync: true,
            })
            .unwrap()
        };
        assert_eq!(migrate(true)["backup_dir"], Value::Null);
        assert!(!project.join(".potto").exists());

        let report = migrate(false);
        let backup = PathBuf::from(report["backup_dir"].as_str().unwrap());
        let mut changed = Vec::new();
        for (path, original) in files {
            if fs::read_to_string(project.join(path)).ok().as_deref() == Some(original) {
                continue;
            }
            changed.push(path);
            let copy = fs::read_to_string(backup.join(path));
            assert_eq!(copy.ok().as_deref(), Some(original), "{path}");
        }
        let expected = [
            "package.json",
            "index.html",
            "src/config.json",
            "src/a.ts",
            "src/main.ts",
            "src/__potto_env__.ts",
            "app.toml",
        ];
        assert_eq!(changed, expected);
        let page = fs::read_to_string(project.join("index.html")).unwrap();
        assert!(!page.contains("Content-Security-Policy"), "{page}");
        let todos = report["todos"].as_array().unwrap();
        assert!(todos.iter().any(|todo| todo["kind"] == "HTML_CSP_REMOVED"));

        // Another run does not replace the originals with what the first one made of them.
        let again = migrate(false);
        assert_ne!(again["backup_dir"], report["backup_dir"]);
        let page = fs::read_to_string(backup.join("index.html")).unwrap();
        assert_eq!(page, html);
        fs::remove_dir_all(&project).unwrap();
    }
}
