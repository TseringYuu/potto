# `potto-plugin-tailwind` (Reference Plugin Demo)

> **Reference Demo Only — Not Officially Maintained.**
> Potto core ships **zero** official precompiler plugins to stay minimal and framework-agnostic (`potto` + `1.3 MB` `potto-runtime`). This standalone pure-Rust example demonstrates how community authors or AI agents can implement any custom external precompiler plugin (Tailwind, Sass, Vue, Svelte, MDX, etc.) using Potto's language-agnostic JSON hook protocol.

## Potto Plugin Protocol (`schema = 1`)

Any executable (Rust, Go, Swift, Python, Zig, Shell, etc.) becomes a `potto` plugin by supporting two flags:

1. **`--plugin-manifest`** — prints plugin metadata JSON to stdout:
   ```json
   {
     "schema": 1,
     "name": "tailwind",
     "version": "0.6.0",
     "format": "native",
     "hooks": ["precompile"],
     "description": "Reference Tailwind CSS precompiler demo"
   }
   ```
2. **`--plugin-run`** — reads hook input JSON from stdin and writes a JSON result to stdout:
   - **Stdin**:
     ```json
     {
       "schema": 1,
       "hook": "precompile",
       "mode": "auto",
       "app_dir": "/abs/path/to/app",
       "config": {}
     }
     ```
   - **Stdout**:
     ```json
     {
       "ok": true,
       "plugin": "tailwind",
       "hook": "precompile",
       "generated_files": ["src/tailwind.generated.css"],
       "duration_ms": 12,
       "diagnostics": []
     }
     ```

## Build & Install Locally

```bash
cd examples/plugins/potto-plugin-tailwind
cargo build --release
potto plugin install ./target/release/potto-plugin-tailwind --dir /path/to/your-app --save
```

This copies the binary into `~/.potto/plugins/tailwind/` and adds `[plugins] tailwind = "^0.6.0"` to your app's `app.toml`. You can set `order = 50` inside `[plugins.tailwind]` to control execution order when chaining multiple external plugins.
