---
name: potto
description: >-
  Build, headlessly verify, and package zero-Node cross-platform desktop
  (macOS .app, Windows .exe) and static Web applications using `potto` CLI or
  MCP (`potto_init`, `potto_add`, `potto_verify`, `potto_eval`, `potto_inspect`, `potto_act`, `potto_pack`).
  Use whenever the user asks to create, develop, debug, test, or bundle a
  potto app or a lightweight zero-Node desktop/web application.
---

# Building & Verifying Apps with `potto`

`potto` is a **zero-Node, 100% content-agnostic Agent-Native runtime & builder** targeting **macOS (`.app`) + Windows (`.exe`) + Static Web**. It injects zero CSS or DOM into `<body>` and requires no `Node.js`, `npm`, `node_modules`, or user-side compiler toolchain.

## Hard Boundaries & Styling Policy
- **Supported targets**: macOS `.app`, Windows `.exe`, static Web SPA (`potto pack --target macos|windows|web`).
- **Out of scope**: Mobile (iOS/Android) and pure web-only SSR deployments. For desktop native capabilities, use `potto:sys` (`db` SQLite, `fs` + `fs.watch`, `exec`, `pty`, `net`, `dialog`, `clipboard`) directly, or host any prebuilt native/Node/Python/Rust/Go/LSP backend runtime via bundled `[sidecars.<name>]` (single binary or `bundle_dir`, zero Electron/Chromium).
- **Autonomous Plumbing Rule**: Users only specify what product/features they want — **never burden them with low-level plumbing questions** (`CSP`, `bundle_dir`, `jsonl` vs `http`, `pty`, `fs.watch`). Select the right `potto:sys` or `[sidecars.*]` primitive automatically:
  - Standard files/SQLite/HTTP-SSE/CLI → `potto:sys` (`fs`, `db`, `net`, `exec`).
  - Interactive terminal → `[permissions].pty = true` + `potto:sys` `pty`.
  - Live directory/file watching → `potto:sys` `fs.watch` / `onWatch`.
  - Heavy custom backend / Node extension host / LSP / local ML engine → `[sidecars.<name>]` (`protocol = "jsonl"` RPC or `"http"` auto-port loopback with automatic `http://127.0.0.1:*` & `ws://127.0.0.1:*` CSP + `bundle_dir` packaging/signing). Never silently substitute a simplified toy rewrite when the user asked to migrate a real app whose upstream UI + sidecar backend can be hosted faithfully.
- **Styling Policy for NEW Apps**: **Do NOT use Tailwind CSS or Node CSS preprocessors when creating a new `potto` app.** Write clean native CSS directly (modern WKWebView & Chromium support CSS Custom Properties `--var`, CSS Grid/Flexbox, `:has()`, `color-mix()`, and native CSS nesting with zero build step). Potto core ships zero official compiler plugins; external user/community precompilers can be attached via `potto plugin install <path> --save` (`[plugins]` in `app.toml`, adding `0 B` to `potto-runtime`; see `examples/plugins/potto-plugin-tailwind` for a reference demo).
- **Workflow Routing**: For **greenfield new apps**, **clean-room refactors**, or **replicating a reference product**, start fresh with `potto init` + native CSS + `potto:sys`. For **in-place/direct migration** of an existing Node.js + Vite + React/Vue/Electron/Tauri repo, switch to the companion **`potto-migrate`** skill (`potto migrate <src> --out <dst> --json`).

---

## 1. Scaffold or Create Minimal App Layout

Use `potto init <dir> --template <minimal|ts|react> --json` to scaffold a clean native-CSS app with starter `potto.verify.toml` and `.potto/potto-sys.d.ts`, or create `app.toml` + an entry file manually:

```toml
schema = 1
id = "dev.example.myapp"
name = "My App"
version = "0.1.0"
entry = "index.html"
icon = "icon.png" # optional 512x512 PNG -> auto .icns (macOS), PE .ico (Windows), & favicon (Web)

[window]
width = 1280
height = 800
min_width = 640
min_height = 480
titlebar = "native" # "native" | "overlay" (on macOS, "overlay" injects --potto-titlebar-safe-left: 78px & --potto-titlebar-safe-top: 38px)
background = "#0b0d12" # optional: native first-frame backdrop (zero dark-mode white flash)

[build]
jsx_import_source = "react" # auto-detected from [deps] ("react" or "preact")
# raw_dirs = ["resources"]  # optional: directories served/packed verbatim (skip OXC transpile & ESM scan)

[deps]
react = "19.0.0"
react-dom = "19.0.0"

[permissions]
app_data = true    # grants OS-standard persistent app data dir ($DATA) for fs & SQLite
fs_read = ["$DATA", "$DROPPED", "$DIALOG"]
fs_write = ["$DATA", "$DIALOG"]
db = false         # SQLite stored in $DATA/state.db (isolated automatically during potto verify)
exec = []          # bare binary names only; shells are unconditionally blocked
pty = false        # false | true (OS shell + exec allowlist) | ["zsh", "bash"]
net = []           # exact hostnames or *.domain.com
clipboard = "none" # none | read | write | readwrite
notify = false     # true for desktop notifications
shortcut = false   # true for global hotkeys
events = true

# Optional bundled prebuilt sidecar binaries or multi-file runtime dirs (zero compilation; macOS/Windows)
# [sidecars.backend]
# bundle_dir = "sidecars/backend-runtime"           # optional for multi-file runtimes (Node/Python/LSP/vscode-reh-web)
# macos_arm64 = "sidecars/backend-runtime/bin/srv"  # or single binary e.g. "sidecars/backend-macos-arm64"
# windows_x64 = "sidecars/backend-windows-x64.exe"
# protocol = "jsonl"   # "jsonl" (RPC) | "http" (loopback + auto HTTP/WS CSP) | "raw"
# restart = "on-failure"
# entitlements = "srv.plist"  # optional macOS entitlements; by default the binary keeps those it was signed with
```

---

## 2. Zero-Node Open-Source Libraries (`potto add` / `potto sync`)

Add npm ESM packages without Node.js (mirrors offline to `.potto/pkg/` + SHA-256 `potto.lock`):

```bash
potto add --dir <app> react@19.0.0 react-dom@19.0.0 echarts@5.6.0 lucide-react@0.468.0 --json
potto sync <app> --json
```

Commit `potto.lock`. It is binding: files in `.potto/pkg/` that differ are restored, versions behind ranges stay, and other code from the registry is an error until `potto sync --force` accepts it.

**On-Demand Tree-Shaking Best Practice**:
- Import modular subpaths (`echarts/core`, `echarts/charts`, `echarts/components`, `highlight.js/lib/core`, `antd/es/button`, `date-fns/format`, `lucide-react`) rather than monolithic roots. `potto` scans your TS/JS/JSX/TSX AST via embedded `oxc` to mirror only used modules, prune pure & star barrels, and mirror CSS `@import`/`url()` `.woff2` fonts offline.
- Extensionless relative TS/TSX/JS imports (`import App from "./App"`, `import { X } from "./components"`) and side-effect CSS imports (`import "./styles.css"`, `import "katex/dist/katex.min.css"`) work natively across dev, `.app`, `.exe`, and static Web.
- 2D/3D graphics, game, physics, and animation engines (`pixi.js` v8 — zero-`unsafe-eval` CSP polyfill auto-injected, `phaser`, `three`, `matter-js`, `gsap`, `kaplay`, `konva`, `canvas-confetti`) work out of the box via `potto add` (for WebGL `canvas_non_blank` verification, pass `preserveDrawingBuffer: true`).

---

## 3. Isomorphic `potto:sys` API (Desktop + Static Web Parity)

Read `.potto/potto-sys.d.ts` (auto-generated by `potto init`, `add`, `sync`, `check`, and `migrate`) for exact TypeScript signatures — never guess IPC return shapes. Import from `"potto:sys"` (all methods return Promises):

```ts
import {
  env, app, fs, db, exec, pty, sidecar, dialog, clipboard, net, win, menu, tray, shortcut, notify, drop, events,
} from "potto:sys";
// env === "desktop" (macOS / Windows) | "web" (static browser export)
```

- **Always guard desktop-only capabilities (`db`, `exec`, `pty`, `sidecar`, `fs.watch`) with `if (env === "desktop")`** and provide a clean Web fallback (e.g., `fs.readText`/`fs.writeText` with `$DATA/...` automatically maps to `localStorage` in Web builds!).
- **App Paths & Updater (`app`)**: `app.paths()` (`{ appId, name, version, dataDir, cacheDir, appDir }`; the directories are `null` without a file, `exec` or `pty` permission), `app.checkUpdate(manifestUrl)` (SemVer check against allowlisted JSON `{ version, notes?, url? }`).
- **Filesystem & Native Watcher (`fs`)**: `readText`, `readBytes`, `writeText`, `writeBytes`, `list` (with `mtime_ms`), `glob`, `stat`, `exists`, `dataDir` (`$DATA`), `homeDir`, `rename`, `mkdir`, `trash`, `remove`, `url`, plus native debounced `watch(path, { recursive?, debounceMs?, ignore? })`, `unwatch(id)`, `onWatch(cb)` (macOS FSEvents / Windows `ReadDirectoryChangesW`, reuses `fs_read` sandbox).
- **SQLite (`db`)**: `exec(sql, params?)`, `query(sql, params?)`, `queryOne(sql, params?)`, `queryExternal(path, sql, params?)` (read-only query against any `$DIALOG`/`$DROPPED`/allowlisted `.db` file). One statement per call with `params` and for `query`; `ATTACH` only works with in-memory databases.
- **Network & Streaming SSE (`net`)**: `net.fetch(url, opts)` and true chunked streaming `net.fetchStream(url, opts)` (returns an `AsyncIterable<string>` handle with `.abort()` and `.onChunk(cb)` / `.onEnd(cb)` / `.onError(cb)` — zero CORS on desktop, native `fetch` stream on Web).
- **Streaming child processes (`exec`)**: `run`, `which`, `spawn`, `write`, `closeStdin`, `kill`, `onOutput(cb)`, `onExit(cb)` — strict byte-level `\n` framing, enriched GUI `PATH`, allowlisted bare binary names only (shells unconditionally blocked), and automatic child reaping on exit.
- **Native Interactive PTY (`pty`)**: `spawn({ program?, args?, cwd?, cols?, rows?, env? })`, `write(id, data)`, `resize(id, cols, rows)`, `kill(id)`, `list()`, `onData(cb)`, `onExit(cb)` — POSIX PTY on macOS / ConPTY on Windows, gated by `[permissions].pty` (`true` or allowlist), auto-reaped on exit.
- **Bundled Sidecar Backends (`sidecar`)**: declare prebuilt Go/Rust/Zig/Python/Node/LSP binaries or multi-file runtime directories (`bundle_dir`) under `[sidecars.<name>]` in `app.toml`; host provides `start`/`stop`/`status`/`list`, `call(name, method, params)` (`protocol = "jsonl"` RPC + push `onMessage`), `fetch(name, path, opts)` (`protocol = "http"` ephemeral `127.0.0.1:<port>` + `X-Potto-Sidecar-Token` + automatic `127.0.0.1` HTTP/WebSocket CSP & `win.open({ url: sc.url })`), and `send(name, data)` (`protocol = "raw"`), with `restart = "on-failure"` and automatic macOS `.app` recursive codesign + Windows `sidecars/`/`.zip`/NSIS bundling (never compiled by potto, never duplicated in `app.pak`).
- **Multi-Window & Drag-Drop (`win`, `drop`)**: `win.label`, `win.open({ label, title?, url?, width?, height?, resizable?, titlebar? })`, `win.list()`, `win.focus(label?)`, `win.emit(target, event, payload)` (`target`: window label or `"*"`), `win.onMessage(cb)`, `win.setTitle(title, label?)`, `win.resize(w, h, label?)`, `win.setZoom(scale, label?)`, `win.isFullscreen(label?)`, `win.onFullscreenChanged(cb)`, `win.setCloseGuard(enabled, label?)`, `win.onCloseRequested(cb)`, `win.close(label?)`; `drop.onFileDrop(cb)` and `drop.onDragEvent(cb)`. For WASD/keyboard games and editors, enable `win.setCloseGuard(true)` on desktop so accidental `Cmd+W` triggers `win.onCloseRequested` instead of closing immediately; when `titlebar = "overlay"`, pad top-left interactive controls with `var(--potto-titlebar-safe-left, 78px)`. Every HTML page of the app can use `potto:sys`. Links to other sites open in the default browser; `window.open` and `target="_blank"` open no windows, use `win.open`.
- **Native Desktop Chrome (`menu`, `tray`, `shortcut`, `notify`)**: `menu.set(menus)` / `menu.onClick(cb)`; `tray.set({ title?, tooltip?, icon?, items? })` / `tray.remove()` / `tray.onClick(cb)`; `shortcut.register(accel)` / `shortcut.unregister(accel)` / `shortcut.list()` / `shortcut.onTrigger(cb)`; `notify.send({ title, body?, subtitle? })` (graceful no-op / Web Notification fallback on Web). `shortcut` and `notify` need `true` under `[permissions]`.
- **Dialogs (`dialog`)**: `openFile({ multiple?, filters?, title? })` (returns `{ path, paths }`), `openDir`, `saveFile` — seamlessly falling back to `<input type="file">` / Blob download on Web.

---

## 4. Contract-First Verification (`potto verify`) & Headless Agent Loop

Always verify changes headlessly before delivering. Prefer **`potto verify`** for deterministic static + headless runtime + declarative behavioral contract verification (writes a source-bound `.potto/verdict.json` receipt with zero runtime bundle overhead):

```bash
# 1. One-shot hermetic contract-first verification (default `--fresh-storage` isolates WebView storage, SQLite, $DATA & ./data; pass `--keep-storage` to opt out)
potto verify <app> --screenshot <app>/screenshots/main.png --json
potto verify <app> --initial-screenshot init.png --screenshot after.png --json  # capture pre- & post-contract PNGs
potto verify <app> --viewport 1280x800,375x812 --profile strict --json         # multi-viewport responsive sweep
potto verify <app> --baseline <app>/screenshots/base.png --max-diff-pct 1.0 --diff-out <app>/screenshots/diff.png --json
potto verify <app> --fuzz 12 --seed 42 --json                                  # deterministic seeded interactive explorer (catches crashes & 404s)
potto verify <app> --profile migrated --json                                   # low-friction profile for migrated legacy apps
potto verify <app> --static-only --json                                        # <10 ms static AST/spec/import/asset/CSP/permission/deps proof
```

Built-in deterministic gates (before AI visual inspection):
- **Static (Layer 0–1)**: OXC syntax, `potto.verify.toml` spec/predicate/action validation, relative local JS/TS import resolution (`static.missing_local_import`), local HTML `<script>`/`<link>` existence (`static.missing_html_asset`), static `exec`/`net` permission policy enforcement, CSP/eval & lockfile integrity.
- **Runtime & Media (Layer 2)**: WebView renderer crash detection (`runtime.renderer_crashed`), uncaught exceptions/rejections, protocol-level 4xx/5xx local requests, full-DOM geometry audit (up to 4,000 nodes & depth 32, decoupled from compact DOM tree), `ui.broken_image` (`naturalWidth == 0`, opt-out `data-potto-ignore-image`), `runtime.stylesheet_failed`, `ui.font_load_failed`, `ui.placeholder_leak` (`NaN` / `[object Object]` / `undefined` outside code/editors, opt-out `data-potto-ignore-text`), overlay-aware `ui.no_overlap`, `ui.titlebar_occlusion` (`titlebar = "overlay"` top-left `76×34` traffic-light collision blocker, opt-out `data-potto-ignore-titlebar`), `ui.no_overflow` (horizontal + fixed-shell `overflow: hidden` vertical + non-scrolling container clip blocker, opt-out `data-potto-overflow-ok`), automatic `(min_width, min_height)` secondary viewport sweep when `resizable = true` and `min_width`/`min_height` are declared in `app.toml`, `ui.blank_screenshot` (automatic solid-color screen guard even without `--screenshot`), `ui.blank_canvas`, `ui.viewport_overflow_x`, and `ui.no_text_truncation`.

```bash
# 2. Granular headless inspection / interaction when debugging or exploring
potto eval <app> --headless --json
potto inspect <app> --screenshot <app>/screenshots/main.png --wait-ms 200 --json
potto act --dir <app> click "#btn-add" --json
potto act --dir <app> click "#canvas" --pointer --json   # real PointerEvent+MouseEvent sequence (canvas/SVG/drag UIs)
potto act --dir <app> drag "#node-a" "#canvas" --steps 10 --json
potto act --dir <app> type "#title-input" "Hello" --json
potto act --dir <app> key "w+Shift" --hold-ms 400 --json
potto act --dir <app> mock-dialog /tmp/export.json --json
potto act --dir <app> eval-js "document.title" --json

# 3. Atomic self-healing edit (any failure restores the app; exit code 1, `stage` names the step)
potto patch <app> --file src/App.tsx --target "old" --replace "new" --atomic --inspect --json
potto rollback <app> [snapshot_id] --json   # `backup` in the output leads back again

# 4. Clean daemon shutdown when done
potto stop <app> --json
```

### Optional `potto.verify.toml` (Declarative Contracts & Auditable Exemptions)
Create `potto.verify.toml` (never bundled into `.app`/`.exe`/Web outputs) to define `requires → actions → ensures` behavioral contracts and explicit `[[allow]]` exemptions. Contracts execute **sequentially in one live session** with automatic async settle-polling (`requires` up to `wait_for_ms`, default `2500ms`; `ensures`/`assert` up to `ensure_timeout_ms`, default `500ms`).
- **Predicates**: `exists(sel)`, `!exists(sel)` / `not exists(sel)`, `visible(sel)` / `!visible(sel)` / `not visible(sel)` (ancestor opacity/display/clip aware), `clickable(sel)` / `not clickable(sel)` (hit-test occlusion aware), `has_class(sel, cls)` / `!has_class(sel, cls)` / `not has_class(sel, cls)`, `img_loaded(sel)`, `moved(sel)`, `count(sel)` (Shadow-DOM deep, supports `prev_count(sel) +/- K`), `number(sel)` (`prev_number`), `text(sel)` (`==`/`!=`/`contains`/`prev_text`), `value(sel)`, `attr(sel, name)` (`==`/`!=`/`contains`/`prev_attr`), `style(sel, prop)` (`==`/`!=`/`contains`/`prev_style`), `canvas_non_blank(sel)`, `no_overflow`, `no_overlap(a, b)`, `runtime_errors == 0`, `no_console_errors`, `no_failed_requests`, `js(expr)` (prefix any boolean predicate with `!` or `not `).
- **Actions**: `click`, `pointer_click`, `drag` (`target`/`from` → `to`/`to_x`/`to_y`, `steps`), `set`, `fill`, `type`, `key`, `scroll`, `resize`, `wait_for` (`target`, `timeout_ms`), `wait_ms` (`ms`), `assert` (`predicate`), `eval_js` (`code`/`script`).
- **Visual diff masking**: `[verify]` supports `mask_selectors = [".live-clock"]` (DPR-agnostic exact pixel masking) and `ignore_rects = ["x,y,w,h"]`, plus `initial_screenshot`, `ensure_timeout_ms`, `check_blank_screenshot`, and per-contract `screenshot`.

```toml
[verify]
profile = "standard" # migrated | standard | strict
viewports = ["1280x720"]
mask_selectors = [".live-clock"]

[[allow]]
rule = "ui.no_overlap"
selector = "*floating-toolbar*" # supports exact, substring, and glob patterns
reason = "Intentional floating canvas toolbar"

[[contract]]
name = "formula_updates_total"
screenshot = "screenshots/after_formula.png"
requires = ["clickable('#cell-E3')", "number('#total') > 0"]
actions = [
  { op = "click", target = "#cell-E3" },
  { op = "set", target = "#formula-input", value = "800" },
  { op = "key", key = "Enter" },
  { op = "assert", predicate = "value('#formula-input') == '800'" },
]
ensures = [
  "number('#total') == prev_number('#total') + 105",
  "no_console_errors",
  "no_failed_requests",
]
```

Visually inspect your PNG screenshot to confirm zero layout glitches, blank charts, or clipped text.

---

## 5. Multi-Platform Packaging & Local Web Preview

```bash
# macOS standalone .app (~1.6 MB / 1.54 MiB potto-runtime stub + app.pak + .icns + ad-hoc codesign)
# Add `--verified` (opt-in gate), `--dmg` (UDZO installer DMG), `--sign <identity>`, `--notarize <profile>`
potto pack <app> --target macos -o <app>/dist --json
potto pack <app> --target macos -o <app>/dist --verified --dmg --json

# Static Web SPA (materialized static CSS shims + browser bridge + offline __pkg__)
potto pack <app> --target web -o <app>/dist --json
potto serve <app>/dist/<name>-web --port 4173

# Windows standalone .exe (~2.7 MB / 2.6 MiB PE overlay + embedded .ico & VS_VERSION_INFO; `--installer` builds NSIS + portable zip)
potto pack <app> --target windows -o <app>/dist --json
```

> Migrating an existing Node.js + Vite + React app instead? Use the companion **`potto-migrate`** skill (`potto migrate <src> --out <dst> --json`).
