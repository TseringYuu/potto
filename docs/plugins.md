# External Plugin Development Guide (`potto plugin`)

`potto` core ships **zero** official precompiler plugins so the core toolchain stays minimal (`potto` CLI + `~1.4 MB` `potto-runtime`). Any community author, team, or AI agent can attach external precompilers (Tailwind CSS, Sass, Vue SFC, Svelte, MDX, GraphQL codegen, etc.) through Potto's language-agnostic JSON stdin/stdout hook protocol.

---

## 1. Protocol Contract (`schema = 1`)

Any executable written in Rust, Go, Swift, Python, Zig, or Shell becomes a `potto` plugin by implementing two CLI flags:

### `--plugin-manifest`
Prints plugin metadata JSON to `stdout` and exits `0`:

```json
{
  "schema": 1,
  "name": "my-compiler",
  "version": "0.1.0",
  "format": "native",
  "hooks": ["precompile"],
  "description": "Custom precompiler plugin"
}
```

### `--plugin-run`
Reads a single JSON payload from `stdin` and writes a JSON result to `stdout`:

- **Input (`stdin`)**:
  ```json
  {
    "schema": 1,
    "hook": "precompile",
    "mode": "verify",
    "app_dir": "/abs/path/to/app",
    "config": {
      "entry": "src/styles.css"
    }
  }
  ```
  - `mode`: caller stage (`"sync"`, `"check"`, `"verify"`, `"dev"`, `"pack"`, or `"auto"`).
  - `config`: arbitrary table fields from `[plugins.<name>]` in `app.toml` (excluding `version`, `enabled`, `order`).

- **Output (`stdout`)**:
  ```json
  {
    "ok": true,
    "plugin": "my-compiler",
    "hook": "precompile",
    "generated_files": ["src/generated.css"],
    "duration_ms": 14,
    "diagnostics": []
  }
  ```
  - On compilation errors, return `"ok": false` with structured `diagnostics` (`[{ "severity": "error", "message": "...", "file": "...", "line": 12 }]`) and exit non-zero (or exit `0` with `"ok": false`); `potto` surfaces the diagnostics directly to the user/agent.

---

## 2. Installing, Ordering & Running Plugins

```bash
# Install a local binary into ~/.potto/plugins/<name>/ and save to app.toml
potto plugin install ./path/to/my-plugin --dir ./my-app --save --json

# List installed & enabled plugins
potto plugin list ./my-app --json

# Run precompile hooks manually for debugging
potto plugin run ./my-app --json

# Remove a plugin from app.toml
potto plugin remove my-compiler --dir ./my-app --json
```

In `app.toml`, plugins run deterministically in ascending `order` (default `50`):

```toml
[plugins]
vue = { version = "^0.1", order = 10 }
sass = { version = "^0.1", order = 20 }
tailwind = { version = "^0.6", order = 30, entry = "src/index.css" }
```

`potto` automatically invokes enabled plugins before `sync`, `check`, `verify`, `dev`, `eval`, and `pack`. Plugins add **0 bytes** to `potto-runtime` and are never bundled into `.app`, `.exe`, or Static Web outputs (only their generated `.css`/`.ts`/`.js` artifacts are packed).

---

## 3. Debugging & Testing Checklist

1. **Test manifest handshake directly**:
   ```bash
   ./my-plugin --plugin-manifest
   ```
2. **Test hook invocation directly via stdin**:
   ```bash
   echo '{"schema":1,"hook":"precompile","mode":"auto","app_dir":"/abs/path/to/app","config":{}}' | ./my-plugin --plugin-run
   ```
3. **Keep runs idempotent & incremental**: hash inputs or compare output bytes before rewriting files so `potto dev` file watchers do not trigger infinite reload loops.
4. **Reference implementation**: see [examples/plugins/potto-plugin-tailwind](../examples/plugins/potto-plugin-tailwind/README.md) for a complete, standalone pure-Rust plugin example.
