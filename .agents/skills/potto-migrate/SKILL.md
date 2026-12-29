---
name: potto-migrate
description: >-
  Migrate an existing Node.js + Vite + React/Preact/Vue web application into a
  zero-Node, cross-platform `potto` application (macOS .app, Windows .exe, and
  static Web) using `potto migrate`, resolving bundler-specific idioms,
  verifying headlessly, and packaging cleanly. Use whenever the user asks to
  migrate, port, or convert a Vite, Create React App, Electron, or Node frontend
  project to `potto`.
---

# Migrating a Node.js + Vite + React App to `potto`

This runbook guides you from an existing Node.js / Vite frontend repository to a verified, zero-Node `potto` project targeting **macOS `.app` + Windows `.exe` + static Web**.

## Capability Routing & Fidelity First (Autonomous Decision Matrix)

Developers only care that their migrated app works with full fidelity — **do NOT burden them with low-level plumbing choices** (CSP, `bundle_dir`, sidecar protocols, PTY/watcher wiring) and **never silently replace a full-app migration request with a stripped-down mock rewrite** when real upstream code can run cleanly in `potto`:

- **Direct zero-Node migration (`MIGRATE` / `HYBRID`)**: CSR/SPA apps (React, Preact, Vue, Vanilla TS/JS, Canvas/WebGL), local desktop features mapped directly to built-in `potto:sys` primitives:
  - Files / SQLite / HTTP+SSE / Dialog / Clipboard / Multi-window / Menu / Tray / Global Hotkeys / CLI → `fs`, `db`, `net`, `dialog`, `clipboard`, `win`, `menu`, `tray`, `shortcut`, `notify`, `exec`.
  - Interactive terminal (`node-pty`, `xterm`) → `[permissions].pty = true` + `potto:sys` `pty` (POSIX PTY / Win32 ConPTY).
  - Real-time file watching (`chokidar`, `@parcel/watcher`, `nsfw`) → `potto:sys` `fs.watch` / `unwatch` / `onWatch` (macOS FSEvents / Windows `ReadDirectoryChangesW`).
- **Full-fidelity heavy backend hosting (`SIDECAR_HOSTING`)**: When migrating a complex desktop app whose real functionality depends on a custom native/Node/Python/Rust/Go server, LSP, local ML engine, or Node extension host (e.g. VS Code `vscode-reh-web`, Electron main-process daemon, custom `#[tauri::command]` backend):
  1. Preserve real upstream UI & backend code (compile upstream artifacts externally in a temp/build directory if needed so the target `potto` repo stays clean and Electron-free).
  2. Host the backend under `[sidecars.<name>]` in `app.toml` using either a single binary (`macos_arm64`/`windows_x64`) or a multi-file runtime directory (`bundle_dir`), with `protocol = "jsonl"` (structured RPC) or `protocol = "http"` (auto loopback port + `POTTO_SIDECAR_TOKEN` + automatic `http://127.0.0.1:*` & `ws://127.0.0.1:*` CSP + macOS `NSAllowsLocalNetworking` + `win.open({ url: sc.url })`). Always enforce `POTTO_SIDECAR_TOKEN` and honor `POTTO_DATA_DIR`; for full-screen HTTP sidecars using `SameSite=Lax` session cookies (such as VS Code Server), navigate top-level via `window.location.replace(url)` rather than a cross-origin `<iframe>`.
  3. `potto pack` automatically copies, recursively codesigns (macOS Mach-O/`.dylib`/`.node`), and packages (`sidecars/` + `.zip` + NSIS on Windows) without duplicating sidecars into `app.pak`.
- **Truly out of scope**: Mobile (iOS/Android). Only report a blocker when no `potto:sys` or `[sidecars.*]` path can fulfill the user's goal.

---

## Step 1: Run Deterministic Scaffold & Audit (`potto migrate`)

Prefer non-destructive migration into a fresh output directory (`--out`) so the original Vite repo remains intact for comparison:

```bash
potto migrate <vite-src-dir> --out <potto-dst-dir> --json
```

(Or use `--dry-run --json` first to inspect without writing files, or call MCP tool `potto_migrate`.)

Without `--out`, the project is changed in place. The original of every file that is changed or removed is saved to `backup_dir` in the output (`.potto/migrate-backup`, then `migrate-backup-2` and so on).

### What `potto migrate` Automates for You (Do Not Redo Manually)
- Parses `package.json`: migrates runtime ESM `dependencies` into `app.toml [deps]` (normalizing `^`/`~` semver), drops Node/Vite/Tauri dev/build tooling (`vite`, `typescript`, `@types/*`, `eslint`, `@tauri-apps/*`, etc.), and auto-sets `[build].jsx_import_source` (`react` or `preact`).
- If `src-tauri/tauri.conf.json` exists, automatically imports window size/titlebar (`overlay`/`native`), `icon.png`, and `src-tauri/resources/` (adding `raw_dirs = ["resources"]` in `[build]` so external Node/CLI helper scripts are served and packed verbatim without OXC transpilation), while skipping `src-tauri/`, `target/`, and `__tests__/`.
- Extracts `tsconfig*.json` & `vite.config.*` path aliases (e.g. `@/*` → `./src/*`) and rewrites all static & dynamic imports to relative paths via AST spans.
- Captures `VITE_*` variables from `.env*`, generates `src/__potto_env__.ts`, injects it into the entry module, and rewrites `import.meta.env` → `globalThis.__POTTO_ENV__`.
- Converts default JSON imports (`import cfg from "./cfg.json"`) into synchronous offline `.json.ts` modules.
- Rewrites default static asset URL imports (`import logo from "./assets/logo.svg"`) into native `const logo = new URL("./assets/logo.svg", import.meta.url).href;`.
- Hoists `public/*` files into the app root, normalizes `index.html` asset paths, auto-detects `.png` icons, runs `potto sync` + `potto check`, and returns a structured `todos[]` list (plus `user_decision_required` if Tailwind CSS is detected).

---

## Step 1.5: Mandatory Tailwind CSS Decision Gate (When `tailwind_detected: true`)

If `potto migrate` reports `"tailwind_detected": true` (`TAILWIND_BUILD_PLUGIN` or `TAILWIND_DIRECTIVE`):

**STOP and ask the user BEFORE rewriting or compiling Tailwind styles** (unless the user already specified their preference in the prompt):

1. **(Recommended) Refactor CSS away from Tailwind**: Replace Tailwind utility classes and `@import "tailwindcss"` / `@tailwind` directives with clean, self-contained native CSS + CSS custom properties (`--var`). Results in a pure zero-toolchain `potto` app with no extra CSS compiler.
2. **Attach an optional external precompile plugin (if the user declines CSS refactoring)**: Potto ships no official Tailwind/Sass/Vue plugins; users or agents can attach any custom plugin implementing `--plugin-manifest` / `--plugin-run` (see `examples/plugins/potto-plugin-tailwind` for a standalone reference demo) via `potto plugin install <path> --save`.

---

## Step 2: Resolve Every Item in `todos[]` (Cookbook by `kind`)

Inspect `todos[]`, `sync_error`, and `syntax_diagnostics` in the JSON output and resolve every `error` and relevant `warn` item:

| `todo.kind` | How to Migrate Cleanly |
| :--- | :--- |
| `CSS_MODULE` | Rename `Foo.module.css` → `Foo.css`, namespace class names (e.g. `.foo-card`), replace `import styles from "./Foo.module.css"` with side-effect `import "./Foo.css"`, and replace `styles.card` with `"foo-card"`. |
| `TAILWIND_BUILD_PLUGIN` / `TAILWIND_DIRECTIVE` | **Ask the user first (Step 1.5)**: (1, Recommended) Refactor utility classes into native CSS + custom properties; (2) Otherwise attach an optional external `[plugins]` precompiler (`examples/plugins/potto-plugin-tailwind`). |
| `PREPROCESSOR_CSS` | Convert `.scss`/`.less` files into modern native `.css` (WKWebView & Chromium natively support CSS nesting `&` and `--var`), or attach an optional external precompiler plugin. |
| `VUE_SFC` | Rewrite components using standard ESM/TSX or Vue 3 `h()` render functions, or attach an optional external precompiler plugin. |
| `VITE_QUERY_IMPORT` | `?raw` → export the string from a `.ts` file (or `await fetch(new URL("./f", import.meta.url)).then(r => r.text())`); `?url` → `new URL("./asset", import.meta.url).href`; `?react` SVG → small inline TSX `<svg>` component. |
| `BROWSER_ROUTER` / `ROUTER_MODE` | Replace `BrowserRouter` with `HashRouter` from `react-router-dom` so routes work cleanly on `potto://localhost` and static Web subpaths without server rewrites. |
| `VITE_GLOB` | Replace `import.meta.glob(...)` with explicit static `import` statements or a small index barrel file. |
| `MIGRATE_PTY` | Enable `pty = true` (or explicit allowlist) under `[permissions]` in `app.toml` and replace `node-pty` calls with `import { pty } from "potto:sys"` (`pty.spawn/write/resize/kill/onData/onExit`). |
| `MIGRATE_FS_WATCH` | Replace `chokidar` / `@parcel/watcher` / `nsfw` with `import { fs } from "potto:sys"` (`fs.watch(path, { recursive, debounceMs })`, `fs.unwatch(id)`, `fs.onWatch(cb)` — reuses `[permissions].fs_read`). |
| `NODE_BUILTIN` / `NODE_NATIVE_DB` / `ELECTRON_API` / `TAURI_API` / `NODE_ONLY_DEP` | Map standard capabilities to `import { env, fs, db, dialog, clipboard, win, menu, tray, shortcut, notify, net, exec, pty, sidecar, drop, events } from "potto:sys"`. For heavy custom backends, LSPs, or Node extension hosts that must keep 100% upstream fidelity, declare `[sidecars.<name>]` (single binary or `bundle_dir`, `protocol = "jsonl" | "http"`) and let `potto` manage lifecycle, loopback CSP, and packaging automatically. Always guard desktop-only calls (`db`, `exec`, `pty`, `sidecar`, `fs.watch`) with `env === "desktop"`. |
| `VITE_PROXY` | Remove dev proxy reliance; use full API URLs with `[permissions].net = ["api.example.com"]` + `net.fetch` on desktop (or CORS-enabled endpoints on Web). |
| `PROCESS_ENV` | Replace `process.env.*` with `globalThis.__POTTO_ENV__.*` or explicit constants. |
| `HTML_CSP_REMOVED` | Nothing to do: `[permissions].net` limits network access. For stricter rules, add a `<meta http-equiv="Content-Security-Policy">` again; `runtime.blocked_by_app_csp` in `potto verify` names what it blocks. |
| `ICON_PNG_OPTIONAL` | If only an SVG favicon exists and you want a crisp macOS `.app` icon, generate a 512×512 `icon.png` and set `icon = "icon.png"` in `app.toml`. |

### Performance & Compatibility Tips
- **On-demand imports**: Where possible, prefer modular subpaths (`echarts/core`, `echarts/charts`, `highlight.js/lib/core`, `antd/es/*`, `date-fns/*`) so `potto sync` AST tree-shaking keeps `.potto/pkg` and `app.pak` small.
- **Extensionless relative TS/TSX imports** (`import App from "./App"`, `import { X } from "./components"`) are natively resolved by `potto` across dev, `.app`, `.exe`, and static Web — no need to rewrite them unless an import target is genuinely missing.
- **Keep desktop + web parity**: Store app data via `potto:sys` `fs` (`./data/...` — automatically backed by `localStorage` in Web builds!) or guard SQLite (`db`) behind `if (env === "desktop")`.

---

## Step 3: Re-Sync Dependencies & Static Check

After resolving `todos[]`, re-run sync (so any newly added/removed imports are reflected in `.potto/pkg` and `potto.lock`) and static AST check:

```bash
potto sync <potto-dst-dir> --json
potto check <potto-dst-dir> --json
```

Confirm `"ok": true` and `"diagnostics": []`.

---

## Step 4: Headless Desktop Verification Loop (`migrated` Profile)

`potto migrate` automatically writes `[verify] profile = "migrated"` into `app.toml`, so `potto verify` catches real crashes and missing local assets without false-positive blockers on legacy `console.error`, third-party library eval fallbacks, or intentional floating overlays:

```bash
potto verify <potto-dst-dir> --screenshot <potto-dst-dir>/screenshots/migrated.png --json
```

1. Confirm `"ok": true` and zero `blockers` (inspect any `advisories` to decide whether they are genuine migration issues or benign legacy behavior; optionally add `[[allow]]` rules in `potto.verify.toml`).
2. **Visually inspect** `screenshots/migrated.png` (via `read_file`) to confirm styling, icons, fonts, charts, and layout match the original Vite app. Note: SVG/Canvas chart libraries with mount animations (e.g. Recharts) may take ~500–1500 ms to draw curves; if an immediate screenshot shows empty axes, wait briefly or trigger an action and re-capture.
3. Exercise key interactive flows with `potto act --dir <potto-dst-dir> <click|type|set|key|mock-dialog|eval-js> ... --json` (or write key flows as `[[contract]]` in `potto.verify.toml` and re-run `potto verify`).
4. Stop the project daemon cleanly when done: `potto stop <potto-dst-dir> --json`.

---

## Step 5: Package & Verify Multi-Platform Deliverables

```bash
# macOS native standalone .app (~1.3–3 MB with potto-runtime + .icns + codesign)
potto pack <potto-dst-dir> --target macos -o <potto-dst-dir>/dist --json

# Static Web SPA (CSS shims + browser bridge + offline __pkg__)
potto pack <potto-dst-dir> --target web -o <potto-dst-dir>/dist --json

# Optional local static preview (zero Node.js)
potto serve <potto-dst-dir>/dist/<name>-web --port 4173
```

Confirm `sign_verified: true` on macOS and zero HTTP 404 / console errors on the static Web bundle. If migrating in-place, only delete legacy `node_modules/`, `package.json`, `vite.config.*`, and `tsconfig*.json` **after** both desktop and Web verification pass.
