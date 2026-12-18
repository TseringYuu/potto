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
[![Platforms](https://img.shields.io/badge/Targets-macOS%20%C2%B7%20Windows%20%C2%B7%20Web-0f172a.svg)](#三端打包与本地预览)

[English](README.md) · **简体中文**

</div>

---

和 Electron、Tauri 一样，用 Web 技术构建 macOS、Windows 与 Web 应用——但**无需 `Node.js`、告别 `node_modules`、零 UI 侵入**。

## 核心特性

- **AI 全程自主设计、开发、验证与打包**：内置不抢焦点的无头运行、真实截图、自动点击/输入/布局诊断与出错自动回滚，让 Claude Code、Codex、Cursor、Windsurf、Antigravity 等 Agent 独立跑完闭环。
- **数 GB 项目瘦身至几十 MB，极速出包**：彻底摆脱 `Node.js`、`node_modules` 与本机 Rust 编译链。原有数百 MB 到数 GB 的前端项目迁入后通常可压到 **50 MB 以内**，最终独立桌面包仅 **2–3 MB**，**~250 ms** 完成打包。
- **直接复用开源生态，告别打包器配置**：照常用 React、Vue、Ant Design、ECharts、Three.js、KaTeX 与 TypeScript/TSX，`potto` 自动按需精简依赖并离线锁定。
- **一套代码交付 macOS、Windows 与 Web**：同一份代码一键输出 macOS `.app`、Windows `.exe` 与静态 Web，通过 `potto:sys` 统一提供带权限沙箱的文件读写、SQLite、弹窗、剪贴板与网络能力。
- **100% 保留 UI 自由度，支持存量 Vite 项目迁移**：绝不向页面注入任何样式或组件框架；内置 `potto migrate` 命令与专属 Agent Skill，辅助 AI 平滑迁移现有 Node.js + Vite + React 项目。

<sub>想了解 1.25 MB 运行时裁剪与按需依赖分析的底层实现？查看 [架构文档](docs/architecture.md)。</sub>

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

## 常用命令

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
