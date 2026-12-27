<div align="center">

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/wordmark-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset="docs/assets/wordmark-light.svg" />
    <img src="docs/assets/wordmark.svg" alt="potto" width="280" height="102" />
  </picture>
</p>

**A minimal app builder and runtime (macOS, Windows & Web)**

[![CI](https://github.com/TseringYuu/potto/actions/workflows/ci.yml/badge.svg)](https://github.com/TseringYuu/potto/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/TseringYuu/potto?include_prereleases&color=2563eb)](https://github.com/TseringYuu/potto/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Platforms](https://img.shields.io/badge/Targets-macOS%20%C2%B7%20Windows%20%C2%B7%20Web-0f172a.svg)](https://potto.aiware.store/llms.txt)

<p align="center">
  <a href="https://potto.aiware.store">Website</a> ·
  <a href="#quickstart">Quickstart</a> ·
  <a href="#everyday-usage">Everyday Usage</a> ·
  <a href="https://potto.aiware.store/llms.txt">llms.txt</a> ·
  <a href="docs/compatibility.md">Compatibility (16/16)</a> ·
  <a href="docs/architecture.md">Architecture</a> ·
  <a href="README.zh-CN.md" lang="zh-CN">简体中文</a>
</p>

</div>

---

Build macOS, Windows, and Web apps with web tech like Electron or Tauri — **without `Node.js`, without `node_modules`, and without UI lock-in**.

## Why `potto`?

- **End-to-end autonomous AI workflow**: Built-in headless preview, contract-first verification (`potto verify` with static AST/CSP/permission checks, overlay-aware UI invariants, declarative `requires → ensures` contracts, and seeded fuzzing), real GPU screenshots, and auto-rollback let AI agents (Claude Code, Codex, Cursor, Windsurf, Antigravity) build, prove, and ship without stealing window focus.
- **Shrink multi-GB projects down to megabytes**: No `Node.js`, no `node_modules`, no local Rust toolchain. Heavy frontend repos typically drop **under 50 MB** after migration, and packaged desktop apps are just **2–3 MB** (built in **~250 ms**).
- **Real npm ecosystem, zero bundler pain**: Use React, Vue, Ant Design, ECharts, Three.js, KaTeX, and TypeScript/TSX directly — `potto` mirrors only the code you actually import and locks it offline.
- **One codebase for macOS, Windows & Web**: Ship signed `.app`, single-file `.exe`, and static Web from the same source, with sandboxed native filesystem, file watching, SQLite, PTY terminals, bundled sidecars, dialogs, clipboard, and networking via `potto:sys`.
- **Zero UI opinions + built-in Vite migration**: Never injects CSS or DOM into your `<body>`; includes `potto migrate` and an Agent Skill to port existing Node.js + Vite + React projects smoothly.

---

## Quickstart

Paste this straight into your AI agent:

```text
Build a Hello World app using potto (https://potto.aiware.store)
```

Measured end-to-end times for that TypeScript Hello World app on Apple Silicon macOS (dual-OS verified **38/38** real-world apps & **160/160** contracts and **16/16** open-source libraries across macOS & Windows 11):

| Step | Command | Time | Result |
| :--- | :--- | :---: | :--- |
| Syntax & manifest check | `potto check` | **7 ms** | TS & schema validated |
| Headless launch | `potto eval --headless` | **386 ms** (**43 ms** hot reload) | Live WebView session ready |
| Full contract verify | `potto verify` (`--screenshot`) | **~850 ms** (Win11 **~1.8 s**) | Static + runtime invariants, contracts & PNG |
| Build & package | `potto pack --target macos` / `windows` / `web` | **30–60 ms** / **5–42 ms** / **6 ms** | **~1.4 MB** (`1.35 MiB`) `.app` / **~2.4 MB** (`2.38 MiB`) `.exe` / **18 KB** Web |

---

## Everyday Usage

### Step 1 · Install

Tell your AI agent `Install potto (https://potto.aiware.store)`, or install directly:

```bash
# macOS (Homebrew or shell installer)
brew install TseringYuu/tap/potto
curl -fsSL https://raw.githubusercontent.com/TseringYuu/potto/main/install.sh | sh

# Windows (PowerShell x64)
irm https://raw.githubusercontent.com/TseringYuu/potto/main/install.ps1 | iex
```

### Step 2 · Choose Your Build Workflow

Tell your AI agent what you want — `potto` supports four core workflows and ships macOS, Windows, and Static Web from the same codebase:

| Workflow | When to use | Example prompt for your AI agent |
| :--- | :--- | :--- |
| **1. Build from scratch** | New desktop tool, 3D/data app, or responsive Web SPA with native CSS + `potto:sys` | *"Use potto to build a local-first SQLite finance tracker with ECharts and tray shortcut, verify with contracts, and pack for macOS, Windows & Web."* |
| **2. Migrate existing repo** | Port an existing Node.js + Vite + React / Vue / Electron / Tauri project via `potto migrate` | *"Migrate `./my-vite-app` to potto, ask me before replacing Tailwind, run `potto verify`, and package `.app` + `.exe`."* |
| **3. Clean-room refactor** | Keep a legacy app's specs & features, rewrite cleanly in zero-Node native CSS + `potto:sys` to drop GBs down to MBs | *"Read `./legacy-electron-app`'s features and rebuild it cleanly from scratch with potto + native CSS (zero Node.js)."* |
| **4. Replicate a reference app** | Clone or re-imagine an existing desktop/web product into a fast local-first offline tool | *"Use potto to replicate a local-first Excalidraw-style whiteboard with PNG/SVG export and verify every flow with `potto.verify.toml`."* |

### Step 3 · Multi-Target Packaging (Same Source)

```bash
potto verify ./my-app --json                                  # Hermetic headless check + .potto/verdict.json
potto pack ./my-app --target macos --verified --dmg           # Signed macOS .app + .dmg (~1.4 MB runtime)
potto pack ./my-app --target windows --verified --installer   # Windows .exe + portable .zip + NSIS installer (~2.4 MB; cross-packs from macOS too)
potto pack ./my-app --target web --verified                   # Zero-404 offline static Web SPA
```

> **Full reference for AI agents & developers** — complete installation options (`install.sh` / `install.ps1` / Homebrew / Agent Skills / Claude Code plugin / MCP), CLI & MCP reference, `app.toml` schema, `potto:sys` API, packaging, external plugins, and Vite migration guide: see **[`https://potto.aiware.store/llms.txt`](https://potto.aiware.store/llms.txt)**.

---

## Community

- [LINUX DO](https://linux.do) — A community for discussion, sharing, and collaboration

---

[Website](https://potto.aiware.store) · [llms.txt](https://potto.aiware.store/llms.txt) · [Compatibility](docs/compatibility.md) · [Architecture](docs/architecture.md) · [Plugins](docs/plugins.md) · [Changelog](CHANGELOG.md) · [Contributing](CONTRIBUTING.md) · [Security](SECURITY.md) · [Third-Party Notices](THIRD_PARTY_NOTICES.md) · [MIT License](LICENSE) © 2026 Tsering Yuu
