# `potto` Architecture Overview

`potto` uses a **dual-binary, zero-Node, content-agnostic** architecture designed to give developers and AI coding agents deterministic tooling during development while shipping ultra-lean native applications (`1.35 MiB` macOS / `2.38 MiB` Windows runtime stub) and zero-404 static Web bundles.

## Layered Architecture

```mermaid
flowchart TD
    subgraph L1["1. Entry & Agent Interfaces"]
        CLI["CLI (src/cli/mod.rs)\ninit / add / sync / check / verify / eval / inspect / act / patch / rollback / events / pack / serve / migrate / plugin"]
        MCP["MCP stdio Server (src/cli/mcp.rs)\n14 JSON-RPC 2.0 tools"]
        SKILLS["Agent Skills (skills/)\npotto + potto-migrate"]
    end

    subgraph L2["2. Zero-Node Compiler, Verifier, Dependency & Plugin Engine (dev-cli feature only)"]
        MANIFEST["AppManifest (src/core/manifest.rs)"]
        OXC["Embedded OXC Transpiler (src/core/transpiler.rs)\nTS/TSX/JSX + CSS imports + Module Workers + static assets"]
        VERIFY["Contract-First Verifier (src/cli/verify/)\nstatic AST/spec/imports/perms / 4000-node DOM & media / blank-screenshot / [[contract]] / masked visual diff / seeded fuzz"]
        DEPS["5-Layer On-Demand Mirror (src/core/import_scan/ + src/core/deps/)\nesm.sh mirror / barrel pruning / CJS export bridge / WOFF2 fonts"]
        PLUGINS["External Plugin Host (src/core/plugin_host.rs)\nopt-in [plugins] stdin/stdout JSON hook protocol"]
        MIG["Vite Migrator (src/cli/migrate/)\nmonorepo detect / aliases / .env / JSON / asset URLs / migrated profile"]
        SNAP["Content-Addressed Snapshots (src/core/snapshot.rs + src/cli/patch.rs)"]
    end

    subgraph L3["3. Dual-Mode Host & Per-App Origin Protocol (src/host/ + src/platform/ + runtime-js/)"]
        SESSION["Persistent IPC Host (session.rs)\nUnix 0600 Socket / Windows TCP+Token"]
        WIN["Multi-Window tao + wry Host (window.rs)\nNative Menu / Tray / Global Hotkeys"]
        PROTO["Per-App Origin Protocol (protocol.rs)\npotto://<app-id>/ (macOS) · https://potto.<app-id>.localhost/ (Windows)"]
        RJS["Runtime JS (bridge.js + inspect.js)\nZero body injection; shadow-piercing audit & hit-test probes"]
        GPU["Native GPU Offscreen Snapshot\nsnapshot_macos.rs / snapshot_windows.rs"]
    end

    subgraph L4["4. Deny-by-Default Capability Sandbox (src/core/policy.rs + src/sys/)"]
        POLICY["PermissionPolicy\n$DATA / canonical fs roots / ephemeral --fresh-storage sandbox / $DIALOG / $DROPPED / shell denylist / SSRF allowlist"]
        SYS["potto:sys Implementations\napp / fs / db (SQLite WAL) / dialog / clipboard / net (+fetchStream) / exec / win / menu / tray / shortcut / notify / drop / events"]
    end

    subgraph L5["5. Zero-Compiler Packaging (src/pack/ + potto-runtime)"]
        PAK["app.pak Archive (src/core/pak.rs + pack_graph.rs)"]
        MAC["macOS .app / .dmg (1.35 MiB stub + .icns + codesign/notarize)"]
        WINEXE["Windows .exe / .zip / NSIS Installer (2.38 MiB PE Overlay + .ico/VersionInfo + 32B POTTOPAK trailer)"]
        WEB["Static Web (pack/web.rs + web_bridge.js + potto serve)"]
    end

    CLI --> MANIFEST
    MCP --> MANIFEST
    SKILLS -. "guides agent" .-> MIG
    CLI --> VERIFY
    MCP --> VERIFY
    VERIFY --> OXC
    VERIFY --> SESSION
    CLI --> PLUGINS
    CLI --> MIG
    CLI --> SNAP
    MANIFEST --> OXC
    MANIFEST --> DEPS
    MANIFEST --> PLUGINS
    OXC --> PROTO
    DEPS --> PROTO
    CLI --> SESSION
    MCP --> SESSION
    SESSION --> WIN
    WIN --> PROTO
    WIN --> GPU
    PROTO --> RJS
    RJS -- "sys_rpc IPC" --> WIN
    WIN --> POLICY
    POLICY --> SYS
    OXC --> PAK
    DEPS --> PAK
    PAK --> MAC
    PAK --> WINEXE
    OXC --> WEB
    DEPS --> WEB
```

## Dual-Binary Cargo Split

| Binary | Cargo Features | Typical Size | Role |
| :--- | :--- | :---: | :--- |
| `potto` | `default` (`dev-cli`, `net-reqwest`, `sqlite-bundled`) | ~5.0 MB (macOS) / ~6.0 MB (Win) | Full developer & Agent CLI, 14-tool MCP server, `oxc` transpiler, `potto verify` contract verifier, `esm.sh` mirror, external plugin runner, migrator, packager, preview server |
| `potto-runtime` | `--no-default-features` (macOS) / `--features sqlite-bundled` (Windows) | 1.35 MiB (macOS) / 2.38 MiB (Win) | Standalone user app stub embedded into `.app` / `.exe`: multi-window WebView host + `app.pak` per-app origin protocol + `PermissionPolicy` + `potto:sys` (zero verifier/compiler overhead) |

## Headless Verification & Dialog Mock Loop

```mermaid
sequenceDiagram
    participant Agent as Agent / CLI
    participant Host as potto __host
    participant WV as WKWebView / WebView2
    participant Sys as PermissionPolicy + potto:sys

    Agent->>Host: potto verify --fresh-storage
    Host->>WV: Load per-app origin (potto://<id>/ or https://potto.<id>.localhost/)
    WV-->>Host: boot_ready + bootstrap IPC quiescence
    Agent->>Host: potto act mock-dialog /tmp/out.json
    Agent->>Host: potto act click "#btn-export"
    WV->>Host: sys_rpc dialog.saveFile
    Host->>Sys: Pop mock path & grant $DIALOG write
    Sys-->>WV: { path: "/tmp/out.json" }
    WV->>Host: sys_rpc fs.writeText
    Host->>Sys: Verify policy & write isolated sandbox
    Agent->>Host: potto inspect --screenshot out.png
    Host->>WV: 4000-node DOM/media audit + native GPU snapshot + blank-screen check
    Host-->>Agent: Verdict JSON + PNG path
```

## Platform Roadmap

| Platform / Target | Status | Notes |
| :--- | :---: | :--- |
| macOS Apple Silicon (`arm64` `.app` / `.dmg`) | **Supported** | Native WKWebView, Menu/Tray/Global Hotkey/Notification, codesign & notarization |
| macOS Intel (`x86_64` `.app` / `.dmg`) | **Supported** | Prebuilt in GitHub Releases (`macos-15-intel`) |
| Windows x64 (`x86_64` `.exe` / `.zip` / NSIS) | **Supported** | Native WebView2, Win32 Menu/Tray/Global Hotkey/Notification, PE `.ico`/VersionInfo, WebView2 NSIS check |
| Static Web (CSR / SPA) | **Supported** | Zero-404 offline `__pkg__`, materialized CSS shims, `web_bridge.js` parity, `potto serve` |
| macOS Universal Binary (`arm64` + `x86_64` lipo) | Planned | Single-bundle dual-arch `.app` / `.dmg` distribution |
| Windows ARM64 (`aarch64-pc-windows-msvc`) | Planned | Native ARM64 `potto` & `potto-runtime.exe` release binaries (currently runs via Prism x64 emulation or source build) |
| Linux Desktop (`WebKitGTK` `.AppImage` / `.deb`) | Planned | Headless Xvfb/Wayland verify parity + AppImage packaging |
