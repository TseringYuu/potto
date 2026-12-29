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
- **`fs_read` / `fs_write`**: All read paths are `canonicalize()`d and verified against configured roots or dynamic grants (`$DROPPED`, `$DIALOG`). Write targets canonicalize their deepest existing ancestor (`normalize_target_path`) to defeat `..` traversal and symlink escapes even before target files exist; a symlink that leads nowhere yet counts as the path it points to. `$DROPPED` never grants implicit write permission. The paths of the home and data directories are only told to apps with a file, `exec` or `pty` permission.
- **`exec`**: Bare program names only (`/` and `\` rejected). Command shells (`sh`, `ash`, `bash`, `dash`, `zsh`, `csh`, `tcsh`, `ksh`, `mksh`, `fish`, `nu`, `elvish`, `xonsh`, `yash`, `rbash`, `cmd`, `command`, `powershell`, `powershell_ise`, `pwsh`) are unconditionally blocked even if listed in `app.toml`, in any spelling Windows accepts (`PowerShell.EXE`, `bash.cmd`). Other interpreters, such as `node`, `python3` or `osascript`, can run any code as well: list them only for an app you trust that far.
- **`net`**: Exact host or `*.domain.com` suffix allowlist. Only `http://` and `https://` are permitted. Every 3xx redirect hop is re-validated against `PermissionPolicy` in both `reqwest` and standalone `curl` modes to block open-redirect SSRF, and a redirect to another host does not take `Authorization` or `Cookie` headers along. Responses are streamed with a hard 8 MB memory cap, and standalone `curl` request bodies are passed over `stdin` (`--data-binary @-`) rather than process `argv`.
- **`db` (SQLite)**: Scoped to per-app `state.db` under local app data (`PRAGMA journal_mode=WAL`). External database queries (`db.queryExternal`) require `fs_read` permission and open strictly `SQLITE_OPEN_READ_ONLY`. SQL cannot reach other files: `ATTACH` and `VACUUM INTO` only work with in-memory databases.
- **`clipboard`**: Fine-grained `none` | `read` | `write` | `readwrite`.
- **`notify`** and **`shortcut`**: Desktop notifications and global hotkeys, which reach beyond the window of the app, need `true`.

### 2. Who May Call `potto:sys`
- **Pages of the app only**: The host checks which page or frame a message comes from. It answers the files of the app and the pages of an HTTP sidecar while that is running. Frames with any other origin get no answer.
- **Windows stay with the app**: A link or script cannot take a window to another site. `http`, `https`, `mailto` and `tel` links open in the default browser, other schemes are ignored. `win.open` only opens pages of the app and its sidecars.
- **Content Security Policy**: The app's own pages get a policy that allows no scripts from other hosts. A policy that the app brings along applies on top of it.
- **Nothing outlives its page**: The processes, terminals, watchers and streams that a page has started end when it reloads or its window closes. Sidecars end with the app.

### 3. Standalone Archive & Preview Hygiene
- **`potto-runtime` Manifest Validation**: Embedded `app.pak` archives validate `app.toml` fields (`schema`, reverse-DNS ASCII `id`, safe relative `entry`/`icon`, `exec`, `net`) before creating any app data directory, preventing `manifest.id` path traversal.
- **Windows PE Overlay Integrity**: `POTTOPAK` 32-byte trailers verify archive geometry and SHA-256 prefix integrity on startup.
- **Windows Runtime Stub**: `potto pack --target windows --download-runtime` only keeps a `potto-runtime` whose SHA-256 is the one in the `SHA256SUMS.txt` of its release.
- **`potto serve`**: Static file resolution canonicalizes both root and target paths and returns `403 Forbidden` if any symlink escapes the served directory. Hidden files such as `.env` are not served (except `.well-known`), and other websites cannot read what is served, since there are no CORS headers.
- **Session IPC Isolation**: Local headless/dev IPC sockets on Unix are created with `0600` owner-only permissions; Windows TCP loopback sessions authenticate every connection with a per-session random token.

### 4. Dependency Mirroring (`potto add` / `potto sync`)
- Dependencies are fetched from the configured ESM registry (default `https://esm.sh`), rewritten to local `/__pkg__/` paths, SHA-256 recorded in `potto.lock`, and bundled offline into `app.pak` and static Web exports — packaged apps make zero runtime CDN requests unless explicitly coded by the app author.
- `potto.lock` is binding: files in `.potto/pkg/` that differ from it are replaced, version ranges keep their recorded version, and a registry that answers with other code for unchanged dependencies is an error. `potto sync --force` accepts the new code.
