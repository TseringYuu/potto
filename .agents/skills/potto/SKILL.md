---
name: potto
description: >-
  Build, headlessly verify, and package zero-Node cross-platform desktop
  (macOS .app, Windows .exe) and static Web applications using `potto` CLI or
  MCP (`potto_add`, `potto_eval`, `potto_inspect`, `potto_act`, `potto_pack`).
  Use whenever the user asks to create, develop, debug, test, or bundle a
  potto app or a lightweight zero-Node desktop/web application.
---

# Building & Verifying Apps with `potto`

`potto` is a **zero-Node, 100% content-agnostic Agent-Native runtime & builder** targeting **macOS (`.app`) + Windows (`.exe`) + Static Web**. It injects zero CSS or DOM into `<body>` and requires no `Node.js`, `npm`, `node_modules`, or user-side compiler toolchain.

## Hard Boundaries
- **Supported targets**: macOS `.app`, Windows `.exe`, static Web SPA (`potto pack --target macos|windows|web`).
- **Out of scope**: Mobile (iOS/Android), SSR/Node backend servers, and Node.js C++ native addons (`sharp`, `better-sqlite3`, `node-pty`). Use `potto:sys` (`db` SQLite, `fs`, `exec`, `net`, `dialog`, `clipboard`) instead.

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
- **`dialog.openFile` / `dialog.saveFile`** dynamically grant `$DIALOG` access on desktop and seamlessly fall back to `<input type="file">` / Blob download on Web.
- **`fs.stat(path)`** returns `{ path, is_dir, is_file, size }` on both Desktop and Web (throws when missing).

---

## 4. Deterministic Headless Agent Loop (Zero Focus Theft)

Always verify changes headlessly before delivering:

```bash
# 1. Static manifest + oxc AST check
potto check <app> --json

# 2. Snapshot + hot-reload in invisible non-focus-stealing WebView
potto eval <app> --headless --json

# 3. Shadow-piercing DOM/ARIA/geometry audit + native GPU screenshot
potto inspect <app> --screenshot <app>/screenshots/main.png --json

# 4. Drive real interactions (note `--dir` on `act`)
potto act --dir <app> click "#btn-add" --json
potto act --dir <app> type "#title-input" "Hello" --json
potto act --dir <app> key "w+Shift" --hold-ms 400 --json
potto act --dir <app> mock-dialog /tmp/export.json --json
potto act --dir <app> click "#btn-export" --json
potto act --dir <app> eval-js "document.title" --json

# 5. Atomic self-healing edit (auto-rolls back on syntax/runtime/layout error)
potto patch <app> --file src/App.tsx --target "old" --replace "new" --atomic --inspect --json

# 6. Clean daemon shutdown when done
potto stop <app> --json
```

Visually inspect your PNG screenshot to confirm zero layout glitches, blank charts, or clipped text.

---

## 5. Multi-Platform Packaging & Local Web Preview

```bash
# macOS standalone .app (~1.25 MB potto-runtime stub + app.pak + .icns + ad-hoc codesign)
potto pack <app> --target macos -o <app>/dist --json

# Static Web SPA (materialized static CSS shims + browser bridge + offline __pkg__)
potto pack <app> --target web -o <app>/dist --json
potto serve <app>/dist/<name>-web --port 4173

# Windows standalone .exe (PE overlay; auto-discovers cached potto-runtime-windows-x64.exe)
potto pack <app> --target windows -o <app>/dist --json
```

> Migrating an existing Node.js + Vite + React app instead? Use the companion **`potto-migrate`** skill (`potto migrate <src> --out <dst> --json`).
