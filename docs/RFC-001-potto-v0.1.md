# RFC-001: `potto` v0.1 Architecture Specification

> [!NOTE]
> Historical founding design RFC from v0.1. For the current `v0.8.0` layered architecture, 14-tool MCP server, Windows native parity, and platform roadmap, see [docs/architecture.md](architecture.md).

`potto` is a **Zero-Node, content-agnostic Agent-Native desktop application runtime and builder**.

Like Electron and Tauri, `potto` provides the native window, WebView runtime, sandboxed OS bridges, and cross-platform app packaging — while leaving **100% of UI architecture, styling, frameworks, and content freedom to the user**.

## Core Principles

1. **Zero UI Lock-In**: `potto` injects zero CSS, zero UI components, and zero DOM elements into the user's document body. Users build with plain HTML/CSS/ESM, native Web Components, Canvas, WebGL/Three.js, or any vendored pure-JS library.
2. **Zero Node.js / Zero Build Wait**: A single ~10 MB Rust binary (`wry` + `tao`) runs directly from `app.toml` + `index.html` (or `app.js`).
3. **Declarative Capability Sandbox (`app.toml` + `potto:sys`)**: Deny-by-default permissions enforced strictly in Rust (canonicalized path bounds, zero-shell `exec` allowlist, host-allowlisted `net`, dynamic `$DROPPED`/`$DIALOG` grants).
4. **Content-Agnostic Agent Loop (CLI + MCP)**: `eval → inspect → act → patch → rollback → pack` via a persistent non-focus-stealing session host, native GPU compositor screenshots (`WKWebView.takeSnapshot` / `ICoreWebView2::CapturePreview`), and Shadow-piercing DOM/ARIA/layout inspection.
5. **Zero-Compiler Packaging (`potto pack`)**: Assembles platform-native outputs without Node, Rust, Xcode, or MSVC on the user's machine (macOS `.app` bundle + ad-hoc/Developer ID signing, Windows PE overlay `.exe`, Static Web).

## Milestones (v0.1 Complete)

- **M1 (Irreducible Kernel) — Done**: `manifest`, `policy`, `snapshot`, `html_inject`, persistent non-focus-stealing `tao`/`wry` session host, async custom protocol (`/__potto__`, `/__fs__`, user files), native macOS `WKWebView.takeSnapshot`, content-agnostic `inspect.js` probe, `potto eval / inspect / check / stop / dev`.
- **M2 (System Providers & Full Agent Loop) — Done**: `potto:sys` providers (`fs`, cross-platform bundled `rusqlite` `db`, `exec`, `dialog`, `clipboard`, `net` with redirect host re-validation, `win`, `drop`, `events`), embedded `oxc` TypeScript stripping + Stage 1 static AST diagnostics, universal `potto act` (incl. native privileged `eval-js`), atomic `potto patch` / `rollback`, `potto dev` hot-watcher, `potto mcp` (zero-dep stdio JSON-RPC 2.0 with multimodal PNG inspect).
- **M3 (Zero-Compiler Pack & Launch) — Done**: `app.pak` in-RAM standalone boot (with pack-time TS stripping), `potto pack` (`macos` `.app` + strict `codesign` / `web` static export with `.ts` → `.js` rewriting / `windows` PE trailer), native Windows `ICoreWebView2::CapturePreview` + cross-platform session IPC, `examples/data-studio` & `examples/ts-starter` showcases, dual-platform CI, `README.md`.
