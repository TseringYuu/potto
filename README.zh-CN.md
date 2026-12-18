<div align="center">

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/wordmark-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset="docs/assets/wordmark-light.svg" />
    <img src="docs/assets/wordmark.svg" alt="potto" width="280" height="102" />
  </picture>
</p>

**零 Node.js、100% 内容无关的 Agent-Native 应用运行时与构建工具（macOS · Windows · 静态 Web）**

[![CI](https://github.com/TseringYuu/potto/actions/workflows/ci.yml/badge.svg)](https://github.com/TseringYuu/potto/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/TseringYuu/potto?include_prereleases&color=2563eb)](https://github.com/TseringYuu/potto/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Platforms](https://img.shields.io/badge/Targets-macOS%20%C2%B7%20Windows%20%C2%B7%20Web-0f172a.svg)](#三端打包与本地预览)

[English](README.md) · **简体中文**

</div>

---

和 Electron、Tauri 一样，`potto` 将 Web 代码构建为跨平台原生桌面应用与静态 Web 站点——但**完全不依赖 `Node.js`、`node_modules` 或用户侧 Rust 编译链**，也**绝不向用户页面 `<body>` 注入任何 CSS、组件库或 DOM**，将 UI 与交互自由度 100% 交还给开发者与 AI Agent。

面向人类开发者与主流 AI 编程助手（Claude Code、Codex、Cursor、Windsurf、Antigravity、Pi）原生设计。

## 核心特性

- **约 1.25 MB 极简独立运行时壳（`potto-runtime`）**：通过双二进制 Cargo 裁剪分离出全功能开发 CLI（`potto`，4.4 MB）与极简交付壳（`potto-runtime`，1.25 MB，零 `oxc`、零 `reqwest`/`rustls`、macOS 动态链接系统 `libsqlite3`）。真实 React + ECharts / Ant Design / KaTeX 应用打包为签名 macOS `.app` 仅 **2.0–3.0 MB**，打包耗时 **~250 ms**。
- **零 Node 开源生态 + 5 层 AST 按需树剪枝**：通过 `[deps]` + `potto add` / `potto sync` 直接使用主流 npm ESM 开源库（`react`、`preact`、`vue`、`antd`、`echarts`、`recharts`、`three`、`katex`、`highlight.js`、`marked`、`lucide-react`、`zustand`、`zod`、`date-fns`、`@tanstack/react-table`、`xlsx` 等）。内置 `oxc` 扫描 TS/JS/JSX/TSX AST，仅镜像实际引用的子路径与动态 `import()`，本地裁剪纯导出与星号 Barrel（体积直降 **50%–98%**），自动桥接动态 CJS 具名导出并离线镜像 CSS `.woff2` 字体，全部锁定至 SHA-256 `potto.lock`。
- **一套代码同构交付 macOS + Windows + 静态 Web**：统一引入 `potto:sys`（`env`、`fs`、`db`、`dialog`、`clipboard`、`net`、`exec`、`win`、`drop`、`events`）。桌面端由 Rust 默认拒绝能力沙箱（`app.toml [permissions]`）严格隔离；`potto pack --target web` 自动物化静态 CSS 加载器并嵌入浏览器降级桥（`env === "web"`），零 404 部署至任意静态托管。
- **确定性无头 Agent 闭环（CLI + MCP）**：`check → eval --headless → inspect --screenshot → act (click / type / key / mock-dialog / eval-js) → patch --atomic → pack`。在零抢焦点常驻后台会话中提供原生 60 FPS Rust `rAF` 时钟、GPU 合成器离屏截图与穿透 Shadow DOM 的几何布局诊断。
- **内置 Node.js + Vite + React 一键迁移（`potto migrate` + Skill）**：自动转换 `package.json` 依赖、`tsconfig`/`vite.config` `@/*` 路径别名、`.env` `VITE_*` 与 `import.meta.env`、`.json` 导入、静态资源 URL 导入与 `public/` 文件，同时为 CSS Modules、`?raw`、`BrowserRouter`、Tailwind 等打包器特性输出带行号与改写指引的结构化 `todos[]`。

---

## 安装方式

### 1. 一键安装二进制 + Agent Skills（推荐，零 Node.js）

**macOS（Apple Silicon / Intel）：**

```bash
curl -fsSL https://raw.githubusercontent.com/TseringYuu/potto/main/install.sh | sh
```

**Windows（PowerShell，x64）：**

```powershell
irm https://raw.githubusercontent.com/TseringYuu/potto/main/install.ps1 | iex
```

**离线 / 从源码编译安装（需 Rust stable）：**

```bash
git clone --depth 1 https://github.com/TseringYuu/potto.git
sh potto/install.sh --from-source          # macOS / Unix
# .\potto\install.ps1 -FromSource          # Windows PowerShell
```

### 2. 仅安装 Agent Skills（`potto` + `potto-migrate`）

**Agent Skills CLI（Claude Code、Codex、Cursor、Windsurf、Antigravity）：**

```bash
npx skills add TseringYuu/potto
```

**Claude Code 插件市场：**

```bash
/plugin marketplace add TseringYuu/potto
/plugin install potto@potto
```

**MCP Server 配置（适用于支持 MCP 的 Agent）：**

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

## 快速上手

```bash
# 1. 添加 npm ESM 依赖（零 Node.js，离线镜像至 .potto/pkg + potto.lock）
potto add --dir my-app react@19.0.0 react-dom@19.0.0 lucide-react@0.468.0 --json
potto sync my-app --json

# 2. 启动带自动文件热重载的可视化原生窗口
potto dev examples/data-studio
potto dev examples/ts-starter

# 3. 零抢焦点无头验证闭环
potto check examples/data-studio --json
potto eval examples/data-studio --headless --json
potto inspect examples/data-studio --screenshot screenshots/out.png --json
potto act --dir examples/data-studio click "#export-btn" --json
potto act --dir examples/data-studio mock-dialog /tmp/demo.json --json
potto stop examples/data-studio --json

# 4. 原子自愈补丁（语法/运行/布局出错自动回滚）
potto patch examples/minimal --file index.html \
  --target "Potto M1 Kernel Alive" --replace "Potto Ready" --atomic --inspect --json

# 5. 将现有 Node.js + Vite + React 项目迁移为零 Node potto 应用
potto migrate ./my-vite-app --out ./my-potto-app --json
```

### 三端打包与本地预览

```bash
# macOS 独立 .app（约 1.25 MB 运行时壳 + app.pak + .png 自动转 .icns + ad-hoc 签名）
potto pack examples/data-studio --target macos -o dist --json

# Windows 单文件 .exe（PE Overlay；自动发现本地缓存的 potto-runtime-windows-x64.exe）
potto pack examples/data-studio --target windows -o dist --json

# 静态 Web 站点（静态 CSS Shim + 浏览器降级桥 + 离线 __pkg__）
potto pack examples/data-studio --target web -o dist --json
potto serve dist/potto-data-studio-web --port 4173
```

---

## 最小应用结构与 `potto:sys`

只需一个 `app.toml` + `index.html`（或直接以 `.js`/`.ts`/`.tsx` 作为入口）：

```toml
schema = 1
id = "dev.example.notes"
name = "Quick Notes"
version = "0.1.0"
entry = "index.html"
icon = "icon.png"           # 可选：macOS 自动生成 .icns，Web 自动注入 favicon

[window]
width = 1280
height = 800
titlebar = "native"         # "native" | "overlay"

[build]
jsx_import_source = "react" # 根据 [deps] 自动识别 "react" 或 "preact"

[deps]
react = "19.0.0"
react-dom = "19.0.0"
echarts = "5.6.0"

[permissions]
fs_read = ["./data", "$DROPPED", "$DIALOG"]
fs_write = ["./data", "$DIALOG"]
db = true
exec = []                   # 仅允许裸程序名，所有 Shell 解释器默认禁用
net = []                    # 精确域名或 *.example.com
clipboard = "write"         # none | read | write | readwrite
events = true               # GUI <-> Agent 双向事件总线
```

在 JS/TS/TSX 中引入 `potto:sys`（所有方法均返回 Promise）：

```ts
import { env, fs, db, exec, dialog, clipboard, net, win, drop, events } from "potto:sys";
// env === "desktop"（macOS / Windows）| "web"（静态浏览器端）
```

详细模块接口、CLI/MCP 清单与安全架构边界请参见 [README.md](README.md)、[docs/architecture.md](docs/architecture.md) 与 [SECURITY.md](SECURITY.md)。

---

## 目标边界

- **聚焦三端**：**macOS (`.app`)**、**Windows (`.exe`)** 与 **静态 Web (CSR/SPA)**。
- **明确不做**：移动端（iOS/Android）、SSR/Node 服务端框架（如 Next.js/Nuxt 服务端路由）以及 Node.js C++ 原生扩展（如 `sharp`、`better-sqlite3`、`node-pty`）。

---

[架构文档](docs/architecture.md) · [更新日志](CHANGELOG.md) · [参与贡献](CONTRIBUTING.md) · [安全策略](SECURITY.md) · [第三方许可声明](THIRD_PARTY_NOTICES.md) · [MIT 协议](LICENSE) © 2026 Tsering Yuu
