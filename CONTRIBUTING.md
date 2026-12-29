# Contributing to `potto`

Thank you for your interest in contributing to `potto`! Whether you are fixing a bug, improving Windows WebView2 parity, expanding open-source npm ESM compatibility, or adding migration rules, your help is warmly welcome.

---

## Core Design Invariants

Please keep these principles intact in every PR:

1. **Zero Node.js Runtime & Packaging**: `potto` must never require `node`, `npm`, `pnpm`, or `node_modules` to develop, verify, migrate, serve, or package apps.
2. **100% Content-Agnostic**: Never inject UI frameworks, stylesheets, resets, or DOM nodes into user `<body>`. Runtime bridges belong strictly in `<head>` and stay invisible to user layouts.
3. **Dual-Binary Lean Runtime**: Keep `potto-runtime` (`--no-default-features`) free of `oxc`, `reqwest`/`rustls`, and CLI/packager dependencies so packaged apps stay near `~1.6 MB` on macOS (`1.54 MiB`) and `~2.7 MB` on Windows (`2.6 MiB`).
4. **Deny-by-Default Security**: Any new `potto:sys` capability must be permission-gated in `src/core/policy.rs` and include graceful browser behavior in `runtime-js/web_bridge.js`.
5. **Zero Focus Theft in Headless Mode**: `potto eval --headless`, `potto inspect`, and `potto act` must never steal desktop focus or pop native OS dialogs when `mock-dialog` is queued.
6. **Three Locked Targets**: Focus engineering effort on **macOS (`.app`) + Windows (`.exe`) + Static Web**.

---

## Development Setup

### Prerequisites
- Rust stable toolchain (`rustup` / `cargo`)
- **macOS**: Xcode Command Line Tools (`sips`, `iconutil`, `codesign`)
- **Windows**: MSVC Build Tools + Microsoft Edge WebView2 Runtime (preinstalled on Windows 10/11)

### Build & Test Commands

```bash
# 1. Run full CLI unit tests
cargo test --bin potto

# 2. Run standalone runtime stub unit tests
# macOS:
cargo test --no-default-features --bin potto-runtime
# Windows:
cargo test --no-default-features --features sqlite-bundled --bin potto-runtime

# 3. Run live headless WebView E2E tests
cargo test --locked --test verify_e2e -- --test-threads=2

# 4. Lint with zero warnings
cargo clippy --locked --all-targets -- -D warnings
cargo clippy --locked --no-default-features --bin potto-runtime --all-targets -- -D warnings             # macOS
# cargo clippy --locked --no-default-features --features sqlite-bundled --bin potto-runtime --all-targets -- -D warnings  # Windows

# 5. Build both release binaries
cargo build --release --bin potto
cargo build --release --no-default-features --bin potto-runtime          # macOS
# cargo build --release --no-default-features --features sqlite-bundled --bin potto-runtime  # Windows
```

### Live Smoke Verification

```bash
./target/release/potto check examples/minimal --json
./target/release/potto eval examples/minimal --headless --json
./target/release/potto inspect examples/minimal --json
./target/release/potto stop examples/minimal --json
```

`POTTO_SMOKE_TEST=1` starts a packed app without showing a window; the exit code says whether its page started. CI does this with a freshly packed app on both systems.

---

## Pull Request Checklist

- [ ] `cargo test --bin potto` and `cargo test --no-default-features --bin potto-runtime` pass with **0 warnings**
- [ ] New features or bug fixes include unit tests (and live headless/Web checks when touching runtime or bundler paths)
- [ ] `runtime-js/bridge.js` and `runtime-js/web_bridge.js` stay in API parity for any `potto:sys` changes
- [ ] Both `skills/potto/SKILL.md` / `skills/potto-migrate/SKILL.md` and `.agents/skills/` stay in sync if CLI flags change
- [ ] No hardcoded personal paths, credentials, or untracked build outputs
