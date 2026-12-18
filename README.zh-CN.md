<div align="center">

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/wordmark-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset="docs/assets/wordmark-light.svg" />
    <img src="docs/assets/wordmark.svg" alt="potto" width="280" height="102" />
  </picture>
</p>

**极小的应用构建工具与运行时（mac & windows & web）**

[![CI](https://github.com/TseringYuu/potto/actions/workflows/ci.yml/badge.svg)](https://github.com/TseringYuu/potto/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/TseringYuu/potto?include_prereleases&color=2563eb)](https://github.com/TseringYuu/potto/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Platforms](https://img.shields.io/badge/Targets-macOS%20%C2%B7%20Windows%20%C2%B7%20Web-0f172a.svg)](#目标边界)

<p align="center">
  <a href="#快速开始">快速开始</a> ·
  <a href="#日常使用">日常使用</a> ·
  <a href="llms.txt">llms.txt</a> ·
  <a href="docs/architecture.md">架构文档</a> ·
  <a href="README.md">English</a>
</p>

</div>

---

和 Electron、Tauri 一样，用 Web 技术构建 macOS、Windows 与 Web 应用——但**无需 `Node.js`、告别 `node_modules`、零 UI 侵入**。

## 核心特性

- **AI 全程自主设计、开发、验证与打包**：内置不抢焦点的无头运行、真实截图、自动点击/输入/布局诊断与出错自动回滚，让 Claude Code、Codex、Cursor、Windsurf、Antigravity 等 Agent 独立跑完闭环。
- **数 GB 项目瘦身至几十 MB，极速出包**：彻底摆脱 `Node.js`、`node_modules` 与本机 Rust 编译链。原有数百 MB 到数 GB 的前端项目迁入后通常可压到 **50 MB 以内**，最终独立桌面包仅 **2–3 MB**，**~250 ms** 完成打包。
- **直接复用开源生态，告别打包器配置**：照常用 React、Vue、Ant Design、ECharts、Three.js、KaTeX 与 TypeScript/TSX，`potto` 自动按需精简依赖并离线锁定。
- **一套代码交付 macOS、Windows 与 Web**：同一份代码一键输出 macOS `.app`、Windows `.exe` 与静态 Web，通过 `potto:sys` 统一提供带权限沙箱的文件读写、SQLite、弹窗、剪贴板与网络能力。
- **100% 保留 UI 自由度，支持存量 Vite 项目迁移**：绝不向页面注入任何样式或组件框架；内置 `potto migrate` 命令与专属 Agent Skill，辅助 AI 平滑迁移现有 Node.js + Vite + React 项目。

---

## 快速开始

向你的 AI Agent 直接输入以下内容：

```text
使用 potto「https://github.com/TseringYuu/potto」构建一个 Hello World 应用
```

该 TypeScript Hello World 应用在 Apple Silicon macOS 上的实测端到端耗时：

| 阶段 | 命令 | 耗时 | 产出 |
| :--- | :--- | :---: | :--- |
| 语法与配置检查 | `potto check` | **7 ms** | TS 与配置校验通过 |
| 无头启动 | `potto eval --headless` | **386 ms**（热重载 **43 ms**） | 后台 WebView 加载就绪 |
| 验证 + 真实截图 | `potto inspect --screenshot` | **37 ms** | DOM / 布局诊断 + PNG 截图 |
| 构建打包 | `potto pack --target macos` / `web` | **30 ms** / **6 ms** | **1.21 MB** 签名 `.app` / **18 KB** 静态 Web |

---

## 日常使用

### 第一步：安装

告诉你的 AI Agent：

```text
安装 potto（https://github.com/TseringYuu/potto）
```

### 第二步：使用

之后无论想做什么桌面或 Web 应用，直接告诉它：

```text
使用 potto 构建一个 XX 应用
```

> **完整安装与使用手册（供 AI Agent 与开发者阅读，后续亦作为官网 `llms.txt`）**：包含一键安装脚本、源码编译、Agent Skills / Claude Code 插件 / MCP 配置、完整 CLI 与 `app.toml` / `potto:sys` API 及 Vite 迁移指南，请直接查看 **[`llms.txt`](llms.txt)**。

---

## 目标边界

- **聚焦三端**：**macOS (`.app`)**、**Windows (`.exe`)** 与 **静态 Web (CSR/SPA)**。
- **明确不做**：移动端（iOS/Android）、SSR/Node 服务端框架（如 Next.js/Nuxt 服务端路由）以及 Node.js C++ 原生扩展（如 `sharp`、`better-sqlite3`、`node-pty`）。

---

[llms.txt](llms.txt) · [架构文档](docs/architecture.md) · [更新日志](CHANGELOG.md) · [参与贡献](CONTRIBUTING.md) · [安全策略](SECURITY.md) · [第三方许可声明](THIRD_PARTY_NOTICES.md) · [MIT 协议](LICENSE) © 2026 Tsering Yuu
