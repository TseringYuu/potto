# Changelog

All notable changes to `potto` are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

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
