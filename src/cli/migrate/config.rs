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
            check_special_package(name, &mut todos);
        }
    }

    if let Some(dep_obj) = pkg.get("dependencies").and_then(Value::as_object) {
        for (name, ver_val) in dep_obj {
            if is_build_or_dev_only_pkg(name) || is_incompatible_node_pkg(name) {
                dropped.push(name.clone());
                check_special_package(name, &mut todos);
                continue;
            }
            check_special_package(name, &mut todos);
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
            let effective_raw = if trimmed_raw == "catalog:" || trimmed_raw.starts_with("catalog:") {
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
                    let chosen = lock_versions
                        .get(name)
                        .cloned()
                        .unwrap_or(norm);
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

/// Reads exact installed package versions from `package-lock.json` (v2/v3) if present,
/// preventing peer-version drift (e.g. `lexical 0.12.5` vs `@lexical/react 0.12.6`).
pub(super) fn read_package_lock_versions(src_dir: &Path) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let Ok(raw) = fs::read_to_string(src_dir.join("package-lock.json")) else {
        return map;
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return map;
    };
    if let Some(pkgs) = val.get("packages").and_then(Value::as_object) {
        for (k, v) in pkgs {
            if let Some(name) = k.strip_prefix("node_modules/") {
                if !name.contains("node_modules/") {
                    if let Some(ver) = v.get("version").and_then(Value::as_str) {
                        map.insert(name.to_string(), ver.to_string());
                    }
                }
            }
        }
    }
    map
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

fn check_special_package(name: &str, todos: &mut Vec<MigrateTodo>) {
    match name {
        "tailwindcss" | "@tailwindcss/vite" | "@tailwindcss/postcss" => todos.push(MigrateTodo {
            severity: "warn",
            kind: "TAILWIND_BUILD_PLUGIN",
            file: "package.json".into(),
            line: 1,
            message: format!("'{name}' requires a Node.js build pipeline and was not added to [deps]."),
            hint: "ASK THE USER FIRST: (1, Recommended) Refactor Tailwind classes into clean native CSS + CSS custom properties; (2) If the user declines CSS refactoring, keep Tailwind by setting `[build] tailwind = true` in `app.toml` and running the zero-Node companion compiler `potto-tailwind <dir> --rewrite-entry`.".into(),
        }),
        "unocss" => todos.push(MigrateTodo {
            severity: "error",
            kind: "UNOCSS_PLUGIN",
            file: "package.json".into(),
            line: 1,
            message: "UnoCSS (`virtual:uno.css`) requires a Vite build plugin.".into(),
            hint: "Replace UnoCSS utility classes with native CSS or `potto-tailwind` and remove `import 'virtual:uno.css'`.".into(),
        }),
        "tw-animate-css" => todos.push(MigrateTodo {
            severity: "warn",
            kind: "TW_ANIMATE_CSS",
            file: "package.json".into(),
            line: 1,
            message: "`tw-animate-css` was dropped (`@import 'tw-animate-css'` in CSS will 404 unless removed or compiled via `potto-tailwind`).".into(),
            hint: "Run `potto-tailwind --rewrite-entry` (which handles `tw-animate-css` essentials) or remove `@import 'tw-animate-css'`.".into(),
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
            hint: "Import `{ env, fs, db, dialog, clipboard, win, net, exec, drop, events }` from `\"potto:sys\"` (supports streaming `exec.spawn/write/kill/onOutput/onExit`, scoped `~/subpath` & `$HOME` FS + `fs.homeDir/exists/rename/trash`, `win.setCloseGuard/onCloseRequested/close/isFullscreen/onFullscreenChanged/setZoom`, `drop.onDragEvent`, and multi-select `dialog.openFile({ multiple: true })`) and declare least-privilege permissions in `app.toml`.".into(),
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

pub(super) fn discover_aliases(src_dir: &Path, todos: &mut Vec<MigrateTodo>) -> Vec<(String, String)> {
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
            if !map.contains_key("@/") && (raw.contains("'@'") || raw.contains("\"@\"")) && raw.contains("src") {
                map.insert("@/".into(), "src/".into());
            }
        }
    }

    let mut list: Vec<(String, String)> = map.into_iter().collect();
    list.sort_by_key(|a| std::cmp::Reverse(a.0.len()));
    list
}

pub(super) fn read_vite_env_files(src_dir: &Path) -> BTreeMap<String, String> {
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
    if v.len() >= 2 && ((v.starts_with('"') && v.ends_with('"')) || (v.starts_with('\'') && v.ends_with('\''))) {
        v[1..v.len() - 1].to_string()
    } else {
        v.to_string()
    }
}

pub(super) fn write_potto_env_module(dst: &Path, vite_envs: &BTreeMap<String, String>) -> Result<()> {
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
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' })
        .collect();
    let trimmed = cleaned.trim_matches('-').to_string();
    if trimmed.is_empty() { "app".into() } else { trimmed }
}

pub(super) fn extract_html_title(src_dir: &Path) -> Option<String> {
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
