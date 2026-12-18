# Security Policy

## Reporting a Vulnerability

If you discover a security vulnerability in `potto`, please **do not** open a public issue with exploit details.

Instead, report it privately via **GitHub Security Advisories** (`Security` → `Advisories` → `Report a vulnerability` on `https://github.com/TseringYuu/potto`), or open a minimal coordination issue asking for a private contact channel.

Please include:
- A clear description of the issue and potential impact
- Steps to reproduce or a minimal proof of concept
- Affected `potto` version and OS (`macOS` / `Windows`)

---

## Security Architecture & Trust Boundaries

`potto` runs untrusted or AI-generated web code inside native system WebViews (`WKWebView` on macOS, `WebView2` on Windows) while enforcing OS capability isolation strictly in Rust (`src/core/policy.rs`).

### 1. Deny-by-Default Capability Sandbox (`app.toml [permissions]`)
Every OS capability exposed via `potto:sys` is **denied by default** unless explicitly declared in `app.toml`:
- **`fs_read` / `fs_write`**: All read paths are `canonicalize()`d and verified against configured roots or dynamic grants (`$DROPPED`, `$DIALOG`). Write targets canonicalize their deepest existing ancestor (`normalize_target_path`) to defeat `..` traversal and symlink escapes even before target files exist. `$DROPPED` never grants implicit write permission.
- **`exec`**: Bare program names only (`/` and `\` rejected). Common shell interpreters (`sh`, `bash`, `zsh`, `dash`, `fish`, `cmd`, `cmd.exe`, `powershell`, `pwsh`) are unconditionally blocked even if listed in `app.toml`.
- **`net`**: Exact host or `*.domain.com` suffix allowlist. Only `http://` and `https://` are permitted. Every 3xx redirect hop is re-validated against `PermissionPolicy` in both `reqwest` and standalone `curl` modes to block open-redirect SSRF. Responses are streamed with a hard 8 MB memory cap, and standalone `curl` request bodies are passed over `stdin` (`--data-binary @-`) rather than process `argv`.
- **`db` (SQLite)**: Scoped to per-app `state.db` under local app data (`PRAGMA journal_mode=WAL`). External database queries (`db.queryExternal`) require `fs_read` permission and open strictly `SQLITE_OPEN_READ_ONLY`.
- **`clipboard`**: Fine-grained `none` | `read` | `write` | `readwrite`.

### 2. Standalone Archive & Preview Hygiene
- **`potto-runtime` Manifest Validation**: Embedded `app.pak` archives validate `app.toml` fields (`schema`, reverse-DNS ASCII `id`, safe relative `entry`/`icon`, `exec`, `net`) before creating any app data directory, preventing `manifest.id` path traversal.
- **Windows PE Overlay Integrity**: `POTTOPAK` 32-byte trailers verify archive geometry and SHA-256 prefix integrity on startup.
- **`potto serve` Symlink Guard**: Static file resolution canonicalizes both root and target paths and returns `403 Forbidden` if any symlink escapes the served directory.
- **Session IPC Isolation**: Local headless/dev IPC sockets on Unix are created with `0600` owner-only permissions; Windows TCP loopback sessions authenticate every connection with a per-session random token.

### 3. Dependency Mirroring (`potto add` / `potto sync`)
- Dependencies are fetched from the configured ESM registry (default `https://esm.sh`), rewritten to local `/__pkg__/` paths, SHA-256 recorded in `potto.lock`, and bundled offline into `app.pak` and static Web exports — packaged apps make zero runtime CDN requests unless explicitly coded by the app author.
