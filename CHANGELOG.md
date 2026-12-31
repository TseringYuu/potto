# Changelog

All notable changes to `potto` are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

---

## [0.11.0] - 2026-12-31

Hardened `potto verify` desktop geometry & native chrome auditing, out-of-the-box 2D WebGL/Canvas game & physics engine compatibility (`pixi.js` v8, `phaser`, `matter-js`, `gsap`, `kaplay`, `canvas-confetti` — **22/22** live matrix), and macOS WebView `WebContent` crash observability — keeping `potto-runtime` at **1.54 MiB** on macOS arm64.

### Hardened — `potto verify` Desktop Geometry, Native Chrome & Fuzz Invariants
- **Fixed-shell vertical & non-scrolling `overflow: hidden` clipping (`runtime-js/inspect.js`, `cli/verify/mod.rs`)**: `ui.no_overflow` now catches vertical overflow in fixed (`100%` / `overflow: hidden`) desktop shells, horizontal overflow previously masked by `body { overflow: hidden }`, and interactive controls or `<canvas>` elements clipped by non-scrolling containers — promoted to `Blocker` in `standard` and `strict` (`Advisory` in `migrated`), while exempting CSS-translated offscreen carousels and collapsed `0px` accordions.
- **`titlebar = "overlay"` traffic-light collision guard & safe-area CSS variables (`host/window.rs`, `runtime-js/inspect.js`, `cli/verify/mod.rs`)**: injects `:root { --potto-titlebar-safe-left: 78px; --potto-titlebar-safe-top: 38px }` on macOS overlay windows and flags top-left interactive controls colliding with the `0..76 × 0..34` traffic-light zone as `ui.titlebar_occlusion` (`Blocker` in `standard`/`strict`, skipped automatically on simulated mobile Web viewports narrower than `min_width`).
- **Automatic `(min_width, min_height)` viewport sweep (`core/manifest.rs`, `cli/verify/mod.rs`)**: resizable apps declaring `min_width`/`min_height` in `app.toml` automatically verify both `(width, height)` and `(min_width, min_height)` (with `ResizeObserver`/rAF settling and un-clamped headless window resizing).
- **Fuzz layout regression & contract ergonomics (`cli/verify/contracts.rs`, `runtime-js/inspect.js`)**: `--fuzz` now catches newly introduced `ELEMENT_OVERLAP`, `TITLEBAR_OCCLUSION`, and `VIEWPORT_OVERFLOW` regressions in `standard` and `strict`; `[[contract]]` predicates accept natural `not <predicate>` syntax (`not visible(...)`, `not clickable(...)`, etc.); `click` on `<canvas>`/`<svg>` dispatches center-coordinate `pointerdown`→`mouseup`→`click` events.

### Fixed — Game Engine Bundling, WebView Crash Observability & CLI Polish
- **PixiJS v8 singleton & zero-`unsafe-eval` CSP compatibility (`core/deps/mirror.rs`)**: mirrors `pixi.js` with `bundle=false` (eliminating duplicate `BatcherPipe` registrations across dynamic WebGL/WebGPU chunks), externalizes `pixi.js` across `@pixi/*` packages, and auto-injects `pixi.js/unsafe-eval` so standard `import { Application } from "pixi.js"` works out of the box under strict `script-src 'self'` CSP.
- **WebView renderer crash observability (`host/macos_hooks.rs`, `host/window.rs`, `cli/verify/mod.rs`)**: hooks `WKNavigationDelegate` `webViewWebContentProcessDidTerminate:` so `WebContent` crashes / WebGL OOMs never hang headless `eval`/`inspect`/`act`/`verify`, reporting `runtime.renderer_crashed` and auto-reloading visible windows.
- **CLI & cross-pack ergonomics (`cli/mod.rs`, `cli/mcp.rs`, `pack/windows.rs`)**: added `potto inspect --wait-ms <ms>` (`wait_ms` in `potto_inspect` MCP) and clear actionable diagnostics when `--download-runtime` hits an unpublished release version.

---

## [0.10.0] - 2026-12-29

Fixes from a review of the whole repository: who may call `potto:sys`, failures that were reported as `ok: true`, and code that only packaged apps run and no test covered. `potto-runtime` is **1.54 MiB** on macOS arm64.

### Changed — Check These When You Upgrade
- **`notify` and `shortcut` permissions (`policy.rs`)**: desktop notifications and global hotkeys are off by default like everything else. Apps that use them need `notify = true` / `shortcut = true` in `[permissions]`; `potto verify` reports calls without it as `permissions.undeclared_api`.
- **Links to other sites (`host/navigation.rs`)**: `http`, `https`, `mailto` and `tel` links open in the default browser instead of replacing the page of the app. `window.open` and `target="_blank"` open no windows of the app; use `win.open`.
- **The CSP of an app counts (`html_inject.rs`)**: since 0.7.0, `<meta http-equiv="Content-Security-Policy">` tags were removed from pages. They now apply on top of potto's own policy. `runtime.blocked_by_app_csp` in `potto verify` names what they block, and `potto migrate` leaves out those written for the previous platform (`HTML_CSP_REMOVED`).
- **`potto.lock` is binding (`core/deps/`)**: files in `.potto/pkg/` that differ from it are restored, version ranges keep the version they were locked with, and other code from the registry for unchanged dependencies is an error until `potto sync --force` accepts it. The lock has a new field, `resolved`; older ones still work.
- **`potto patch` and `potto rollback` (`cli/patch.rs`, `snapshot.rs`)**: a patch that fails exits with 1 and names the `stage`; an inspection that finds errors counts as a failure without `--atomic` too. `potto rollback` without an id goes to the state before the current one, and returns the snapshot of the current one as `backup`.
- **SQL (`sys/db.rs`)**: `ATTACH` and `VACUUM INTO` only work with in-memory databases. More than one statement in `db.query`, or in `db.exec` with parameters, is an error; the rest used to be skipped without a word.
- **Paths (`policy.rs`)**: `fs.homeDir()`, `fs.dataDir()` and the directories in `app.paths()` need a file, `exec` or `pty` permission.
- **Windows runtime cache (`pack/windows.rs`, `install.sh`)**: the cached stub has the version in its name, and one of another version is not used any more. Run `install.sh` again, or `potto pack --target windows --download-runtime`.
- **`potto serve` (`cli/serve.rs`)**: other websites can no longer read what it serves, and hidden files such as `.env` are answered with 404.

### Fixed — Sandbox
- **Pages from elsewhere had all permissions of the app (`host/window.rs`, `host/navigation.rs`)**: one click on an external link was enough. The host now checks which page or frame a call comes from, and `win.open` compares the whole origin instead of the beginning of the URL.
- **Files outside the sandbox**: `ATTACH` reached any database file (`sys/db.rs`), and a symlink that leads nowhere yet let `fs.writeText` create its target (`policy.rs`).
- **Shell denylist (`policy.rs`)**: covers more shells, and names such as `PowerShell.EXE` or `bash.cmd`.
- **Bundled SQLite**: `rusqlite` 0.41 fixes RUSTSEC-2026-0459.
- **Downloaded Windows runtime (`pack/windows.rs`)**: has to match the `SHA256SUMS.txt` of its release.

### Fixed — Packaging
- **Windows (`runtime_main.rs`, `pe.rs`, `pak.rs`)**: apps start without a console window, say in a dialog why they cannot start, and still start after `signtool` has signed them.
- **macOS (`pack/macos/sign.rs`, `pack/sidecar_dir.rs`)**: `potto pack` fails if signing, notarizing or stapling does. Sidecar directories keep their symlinks, and sidecars keep their entitlements or get those of `[sidecars.<name>] entitlements`.
- **Static Web (`pack/web.rs`, `html_scan.rs`)**: only real references are rewritten, not every occurrence of a file name. The output also works in a subdirectory, every HTML page gets the browser bridge, and files that are missing are listed in `warnings`.
- **`net` in packaged apps (`sys/net/`)**: `curl` now behaves like the client used in development: no `~/.curlrc`, no URL globbing, `HEAD` without waiting for a body, no `Authorization` or `Cookie` after a redirect to another host, and an error when a stream breaks off.
- **Smoke test**: `POTTO_SMOKE_TEST=1` starts a packed app without showing a window; the exit code says whether its page started.

### Fixed — Runtime
- **Large writes to terminals and processes (`sys/input_queue.rs`)**: a program that does not read its input no longer blocks the app and its shutdown.
- **What a page starts ends with it (`sys/page.rs`)**: processes, terminals, watchers and streams end when their page reloads or its window closes.
- **Every HTML page of an app has `potto:sys` (`host/protocol.rs`)**: not only the entry.
- **`net.fetchStream` (`bridge.js`)**: streams of two windows no longer interrupt each other, and `.onDone` works as documented, as another name for `.onEnd`.
- **`fs.trash` (`sys/trash.rs`)**: uses the trash of the system on macOS and Windows, and rejects if a file cannot go there instead of deleting it.
- **`fs.url` (`host/protocol.rs`)**: reads in parts and supports `Range`, so that large videos play and seek.
- **`exec.run` (`sys/exec.rs`)**: output beyond 2 MB is dropped while it is read, not afterwards.
- **Sidecars (`sys/sidecar.rs`)**: `sidecar.stop` also cancels a restart that is about to happen.
- **`fs.unwatch` (`sys/watch.rs`)**: waits for the last events before it lets go of their memory. Without that, the app could crash.
- **Windows terminals (`sys/pty.rs`)**: `pty.onExit` also fires when the shell ends by itself.
- **Close guard on macOS (`host/macos_hooks.rs`)**: Cmd+Q, quitting from the Dock and logging out ask `win.onCloseRequested` as well.

### Fixed — Agent Loop
- **A page that hangs is an error (`host/window.rs`)**: `eval`, `inspect`, `act` and `verify` say so after 10 seconds (Windows: 15). The session goes on once the code is fixed.
- **Sessions on Windows (`cli/client.rs`)**: a command that starts a session (`eval`, `inspect`, `act`, `patch`) no longer passes on the output it writes to, or that of the shell around it. Whoever reads such an output to its end, as agents do, had to wait until the session ended.
- **Snapshots (`snapshot.rs`)**: `potto rollback` no longer deletes files that are in no snapshot, and restores permissions and symlinks. The command in a regression report leads to the version that passed, which is kept. Commands that run at the same time no longer get in each other's way.
- **`potto patch --atomic` (`cli/patch.rs`)**: every failure restores the app, also one while dependencies are downloaded. That used to leave `.potto/pkg/` empty.
- **`potto migrate` (`cli/migrate/backup.rs`)**: without `--out`, the original of every file that is changed or removed goes to `backup_dir` (`.potto/migrate-backup`) first.
- **Animations (`bridge.js`)**: headless screenshots show the end of a CSS animation. Content that fades in no longer counts as a blank page.
- **`potto dev` (`host/watcher.rs`, `host/session.rs`)**: files that the app writes to its `fs_write` directories do not reload it, and a session of the same app that is already running is ended instead of cut off.
- **`potto add` (`core/deps/`)**: keeps the comments and the order of `app.toml`, and the versions of all other packages.

### CI & Release
- **`release.yml`**: a tag is only published if all of CI passes. Actions are pinned to a commit, and only the publishing job may write.
- **`ci.yml`**: tests and lints `potto-runtime` as it is shipped, starts a packed app, and on Windows signs it and starts it again. Nine new live WebView tests (`e2e_39`–`e2e_47`).

---

## [0.9.0] - 2026-12-27

Zero-compile native backend primitives (`pty`, `fs.watch`, bundled `sidecars`), full-fidelity HTTP sidecar hosting & authentication hardening (validated by full upstream Code - OSS 1.152.0 packaging), and `[verify] wait_for` readiness gating — keeping `potto-runtime` at **1.50 MiB** on macOS arm64.

### Added — Zero-Compile Native Desktop Primitives (`potto:sys`)
- **Native PTY (`src/sys/pty.rs`)**: POSIX `posix_openpt`/`TIOCSWINSZ` on macOS/Unix and Win32 ConPTY (`CreatePseudoConsole` + `STARTF_USESTDHANDLES` headless stdio attachment) on Windows; `pty.spawn`/`write`/`resize`/`kill`/`list`/`onData`/`onExit` with `[permissions].pty` (`bool | Vec<String>`) sandboxing and guaranteed shutdown cleanup.
- **Native File Watcher (`src/sys/watch.rs`)**: macOS `CoreServices` `FSEventStream` and Windows Overlapped `ReadDirectoryChangesW` (4-byte aligned buffer) with debounced `fs.watch`/`fs.unwatch`/`fs.onWatch` inside `[permissions].fs_read`.
- **Bundled Sidecar Runtime & Packaging (`src/sys/sidecar.rs`, `src/pack/macos.rs`, `src/pack/windows.rs`, `src/pack/web.rs`)**: `[sidecars.<name>]` supporting single binaries and `bundle_dir` multi-file runtimes, `jsonl` RPC + push events, `http` auto-port loopback with `POTTO_SIDECAR_TOKEN` & `X-Potto-Sidecar-Token`, `raw` stdin/stdout, `auto_start`, `restart = "on-failure"`, recursive Mach-O codesigning in macOS `.app`, and Windows `sidecars/` + portable `.zip` + NSIS bundling.

### Hardened — HTTP Sidecar Boot, Top-Level Auth Bridge & Autonomous Migration Guidance
- **Auto-start readiness synchronization (`src/sys/sidecar.rs`)**: eliminates cold-boot `ECONNREFUSED` races between `auto_start` HTTP sidecars and fast `app.pak` boots via `tokio::sync::watch::channel` + per-sidecar spawn gating.
- **macOS ATS loopback & top-level auth bridge (`src/pack/macos.rs`, `src/core/html_inject.rs`, `src/host/window.rs`)**: automatically adds `NSAppTransportSecurity/NSAllowsLocalNetworking = true` to macOS `.app` `Info.plist` and `http://127.0.0.1:*` + `ws://127.0.0.1:*` CSP when HTTP sidecars are declared, and auto-injects `BRIDGE_JS` on top-level `http://127.0.0.1` windows so `SameSite=Lax` token-authenticated sidecars keep `window.potto` and `potto verify` working natively.
- **Verify & migrate improvements (`src/cli/verify/*`, `src/cli/migrate/*`)**: added `[verify] wait_for` / `wait_for_ms` selector readiness polling before initial DOM audits, skipped `sidecars.*.bundle_dir` in static user-script auditing, added autonomous `SIDECAR_HOSTING` / `MIGRATE_PTY` / `MIGRATE_FS_WATCH` migration guidance, and expanded E2E coverage to 38 live WebView tests (`e2e_33`–`e2e_38`).

---

## [0.8.0] - 2026-12-23

Full desktop/Web runtime parity, production packaging (`--dmg`, `--notarize`, `--installer`), and contract-first `potto verify` hardening backed by 190 automated unit + live WebView E2E tests and a 38-app real-world zero-regression sweep.

### Added — Desktop Native Capabilities & Multi-Window Parity (`potto:sys`)
- **Multi-window management (`win` in `host/window.rs`, `bridge.js`, `web_bridge.js`)**: `win.open({ label, title?, url?, width?, height?, resizable?, titlebar? })`, `win.list()`, `win.focus(label?)`, `win.emit(target, event, payload)`, `win.onMessage(cb)` with clean Web `BroadcastChannel` fallback.
- **Native desktop chrome (`menu`, `tray`, `shortcut`, `notify`)**: application menu bar (`menu.set`/`onClick`), system tray / status bar (`tray.set`/`remove`/`onClick`), global hotkeys (`shortcut.register`/`unregister`/`list`/`onTrigger`), and OS notifications (`notify.send`).
- **True chunked SSE streaming (`net.fetchStream`)**: zero-CORS chunked UTF-8 streaming with `AsyncIterable<string>`, `.abort()`, `.onChunk`, `.onDone`, `.onError`, and 5× TLS retry resilience.
- **Persistent app data & updater (`app.paths`, `app.checkUpdate`, `$DATA`)**: `app_data = true` grants OS-standard `$DATA` paths with persistent SQLite WAL connection pooling (`src/sys/db.rs`) and automatic isolation during `potto verify --fresh-storage` (including relative `./data` sandbox redirection).
- **Distribution packaging (`src/pack/macos.rs`, `src/pack/windows.rs`)**: macOS `--dmg`, `--sign`, `--notarize` support; Windows portable `.zip` + per-user NSIS `--installer` script generation; monorepo frontend subdir auto-detection in `potto migrate`.

### Hardened — Deterministic Pre-Gate `potto verify` & Adversarial Test Suite
- **Full-DOM & media probes (`runtime-js/inspect.js`, `bridge.js`)**: decoupled compact DOM tree (`treeBudget=160`) from full-DOM audit (`auditBudget=4000`, depth `32`, `300` interactive boxes); added `ui.broken_image` (`naturalWidth == 0`), `runtime.stylesheet_failed`, `ui.font_load_failed`, `ui.placeholder_leak` (`NaN` / `[object Object]` / `undefined` outside code/editors), ancestor-aware `isElementVisible`, Shadow-DOM hit-test `isElementClickable`, dense `Uint32Array` canvas scanning, and `pointer-events: none` / `aria-hidden` overlap exclusion.
- **Layer 0–1 static proofs (`static_audit.rs`, `spec.rs`)**: added `static.missing_local_import`, `static.missing_html_asset`, static literal `exec`/`net` policy validation, upfront `potto.verify.toml` spec/predicate/action validation even in `--static-only`, and glob-aware `[[allow]] selector` matching.
- **Expanded contract DSL & auto-polling (`contracts.rs`)**: added `clickable()`, `has_class()`/`!has_class()`, `img_loaded()`, `moved()`, `attr()`/`prev_attr()`, `style()`/`prev_style()`, `no_failed_requests`, `no_console_errors`, inline `{ op = "assert", predicate }`, automatic async settle-polling, and `fuzz.missing_resource` 404 detection.
- **Visual diff masking & blank-screen guard (`visual_diff.rs`, `verify/mod.rs`)**: DPR-agnostic `mask_selectors` + `ignore_rects`, automatic `ui.blank_screenshot` solid-color guard (runs even without `--screenshot`), `--initial-screenshot`, `--viewport WxH`, per-contract `screenshot`, and per-viewport `Verdict.viewports` metrics.
- **Release & CI alignment**: unified release asset naming (`potto-<tag>-<target>` + `SHA256SUMS.txt`) across `release.yml`, `install.sh`, `install.ps1`, and Homebrew Formula; added 32 live WebView adversarial E2E integration tests (`tests/verify_e2e.rs`).
- **Windows 11 WebView2 & headless parity (`src/host/windows_chrome.rs`, `src/pack/windows.rs`, `src/host/window.rs`, `runtime-js/bridge.js`)**: native Win32 menu/tray/hotkey/notification FFI (zero subprocesses), pure-Rust PNG-to-ICO + PE `VS_VERSION_INFO`/`RT_GROUP_ICON` embedding + NSIS WebView2 Runtime check, single-load hermetic `EphemeralVerifySession` boot (eliminating double-load storage races & cutting E2E runtime by ~2×), Win32 headless viewport restoration & `Screen.prototype` clamping on low-resolution CI displays, benign Chromium `ResizeObserver loop` filtering, and automatic macOS AppleDouble (`._*`) skip across directory walkers.

---

## [0.7.0] - 2026-12-22

Pure zero-Node core hardening driven by a 20-repository blind migration stress test (~313k combined GitHub stars). Ships strictly two binaries (`potto` + `potto-runtime` at **1.27 MiB**, zero official compiler plugins).

### Hardened — Pure Zero-Node Core Runtime & Host (`potto-runtime` stays ≤ `1.5 MiB`)
- **Per-app origin isolation (`host/mod.rs`, `protocol.rs`, `window.rs`)**: isolates every app under `potto://<sanitized-app-id>/` (macOS/Linux) and `https://potto.<sanitized-app-id>.localhost/` (Windows) so `localStorage`, `IndexedDB`, and `CacheStorage` never leak across apps.
- **Clean hot reload (`window.rs`)**: reloads via `window.location.reload()` without injecting `?__potto_reload=N` query strings, preserving `HashRouter` URLs (`#/route?tab=1`) and `location.search`.
- **Media MIME types & deduplicated CSP (`protocol.rs`, `serve.rs`, `html_inject.rs`)**: adds audio/video/font/3D MIME types (`.mp3`, `.wav`, `.ogg`, `.flac`, `.m4a`, `.mp4`, `.webm`, `.avif`, `.otf`, `.eot`, `.gltf`), adds `data: blob:` to `style-src` and `font-src`, and strips preexisting `<meta http-equiv="Content-Security-Policy">` tags before injecting Potto's unified CSP.
- **Dedicated Module Web Worker ESM & static asset imports (`transpiler.rs`, `pak.rs`, `pack/web.rs`)**: lowers `import asset from "./foo.{png,svg,mp3,woff2,...}"` to `new URL(..., import.meta.url).href`, rewrites bare npm specifiers via `import_map` so Module Web Workers work without document importmaps, and rewrites `new URL("./w.ts", import.meta.url)` -> `.js` in static Web exports.
- **Reachability pack graph (`pack_graph.rs`)**: packs explicitly referenced `dist/` files without sweeping unreferenced `dist/` bundles, traces inline `<style>` `url(...)` inside HTML, probes bare relative asset literals (`'LDR_LLL1_0.png'`, `'music.mp3'`) when present on disk, and emits warnings for non-literal dynamic `import(...)`.
- **`potto sync` mirror & CJS bridge (`mirror.rs`, `cjs_bridge.rs`, `import_scan/mod.rs`)**: auto-wraps bare JS-imported CSS npm packages into `.css.mjs` shims, strips `/* esm.sh ... */` banners before fixpoint SHA-256 module dedup, auto-pins same-`@scope/*` & peer families (`@react-three/fiber`, `prosemirror-*`, `markdown-it`, etc.), resolves bare transitive subpaths, supports `npm:real-pkg@ver` aliases in `[deps]`, marks implicit `react-dom/client` / `react/jsx-runtime` as fallback roots for React 16/17, strips invalid `export { default } from "..."` stubs, and bridges user-code `import * as ns` member accesses.
- **`potto act` / `inspect` / `verify` / static audit (`inspect.js`, `bridge.js`, `window.rs`, `cli/mod.rs`, `verify/*`)**: populates WebKit-safe `keyCode`/`which` and submits `<form>` on `Enter`; supports SVG fallback & `--at x,y` coordinate clicks; accepts `set` alias and fires `keyup` on `type`/`set`; returns trailing expressions and fast-fails syntax errors in `eval-js`; queues cold-start `inspect`/`act` until `boot_ready`; waits 2× rAF before verify screenshots; settles finite headless WAAPI animations; formats `Event` rejections cleanly; scans all nested/ShadowRoot canvases; respects ancestor `overflow-x: hidden/clip`; excludes verify's own screenshot from stale-verdict hashes; fixes relative CSS `@import`, `new onnx.Function(...)`, unguarded `module.exports`, reachable-only `deps.unlocked_import`, and clean `--json` exit behavior.
- **`potto migrate` scaffold (`cli/migrate/*`)**: supports static HTML repos without `package.json`, skips `docs/` only at repo root, suppresses `NODE_ONLY_DEP` errors for `devDependencies`, parses exact versions from `yarn.lock` and `pnpm-lock.yaml`, strips ES2025 `with { type: "json" }` on `.json.ts` conversion, decodes HTML entities in `<title>`, and resolves `tsconfig` `references` + `electron.vite.config.*` aliases.

---

## [0.6.0] - 2026-12-21

Decentralized zero-Node `potto plugin` ecosystem (`tailwind`, `sass`, `vue`) plus 10 converging runtime/mirror/migrator fixes driven by Wave-2 blind migration stress testing across 5 major repositories (~310k+ combined stars: `excalidraw`, `memos`, `jsoncrack`, `chatbox`, `yaak`). `potto-runtime` stays **1.3 MB** (`0 B` added by plugins).

### Added — Decentralized `potto plugin` Store & Zero-Node Companion Precompilers
- **Static verifiable plugin index & host (`registry/plugins.json`, `plugin_host.rs`)**:
  - Declares opt-in companion precompilers cleanly in `app.toml [plugins]` (e.g. `sass = "^0.6"`, `vue = "^0.6"`, `tailwind = "^0.6"`).
  - Adds `potto plugin <search|list|install|remove|run>` CLI commands and the 14th MCP tool `potto_plugin`.
  - Standardizes a language-agnostic JSON stdin/stdout hook protocol (`--plugin-manifest` & `--plugin-run`) invoked automatically in deterministic order (`vue -> sass -> tailwind`) across `sync`, `dev`, `run`, `eval`, `verify`, `check`, and `pack`.
  - `potto pack` reachability tracing (`pack_graph.rs`) and OXC transpiler (`transpiler.rs`) automatically resolve `.vue` -> `.vue.ts` and `.scss`/`.sass` -> `.css` compiled outputs without bundling raw precompiler sources.
- **`potto-plugin-sass` (`src/plugin_sass_main.rs`, optional Cargo feature `plugin-sass`)**:
  - Pure-Rust Dart Sass (`.scss` / `.sass` -> `.css`) powered by `grass` — full `@use "sass:color"`, `@forward`, `@mixin`, `@include`, `@at-root`, variables, nesting, and `_partial.scss` handling with zero Node.js and `0 B` overhead in `potto` / `potto-runtime`.
- **`potto-plugin-vue` (`src/plugin_vue_main.rs`)**:
  - Zero-Node, 100% CSP-strict Vue 3 SFC (`.vue` -> `.vue.ts` + `.vue.css`) precompiler powered by `oxc_parser`.
  - Supports `<script setup lang="ts">`, `defineProps` (runtime & TS interfaces/types), `withDefaults`, `defineEmits`, `defineModel`, `defineExpose`, `defineOptions`, normal `<script>`, `<template>` (`v-if`/`v-else-if`/`v-else`, `v-for`, `v-model` with `.trim`/`.number`/`.lazy`, `v-show`, `@event` modifiers/keys, `:class`/`:style`, `<slot>` & named/scoped slots, custom components), and `<style scoped>` — compiling directly to pure Vue 3 `h(...)` render functions with zero `new Function` / `unsafe-eval`.
- **`potto-tailwind` upgraded to speak `--plugin-manifest` / `--plugin-run`**:
  - Fixes comment-corrupted `/* @tailwind ... */` rewriting, multi-line `@custom-variant { ... }` blocks, `@reference`/`@source` directives, strict entry discovery (never picks component CSS with `@apply`), `--color-*: initial` wildcard resets, `.potto/pkg/*.css` `@theme` scanning, `tailwind.config.*` `colors` + `corePlugins: { preflight: false }`, and `text-pretty` + default sans `font-family`.

### Fixed & Hardened — Wave-2 Converging Runtime, Mirror & CLI Issues (`potto-runtime` stays `1.3 MB`)
- **CSP WebAssembly & Web Worker support (`html_inject.rs`)**: adds `'wasm-unsafe-eval'` to `script-src` and `worker-src 'self' blob: data:` so WASM libraries (`shiki`, `onnx`, `sqlite-wasm`, `elkjs`) and inline `blob:`/`data:` Web Workers run cleanly in WKWebView & WebView2.
- **Nested HTML entry `<base href>` & static Web asset rebasing (`html_inject.rs`, `protocol.rs`, `pack/web.rs`)**: apps with `entry = "src/renderer/index.html"` resolve relative `./index.tsx` and icons cleanly across desktop, `app.pak`, and static Web.
- **Directory dot & double-slash relative imports (`transpiler.rs`, `import_scan/mod.rs`, `pack_graph.rs`)**: resolves `from "."` / `from ".."` -> `./index.ts` / `../index.ts` and collapses malformed `..//foo` double slashes cleanly.
- **CSS `/* ... */` comment-safe scanning & scoped package `@import` resolution (`barrel.rs`, `protocol.rs`, `pack/web.rs`, `mirror.rs`)**: skips commented-out `@import`/`url(...)` rules and resolves bare scoped CSS imports (e.g. `@usememos/ui/styles.css`) against the registry root.
- **Namespace-import CJS bridging (`cjs_bridge.rs`)**: bridges `<ns>.<prop>` member accesses on `import * as ns from "/__pkg__/..."` (fixes `zod/v4` `t.lazy is not a function`).
- **Context-singleton & mirror scale fixes (`mirror.rs`)**: raises `MAX_MIRROR_MODULES` to `8000` with top-5 heaviest package diagnostics, adds family-scoped Context singletons (`@mantine/core`, `@mantine/hooks`, `@mui/material`, `@emotion/*`, `@tanstack/react-query`, `pinia`, `vue-router`, `jotai`, `three`), and protects shared Context cores from barrel over-pruning.
- **Empty clipboard tolerance & atomic `potto add` rollback (`dialog_clip.rs`, `deps/mod.rs`)**: `clipboard.readText()` returns `""` on empty/non-text clipboards instead of rejecting; failed `potto add` restores `app.toml` cleanly.
- **Content-addressed hardlink snapshot deduplication (`snapshot.rs`)**: stores snapshot file blobs under `.potto/snapshots/_blobs/<sha256>` via hardlinks with GC (`MAX_SNAPSHOTS = 5`), cutting `.potto/snapshots/` disk overhead by >90%.
- **Configurable async settle wait (`potto verify --wait-ms <ms>` & `[verify] wait_ms`)**: waits cleanly for async data/WASM hydration before DOM inspection & screenshots.
- **`potto migrate` Wave-2 upgrades (`config.rs`, `transform.rs`, `migrate/mod.rs`)**: supports `pnpm-workspace.yaml` `catalog:` versions, explicit `WORKSPACE_DEP` todos, `NEXT_PUBLIC_*` env vars, Next.js/webpack/sentry/libsql filtering, `@tanstack/react-router` history hint, font URL rewriting (`.woff2`/`.woff`/`.ttf`/`.otf`/`.eot`), `.module.css` alias rewriting, EJS `<% ... %>` detection, `crates-tauri/**/tauri.conf.json` discovery, skips `.test.`/`.spec.`/`.stories.`/`.d.ts`, and emits `recommended_plugins[]` (`sass`, `vue`, `tailwind`).

---

## [0.5.0] - 2026-12-21

Battle-hardening release driven by real-world zero-Node migration stress testing across 5 flagship GitHub repositories (~313k+ combined stars: `clash-verge-rev`, `lossless-cut`, `it-tools`, `drawdb`, `shadcn-admin`).

### Fixed & Hardened — Mirror, Transpiler & Runtime (`potto-runtime` stays `1.3 MB`)
- **Fixed P0 UTF-8 non-char-boundary panic in `barrel.rs`** (`extract_css_asset_spans`): switched CSS `url(...)`/`@import` scanner to pure ASCII byte-slice matching so multi-byte UTF-8 / ZWJ characters (e.g. `@radix-ui/themes`, `@douyinfe/semi-foundation`) never abort `potto sync`.
- **Automatic CSS & JSON ESM wrapping inside mirrored `.potto/pkg/`**:
  - `.mjs` modules inside `.potto/pkg/` that import `.css` (e.g. Semi UI) are rewritten to `/__potto__/css?href=%2F__pkg__%2F...` on desktop AND materialized into standalone `.css.mjs` modules during `potto pack --target web`.
  - JS-imported `.json` modules inside `.potto/pkg/` (e.g. Monaco / `meta-json-schema.json`) are wrapped into valid ESM `.json.mjs` with both `export default` and named top-level exports.
- **User-code CJS named-export bridging (`cjs_bridge.rs`)**: extends automatic CJS named-export synthesis from package-to-package imports to user-app named imports (`crypto-js`, `file-saver`, `@drawdb/node-sql-parser`, `@lexical/*`) and captures `export default <Ident>` wrappers.
- **Large bundle resilience & peer-version pinning (`mirror.rs`)**:
  - Enables `gzip` + `90s` request timeout (`dev-cli` only; `0 B` in `potto-runtime`) so giant bundles like 15 MB `@dbml/core` sync reliably.
  - Passes `&deps=<pkg>@<ver>` peer pinning for peer-sensitive families (`vue`, `@vueuse/*`, `lexical`, `@emotion/*`, `@mui/*`) to prevent dual-version conflicts.
  - Gracefully skips HTTP 404 on unused fallback package roots (e.g. `@tiptap/pm`, `meta-json-schema`) when subpath imports already succeeded.
- **Bare package `@import` scanning in user `.css` files** (`import_scan/mod.rs`, `protocol.rs`, `pack/web.rs`): automatically discovers, mirrors, and rewrites `@import "@radix-ui/colors/gray.css"` in both desktop and static Web targets.
- **TypeScript NodeNext & `.json.ts` transpiler fixes (`transpiler.rs`)**: fixes `.json.ts` -> `.json.ts.ts` double-extension bug and maps relative `.js`/`.mjs`/`.jsx` imports to `.ts`/`.tsx`/`.mts` when the compiled JS doesn't exist on disk.
- **Synthesized JS-entry HTML shell (`html_inject.rs`)**: includes `<div id="root"></div>` so React/Preact JS-entry apps mount cleanly without manual HTML scaffolding.

### Improved — `potto migrate`
- **Rescues runtime-imported `devDependencies` & transitive lockfile packages** (`config.rs`, `migrate/mod.rs`): keeps `@faker-js/faker`, Electron-Vite UI deps (`react`, `@radix-ui/*`), and exact `package-lock.json` versions (`@douyinfe/semi-icons`, `@lexical/*`), and infers `jsx_import_source` AFTER rescue.
- **Multi-importer `.json` + `package.json` conversion (`transform.rs`, `migrate/mod.rs`)**: stops deleting `.json` files mid-loop, emits named `export const <key>` exports alongside `export default`, and synthesizes a safe metadata `package.json.ts` when source code imports `package.json`.
- **Yarn Berry `patch:` & non-registry protocol handling**: extracts clean semver from `patch:mitt@npm%3A3.0.1#...` and drops `github:`/`file:`/`git+` specs cleanly with a `NON_NPM_DEP` warning instead of breaking `potto sync`.
- **Entry HTML & classic `<script>` protection**: detects `src/renderer/index.html` and `src/index.html`, only injects `__potto_env__.ts` into `<script type="module">` (never classic `<script src="/config.js">`), normalizes root-relative `src="/..."`/`href="/..."` (preserving `//`), and preserves `tailwind.config.*` in `.potto/` for `potto-tailwind`.
- **Cleaner project copy & explicit bundler-only diagnostics**: skips non-app directories (`crates/`, `scripts/`, `script/`, `docs/`, `website/`, `.github/`, `e2e/`), ignores erased `import type` from `node:*`, and reports `.vue` SFCs, `virtual:*`, `~icons/*`, dynamic `?worker`/`?raw` imports, `unocss`, `unplugin-*`, and `tw-animate-css`.

### Improved — `potto verify` & `runtime-js/inspect.js`
- **Protocol-level 4xx/5xx request capture (`protocol.rs`, `window.rs`, `verify/mod.rs`)**: surfaces exact failing local/package URLs in `inspect` and `potto verify` (`runtime.missing_local_resource`) even when WKWebView only logs generic `Load failed`.
- **Zero false `ok: true` on `.vue` / `virtual:*` in `--static-only`** (`static_audit.rs`): emits `deps.unsupported_bundler_module` (`Blocker` in all profiles).
- **Accurate `regression` tracking & cleaner geometry checks**: prevents `--static-only` from triggering false `regression: true` on subsequent full runs; ignores `.sr-only` in `TEXT_TRUNCATION`, clips interactive bounds against scroll containers before `ELEMENT_OVERLAP`, and ignores empty focus sentinels and Monaco auxiliary canvases in `ZERO_SIZE_VISIBLE`.

### Upgraded — `potto-tailwind` (Tailwind v4 & Shadcn Engine)
- **Full `@theme` / `@theme inline` & `@utility` support**: reads `--color-*`, `--font-*`, and `--radius-*` tokens across project CSS files (with `/opacity` `color-mix` support), emits `:root, .dark` variables and `@utility` rules, and expands `@apply` + strips `@import 'tw-animate-css'`, `@config`, and `@custom-variant` in `--rewrite-entry`.
- **Custom `tailwind.config.*` `screens` support**: parses desktop-first `{ max: '820px' }` and custom `{ min, max }` breakpoints from root or `.potto/tailwind.config.*`.
- **Tailwind v4 / Shadcn utilities & variants**: fixes `ring-[3px]` length-vs-color collision, adds `w-(--var)` paren syntax, `--spacing(n)` expansion, logical properties (`ps-/pe-/ms-/me-/inset-s-/inset-e-/border-s/border-e/rounded-s/rounded-e`), gradients (`bg-linear-to-*`/`bg-gradient-to-*`/`from-`/`via-`/`to-`/`bg-clip-text`), `tw-animate-css` essentials (`animate-in`/`fade-in-*`/`zoom-in-*`/`slide-in-from-*`), `@container` / `@xl/main:*` container queries, `has-[...]:*` / `has-data-[...]:*`, `text-sm/6`, `outline-hidden`, `field-sizing-content`, `drop-shadow-*`, `flex-1/3`, and balanced quotes inside `[&_svg:not([class*='size-'])]:*`.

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
