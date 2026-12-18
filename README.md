# potto

**Zero-Node, content-agnostic Agent-Native desktop app runtime & builder.**

Like Electron and Tauri, `potto` turns web code into cross-platform native desktop applications — without `Node.js`, without `node_modules`, without build pipelines, and without imposing any UI framework, CSS, or component library.

- **Zero-Node Open-Source Ecosystem with Automatic On-Demand Tree-Shaking (`[deps]` + `potto add` / `potto sync`)**: Use npm packages (`three`, `react`, `antd`, `@radix-ui/*`, `echarts`, `recharts`, `zustand`, `lucide-react`, `xlsx`, `katex`, `lodash-es`, `date-fns`, `preact`, `vue`, etc.) without `Node.js` or `node_modules`. `potto` scans your TS/JS/JSX/TSX AST via embedded `oxc` to mirror **only imported subpaths & dynamic `import()` targets** (skipping unused monolithic roots), prunes pure re-export & star barrels locally, bridges dynamic CJS named exports, rewrites CSS `url()`/`@import` fonts/assets offline into `.potto/pkg/` + SHA-256 `potto.lock`, and bakes everything offline into `app.pak`.
- **Single Rust Binary (`wry` + `tao` + `oxc` + bundled `rusqlite`)**: Drives native system WebViews (`WKWebView` on macOS, `WebView2` on Windows) with Stage 1 AST syntax diagnostics before code ever hits the window.
- **Declarative Capability Sandbox (`app.toml` + `potto:sys`)**: Deny-by-default OS bridges (`fs`, `db` SQLite, `exec`, `net`, `dialog`, `clipboard`, `win`, `drop`, `events`) enforced strictly in Rust — zero Rust IPC glue required.
- **Agent-Native Deterministic Loop (CLI + MCP)**: `eval → inspect → act → patch → rollback → pack` over a persistent non-focus-stealing session host, native GPU compositor screenshots, and content-agnostic Shadow-piercing DOM/layout diagnostics.
- **Zero-Compiler Packaging (`potto pack`)**: Automatically embeds the ultra-lean `potto-runtime` stub (`~1.2 MB`, zero `oxc`/`reqwest`, system `libsqlite3` on macOS) into native macOS `.app` bundles (with `codesign`), Windows `.exe` binaries (PE overlay), or static Web bundles in under 100 ms.

## Quickstart

```bash
# Build full developer CLI + ultra-lean standalone runtime stub (~1.2 MB)
cargo build --release --bin potto
cargo build --release --no-default-features --bin potto-runtime

# Add npm ESM dependencies (offline mirror + potto.lock, zero Node.js)
./target/release/potto add --dir my-app react@19.0.0 react-dom@19.0.0 lucide-react@0.468.0
./target/release/potto sync my-app --json

# Launch interactive native window with auto hot-reload (HTML or pure .ts/.tsx entry!)
./target/release/potto dev examples/data-studio
./target/release/potto dev examples/ts-starter

# Headless Agent-Native loop (zero focus theft on macOS)
./target/release/potto eval examples/data-studio --headless --json
./target/release/potto inspect examples/data-studio --screenshot /tmp/out.png --json
./target/release/potto act --dir examples/data-studio click "#export-btn" --json

# Atomic self-healing patch (auto-rolls back on crash or inspect error)
./target/release/potto patch examples/minimal --file index.html \
  --target "Potto M1 Kernel Alive" --replace "Potto v0.1 Ready" --atomic --inspect --json

# Migrate an existing Node.js + Vite + React app into zero-Node potto
./target/release/potto migrate ./my-vite-app --out ./my-potto-app --json

# Zero-compiler packaging (macOS .app ~1.25 MB, Windows .exe PE overlay, static Web)
./target/release/potto pack examples/data-studio --target macos -o dist --json
./target/release/potto pack examples/minimal --target web -o dist --json
./target/release/potto serve examples/minimal --port 4173

# Start stdio MCP server for Claude Code / Codex / Pi / Antigravity
./target/release/potto mcp
```

## Minimal App Structure

An app only needs `app.toml` + `index.html` (or a single `app.js` entry):

```toml
schema = 1
id = "dev.example.notes"
name = "Quick Notes"
version = "0.1.0"
entry = "index.html"
icon = "icon.png"           # optional: auto-converted to .icns on macOS & <link rel="icon"> on Web

[window]
width = 960
height = 640
titlebar = "native"   # "native" | "overlay"

[build]
jsx_import_source = "react"  # auto-detected from [deps] ("react" or "preact")

[deps]
three = "0.172.0"
xlsx = "0.18.5"

[permissions]
fs_read = ["./data", "$DROPPED", "$DIALOG"]
fs_write = ["./out", "$DIALOG"]
db = true
exec = []             # bare binary names only; shells are blocked
net = []              # exact hostnames or *.domain.com
clipboard = "write"   # none | read | write | readwrite
events = true         # bidirectional GUI <-> Agent event bus
```

Inside your JS/ESM, import `potto:sys` (or read `window.potto`). All methods return Promises:

```js
import { env, fs, db, exec, dialog, clipboard, net, win, drop, events } from "potto:sys";
// env === "desktop" (macOS / Windows) | "web" (static browser export with graceful fallbacks)
```

| Module | Methods (permission gated by `app.toml [permissions]`) |
|---|---|
| `fs` | `readText(path)` *(returns `string`)*, `readBytes(path)` *(returns `{ base64, bytes }`)*, `writeText(path, content)`, `writeBytes(path, base64)`, `list(path?)`, `glob(pattern)`, `stat(path)`, `mkdir(path)`, `remove(path)`, `url(path)` |
| `db` | `exec(sql, params?)` *(returns `{ ok, changes }`)*, `query(sql, params?)` *(returns row objects)*, `queryOne(sql, params?)`, `queryExternal(path, sql, params?)` |
| `dialog` | `openFile(opts?)`, `openDir(opts?)`, `saveFile(opts?)` *(opts: `{ title?, defaultName?, filters?: [{ name, extensions }] }`; returns `{ path: string \| null }` and grants `$DIALOG` access)* |
| `clipboard` | `readText()`, `writeText(text)` |
| `exec` | `run(program, args?, opts?)` |
| `net` | `fetch(url, opts?)` |
| `win` | `setTitle(title)`, `resize(width, height)` |
| `drop` | `onFileDrop((paths, pos) => ...)` *(returns unsubscribe fn; grants `$DROPPED`)* |
| `events` | `emit(action, payload?)`, `on((evt) => ...)` |

## CLI & MCP Reference

| CLI Command | MCP Tool | Description |
|---|---|---|
| `potto add --dir <d> <pkg[@ver]>` | `potto_add` | Add npm ESM package(s) to `[deps]` and mirror offline to `.potto/pkg/` + `potto.lock` (works before `index.html` exists) |
| `potto sync [dir]` | `potto_sync` | Sync `[deps]` into offline cache and lockfile |
| `potto check [dir]` | `potto_check` | Validate `app.toml` schema, permissions, and JS/JSX/TS/TSX syntax |
| `potto eval [dir]` | `potto_eval` | Snapshot + hot-reload in persistent non-focus-stealing session (native-clock 60 FPS `rAF` + WebGL active in headless mode) |
| `potto inspect [dir]` | `potto_inspect` | Shadow-piercing DOM/ARIA/geometry audit + native GPU PNG screenshot |
| `potto act --dir <d> ...` | `potto_act` | `click <sel>`, `type <sel> <txt>`, `key <key\|chord> [--hold-ms <ms>]`, `mock-dialog <path\|--cancel>`, `scroll <dx> <dy>`, `resize <w> <h>`, `eval-js <expr-or-async-block>` |
| `potto patch [dir] ...` | `potto_patch` | Atomic file edit + eval/inspect + auto-rollback on error |
| `potto rollback [dir]` | `potto_rollback` | Restore a previous snapshot and reload |
| `potto events [dir]` | `potto_events` | Drain GUI → Agent events or push Agent → GUI events |
| `potto pack [dir]` | `potto_pack` | Zero-compiler bundle to `macos` `.app` (`~1.25 MB` stub + `.icns`), `windows` `.exe`, or static `web` (CSS shims + browser bridge) |
| `potto migrate [src]` | `potto_migrate` | Migrate a Node.js + Vite + React/Preact/Vue app into zero-Node `potto` (auto-rewrites aliases, `.env`, `.json`, asset URLs, `public/`, generates `app.toml`, and emits structured `todos[]`; pairs with `.agents/skills/potto-migrate/SKILL.md`) |
| `potto serve [dir]` | — | Zero-Node local HTTP/1.1 static Web preview server |
| `potto dev [dir]` | — | Visible native window with automatic file-change hot-reload |
| `potto mcp` | — | JSON-RPC 2.0 MCP server over stdio |

## License

MIT
