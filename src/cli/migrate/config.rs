use super::MigrateTodo;
use crate::core::import_scan::{is_bare_specifier, AppImportScan};
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

pub(super) fn classify_package_deps(
    pkg: &Value,
    lock_versions: &BTreeMap<String, String>,
    catalog_versions: &BTreeMap<String, String>,
) -> (BTreeMap<String, String>, Vec<String>, Vec<MigrateTodo>) {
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
            if is_build_or_dev_only_pkg(name) || is_incompatible_node_pkg(name) {
                dropped.push(name.clone());
                check_special_package(name, false, &mut todos);
                continue;
            }
            check_special_package(name, false, &mut todos);
            let raw_ver = ver_val.as_str().unwrap_or("latest");
            let trimmed_raw = raw_ver.trim();
            if trimmed_raw.starts_with("workspace:") {
                dropped.push(name.clone());
                todos.push(MigrateTodo {
                    severity: "error",
                    kind: "WORKSPACE_DEP",
                    file: "package.json".into(),
                    line: 1,
                    message: format!("Skipped monorepo workspace dependency `{name}` (`{raw_ver}`); cannot be fetched from npm."),
                    hint: "Copy the sibling workspace package source into your app directory and rewrite imports to relative paths according to its `package.json` `exports`.".into(),
                });
                continue;
            }
            let effective_raw = if trimmed_raw == "catalog:" || trimmed_raw.starts_with("catalog:")
            {
                if let Some(cat_ver) = catalog_versions.get(name) {
                    cat_ver.as_str()
                } else {
                    dropped.push(name.clone());
                    todos.push(MigrateTodo {
                        severity: "warn",
                        kind: "PNPM_CATALOG_DEP",
                        file: "package.json".into(),
                        line: 1,
                        message: format!("Could not resolve pnpm `catalog:` version for `{name}`."),
                        hint: "Check `pnpm-workspace.yaml` and add the exact version via `potto add <pkg>@<ver>`.".into(),
                    });
                    continue;
                }
            } else {
                raw_ver
            };
            match normalize_semver(effective_raw) {
                Some(norm) => {
                    // Preserve `npm:real-pkg@ver` aliases verbatim (lockfile key is the alias name).
                    let chosen = if norm.starts_with("npm:") {
                        norm
                    } else {
                        lock_versions.get(name).cloned().unwrap_or(norm)
                    };
                    deps_map.insert(name.clone(), chosen);
                }
                None => {
                    dropped.push(name.clone());
                    todos.push(MigrateTodo {
                        severity: "warn",
                        kind: "NON_NPM_DEP",
                        file: "package.json".into(),
                        line: 1,
                        message: format!("Skipped non-registry dependency `{name}` (`{raw_ver}`)."),
                        hint: "Replace with a published npm version via `potto add <pkg>@<ver>`, or vendor/shim locally.".into(),
                    });
                }
            }
        }
    }

    dropped.sort();
    dropped.dedup();
    (deps_map, dropped, todos)
}

/// Reads `catalog:` entries from `pnpm-workspace.yaml` (in `src_dir` or up to 2 parent directories).
pub(super) fn read_pnpm_workspace_catalog(src_dir: &Path) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let mut cur = Some(src_dir);
    for _ in 0..3 {
        let Some(dir) = cur else { break };
        let p = dir.join("pnpm-workspace.yaml");
        if let Ok(raw) = fs::read_to_string(&p) {
            let mut in_catalog = false;
            for line in raw.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                let indent = line.len() - line.trim_start().len();
                if indent == 0 {
                    in_catalog = trimmed == "catalog:" || trimmed.starts_with("catalog:");
                    continue;
                }
                if in_catalog {
                    if let Some((k, v)) = trimmed.split_once(':') {
                        let key = k.trim().trim_matches(['"', '\'']);
                        let val = v.trim().trim_matches(['"', '\'']);
                        if !key.is_empty() && !val.is_empty() {
                            map.insert(key.to_string(), val.to_string());
                        }
                    }
                }
            }
            if !map.is_empty() {
                break;
            }
        }
        cur = dir.parent();
    }
    map
}

/// Rescues `devDependencies` (e.g. `@faker-js/faker` or Electron-Vite UI deps) and transitive
/// lockfile packages (e.g. `@douyinfe/semi-icons`, `@lexical/*`) that are ACTUALLY imported
/// at runtime by app source files.
pub(super) fn rescue_used_deps(
    pkg: &Value,
    lock_versions: &BTreeMap<String, String>,
    scan: &AppImportScan,
    deps_map: &mut BTreeMap<String, String>,
    dropped: &mut Vec<String>,
) -> usize {
    let dev_obj = pkg.get("devDependencies").and_then(Value::as_object);
    let mut needed_pkgs: BTreeSet<String> = BTreeSet::new();
    for spec in scan.imports.keys() {
        if !is_bare_specifier(spec)
            || spec.starts_with("virtual:")
            || spec.starts_with("~icons/")
            || spec.starts_with("node:")
            || spec.contains('?')
        {
            continue;
        }
        let pkg_name = root_package_name(spec);
        if deps_map.contains_key(pkg_name)
            || is_build_or_dev_only_pkg(pkg_name)
            || is_incompatible_node_pkg(pkg_name)
        {
            continue;
        }
        needed_pkgs.insert(pkg_name.to_string());
    }

    let mut rescued = 0usize;
    for name in needed_pkgs {
        let ver_opt = if let Some(locked) = lock_versions.get(&name) {
            Some(locked.clone())
        } else if let Some(raw_dev) = dev_obj.and_then(|d| d.get(&name)).and_then(Value::as_str) {
            normalize_semver(raw_dev)
        } else {
            None
        };
        if let Some(ver) = ver_opt {
            deps_map.insert(name.clone(), ver);
            dropped.retain(|d| d != &name);
            rescued += 1;
        }
    }
    rescued
}

/// Reads exact installed package versions from `package-lock.json`, `pnpm-lock.yaml`,
/// or `yarn.lock` (searching `src_dir` and parent monorepo root) to prevent peer-version drift.
pub(super) fn read_package_lock_versions(src_dir: &Path) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let search_dirs: Vec<&Path> = [Some(src_dir), src_dir.parent()]
        .into_iter()
        .flatten()
        .collect();

    for dir in &search_dirs {
        if let Ok(raw) = fs::read_to_string(dir.join("package-lock.json")) {
            if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                if let Some(pkgs) = val.get("packages").and_then(Value::as_object) {
                    for (k, v) in pkgs {
                        if let Some(name) = k.strip_prefix("node_modules/") {
                            if !name.contains("node_modules/") {
                                if let Some(ver) = v.get("version").and_then(Value::as_str) {
                                    map.entry(name.to_string())
                                        .or_insert_with(|| ver.to_string());
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    for dir in &search_dirs {
        if let Ok(raw) = fs::read_to_string(dir.join("pnpm-lock.yaml")) {
            parse_pnpm_lock_versions(&raw, &mut map);
        }
    }

    for dir in &search_dirs {
        if let Ok(raw) = fs::read_to_string(dir.join("yarn.lock")) {
            parse_yarn_lock_versions(&raw, &mut map);
        }
    }

    map
}

fn parse_yarn_lock_versions(raw: &str, out: &mut BTreeMap<String, String>) {
    let mut current_pkgs: Vec<String> = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        if indent == 0 && trimmed.ends_with(':') {
            current_pkgs.clear();
            let header = trimmed.trim_end_matches(':');
            for part in header.split(',') {
                let item = part.trim().trim_matches(['"', '\'']);
                if let Some(pkg) = yarn_key_pkg_name(item) {
                    current_pkgs.push(pkg);
                }
            }
        } else if indent > 0 && !current_pkgs.is_empty() {
            let ver_opt = trimmed
                .strip_prefix("version ")
                .or_else(|| trimmed.strip_prefix("version:"))
                .map(|v| v.trim().trim_matches(['"', '\'']).to_string());
            if let Some(ver) = ver_opt {
                if ver
                    .chars()
                    .next()
                    .map(|c| c.is_ascii_digit())
                    .unwrap_or(false)
                {
                    for pkg in current_pkgs.drain(..) {
                        out.entry(pkg).or_insert_with(|| ver.clone());
                    }
                }
            }
        }
    }
}

fn yarn_key_pkg_name(item: &str) -> Option<String> {
    if item.is_empty() {
        return None;
    }
    if let Some(rest) = item.strip_prefix('@') {
        let slash = rest.find('/')?;
        let after_slash = &rest[slash + 1..];
        let at = after_slash.find('@')?;
        let name = &after_slash[..at];
        if !name.is_empty() {
            Some(format!("@{}/{}", &rest[..slash], name))
        } else {
            None
        }
    } else {
        let at = item.find('@')?;
        let name = &item[..at];
        if !name.is_empty() {
            Some(name.to_string())
        } else {
            None
        }
    }
}

fn parse_pnpm_lock_versions(raw: &str, out: &mut BTreeMap<String, String>) {
    let mut in_packages = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        if indent == 0 {
            in_packages = trimmed == "packages:";
            continue;
        }
        if in_packages && indent == 2 && trimmed.ends_with(':') {
            let key = trimmed
                .trim_end_matches(':')
                .trim_matches(['"', '\''])
                .trim_start_matches('/');
            // Strip peer-dep suffix `react@18.3.1(foo@1.0.0)`
            let base = key.split('(').next().unwrap_or(key);
            if let Some((pkg, ver)) = split_pnpm_pkg_ver(base) {
                if ver
                    .chars()
                    .next()
                    .map(|c| c.is_ascii_digit())
                    .unwrap_or(false)
                {
                    out.entry(pkg).or_insert(ver);
                }
            }
        }
    }
}

fn split_pnpm_pkg_ver(base: &str) -> Option<(String, String)> {
    if let Some(rest) = base.strip_prefix('@') {
        let (scope_name, ver) = rest.rsplit_once('@')?;
        if !scope_name.is_empty() && !ver.is_empty() {
            return Some((format!("@{scope_name}"), ver.to_string()));
        }
        None
    } else {
        let (name, ver) = base.rsplit_once('@')?;
        if !name.is_empty() && !ver.is_empty() {
            return Some((name.to_string(), ver.to_string()));
        }
        None
    }
}

fn root_package_name(spec: &str) -> &str {
    if let Some(rest) = spec.strip_prefix('@') {
        if let Some(s1) = rest.find('/') {
            let after = &rest[s1 + 1..];
            if let Some(s2) = after.find('/') {
                return &spec[..1 + s1 + 1 + s2];
            }
        }
        spec
    } else if let Some(s) = spec.find('/') {
        &spec[..s]
    } else {
        spec
    }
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
            | "vue-tsc"
            | "unocss"
            | "knip"
            | "husky"
            | "lint-staged"
            | "storybook"
            | "cypress"
            | "playwright"
            | "@vercel/analytics"
            | "@vercel/speed-insights"
            | "html-webpack-plugin"
            | "terser-webpack-plugin"
            | "@sentry/vite-plugin"
            | "@sentry/webpack-plugin"
            | "vite-plus"
            | "next-seo"
            | "next-sitemap"
    ) || name.starts_with("@vitejs/")
        || name.starts_with("@types/")
        || name.starts_with("@eslint/")
        || name.starts_with("eslint-")
        || name.starts_with("@next/")
        || name.starts_with("nextjs-")
        || name.starts_with("webpack-")
        || name.starts_with("@tailwindcss/")
        || name.starts_with("@testing-library/")
        || name.starts_with("@babel/")
        || name.starts_with("@playwright/")
        || name.starts_with("@storybook/")
        || name.starts_with("@unocss/")
        || name.starts_with("unocss-")
        || name.starts_with("unplugin-")
        || name.starts_with("vite-plugin-")
        || name == "@tanstack/router-plugin"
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
            | "execa"
            | "winston"
            | "morgan"
            | "i18next-fs-backend"
            | "string-to-stream"
            | "node-fetch"
            | "@sentry/node"
            | "@libsql/client"
            | "auto-launch"
    ) || name.starts_with("@tauri-apps/")
        || name.starts_with("tauri-plugin-")
        || name.starts_with("@electron/")
        || name.starts_with("electron-")
}

fn check_special_package(name: &str, is_dev_dep: bool, todos: &mut Vec<MigrateTodo>) {
    match name {
        "tailwindcss" | "@tailwindcss/vite" | "@tailwindcss/postcss" => todos.push(MigrateTodo {
            severity: "warn",
            kind: "TAILWIND_BUILD_PLUGIN",
            file: "package.json".into(),
            line: 1,
            message: format!("'{name}' requires a Node.js build pipeline and was not added to [deps]."),
            hint: "ASK THE USER FIRST: (1, Recommended) Refactor Tailwind classes into clean native CSS + CSS custom properties; (2) If the user declines CSS refactoring, attach an optional external precompile plugin under `[plugins]` in app.toml (reference demo: examples/plugins/potto-plugin-tailwind).".into(),
        }),
        "unocss" => todos.push(MigrateTodo {
            severity: "error",
            kind: "UNOCSS_PLUGIN",
            file: "package.json".into(),
            line: 1,
            message: "UnoCSS (`virtual:uno.css`) requires a Vite build plugin.".into(),
            hint: "Replace UnoCSS utility classes with native CSS + CSS custom properties and remove `import 'virtual:uno.css'`.".into(),
        }),
        "tw-animate-css" => todos.push(MigrateTodo {
            severity: "warn",
            kind: "TW_ANIMATE_CSS",
            file: "package.json".into(),
            line: 1,
            message: "`tw-animate-css` was dropped (`@import 'tw-animate-css'` in CSS will 404 unless removed or precompiled externally).".into(),
            hint: "Remove `@import 'tw-animate-css'` and use native CSS `@keyframes`, or handle via an external `[plugins]` precompiler.".into(),
        }),
        n if n.starts_with("unplugin-") => todos.push(MigrateTodo {
            severity: "warn",
            kind: "VITE_UNPLUGIN",
            file: "package.json".into(),
            line: 1,
            message: format!("Vite compile-time plugin '{n}' was dropped; auto-imported symbols/components must be explicitly imported."),
            hint: "Add explicit ES `import` statements for auto-imported APIs, components, or icons.".into(),
        }),
        "sass" | "sass-embedded" | "less" | "stylus" => todos.push(MigrateTodo {
            severity: "warn",
            kind: "CSS_PREPROCESSOR",
            file: "package.json".into(),
            line: 1,
            message: format!("CSS preprocessor '{name}' was dropped."),
            hint: "Convert .scss/.less files to native CSS (modern WKWebView and Chromium support native CSS nesting and CSS custom properties).".into(),
        }),
        "better-sqlite3" | "sqlite3" | "@vscode/sqlite3" if !is_dev_dep => todos.push(MigrateTodo {
            severity: "warn",
            kind: "NODE_NATIVE_DB",
            file: "package.json".into(),
            line: 1,
            message: format!("Native Node addon '{name}' replaced by potto's built-in SQLite WAL engine."),
            hint: "Enable `db = true` in `app.toml [permissions]` and use `import { db, env } from \"potto:sys\"` (`db.exec`/`db.query` on Desktop, `fs`/LocalStorage fallback when `env === \"web\"`).".into(),
        }),
        "node-pty" | "@homebridge/node-pty-prebuilt-multiarch" | "pty.js" => todos.push(MigrateTodo {
            severity: "warn",
            kind: "MIGRATE_PTY",
            file: "package.json".into(),
            line: 1,
            message: format!("Native PTY package '{name}' maps directly to potto's built-in cross-platform PTY."),
            hint: "Enable `pty = true` under `[permissions]` in `app.toml` and use `import { pty } from \"potto:sys\"` (`pty.spawn/write/resize/kill/onData/onExit` — POSIX PTY on macOS, ConPTY on Windows).".into(),
        }),
        "chokidar" | "@parcel/watcher" | "nsfw" | "watchpack" => todos.push(MigrateTodo {
            severity: "warn",
            kind: "MIGRATE_FS_WATCH",
            file: "package.json".into(),
            line: 1,
            message: format!("File watcher package '{name}' maps directly to potto's built-in native fs.watch."),
            hint: "Use `import { fs } from \"potto:sys\"` (`fs.watch(path, { recursive, debounceMs })`, `fs.unwatch(id)`, `fs.onWatch(cb)` — macOS FSEvents / Windows ReadDirectoryChangesW, reuses `[permissions].fs_read`).".into(),
        }),
        "electron" | "electron-builder" => todos.push(MigrateTodo {
            severity: if is_dev_dep { "warn" } else { "error" },
            kind: "ELECTRON_API",
            file: "package.json".into(),
            line: 1,
            message: format!("'{name}' was dropped; potto replaces Electron's Chromium shell natively."),
            hint: "Map standard desktop IPC (`fs`, `fs.watch`, `db`, `dialog`, `clipboard`, `win`, `menu`, `tray`, `shortcut`, `notify`, `net`, `exec`, `pty`) to `potto:sys`. If the app relies on a heavy custom main-process backend, LSP, or Node extension host, preserve real upstream code by hosting the prebuilt backend under `[sidecars.<name>]` (`protocol = \"jsonl\"` or `\"http\"`, single binary or `bundle_dir`).".into(),
        }),
        n if n.starts_with("@tauri-apps/") => todos.push(MigrateTodo {
            severity: if is_dev_dep { "warn" } else { "error" },
            kind: "TAURI_API",
            file: "package.json".into(),
            line: 1,
            message: format!("'{name}' was dropped; replace Tauri invoke/plugin calls with `potto:sys` or a bundled sidecar."),
            hint: "Use `import { env, fs, db, dialog, clipboard, win, menu, tray, shortcut, notify, net, exec, pty, sidecar, drop, events } from \"potto:sys\"`. For complex custom `#[tauri::command]` Rust backends that should not be rewritten in JS, compile the backend binary once and host it under `[sidecars.<name>]` (`protocol = \"jsonl\"` RPC or `\"http\"` loopback).".into(),
        }),
        "react-router-dom" | "react-router" => todos.push(MigrateTodo {
            severity: "info",
            kind: "ROUTER_MODE",
            file: "package.json".into(),
            line: 1,
            message: format!("Detected '{name}'."),
            hint: "Prefer `HashRouter` (or memory/state routing) over `BrowserRouter` so routes work reliably inside `potto://` origins and static Web subpath hosts.".into(),
        }),
        n if !is_dev_dep && is_incompatible_node_pkg(n) => todos.push(MigrateTodo {
            severity: "error",
            kind: "NODE_ONLY_DEP",
            file: "package.json".into(),
            line: 1,
            message: format!("Node-only or native C++ package '{n}' cannot run inside the WebView."),
            hint: "Replace with Web APIs, pure ESM packages, or `potto:sys` (`fs`/`fs.watch`/`db`/`net`/`exec`/`pty`). If the feature truly requires a native/Node/Python runtime, host it cleanly via `[sidecars.<name>]` (`jsonl` RPC or `http` loopback, single file or `bundle_dir`).".into(),
        }),
        _ => {}
    }
}

fn normalize_semver(raw: &str) -> Option<String> {
    let s = raw.trim();
    // Reject non-registry protocols (workspace:, catalog:, github:, git+https:, file:, link:, http:) cleanly
    if s.starts_with("workspace:")
        || s.starts_with("catalog:")
        || s.starts_with("github:")
        || s.starts_with("git+")
        || s.starts_with("git://")
        || s.starts_with("http://")
        || s.starts_with("https://")
        || s.starts_with("file:")
        || s.starts_with("link:")
        || s.starts_with("portal:")
    {
        return None;
    }
    // Extract real semver from Yarn Berry `patch:mitt@npm%3A3.0.1#~/.yarn/patches/...`
    if let Some(rest) = s.strip_prefix("patch:") {
        let before_hash = rest.split('#').next().unwrap_or(rest);
        if let Some((_, after_npm)) = before_hash.rsplit_once("%3A") {
            let ver = after_npm.trim();
            if !ver.is_empty() {
                return Some(ver.to_string());
            }
        }
        if let Some((_, after_at)) = before_hash.rsplit_once('@') {
            let ver = after_at.trim_start_matches("npm:").trim();
            if !ver.is_empty() {
                return Some(ver.to_string());
            }
        }
        return None;
    }
    if s.is_empty() || s == "*" || s.eq_ignore_ascii_case("latest") {
        return Some("latest".into());
    }
    let cleaned = s.trim_start_matches(['^', '~', '>', '<', '=', ' ']);
    let first = cleaned.split_whitespace().next().unwrap_or(cleaned);
    if first.is_empty() {
        Some("latest".into())
    } else {
        Some(first.to_string())
    }
}

pub(super) fn discover_aliases(
    src_dir: &Path,
    todos: &mut Vec<MigrateTodo>,
) -> Vec<(String, String)> {
    let mut map: BTreeMap<String, String> = BTreeMap::new();
    let mut visited_tsconfigs: BTreeSet<std::path::PathBuf> = BTreeSet::new();

    for cfg_name in ["tsconfig.json", "tsconfig.app.json", "tsconfig.web.json"] {
        let p = src_dir.join(cfg_name);
        if p.is_file() {
            load_tsconfig_aliases(src_dir, &p, 0, &mut visited_tsconfigs, &mut map);
        }
    }

    for vite_cfg in [
        "vite.config.ts",
        "vite.config.js",
        "vite.config.mjs",
        "vite.config.mts",
        "electron.vite.config.ts",
        "electron.vite.config.js",
        "electron.vite.config.mjs",
        "electron.vite.config.mts",
    ] {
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
            extract_vite_resolve_aliases(&raw, &mut map);
            if !map.contains_key("@/")
                && (raw.contains("'@'") || raw.contains("\"@\""))
                && raw.contains("src")
            {
                map.insert("@/".into(), "src/".into());
            }
        }
    }

    let mut list: Vec<(String, String)> = map.into_iter().collect();
    list.sort_by_key(|a| std::cmp::Reverse(a.0.len()));
    list
}

fn load_tsconfig_aliases(
    src_dir: &Path,
    cfg_path: &Path,
    depth: usize,
    visited: &mut BTreeSet<std::path::PathBuf>,
    map: &mut BTreeMap<String, String>,
) {
    if depth > 2 {
        return;
    }
    let key = cfg_path
        .canonicalize()
        .unwrap_or_else(|_| cfg_path.to_path_buf());
    if !visited.insert(key) {
        return;
    }
    let Ok(raw) = fs::read_to_string(cfg_path) else {
        return;
    };
    let stripped = strip_jsonc(&raw);
    let Ok(val) = serde_json::from_str::<Value>(&stripped) else {
        return;
    };
    let cfg_dir = cfg_path.parent().unwrap_or(src_dir);
    let rel_cfg_dir = cfg_dir
        .strip_prefix(src_dir)
        .ok()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();
    let base_url = val
        .pointer("/compilerOptions/baseUrl")
        .and_then(Value::as_str)
        .unwrap_or(".")
        .trim_start_matches("./")
        .trim_end_matches('/');
    if let Some(paths) = val
        .pointer("/compilerOptions/paths")
        .and_then(Value::as_object)
    {
        for (k, v) in paths {
            let Some(target) = v.as_array().and_then(|a| a.first()).and_then(Value::as_str) else {
                continue;
            };
            let prefix = k.trim_end_matches('*');
            let target_clean = target
                .trim_end_matches('*')
                .trim_start_matches("./")
                .trim_start_matches('/');
            let mut parts: Vec<&str> = Vec::new();
            if !rel_cfg_dir.is_empty() {
                parts.push(&rel_cfg_dir);
            }
            if !base_url.is_empty() && base_url != "." {
                parts.push(base_url);
            }
            if !target_clean.is_empty() {
                parts.push(target_clean);
            }
            let full_target = parts.join("/");
            if !prefix.is_empty() && !full_target.is_empty() {
                map.entry(prefix.to_string()).or_insert(full_target);
            }
        }
    }
    if let Some(refs) = val.get("references").and_then(Value::as_array) {
        for r in refs {
            if let Some(ref_path) = r.get("path").and_then(Value::as_str) {
                let cand = cfg_dir.join(ref_path);
                let target_cfg = if cand.is_dir() {
                    cand.join("tsconfig.json")
                } else if cand.extension().is_none() && !cand.is_file() {
                    cand.with_extension("json")
                } else {
                    cand
                };
                if target_cfg.is_file() {
                    load_tsconfig_aliases(src_dir, &target_cfg, depth + 1, visited, map);
                }
            }
        }
    }
}

/// Extracts `alias: { '@renderer': resolve('src/renderer/src') }` pairs (single-line or
/// multi-line) from `vite.config.*` and `electron.vite.config.*` without invoking Node.js.
fn extract_vite_resolve_aliases(raw: &str, map: &mut BTreeMap<String, String>) {
    let bytes = raw.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        let q = bytes[i];
        if q == b'\'' || q == b'"' {
            let start = i + 1;
            if let Some(rel_end) = bytes[start..].iter().position(|&b| b == q) {
                let end = start + rel_end;
                let key = &raw[start..end];
                if key.starts_with(['@', '~', '#']) && !key.contains([' ', '\n', '\r', '*']) {
                    let after_q = &raw[end + 1..];
                    let trimmed_after = after_q.trim_start();
                    if let Some(after_colon) = trimmed_after.strip_prefix(':') {
                        let rhs = after_colon.trim_start();
                        let rhs_head = rhs.split(['\n', ',', '}']).next().unwrap_or(rhs);
                        if let Some(resolve_idx) = rhs_head.find("resolve(") {
                            let args = &rhs_head[resolve_idx + "resolve(".len()..];
                            let arg_end = args.find(')').unwrap_or(args.len());
                            let inside = &args[..arg_end];
                            let segs: Vec<String> = inside
                                .split(',')
                                .map(|s| s.trim())
                                .filter(|s| {
                                    (s.starts_with('\'') && s.ends_with('\''))
                                        || (s.starts_with('"') && s.ends_with('"'))
                                })
                                .map(|s| {
                                    s[1..s.len() - 1]
                                        .trim_start_matches("./")
                                        .trim_start_matches('/')
                                        .to_string()
                                })
                                .filter(|s| !s.is_empty())
                                .collect();
                            if !segs.is_empty() {
                                let prefix = if key.ends_with('/') {
                                    key.to_string()
                                } else {
                                    format!("{key}/")
                                };
                                let target = format!("{}/", segs.join("/").trim_end_matches('/'));
                                map.entry(prefix).or_insert(target);
                            }
                        }
                    }
                }
                i = end + 1;
                continue;
            }
        }
        i += 1;
    }
}

pub(super) fn read_vite_env_files(src_dir: &Path) -> BTreeMap<String, String> {
    let mut vars = BTreeMap::new();
    for fname in [
        ".env",
        ".env.production",
        ".env.local",
        ".env.production.local",
    ] {
        let p = src_dir.join(fname);
        if let Ok(raw) = fs::read_to_string(&p) {
            for line in raw.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                if let Some((k, v)) = trimmed.split_once('=') {
                    let key = k.trim();
                    if key.starts_with("VITE_") || key.starts_with("NEXT_PUBLIC_") {
                        vars.insert(key.to_string(), unquote_env_value(v.trim()));
                    }
                }
            }
        }
    }
    vars
}

fn unquote_env_value(v: &str) -> String {
    if v.len() >= 2
        && ((v.starts_with('"') && v.ends_with('"')) || (v.starts_with('\'') && v.ends_with('\'')))
    {
        v[1..v.len() - 1].to_string()
    } else {
        v.to_string()
    }
}

pub(super) fn write_potto_env_module(
    dst: &Path,
    vite_envs: &BTreeMap<String, String>,
) -> Result<()> {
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

pub(super) fn sanitize_id_segment(raw: &str) -> String {
    let cleaned: String = raw
        .trim_start_matches('@')
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "app".into()
    } else {
        trimmed
    }
}

pub(super) fn extract_html_title(src_dir: &Path) -> Option<String> {
    let html = [
        "index.html",
        "src/renderer/index.html",
        "src/index.html",
        "public/index.html",
    ]
    .iter()
    .find_map(|cand| fs::read_to_string(src_dir.join(cand)).ok())?;
    let lower = html.to_ascii_lowercase();
    let open = lower.find("<title")?;
    let start = open + lower[open..].find('>')? + 1;
    let end = start + lower[start..].find("</title>")?;
    let title = decode_html_entities(html[start..end].trim());
    if title.is_empty()
        || title.eq_ignore_ascii_case("vite + react")
        || title.eq_ignore_ascii_case("vite + react + ts")
        || title.eq_ignore_ascii_case("vite app")
    {
        None
    } else {
        Some(title)
    }
}

fn decode_html_entities(raw: &str) -> String {
    if !raw.contains('&') {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        if let Some(semi) = after.find(';') {
            if semi > 0 && semi <= 10 {
                let ent = &after[..semi];
                let decoded = match ent {
                    "amp" => Some("&".to_string()),
                    "lt" => Some("<".to_string()),
                    "gt" => Some(">".to_string()),
                    "quot" => Some("\"".to_string()),
                    "apos" => Some("'".to_string()),
                    "nbsp" => Some(" ".to_string()),
                    "ndash" => Some("–".to_string()),
                    "mdash" => Some("—".to_string()),
                    _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                        u32::from_str_radix(&ent[2..], 16)
                            .ok()
                            .and_then(char::from_u32)
                            .map(|c| c.to_string())
                    }
                    _ if ent.starts_with('#') => ent[1..]
                        .parse::<u32>()
                        .ok()
                        .and_then(char::from_u32)
                        .map(|c| c.to_string()),
                    _ => None,
                };
                if let Some(ch) = decoded {
                    out.push_str(&ch);
                    rest = &after[semi + 1..];
                    continue;
                }
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    out
}

pub(super) fn humanize_name(raw: &str) -> String {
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
    if words.is_empty() {
        "Potto App".into()
    } else {
        words.join(" ")
    }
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
