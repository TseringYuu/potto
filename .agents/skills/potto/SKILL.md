---
name: potto
description: >-
  Build, headlessly verify, and package zero-Node cross-platform desktop
  (macOS .app, Windows .exe) and static Web applications using `potto` CLI or
  MCP (`potto_add`, `potto_verify`, `potto_eval`, `potto_inspect`, `potto_act`, `potto_pack`).
  Use whenever the user asks to create, develop, debug, test, or bundle a
  potto app or a lightweight zero-Node desktop/web application.
---

# Building & Verifying Apps with `potto`

`potto` is a **zero-Node, 100% content-agnostic Agent-Native runtime & builder** targeting **macOS (`.app`) + Windows (`.exe`) + Static Web**. It injects zero CSS or DOM into `<body>` and requires no `Node.js`, `npm`, `node_modules`, or user-side compiler toolchain.

## Hard Boundaries & Styling Policy
- **Supported targets**: macOS `.app`, Windows `.exe`, static Web SPA (`potto pack --target macos|windows|web`).
- **Out of scope**: Mobile (iOS/Android), SSR/Node backend servers, and Node.js C++ native addons (`sharp`, `better-sqlite3`, `node-pty`). Use `potto:sys` (`db` SQLite, `fs`, `exec`, `net`, `dialog`, `clipboard`) instead.
- **Styling Policy for NEW Apps**: **Do NOT use Tailwind CSS or Node CSS preprocessors when creating a new `potto` app.** Write clean native CSS directly (modern WKWebView & Chromium support CSS Custom Properties `--var`, CSS Grid/Flexbox, `:has()`, `color-mix()`, and native CSS nesting with zero build step). (Tailwind is only supported as an opt-in fallback during legacy migration via the standalone `potto-tailwind` companion compiler — see `potto-migrate`.)

---

## 1. Minimal App Layout

Create `app.toml` and an entry file (`index.html` or direct `src/main.tsx`):

```toml
schema = 1
id = "dev.example.myapp"
name = "My App"
version = "0.1.0"
entry = "index.html"
icon = "icon.png" # optional 512x512 PNG -> auto .icns on macOS & favicon on Web

[window]
width = 1280
height = 800
titlebar = "native" # "native" | "overlay"

[build]
jsx_import_source = "react" # auto-detected from [deps] ("react" or "preact")
# raw_dirs = ["resources"]  # optional: directories served/packed verbatim (skip OXC transpile & ESM scan)

[deps]
react = "19.0.0"
react-dom = "19.0.0"

[permissions]
fs_read = ["./data", "$DROPPED", "$DIALOG"]
fs_write = ["./data", "$DIALOG"]
db = false
exec = []          # bare binary names only; shells are unconditionally blocked
net = []           # exact hostnames or *.domain.com
clipboard = "none" # none | read | write | readwrite
events = true
```

---

## 2. Zero-Node Open-Source Libraries (`potto add` / `potto sync`)

Add npm ESM packages without Node.js (mirrors offline to `.potto/pkg/` + SHA-256 `potto.lock`):

```bash
potto add --dir <app> react@19.0.0 react-dom@19.0.0 echarts@5.6.0 lucide-react@0.468.0 --json
potto sync <app> --json
```

**On-Demand Tree-Shaking Best Practice**:
- Import modular subpaths (`echarts/core`, `echarts/charts`, `echarts/components`, `highlight.js/lib/core`, `antd/es/button`, `date-fns/format`, `lucide-react`) rather than monolithic roots. `potto` scans your TS/JS/JSX/TSX AST via embedded `oxc` to mirror only used modules, prune pure & star barrels, and mirror CSS `@import`/`url()` `.woff2` fonts offline.
- Extensionless relative TS/TSX/JS imports (`import App from "./App"`, `import { X } from "./components"`) and side-effect CSS imports (`import "./styles.css"`, `import "katex/dist/katex.min.css"`) work natively across dev, `.app`, `.exe`, and static Web.

---

## 3. Isomorphic `potto:sys` API (Desktop + Static Web Parity)

Import from `"potto:sys"` (all methods return Promises):

```ts
import { env, fs, db, exec, dialog, clipboard, net, win, drop, events } from "potto:sys";
// env === "desktop" (macOS / Windows) | "web" (static browser export)
```

- **Always guard desktop-only capabilities (`db`, `exec`) with `if (env === "desktop")`** and provide a clean Web fallback (e.g., `fs.readText`/`fs.writeText`, which automatically maps to `localStorage` in Web builds!).
- **Filesystem (`fs`)**: `readText`, `readBytes`, `writeText`, `writeBytes`, `list` (with `mtime_ms`), `glob`, `stat` (with `mtime_ms`), `exists`, `homeDir`, `rename`, `mkdir`, `trash` (native OS Trash on macOS), `remove`, `url`. Supports scoped `~/subpath` and `$HOME` roots in `[permissions].fs_read` / `fs_write` (bare `~` is rejected).
- **Streaming child processes (`exec`)**: `run`, `which`, `spawn`, `write`, `closeStdin`, `kill`, `onOutput(cb)`, `onExit(cb)` — strict byte-level `\n` framing, enriched GUI `PATH`, allowlisted bare binary names only (shells unconditionally blocked), and automatic child reaping on window close / `potto stop`.
- **Window & Drag-Drop (`win`, `drop`)**: `win.setTitle`, `win.resize`, `win.setZoom(scale)`, `win.isFullscreen()`, `win.onFullscreenChanged(cb)`, `win.setCloseGuard(enabled)`, `win.onCloseRequested(cb)`, `win.close()`; `drop.onFileDrop(cb)` and full hover lifecycle `drop.onDragEvent(cb)` (`enter`/`over`/`drop`/`leave`).
- **Dialogs (`dialog`)**: `openFile({ multiple?, filters?, title? })` (returns `{ path, paths }`), `openDir` (grants directory-tree read + `$DIALOG` write), `saveFile` — seamlessly falling back to `<input type="file">` / Blob download on Web.

---

## 4. Contract-First Verification (`potto verify`) & Headless Agent Loop

Always verify changes headlessly before delivering. Prefer **`potto verify`** for deterministic static + headless runtime + declarative behavioral contract verification (writes a source-bound `.potto/verdict.json` receipt with zero runtime bundle overhead):

```bash
# 1. One-shot contract-first verification (static AST/CSP/permissions + headless UI invariants + [[contract]] + optional fuzz)
potto verify <app> --screenshot <app>/screenshots/main.png --json
potto verify <app> --fuzz 12 --seed 42 --json            # deterministic seeded interactive explorer
potto verify <app> --profile migrated --json             # low-friction profile for migrated legacy apps
potto verify <app> --static-only --json                  # <10 ms static AST/CSP/permission/deps proof

# 2. Granular headless inspection / interaction when debugging or exploring
potto eval <app> --headless --json
potto inspect <app> --screenshot <app>/screenshots/main.png --json
potto act --dir <app> click "#btn-add" --json
potto act --dir <app> type "#title-input" "Hello" --json
potto act --dir <app> key "w+Shift" --hold-ms 400 --json
potto act --dir <app> mock-dialog /tmp/export.json --json
potto act --dir <app> eval-js "document.title" --json

# 3. Atomic self-healing edit (auto-rolls back on syntax/runtime/layout error)
potto patch <app> --file src/App.tsx --target "old" --replace "new" --atomic --inspect --json

# 4. Clean daemon shutdown when done
potto stop <app> --json
```

### Optional `potto.verify.toml` (Declarative Contracts & Auditable Exemptions)
Create `potto.verify.toml` (never bundled into `.app`/`.exe`/Web outputs) to define `requires → actions → ensures` behavioral contracts and explicit `[[allow]]` exemptions:

```toml
[verify]
profile = "standard" # migrated | standard | strict
viewports = ["1280x720"]

[[allow]]
rule = "ui.no_overlap"
selector = ".floating-toolbar"
reason = "Intentional floating canvas toolbar"

[[contract]]
name = "formula_updates_total"
requires = ["exists('#cell-E3')", "number('#total') > 0"]
actions = [
  { op = "click", target = "#cell-E3" },
  { op = "set", target = "#formula-input", value = "800" },
  { op = "key", value = "Enter" },
]
ensures = [
  "number('#total') == prev_number('#total') + 105",
  "runtime_errors == 0",
]
```

Visually inspect your PNG screenshot to confirm zero layout glitches, blank charts, or clipped text.

---

## 5. Multi-Platform Packaging & Local Web Preview

```bash
# macOS standalone .app (~1.25 MB potto-runtime stub + app.pak + .icns + ad-hoc codesign)
# Add `--verified` (optional opt-in gate) to require a fresh passing `.potto/verdict.json`
potto pack <app> --target macos -o <app>/dist --json
potto pack <app> --target macos -o <app>/dist --verified --json

# Static Web SPA (materialized static CSS shims + browser bridge + offline __pkg__)
potto pack <app> --target web -o <app>/dist --json
potto serve <app>/dist/<name>-web --port 4173

# Windows standalone .exe (PE overlay; auto-discovers cached potto-runtime-windows-x64.exe)
potto pack <app> --target windows -o <app>/dist --json
```

> Migrating an existing Node.js + Vite + React app instead? Use the companion **`potto-migrate`** skill (`potto migrate <src> --out <dst> --json`).
