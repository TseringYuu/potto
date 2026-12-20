# Changelog

All notable changes to `potto` are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

---

## [0.4.0] - 2026-12-21

### Added
- **Zero-Node app scaffolder (`potto init` & `potto_init` MCP tool)**:
  - Scaffolds clean `minimal`, `ts`, and `react` projects using native CSS + CSS custom properties (zero Tailwind), `[window] background`, `potto.verify.toml` starter contracts, `tsconfig.json`, and auto-generated `.potto/potto-sys.d.ts`.
- **Auto-generated TypeScript declarations (`.potto/potto-sys.d.ts`)**:
  - Automatically written and kept fresh by `potto init`, `potto add`, `potto sync`, `potto check`, and `potto migrate` so AI agents and IDEs always know the exact parameter and return types of `"potto:sys"` and `window.potto`.
- **Native macOS menu bar & zero-flash window background (`potto-runtime` stays `1.3 MB`)**:
  - Installs standard macOS `App` / `Edit` / `Window` menus in standalone `.app` and visible `potto dev` windows so native `Cmd+C/V/X/A/Z/Shift+Z/M/W/H/Q` responders work out of the box inside `WKWebView`.
  - Adds optional `[window] background = "#0b0d12"` hex color applied natively to `NSWindow` and `wry` (`WKWebView` / WebView2) to eliminate dark-mode first-frame white flashes with zero CSS injection.
  - Adds `Event::LoopDestroyed` child-process cleanup safety net and Windows `CREATE_NO_WINDOW` (`0x0800_0000`) + `PATHEXT` hardening across `exec.run`, `exec.spawn`, and standalone `net.fetch`.
- **Resilient cross-project offline package cache & mirror fallback**:
  - Reports `global_cache_hits` and `network_fetches` in `SyncReport`, supports `POTTO_CACHE_DIR`, `POTTO_NO_CACHE`, `POTTO_REGISTRY`, and `POTTO_FALLBACK_REGISTRY`, and adds automatic 3-attempt exponential-backoff retry on transient network / HTTP 429 / 5xx errors.
- **Performance probes & pure-Rust PNG visual regression diff in `potto verify`**:
  - Collects `perf` telemetry (`dom_nodes`, `load_ms`, `dom_content_loaded_ms`, `first_paint_ms`, `js_heap_mb`) with optional `max_dom_nodes` / `max_load_ms` budgets in `potto.verify.toml`.
  - Adds `--baseline <png>`, `--max-diff-pct <f64>`, and `--diff-out <png>` (CLI, MCP, and `potto.verify.toml`) powered by a zero-bloat `dev-cli`-only PNG decoder/encoder and red-highlight diff renderer.
- **Automated 16-package open-source compatibility matrix (`scripts/run-compat-matrix.py` & `docs/compatibility.md`)**:
  - Measured 16/16 end-to-end passes (React 19, Preact, Vue 3, Zustand, Lucide, ECharts, Three.js, Marked, highlight.js, KaTeX, Zod, date-fns, D3, Immer, clsx, `@tanstack/react-table`) across `sync` -> headless `verify` -> `--verified` macOS `.app` (`1.27–1.60 MB`) & static Web packing.
- **Distribution & CI hardening**:
  - Updated CI & Release workflows and `install.sh` / `install.ps1` to build, clippy-lint, test, and package all 3 binaries (`potto`, `potto-runtime`, `potto-tailwind`) with a hard CI size budget on `potto-runtime` (`<= 1.6 MB` macOS).
  - Added Homebrew tap formula template (`packaging/homebrew/potto.rb`) and MCP Registry manifest (`packaging/mcp-server.json`).
- **Contract-first verification (`potto verify` CLI & `potto_verify` MCP tool)**:
  - Layer 1 static proofs via embedded `oxc`: `syntax.oxc`, `csp.no_dynamic_eval` (third-party `.potto/pkg/` is always non-blocking Advisory), `permissions.undeclared_api`, and `deps.unlocked_import`.
  - Layer 2 overlay-aware headless runtime invariants (`runtime-js/inspect.js` now distinguishes intentional `fixed`/`sticky`/elevated `z-index`/dialog/popover overlays via `intentional_overlay: true`, adds `selectors`, `viewport_overflow_x`, and 2D/WebGL `canvas` non-blank probing).
  - Layer 3 declarative `potto.verify.toml` `[[contract]]` assertions (`requires → actions → ensures`, including `prev_number('#sel') + delta` postconditions, strict `#[serde(deny_unknown_fields)]`, and post-contract `--screenshot` capture) plus deterministic seeded interactive fuzzing (`--fuzz <N> --seed <u64>`).
  - Layer 4 source-hash-bound `.potto/verdict.json` receipt, automatic regression detection with `potto rollback` hint, auditable `[[allow]]` exemptions, and optional opt-in `potto pack --verified` gate (plain `potto pack` never blocks; `potto.verify.toml` and `potto.verdict.json` are excluded from packaged bundles).
  - Three verification profiles (`migrated`, `standard`, `strict`): `potto migrate` automatically writes `[verify] profile = "migrated"` into `app.toml` so migrated legacy apps suffer zero false positives.
- **Reachability-graph dependency packing (`src/core/pack_graph.rs`)**:
  - `potto pack` (macOS, Windows, and Static Web) now traces the live dependency graph from `entry`, `icon`, `[build].raw_dirs`, `[build].include`, and scoped `./subpath` `fs_read` entries across HTML tags, `oxc` JS/TS/JSX/TSX static & dynamic `import()` / `new URL` / local `fetch` / JSX asset refs, and CSS `@import` / `url(...)` — excluding unreferenced repo files (`docs/`, `README.md`, `scripts/`, unused modules) automatically.
- **Standalone zero-Node `potto-tailwind` companion compiler (`~410 KB`)**:
  - New `potto` apps are guided to use clean native CSS (zero Tailwind).
  - Migrated legacy Tailwind apps trigger a mandatory `user_decision_required` gate in `potto migrate` (1: refactor to native CSS [recommended]; 2: opt into `[build] tailwind = true` using the zero-Node `potto-tailwind` companion binary; `potto-runtime` stays `1.3 MB` with zero Tailwind code).
- **Desktop runtime & CLI-wrapping host upgrades (`potto-runtime` stays `1.3 MB`)**:
  - Bidirectional streaming child processes (`exec.which`, `exec.spawn`, `exec.write`, `exec.closeStdin`, `exec.kill`, `exec.onOutput`, `exec.onExit`) with strict LF framing, enriched GUI `PATH`, and automatic child reaping on exit.
  - Scoped `$HOME` / `~/subpath` FS policy roots (bare `~` rejected), `fs.homeDir`, `fs.exists`, `fs.rename`, native macOS OS Trash `fs.trash`, `mtime_ms` on `fs.list`/`fs.stat`, and directory-tree `$DIALOG` writes on `dialog.openDir`.
  - Native overlay titlebar window dragging (`[data-potto-drag-region]`, `[data-tauri-drag-region]`, `-webkit-app-region: drag`, double-click maximize, `win.startDragging`, `win.toggleMaximize`), native close guard (`win.setCloseGuard`, `win.onCloseRequested`, `win.close`), fullscreen queries/events (`win.isFullscreen`, `win.onFullscreenChanged`), native WebView zoom (`win.setZoom`), full drag-drop hover lifecycle (`drop.onDragEvent`), and multi-select `dialog.openFile({ multiple: true })`.
  - `[build].raw_dirs` for verbatim non-WebView scripts (e.g. `resources/`), plus Tauri v2 metadata/icon/resource auto-import in `potto migrate`.

---

## [0.3.1] - 2026-12-18

### Security & Hardening
- Enforce full `AppManifest::validate_fields()` in standalone `potto-runtime` before creating app data directories (prevents `manifest.id` / `entry` traversal in tampered `app.pak` files).
- Add canonical path-escape guard (`403 Forbidden`) to `potto serve` static file resolution and replace single-read HTTP header parsing with a bounded 16 KB / 5s loop.
- Stream `net.fetch` responses with a hard 8 MB cap in both `reqwest` and standalone `curl` modes; pass `curl` request bodies via concurrent `stdin` pipe (`--data-binary @-`) instead of process `argv`.
- Restrict Unix domain IPC session sockets to `0600` owner-only permissions.
- Reject unsafe path segments in `SnapshotStore::restore(id)`.

### Fixed & Improved
- Align Web `web_bridge.js` `fs.stat()` schema (`{ path, is_dir, is_file, size }` + `NOT_FOUND` on missing) with desktop `fs.stat()`.
- Apply `filters` option to `dialog.saveFile()` in addition to `dialog.openFile()`.
- Offload blocking `fs`, `db`, and `clipboard` RPCs onto `tokio::task::spawn_blocking` and enable SQLite `PRAGMA journal_mode=WAL`.
- Normalize Windows verbatim `\\?\` prefixes and backslashes in `fs.url()` and `/__fs__/` decoding.
- Deduplicate `window.rs` standalone/dev WebView setup and eliminate `shared.write().unwrap()` panic risk.
- Consolidate `IGNORED_DIRS` into `src/core/mod.rs`, eliminate duplicate `potto.lock` reads, and modularize `migrate/`, `import_scan/`, and `deps/`.
- Support `-h` / `--help` uniformly across all 14 CLI subcommands.

### Open-Source Readiness
- Add `LICENSE` (MIT), `SECURITY.md`, `CONTRIBUTING.md`, `CODE_OF_CONDUCT.md`, `THIRD_PARTY_NOTICES.md`, bilingual `README.md` / `README.zh-CN.md`, and `docs/architecture.md`.
- Add Agent Skills (`skills/potto`, `skills/potto-migrate`), Claude Code Plugin Marketplace manifests (`.claude-plugin/`), and zero-Node `install.sh` / `install.ps1` installers.
- Add automated multi-architecture GitHub Release workflow (macOS Apple Silicon & Intel, Windows x64 + `SHA256SUMS.txt`).

---

## [0.3.0-beta.3] - 2026-12-18

### Added
- `potto migrate` CLI command and `potto_migrate` MCP tool to convert Node.js + Vite + React/Preact/Vue projects to zero-Node `potto` (auto-migrates `package.json` deps, `tsconfig`/`vite.config` `@/*` path aliases, `.env` `VITE_*` & `import.meta.env`, `.json` imports, static asset URL imports, and `public/` assets, while emitting structured `todos[]` for bundler-specific idioms).
- `potto-migrate` Agent Skill runbook validated end-to-end on a real Node.js + Vite 6 + React 19 + TypeScript app (`153 MB → 7.5 MB` workspace, `2.06 MiB` signed `.app`).

---

## [0.3.0-beta.2] - 2026-12-18

### Fixed
- Use native HTML element prototype `value` setters + `InputEvent` in `potto act type` so React 18/19 controlled inputs trigger `onChange` cleanly.
- Neutralize frozen CSS transitions and synthesize `animationend`/`transitionend` via the 60 FPS Rust rAF clock in `--headless` mode (fixes theme switches, progress bars, and Ant Design `rc-motion` modals).
- Resolve extensionless relative TS/TSX/JS/JSX and directory `index.*` imports across dev, `app.pak`, and static Web exports.
- Upgrade generic CJS named-export bridge to read from the full CJS namespace `G` before `G.default ?? G` unwraps function defaults (fixes `antd/es/input-number` / `@rc-component/mini-decimal`).
- Suppress false-positive `TEXT_TRUNCATION` warnings in `potto inspect` for intentional `text-overflow: ellipsis; white-space: nowrap`.
- Avoid upscaling 512 px source icons to 1024 px when generating macOS `.icns`, cutting icon bundle size in half.

---

## [0.3.0-beta.1] - 2026-12-18

### Added
- **First-class Static Web parity**: `runtime-js/web_bridge.js` (`env: "web"` with graceful fallbacks for `fs`, `dialog`, `clipboard`, `net`, `win`, `drop`, `events`), static CSS import materialization (`__potto__/css_<hash>.js`), and zero-Node `potto serve` HTTP/1.1 preview server.
- **macOS custom icons & headless dialog mocking**: `icon = "icon.png"` auto-conversion to `.icns` via `sips`/`iconutil`, and `potto act mock-dialog <path|--cancel>` with dynamic `$DIALOG` grants.
- **Windows stub discovery & CI matrix**: Auto-discover `potto-runtime-windows-x64.exe` via `--runtime`, `POTTO_WINDOWS_RUNTIME`, sibling binary, or `~/.cache/potto/runtimes/`.

---

## [0.2.0-beta.1 – beta.6] - 2026-12-17 / 2026-12-18

### Added
- Zero-Node npm ESM ecosystem (`[deps]`, `potto add`, `potto sync`, SHA-256 `potto.lock`) with 5-layer AST on-demand subpath & barrel tree-shaking (`-50%` to `-98%` savings across 11/11 verified open-source stacks), CSS `@import`/`url()` offline `.woff2` font mirroring, and generic CJS named-export bridging.
- Dual-binary split via Cargo features producing the `~1.25 MB` standalone `potto-runtime` stub (zero `oxc`, zero `reqwest`/`rustls`, system `libsqlite3` on macOS).
- Native Rust 60 FPS headless `rAF` clock, WebGL `preserveDrawingBuffer` shim, multi-key chords with `--hold-ms`, and instant `oxc` syntax precheck for `eval-js`.

---

## [0.1.0] - 2026-12-17

### Added
- Initial content-agnostic `potto` kernel: `wry` + `tao`, embedded `oxc` TS/JSX/TSX transpiler, `PermissionPolicy`, `potto:sys`, persistent non-focus-stealing session host, native GPU screenshots, Shadow-piercing `inspect.js`, atomic `patch`/`rollback`, MCP stdio server, and zero-compiler packaging.
