<div align="center">

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/wordmark-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset="docs/assets/wordmark-light.svg" />
    <img src="docs/assets/wordmark.svg" alt="potto" width="280" height="102" />
  </picture>
</p>

**Zero-Node, 100% content-agnostic Agent-Native runtime & builder for macOS, Windows, and Static Web**

[![CI](https://github.com/TseringYuu/potto/actions/workflows/ci.yml/badge.svg)](https://github.com/TseringYuu/potto/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/TseringYuu/potto?include_prereleases&color=2563eb)](https://github.com/TseringYuu/potto/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Platforms](https://img.shields.io/badge/Targets-macOS%20%C2%B7%20Windows%20%C2%B7%20Web-0f172a.svg)](#packaging--web-preview)

**English** · [简体中文](README.zh-CN.md)

</div>

---

Like Electron and Tauri, `potto` turns web code into cross-platform native desktop applications and static Web bundles — **without `Node.js`, without `node_modules`, without user-side Rust toolchains, and without injecting a single byte of CSS or DOM into your `<body>`**.

Built from the ground up for both human developers and AI coding agents (Claude Code, Codex, Cursor, Windsurf, Antigravity, Pi).

## Why `potto`?

- **~1.25 MB Standalone Runtime Stub (`potto-runtime`)**: Dual-binary Cargo split ships a 4.4 MB developer CLI (`potto`) and a 1.25 MB standalone runtime stub (`potto-runtime` — zero `oxc`, zero `reqwest`/`rustls`, system `libsqlite3` on macOS). Real React + ECharts / Ant Design / KaTeX apps bundle to **2.0–3.0 MB** signed macOS `.app`s in **~250 ms**.
- **Zero-Node Open-Source Ecosystem with 5-Layer AST Tree-Shaking**: Use real npm packages (`react`, `preact`, `vue`, `antd`, `echarts`, `recharts`, `three`, `katex`, `highlight.js`, `marked`, `lucide-react`, `zustand`, `zod`, `date-fns`, `@tanstack/react-table`, `xlsx`, etc.) via `[deps]` + `potto add` / `potto sync`. Embedded `oxc` scans your TS/JS/JSX/TSX AST to mirror **only used subpaths & dynamic `import()` targets**, prunes pure & star barrels locally (**-50% to -98%** smaller bundles), bridges dynamic CJS named exports, mirrors CSS `.woff2` fonts offline, and locks everything with SHA-256 `potto.lock`.
- **Same Codebase across macOS + Windows + Static Web**: Import `potto:sys` (`env`, `fs`, `db`, `dialog`, `clipboard`, `net`, `exec`, `win`, `drop`, `events`). Desktop enforces a strict deny-by-default Rust capability sandbox (`app.toml [permissions]`); `potto pack --target web` materializes static CSS shims and embeds a graceful browser bridge (`env === "web"`) with zero 404s.
- **Deterministic Headless Agent Loop (CLI + MCP)**: `check → eval --headless → inspect --screenshot → act (click / type / key / mock-dialog / eval-js) → patch --atomic → pack`. Runs in a persistent non-focus-stealing session with a native 60 FPS Rust `rAF` clock, GPU compositor screenshots, and Shadow-piercing DOM/layout audits.
- **Built-in Node.js + Vite + React Migration (`potto migrate` + Skill)**: Automatically converts `package.json`, `tsconfig`/`vite.config` `@/*` path aliases, `.env` `VITE_*` & `import.meta.env`, `.json` imports, static asset URLs, and `public/` assets, while emitting structured `todos[]` for bundler-only idioms (CSS Modules, `?raw`, `BrowserRouter`, Tailwind).

---

## Install

### 1. Binaries + Agent Skills (Recommended, Zero Node.js)

**macOS (Apple Silicon / Intel):**

```bash
curl -fsSL https://raw.githubusercontent.com/TseringYuu/potto/main/install.sh | sh
```

**Windows (PowerShell, x64):**

```powershell
irm https://raw.githubusercontent.com/TseringYuu/potto/main/install.ps1 | iex
```

**Offline / Build from source (requires Rust stable):**

```bash
git clone --depth 1 https://github.com/TseringYuu/potto.git
sh potto/install.sh --from-source          # macOS / Unix
# .\potto\install.ps1 -FromSource          # Windows PowerShell
```

### 2. Agent Skills Only (`potto` + `potto-migrate`)

**Agent Skills CLI (Claude Code, Codex, Cursor, Windsurf, Antigravity):**

```bash
npx skills add TseringYuu/potto
```

**Claude Code Plugin Marketplace:**

```bash
/plugin marketplace add TseringYuu/potto
/plugin install potto@potto
```

**MCP Server Configuration (optional, for MCP-compatible agents):**

```json
{
  "mcpServers": {
    "potto": {
      "command": "potto",
      "args": ["mcp"]
    }
  }
}
```

---

## Quickstart

```bash
# 1. Add npm ESM dependencies (offline mirror + SHA-256 potto.lock, zero Node.js)
potto add --dir my-app react@19.0.0 react-dom@19.0.0 lucide-react@0.468.0 --json
potto sync my-app --json

# 2. Launch interactive native window with automatic file-change hot-reload
potto dev examples/data-studio
potto dev examples/ts-starter

# 3. Deterministic headless Agent-Native loop (zero focus theft on macOS & Windows)
potto check examples/data-studio --json
potto eval examples/data-studio --headless --json
potto inspect examples/data-studio --screenshot screenshots/out.png --json
potto act --dir examples/data-studio click "#export-btn" --json
potto act --dir examples/data-studio mock-dialog /tmp/demo.json --json
potto stop examples/data-studio --json

# 4. Atomic self-healing edit (auto-rolls back on syntax, runtime, or layout error)
potto patch examples/minimal --file index.html \
  --target "Potto M1 Kernel Alive" --replace "Potto Ready" --atomic --inspect --json

# 5. Migrate an existing Node.js + Vite + React app to zero-Node potto
potto migrate ./my-vite-app --out ./my-potto-app --json
```

### Packaging & Web Preview

```bash
# macOS standalone .app (~1.25 MB stub + app.pak + auto .png -> .icns + ad-hoc codesign)
potto pack examples/data-studio --target macos -o dist --json

# Windows standalone .exe (PE overlay; auto-discovers cached potto-runtime-windows-x64.exe)
potto pack examples/data-studio --target windows -o dist --json

# Static Web SPA (materialized static CSS shims + browser bridge + offline __pkg__)
potto pack examples/data-studio --target web -o dist --json
potto serve dist/potto-data-studio-web --port 4173
```

> On macOS, `install.sh` automatically caches the Windows `potto-runtime-windows-x64.exe` stub (when published on GitHub Releases) into `~/Library/Caches/potto/runtimes/` so you can cross-pack Windows `.exe` binaries directly from macOS.

---

## Minimal App Structure

An app only needs `app.toml` + `index.html` (or a direct `.js`/`.ts`/`.tsx` entry):

```toml
schema = 1
id = "dev.example.notes"
name = "Quick Notes"
version = "0.1.0"
entry = "index.html"
icon = "icon.png"           # optional: auto-converted to .icns on macOS & favicon on Web

[window]
width = 1280
height = 800
titlebar = "native"         # "native" | "overlay"

[build]
jsx_import_source = "react" # auto-detected from [deps] ("react" or "preact")

[deps]
react = "19.0.0"
react-dom = "19.0.0"
echarts = "5.6.0"

[permissions]
fs_read = ["./data", "$DROPPED", "$DIALOG"]
fs_write = ["./data", "$DIALOG"]
db = true
exec = []                   # bare binary names only; shells are unconditionally blocked
net = []                    # exact hostnames or *.domain.com
clipboard = "write"         # none | read | write | readwrite
events = true               # bidirectional GUI <-> Agent event bus
```

Inside your JS/TS/TSX, import `potto:sys` (all methods return Promises):

```ts
import { env, fs, db, exec, dialog, clipboard, net, win, drop, events } from "potto:sys";
// env === "desktop" (macOS / Windows) | "web" (static browser export)
```

| Module | Methods (deny-by-default gated by `app.toml [permissions]`) | Static Web (`env === "web"`) |
| :--- | :--- | :--- |
| `fs` | `readText(p)`, `readBytes(p)`, `writeText(p, s)`, `writeBytes(p, b64)`, `list(p?)`, `glob(pat)`, `stat(p)`, `mkdir(p)`, `remove(p)`, `url(p)` | `localStorage` virtual FS + picked/dropped `File` objects |
| `db` | `exec(sql, params?)`, `query(sql, params?)`, `queryOne(sql, params?)`, `queryExternal(path, sql, params?)` *(WAL mode)* | Throws `UNSUPPORTED_IN_WEB` (check `env === "web"` for fallback) |
| `dialog` | `openFile(opts?)`, `openDir(opts?)`, `saveFile(opts?)` *(grants `$DIALOG`; supports `filters` & headless `mock-dialog`)* | `<input type="file">` / Blob download |
| `clipboard` | `readText()`, `writeText(text)` | `navigator.clipboard` |
| `exec` | `run(program, args?, opts?)` *(shells blocked)* | Throws `UNSUPPORTED_IN_WEB` |
| `net` | `fetch(url, opts?)` *(SSRF redirect-checked, 8 MB streamed cap)* | `window.fetch` |
| `win` | `setTitle(title)`, `resize(width, height)` | `document.title` |
| `drop` | `onFileDrop((paths, pos) => ...)` *(grants `$DROPPED`)* | Browser drag-and-drop `DataTransfer` |
| `events` | `emit(action, payload?)`, `on((evt) => ...)` | In-page event bus |

---

## CLI & MCP Reference

Every CLI subcommand supports `-h` / `--help` and `--json`.

| CLI Command | MCP Tool | Description |
| :--- | :--- | :--- |
| `potto add [--dir <d>] <pkg[@ver]>` | `potto_add` | Add npm ESM package(s) to `[deps]` and mirror offline to `.potto/pkg/` + `potto.lock` |
| `potto sync [dir] [--force]` | `potto_sync` | Sync `[deps]` with 5-layer AST on-demand tree-shaking |
| `potto check [dir]` | `potto_check` | Validate `app.toml` schema, permissions, and JS/JSX/TS/TSX syntax |
| `potto eval [dir] [--headless\|--visible]` | `potto_eval` | Snapshot + hot-reload in persistent non-focus-stealing WebView session |
| `potto inspect [dir] [--screenshot <png>]` | `potto_inspect` | Shadow-piercing DOM/ARIA/geometry audit + native GPU PNG screenshot |
| `potto act [--dir <d>] <op> ...` | `potto_act` | `click`, `type`, `key [--hold-ms]`, `scroll`, `resize`, `mock-dialog`, `eval-js` |
| `potto patch [dir] --file <rel> ...` | `potto_patch` | Atomic file edit + eval/inspect + auto-rollback on error |
| `potto rollback [dir] [snapshot_id]` | `potto_rollback` | Restore a previous snapshot and hot-reload |
| `potto events [dir] [--wait-ms\|--push]` | `potto_events` | Drain GUI → Agent events or push Agent → GUI events |
| `potto pack [dir] --target <macos\|windows\|web>` | `potto_pack` | Zero-compiler bundle to macOS `.app`, Windows `.exe`, or static Web |
| `potto migrate [src] [--out <dst>] [--dry-run]` | `potto_migrate` | Migrate a Node.js + Vite + React/Preact/Vue app to zero-Node `potto` |
| `potto serve [dir] [--port 4173]` | — | Zero-Node HTTP/1.1 static Web preview server with SPA fallback |
| `potto dev [dir]` | — | Visible native window with automatic file-change hot-reload |
| `potto stop [dir]` | — | Stop the background headless session daemon |
| `potto mcp` | — | JSON-RPC 2.0 MCP server over stdio |

---

## Scope & Intentional Non-Goals

- **Focused Targets**: **macOS (`.app`)**, **Windows (`.exe`)**, and **Static Web (CSR/SPA)**.
- **Intentional Non-Goals**: Mobile (iOS/Android), SSR/Node backend frameworks (Next.js/Nuxt server routes), and Node.js C++ native addons (`sharp`, `better-sqlite3`, `node-pty`).

---

[Architecture](docs/architecture.md) · [Changelog](CHANGELOG.md) · [Contributing](CONTRIBUTING.md) · [Security](SECURITY.md) · [Third-Party Notices](THIRD_PARTY_NOTICES.md) · [MIT License](LICENSE) © 2026 Tsering Yuu
