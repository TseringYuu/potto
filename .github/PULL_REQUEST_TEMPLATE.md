## Summary

- What does this PR change and why?

## Potto Design Invariants Checklist

- [ ] Keeps `potto` 100% zero-Node and content-agnostic (zero CSS/DOM injected into user `<body>`)
- [ ] Keeps `potto-runtime` (`--no-default-features`) free of `oxc`, `reqwest`, and CLI/packager crates
- [ ] Any new `potto:sys` capability is deny-by-default gated in `src/core/policy.rs` and mirrored in `runtime-js/web_bridge.js`
- [ ] Skills in `skills/` and `.agents/skills/` stay in sync (if CLI flags or workflows changed)
- [ ] No hardcoded personal paths, credentials, or untracked build artifacts

## Verification

- [ ] `cargo clippy --bin potto -- -D warnings`
- [ ] `cargo test --bin potto`
- [ ] `cargo test --no-default-features --bin potto-runtime` (macOS) / `--features sqlite-bundled` (Windows)
