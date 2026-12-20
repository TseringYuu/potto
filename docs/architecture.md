# `potto` Architecture Overview

`potto` uses a **dual-binary, zero-Node, content-agnostic** architecture designed to give developers and AI coding agents deterministic tooling during development while shipping ultra-lean native applications (~1.25 MB runtime stub) and zero-404 static Web bundles.

## Layered Architecture

```mermaid
flowchart TD
    subgraph L1["1. Entry & Agent Interfaces"]
        CLI["CLI (src/cli/mod.rs)\nadd / sync / check / verify / eval / inspect / act / patch / pack / serve / migrate"]
        MCP["MCP stdio Server (src/cli/mcp.rs)\n12 JSON-RPC 2.0 tools"]
        SKILLS["Agent Skills (skills/)\npotto + potto-migrate"]
    end

    subgraph L2["2. Zero-Node Compiler, Verifier, Dependency & Migration Engine (dev-cli feature only)"]
        MANIFEST["AppManifest (src/core/manifest.rs)"]
        OXC["Embedded OXC Transpiler (src/core/transpiler.rs)\nTS/TSX/JSX + CSS imports + extensionless relative resolution"]
        VERIFY["Contract-First Verifier (src/cli/verify/)\nstatic AST/CSP/perms / overlay-aware UI / [[contract]] / seeded fuzz / .potto/verdict.json"]
        DEPS["5-Layer On-Demand Mirror (src/core/import_scan/ + src/core/deps/)\nesm.sh mirror / barrel pruning / CJS export bridge / WOFF2 fonts"]
        MIG["Vite Migrator (src/cli/migrate/)\naliases / .env / JSON / asset URLs / migrated verify profile / todos"]
        SNAP["Content-Addressed Snapshots (src/core/snapshot.rs + src/cli/patch.rs)"]
    end

    subgraph L3["3. Dual-Mode Host & Custom Protocol (src/host/ + src/platform/ + runtime-js/)"]
        SESSION["Persistent IPC Host (session.rs)\nUnix 0600 Socket / Windows TCP+Token"]
        WIN["tao + wry Window Host (window.rs)"]
        PROTO["potto://localhost Protocol (protocol.rs)\n/__potto__/ + /__pkg__/ + /__fs__/"]
        RJS["Runtime JS (bridge.js + inspect.js)\nZero body injection; headless 60fps rAF & motion bridge"]
        GPU["Native GPU Offscreen Snapshot\nsnapshot_macos.rs / snapshot_windows.rs"]
    end

    subgraph L4["4. Deny-by-Default Capability Sandbox (src/core/policy.rs + src/sys/)"]
        POLICY["PermissionPolicy\ncanonical fs roots / $DIALOG / $DROPPED / shell denylist / SSRF redirect allowlist"]
        SYS["potto:sys Implementations\nfs / db (SQLite WAL) / dialog / clipboard / net / exec / win / drop / events"]
    end

    subgraph L5["5. Zero-Compiler Packaging (src/pack/ + potto-runtime)"]
        PAK["app.pak Archive (src/core/pak.rs)"]
        MAC["macOS .app (~1.25 MB stub + .icns + codesign)"]
        WINEXE["Windows .exe (PE Overlay + 32B POTTOPAK trailer)"]
        WEB["Static Web (pack/web.rs + web_bridge.js + potto serve)"]
    end

    CLI --> MANIFEST
    MCP --> MANIFEST
    SKILLS -. "guides agent" .-> MIG
    CLI --> VERIFY
    MCP --> VERIFY
    VERIFY --> OXC
    VERIFY --> SESSION
    CLI --> MIG
    CLI --> SNAP
    MANIFEST --> OXC
    MANIFEST --> DEPS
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
| `potto` | `default` (`dev-cli`, `net-reqwest`, `sqlite-bundled`) | ~4.6 MB | Full developer & Agent CLI, 12-tool MCP server, `oxc` transpiler, `potto verify` contract verifier, `esm.sh` mirror, migrator, packager, preview server |
| `potto-runtime` | `--no-default-features` (macOS) / `--features sqlite-bundled` (Windows) | ~1.2 MB | Standalone user app stub embedded into `.app` / `.exe`: WebView host + `app.pak` protocol + `PermissionPolicy` + `potto:sys` (zero verifier overhead) |

## Headless Verification & Dialog Mock Loop

```mermaid
sequenceDiagram
    participant Agent as Agent / CLI
    participant Host as potto __host
    participant WV as WKWebView / WebView2
    participant Sys as PermissionPolicy + potto:sys

    Agent->>Host: potto eval --headless
    Host->>WV: Load potto://localhost (alpha=0, non-focusable)
    WV-->>Host: boot_ready (runtime_error_count)
    Agent->>Host: potto act mock-dialog /tmp/out.json
    Agent->>Host: potto act click "#btn-export"
    WV->>Host: sys_rpc dialog.saveFile
    Host->>Sys: Pop mock path & grant $DIALOG write
    Sys-->>WV: { path: "/tmp/out.json" }
    WV->>Host: sys_rpc fs.writeText
    Host->>Sys: Verify policy & write disk (spawn_blocking)
    Agent->>Host: potto inspect --screenshot out.png
    Host->>WV: Shadow-piercing DOM audit + native GPU snapshot
    Host-->>Agent: Layout JSON + PNG path
```
