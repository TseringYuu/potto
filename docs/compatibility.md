# Open-Source Compatibility Matrix

> Measured live on `Darwin arm64` and `Windows 11 x64` with `potto 0.8.0` (2026-12-24) — **Zero Node.js**, real headless WebView execution (`potto verify`), declarative `[[contract]]` assertions, and `--verified` native desktop + static Web packaging.
>
> Result: **16/16 packages passed on macOS** (table below) and **16/16 passed on Windows 11** (`24.8 s` total, standalone `.exe` `2.41–2.74 MB`). Re-run anytime via `python3 scripts/run-compat-matrix.py --write-doc`.

| Package | Version | Category | Status | Mirrored Modules | `.potto/pkg` | `verify` | macOS `.app` | Web Output |
| :--- | :--- | :--- | :---: | ---: | ---: | ---: | ---: | ---: |
| `react + react-dom` | `19.0.0` | UI Framework | PASS | 13 | 224.5 KB | 379 ms | 1.42 MB (30 ms) | 245.6 KB |
| `preact` | `10.25.4` | UI Framework | PASS | 8 | 27.3 KB | 379 ms | 1.36 MB (25 ms) | 48.3 KB |
| `vue` | `3.5.13` | UI Framework | PASS | 6 | 126.4 KB | 383 ms | 1.40 MB (26 ms) | 147.0 KB |
| `zustand` | `5.0.3` | State Management | PASS | 17 | 225.6 KB | 375 ms | 1.43 MB (27 ms) | 246.8 KB |
| `lucide-react` | `0.469.0` | Icons (Tree-Shaken) | PASS | 21 | 228.9 KB | 319 ms | 1.43 MB (27 ms) | 249.9 KB |
| `echarts` | `5.6.0` | Charts (Subpath On-Demand) | PASS | 237 | 585.6 KB | 352 ms | 1.64 MB (44 ms) | 601.1 KB |
| `three` | `0.172.0` | 3D / WebGL | PASS | 3 | 687.8 KB | 384 ms | 1.52 MB (36 ms) | 708.8 KB |
| `marked` | `15.0.6` | Markdown | PASS | 2 | 37.5 KB | 324 ms | 1.36 MB (21 ms) | 58.1 KB |
| `highlight.js` | `11.11.1` | Syntax Highlighting | PASS | 4 | 27.5 KB | 311 ms | 1.36 MB (22 ms) | 48.3 KB |
| `katex` | `0.16.21` | Math + Fonts/CSS | PASS | 23 | 542.3 KB | 326 ms | 1.68 MB (31 ms) | 563.1 KB |
| `zod` | `3.24.1` | Validation | PASS | 2 | 60.2 KB | 316 ms | 1.36 MB (23 ms) | 81.0 KB |
| `date-fns` | `4.1.0` | Date Utilities | PASS | 38 | 29.1 KB | 320 ms | 1.37 MB (24 ms) | 49.3 KB |
| `d3` | `7.9.0` | Data Visualization | PASS | 62 | 285.6 KB | 318 ms | 1.46 MB (29 ms) | 305.4 KB |
| `immer` | `10.1.1` | Immutable State | PASS | 2 | 12.9 KB | 318 ms | 1.35 MB (22 ms) | 33.5 KB |
| `clsx` | `2.1.1` | Utilities | PASS | 2 | 0.6 KB | 307 ms | 1.35 MB (22 ms) | 21.1 KB |
| `@tanstack/react-table` | `8.20.6` | Data Grid / Table | PASS | 16 | 281.8 KB | 317 ms | 1.44 MB (28 ms) | 303.3 KB |

## How On-Demand Tree-Shaking Works

- `potto` scans your actual ES imports with embedded `oxc_parser` and mirrors only referenced subpaths and named exports into `.potto/pkg/` + `potto.lock`.
- Barrel re-export modules (such as `lucide-react` and `echarts/charts`) are pruned automatically at sync time, keeping mirrored payloads and final `.app` / Web bundles tiny.
- `potto.lock` is binding: files that differ from it are restored, and versions behind ranges stay until `POTTO_NO_CACHE=1 potto sync --force` updates them.
- Downloaded ESM modules are cached globally across projects (`~/Library/Caches/potto/pkg` on macOS, `%LOCALAPPDATA%\potto\pkg` on Windows; override via `POTTO_CACHE_DIR`).

## Known Non-Goals

- Native Node.js C++ addons (`node-gyp`, `sharp`, `better-sqlite3`, `node-pty`) cannot run inside WebView JS engines; use built-in `potto:sys` (`db`, `fs`, `exec`, `net`) instead.
- Build-time CSS compilers are intentionally excluded from `potto` core; use native CSS for new apps, or attach an optional external `[plugins]` precompiler (see `examples/plugins/potto-plugin-tailwind` for a reference demo) when migrating an existing Tailwind app.
