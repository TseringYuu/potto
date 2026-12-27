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
[![Platforms](https://img.shields.io/badge/Targets-macOS%20%C2%B7%20Windows%20%C2%B7%20Web-0f172a.svg)](https://potto.aiware.store/llms.txt)

<p align="center">
  <a href="https://potto.aiware.store/zh/">官网</a> ·
  <a href="#快速开始">快速开始</a> ·
  <a href="#日常使用">日常使用</a> ·
  <a href="https://potto.aiware.store/llms.txt">llms.txt</a> ·
  <a href="docs/compatibility.md">生态兼容矩阵 (16/16)</a> ·
  <a href="docs/architecture.md">架构文档</a> ·
  <a href="README.md">English</a>
</p>

</div>

---

和 Electron、Tauri 一样，用 Web 技术构建 macOS、Windows 与 Web 应用——但**无需 `Node.js`、告别 `node_modules`、零 UI 侵入**。

## 核心特性

- **AI 全程自主设计、开发、契约验收与打包**：内置不抢焦点的无头运行、契约优先验证（`potto verify`：静态 AST/CSP/权限检查、层叠感知几何公理、声明式 `requires → ensures` 行为契约与种子 Fuzz，支持老项目 `migrated` 零误杀档位）、真实截图与出错自动回滚，让 Claude Code、Codex、Cursor、Windsurf、Antigravity 等 Agent 独立跑完闭环。
- **数 GB 项目瘦身至几十 MB，极速出包**：彻底摆脱 `Node.js`、`node_modules` 与本机 Rust 编译链。原有数百 MB 到数 GB 的前端项目迁入后通常可压到 **50 MB 以内**，最终独立桌面包仅 **2–3 MB**，**~250 ms** 完成打包。
- **直接复用开源生态，告别打包器配置**：照常用 React、Vue、Ant Design、ECharts、Three.js、KaTeX 与 TypeScript/TSX，`potto` 自动按需精简依赖并离线锁定。
- **一套代码交付 macOS、Windows 与 Web**：同一份代码一键输出 macOS `.app`、Windows `.exe` 与静态 Web，通过 `potto:sys` 统一提供带权限沙箱的文件读写与监听、SQLite、原生 PTY 终端、随包 Sidecar、弹窗、剪贴板与网络能力。
- **100% 保留 UI 自由度，支持存量 Vite 项目迁移**：绝不向页面注入任何样式或组件框架；内置 `potto migrate` 命令与专属 Agent Skill，辅助 AI 平滑迁移现有 Node.js + Vite + React 项目。

---

## 快速开始

向你的 AI Agent 直接输入以下内容：

```text
使用 potto「https://potto.aiware.store」构建一个 Hello World 应用
```

该 TypeScript Hello World 应用在 Apple Silicon macOS 上的实测端到端耗时（macOS 与 Windows 11 双端实测 **38/38** 真实基准应用 / **160/160** 契约与 **16/16** 开源库 100% 通过）：

| 阶段 | 命令 | 耗时 | 产出 |
| :--- | :--- | :---: | :--- |
| 语法与配置检查 | `potto check` | **7 ms** | TS 与配置校验通过 |
| 无头启动 | `potto eval --headless` | **386 ms**（热重载 **43 ms**） | 后台 WebView 加载就绪 |
| 完整契约验收 | `potto verify`（`--screenshot`） | **~850 ms**（Win11 **~1.8 s**） | 静态 + 运行期公理、行为契约与 PNG 截图 |
| 构建打包 | `potto pack --target macos` / `windows` / `web` | **30–60 ms** / **5–42 ms** / **6 ms** | **~1.4 MB**（`1.35 MiB`）`.app` / **~2.4 MB**（`2.38 MiB`）`.exe` / **18 KB** Web |

---

## 日常使用

### 第一步：安装

直接告诉你的 AI Agent「`安装 potto（https://potto.aiware.store）`」，或手动一键安装：

```bash
# macOS（Homebrew 或一键脚本）
brew install TseringYuu/tap/potto
curl -fsSL https://raw.githubusercontent.com/TseringYuu/potto/main/install.sh | sh

# Windows（PowerShell x64）
irm https://raw.githubusercontent.com/TseringYuu/potto/main/install.ps1 | iex
```

### 第二步：按场景选择构建方式（附示例）

`potto` 覆盖「存量迁移」与「新建/重构/复刻」四大常见创作方式，同一份代码可一键交付 macOS、Windows 与静态 Web：

| 构建方式 | 适用场景 | 可直接发给 AI Agent 的示例 Prompt |
| :--- | :--- | :--- |
| **1. 从零新建（Greenfield）** | 全新桌面工具、3D/数据可视化应用或响应式 Web 站点（原生 CSS + `potto:sys`） | 「使用 potto 从零构建一个本地 SQLite 记账与 ECharts 看板应用，带托盘快捷键，写契约验收并打包 macOS、Windows 与 Web。」 |
| **2. 存量项目迁移（Migrate）** | 将现有 Node.js + Vite + React / Vue / Electron / Tauri 仓库原地迁入 `potto`（调用 `potto migrate`） | 「使用 potto 迁移 `./my-vite-app` 到新目录，如检测到 Tailwind 先询问我重构或外置插件，无头验证通过后打包 `.app` 和 `.exe`。」 |
| **3. 新代码净室重构老项目** | 保留老项目的业务逻辑与交互，抛弃臃肿历史工程，用零 Node + 原生 CSS 重新实现并极速瘦身 | 「阅读 `./legacy-electron-app` 的全部功能与交互，使用 potto + 原生 CSS 从零重写一个零 Node 轻量化版本。」 |
| **4. 复刻 / 原型再造应用** | 对标某款知名桌面或 Web 产品（如画板、数据库建模、笔记工具）打造本地离线跨端版 | 「使用 potto 复刻一个本地优先的 Excalidraw 风格白板应用，支持导出 PNG/SVG，并用 `potto.verify.toml` 契约逐项验收。」 |

### 第三步：一套代码多端打包

```bash
potto verify ./my-app --json                                  # 无头契约验收并生成 .potto/verdict.json
potto pack ./my-app --target macos --verified --dmg           # 签名 macOS .app + .dmg（约 1.4 MB 运行时）
potto pack ./my-app --target windows --verified --installer   # Windows .exe + 便携 zip + NSIS 安装包（约 2.4 MB，支持在 macOS 直接跨端出包）
potto pack ./my-app --target web --verified                   # 零 404 离线静态 Web 包
```

> **完整安装与使用手册（供 AI Agent 与开发者阅读）**：包含 Homebrew / 一键脚本 / 源码编译、Agent Skills / Claude Code 插件 / MCP 配置、完整 CLI 与 `app.toml` / `potto:sys` API、外部插件协议及 Vite 迁移指南，请直接查看 **[`https://potto.aiware.store/llms.txt`](https://potto.aiware.store/llms.txt)**。

---

## 社区与友链

- [LINUX DO](https://linux.do) — 新一代综合社区，讨论、分享、共建

---

[官网](https://potto.aiware.store/zh/) · [llms.txt](https://potto.aiware.store/llms.txt) · [生态兼容矩阵](docs/compatibility.md) · [架构文档](docs/architecture.md) · [插件开发](docs/plugins.md) · [更新日志](CHANGELOG.md) · [参与贡献](CONTRIBUTING.md) · [安全策略](SECURITY.md) · [第三方许可声明](THIRD_PARTY_NOTICES.md) · [MIT 协议](LICENSE) © 2026 Tsering Yuu
