<div align="center">

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/wordmark-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset="docs/assets/wordmark-light.svg" />
    <img src="docs/assets/wordmark.svg" alt="potto" width="280" height="102" />
  </picture>
</p>

**An agent-native app builder and runtime for macOS, Windows, and Web — zero `Node.js`, zero `node_modules`, millisecond packaging.**

[![CI](https://github.com/TseringYuu/potto/actions/workflows/ci.yml/badge.svg)](https://github.com/TseringYuu/potto/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/TseringYuu/potto?include_prereleases&color=2563eb)](https://github.com/TseringYuu/potto/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Platforms](https://img.shields.io/badge/Targets-macOS%20%C2%B7%20Windows%20%C2%B7%20Web-0f172a.svg)](https://potto.aiware.store/llms.txt)

<p align="center">
  <a href="https://potto.aiware.store">Website</a> ·
  <a href="#quickstart">Quickstart</a> ·
  <a href="#everyday-usage">Everyday Usage</a> ·
  <a href="#compare">Compare</a> ·
  <a href="https://potto.aiware.store/llms.txt">CLI &amp; MCP Docs (llms.txt)</a> ·
  <a href="docs/compatibility.md">Compatibility (22/22)</a> ·
  <a href="README.zh-CN.md" lang="zh-CN">简体中文</a>
</p>

</div>

---

## Why `potto`

- **Agent-native end-to-end**: Built-in headless preview, deterministic contract verification (`potto verify`), real GPU screenshots, and auto-rollback via CLI & 14 MCP tools — your agent builds, proves, and ships autonomously without stealing window focus.
- **Zero `Node.js`, zero bundler**: Embedded Rust OXC transpiler mirrors only the npm exports you import (React, Vue, Three.js, ECharts, KaTeX…) and locks them offline.
- **Megabyte apps, millisecond packaging**: One codebase ships signed macOS `.app` (~1.6 MB), Windows `.exe` (~2.7 MB), and static Web in **30–60 ms** — no local Rust toolchain required.
- **Native desktop power, zero UI lock-in**: Sandboxed `potto:sys` provides filesystem & `fs.watch`, SQLite, native PTY terminals, bundled sidecars, multi-window, tray/menus/hotkeys, and streaming HTTP — never touches your `<body>`.

## Quickstart

`potto` is designed to be driven directly by your AI agent (Claude Code, Codex, Cursor, Windsurf, Antigravity).

**1. Install** — paste into your AI agent:

```text
Install potto (https://potto.aiware.store)
```

**2. Build your first app** — paste into your AI agent:

```text
Build a Hello World app using potto (https://potto.aiware.store)
```

Behind the scenes, your agent runs the full loop automatically (measured on Apple Silicon macOS):  
`check` **7 ms** → headless `eval` **386 ms** (**43 ms** hot reload) → `verify` **~850 ms** (Win11 **~1.8 s**) → `pack` **30–60 ms** (**~1.6 MB** `.app` · **~2.7 MB** `.exe` · **18 KB** Web).

> Prefer manual install (`brew` / `install.sh` / `install.ps1`), Agent Skills (`npx skills add TseringYuu/potto`), or running CLI / MCP commands yourself? See the complete command, `app.toml`, and `potto:sys` reference in **[`llms.txt`](llms.txt)** ([online mirror](https://potto.aiware.store/llms.txt)).

## Everyday Usage

Tell your AI agent what you want — no bundler configs, no CLI flags to memorize:

| Goal | Prompt for your AI agent |
| :--- | :--- |
| **Build from scratch** | *"Use potto to build a local SQLite finance tracker with ECharts and tray shortcuts, verify with contracts, and pack for macOS, Windows & Web."* |
| **Migrate existing repo** | *"Migrate `./my-vite-app` to potto, verify every core flow with `potto verify`, and package `.app` + `.exe`."* |
| **Clean-room refactor** | *"Read `./legacy-electron-app`'s features and rewrite it cleanly from scratch with potto + native CSS (zero Node.js)."* |
| **Replicate a reference app** | *"Use potto to build an offline local-first Excalidraw-style whiteboard with PNG/SVG export, verified by `potto.verify.toml`."* |
| **Verify & ship cross-platform** | *"Run `potto verify` on `./my-app`, fix any failing invariants or contracts, then pack signed macOS `.dmg`, Windows installer, and static Web."* |

> Detailed guides for humans & agents: **[CLI & MCP Reference (`llms.txt`)](llms.txt)** · **[Architecture](docs/architecture.md)** · **[Compatibility (22/22)](docs/compatibility.md)** · **[External Plugins](docs/plugins.md)**

## Compare

| | Electron | Tauri | `potto` |
| :--- | :--- | :--- | :--- |
| **Required toolchain** | `Node.js` + `npm` | `Node.js` + Rust + OS SDK | **Single `potto` binary** |
| **Typical workspace size** | 300 MB – 1 GB+ | 2 – 20 GB+ (`target/` + `node_modules`) | **< 50 MB** (locked ESM only) |
| **Minimal desktop bundle**<sup>*</sup> | ~100 – 150 MB | ~3 – 10 MB | **~1.6 MB `.app` / ~2.7 MB `.exe`** |
| **Build & package time** | Tens of seconds | Seconds to minutes | **30–60 ms** |
| **AI verification loop** | External (Playwright) | External | **Built-in headless `eval` + `verify` + MCP** |
| **Native backend** | Node.js + C++ addons | Custom Rust | **`potto:sys` (FS/watch, SQLite, PTY, sidecars)** |

<sub><sup>*</sup>Like Tauri, <code>potto</code> reuses the OS WebView (WKWebView on macOS, WebView2 on Windows); bundle sizes exclude the system WebView. Dual-OS verified across 44 real-world apps, 175+ contracts, and 22/22 open-source UI, data, 3D, and 2D game/physics libraries on macOS &amp; Windows 11.</sub>

## Community

- [LINUX DO](https://linux.do) — A community for discussion, sharing, and collaboration

---

[Website](https://potto.aiware.store) · [llms.txt](https://potto.aiware.store/llms.txt) · [Compatibility](docs/compatibility.md) · [Architecture](docs/architecture.md) · [Plugins](docs/plugins.md) · [Changelog](CHANGELOG.md) · [Contributing](CONTRIBUTING.md) · [Security](SECURITY.md) · [Third-Party Notices](THIRD_PARTY_NOTICES.md) · [MIT License](LICENSE) © 2026 Tsering Yuu
