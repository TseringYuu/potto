# Third-Party Notices & Attributions

`potto` is built on top of outstanding open-source Rust crates and ecosystem tools. We are deeply grateful to their authors and communities.

---

## Core Direct Rust Dependencies

- **WRY (`wry`)** & **TAO (`tao`)** (Tauri Programme) — Apache-2.0 / MIT (https://github.com/tauri-apps/wry, https://github.com/tauri-apps/tao)
- **Oxc (`oxc_parser`, `oxc_ast`, `oxc_ast_visit`, `oxc_semantic`, `oxc_transformer`, `oxc_codegen`, `oxc_diagnostics`, `oxc_allocator`, `oxc_span`)** — MIT (https://oxc.rs)
- **Tokio (`tokio`)** — MIT (https://tokio.rs)
- **Rusqlite (`rusqlite`)** — MIT (https://github.com/rusqlite/rusqlite)
- **Reqwest (`reqwest`)** & **Rustls** — MIT / Apache-2.0 (https://github.com/seanmonstar/reqwest)
- **Serde (`serde`, `serde_json`)** — MIT / Apache-2.0 (https://serde.rs)
- **TOML (`toml`)** — MIT / Apache-2.0 (https://github.com/toml-rs/toml)
- **RFD (`rfd`)** — MIT (https://github.com/PolyMeilex/rfd)
- **Arboard (`arboard`)** — MIT / Apache-2.0 (https://github.com/1Password/arboard)
- **Zip (`zip`)** — MIT (https://github.com/zip-rs/zip2)
- **HTTP (`http`)** & **URL (`url`)** & **Percent-Encoding (`percent-encoding`)** — MIT / Apache-2.0
- **Anyhow (`anyhow`)** & **Thiserror (`thiserror`)** — MIT / Apache-2.0
- **SHA-2 (`sha2`)**, **Hex (`hex`)**, **Base64 (`base64`)**, **UUID (`uuid`)**, **Dirs (`dirs`)**, **Glob (`glob`)** — MIT / Apache-2.0
- **objc2 / objc2-app-kit / objc2-foundation / objc2-web-kit / block2** (macOS) — MIT (https://github.com/madsmtm/objc2)
- **windows / windows-core / webview2-com** (Windows) — MIT / Apache-2.0 (https://github.com/microsoft/windows-rs)

## Optional Public ESM Registry

- **`esm.sh`** (https://esm.sh, MIT) — Default configurable ESM registry used during development (`potto add` / `potto sync`) to mirror npm packages offline into `.potto/pkg/`. Users may override `[build].registry` in `app.toml` to point at any self-hosted or compatible ESM CDN.

For the complete transitive dependency tree and exact versions, inspect [`Cargo.lock`](Cargo.lock).
