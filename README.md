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
- **One codebase for macOS, Windows & Web**: Ship signed `.app`, single-file `.exe`, and static Web from the same source, with sandboxed native filesystem, SQLite, dialogs, clipboard, and networking via `potto:sys`.
- **Zero UI opinions + built-in Vite migration**: Never injects CSS or DOM into your `<body>`; includes `potto migrate` and an Agent Skill to port existing Node.js + Vite + React projects smoothly.

---

## Quickstart

Paste this straight into your AI agent:

```text
Build a Hello World app using potto (https://potto.aiware.store)
```

Measured end-to-end times for that TypeScript Hello World app on Apple Silicon macOS (dual-OS verified **38/38** real-world apps and **16/16** open-source libraries across macOS & Windows 11):

| Step | Command | Time | Result |
| :--- | :--- | :---: | :--- |
| Syntax & manifest check | `potto check` | **7 ms** | TS & schema validated |
| Headless launch | `potto eval --headless` | **386 ms** (**43 ms** hot reload) | Live WebView session ready |
| Verify + screenshot | `potto verify` / `inspect --screenshot` | **37–112 ms** | Static + runtime invariants, contracts & PNG |
| Build & package | `potto pack --target macos` / `web` | **30 ms** / **6 ms** | **~1.4 MB** (`1.35 MiB`) signed `.app` / **18 KB** Web |

---

## Everyday Usage

### Step 1 · Install

Tell your AI agent:

```text
Install potto (https://potto.aiware.store)
```

### Step 2 · Build anything

Whenever you want a desktop or web app, just tell your AI agent:

```text
Build a <your app> using potto
```

> **Full reference for AI agents & developers** — complete installation commands (`install.sh` / `install.ps1` / Agent Skills / Claude Code plugin / MCP), CLI & MCP reference, `app.toml` schema, `potto:sys` API, packaging, and Vite migration guide: see **[`https://potto.aiware.store/llms.txt`](https://potto.aiware.store/llms.txt)**.

---

[Website](https://potto.aiware.store) · [llms.txt](https://potto.aiware.store/llms.txt) · [Compatibility](docs/compatibility.md) · [Architecture](docs/architecture.md) · [Plugins](docs/plugins.md) · [Changelog](CHANGELOG.md) · [Contributing](CONTRIBUTING.md) · [Security](SECURITY.md) · [Third-Party Notices](THIRD_PARTY_NOTICES.md) · [MIT License](LICENSE) © 2026 Tsering Yuu
