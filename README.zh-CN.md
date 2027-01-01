<div align="center">

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/wordmark-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset="docs/assets/wordmark-light.svg" />
    <img src="docs/assets/wordmark.svg" alt="potto" width="280" height="102" />
  </picture>
</p>

**面向 AI Agent 的极简跨端应用构建工具与运行时（macOS · Windows · Web）——零 `Node.js`、零 `node_modules`、毫秒级出包。**

[![CI](https://github.com/TseringYuu/potto/actions/workflows/ci.yml/badge.svg)](https://github.com/TseringYuu/potto/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/TseringYuu/potto?include_prereleases&color=2563eb)](https://github.com/TseringYuu/potto/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Platforms](https://img.shields.io/badge/Targets-macOS%20%C2%B7%20Windows%20%C2%B7%20Web-0f172a.svg)](https://potto.aiware.store/llms.txt)

<p align="center">
  <a href="https://potto.aiware.store/zh/">官网</a> ·
  <a href="#快速开始">快速开始</a> ·
  <a href="#日常使用">日常使用</a> ·
  <a href="#对比">对比</a> ·
  <a href="https://potto.aiware.store/llms.txt">详细命令与 MCP 文档</a> ·
  <a href="docs/compatibility.md">生态兼容 (22/22)</a> ·
  <a href="README.md">English</a>
</p>

</div>

---

## 为什么选 `potto`

- **全面 Agent-Native 闭环**：通过 CLI 与 14 项 MCP 工具原生提供不抢焦点的无头运行、确定性契约验收（`potto verify`）、真实 GPU 截图与出错自动回滚，让 Agent 独立完成开发、验证与打包。
- **告别 `Node.js` 与打包器**：内置 Rust OXC 转译器，只镜像你实际引入的 npm 依赖（React、Vue、Three.js、ECharts、KaTeX 等）并离线锁定。
- **MB 级产物，毫秒级出包**：同一套源码无需本机 Rust 工具链，**30–60 ms** 输出签名 macOS `.app`（约 1.6 MB）、Windows `.exe`（约 2.7 MB）与静态 Web。
- **开箱即用的原生能力，零 UI 侵入**：权限沙箱化的 `potto:sys` 提供文件读写与 `fs.watch`、SQLite、原生 PTY 终端、随包 Sidecar、多窗口、托盘/菜单/快捷键与流式 HTTP，绝不侵入你的 `<body>`。

## 快速开始

`potto` 天生为 AI Agent 驱动而设计（Claude Code、Codex、Cursor、Windsurf、Antigravity 均可直接上手）。

**1. 安装**——直接发给你的 AI Agent：

```text
安装 potto（https://potto.aiware.store）
```

**2. 构建第一个应用**——直接发给你的 AI Agent：

```text
使用 potto「https://potto.aiware.store」构建一个 Hello World 应用
```

Agent 会在后台自动跑完整个闭环（Apple Silicon macOS 实测）：  
`check` **7 ms** → 无头 `eval` **386 ms**（热重载 **43 ms**）→ `verify` **~850 ms**（Win11 **~1.8 s**）→ `pack` **30–60 ms**（约 **1.6 MB** `.app` · 约 **2.7 MB** `.exe` · **18 KB** 静态 Web）。

> 需要手动安装（`brew` / `install.sh` / `install.ps1`）、挂载 Agent Skills（`npx skills add TseringYuu/potto`）或直接调用 CLI / MCP 命令？请查看完整命令、`app.toml` 与 `potto:sys` 参考手册：**[`llms.txt`](llms.txt)**（[在线版](https://potto.aiware.store/llms.txt)）。

## 日常使用

直接告诉 AI Agent 你要做什么，无需手写打包配置或背命令行参数：

| 场景 | 直接发给 AI Agent 的 Prompt |
| :--- | :--- |
| **从零新建** | 「用 potto 从零构建本地 SQLite 记账与 ECharts 看板应用，带托盘快捷键，写契约验收并打包 macOS、Windows 与 Web。」 |
| **存量项目迁移** | 「用 potto 迁移 `./my-vite-app`，通过 `potto verify` 逐项验证核心流程后打包 `.app` 和 `.exe`。」 |
| **净室重构老项目** | 「阅读 `./legacy-electron-app` 的全部功能，用 potto + 原生 CSS 从零重写为零 Node 轻量化版本。」 |
| **复刻参考应用** | 「用 potto 复刻一个本地离线的 Excalidraw 风格白板，支持 PNG/SVG 导出并用 `potto.verify.toml` 契约验收。」 |
| **契约验收与多端发布** | 「对 `./my-app` 运行 `potto verify`，自动修复失败的 UI 公理或行为契约，然后打包签名 macOS `.dmg`、Windows 安装包与静态 Web。」 |

> 详细命令与技术文档：**[完整 CLI / MCP 手册（`llms.txt`）](llms.txt)** · **[架构文档](docs/architecture.md)** · **[生态兼容矩阵 (22/22)](docs/compatibility.md)** · **[外部插件协议](docs/plugins.md)**

## 对比

| | Electron | Tauri | `potto` |
| :--- | :--- | :--- | :--- |
| **本机工具链** | `Node.js` + `npm` | `Node.js` + Rust + 系统 SDK | **单个 `potto` 二进制** |
| **常见工作区体积** | 300 MB – 1 GB+ | 2 – 20 GB+（`target/` + `node_modules`） | **50 MB 以内**（仅锁定 ESM） |
| **最小桌面包体积**<sup>*</sup> | 约 100 – 150 MB | 约 3 – 10 MB | **约 1.6 MB `.app` / 约 2.7 MB `.exe`** |
| **构建与打包耗时** | 数十秒 | 数秒至数分钟 | **30–60 ms** |
| **AI 自动化验收闭环** | 需外挂 Playwright | 需外挂外部工具 | **内置无头 `eval` + `verify` + MCP** |
| **原生后端能力** | Node.js + C++ 原生模块 | 自定义 Rust 代码 | **`potto:sys`（文件/监听、SQLite、PTY、Sidecar）** |

<sub><sup>*</sup>与 Tauri 一致，<code>potto</code> 复用操作系统自带 WebView（macOS WKWebView / Windows WebView2），上述包体积不含系统 WebView。已在 macOS 与 Windows 11 双端实测通过 44 个真实应用、175+ 项契约与 22/22 主流开源 UI、数据可视化、3D 与 2D 游戏/物理引擎库。</sub>

## 社区与友链

- [LINUX DO](https://linux.do) — 新一代综合社区，讨论、分享、共建

---

[官网](https://potto.aiware.store/zh/) · [llms.txt](https://potto.aiware.store/llms.txt) · [生态兼容](docs/compatibility.md) · [架构文档](docs/architecture.md) · [插件开发](docs/plugins.md) · [更新日志](CHANGELOG.md) · [参与贡献](CONTRIBUTING.md) · [安全策略](SECURITY.md) · [第三方许可声明](THIRD_PARTY_NOTICES.md) · [MIT 协议](LICENSE) © 2026 Tsering Yuu
