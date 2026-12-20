# Open-Source Compatibility Matrix

> Measured live on `Darwin arm64` with `potto 0.4.0` (2026-12-21) — **Zero Node.js**, real headless WebView execution (`potto verify`), declarative `[[contract]]` assertions, and `--verified` macOS `.app` + static Web packaging.
>
> Result: **16/16 packages passed** end-to-end. Re-run anytime via `python3 scripts/run-compat-matrix.py --write-doc`.

| Package | Version | Category | Status | Mirrored Modules | `.potto/pkg` | `verify` | macOS `.app` | Web Output |
| :--- | :--- | :--- | :---: | ---: | ---: | ---: | ---: | ---: |
| `react + react-dom` | `19.0.0` | UI Framework | PASS | 12 | 224.3 KB | 399 ms | 1.34 MB (30 ms) | 238.5 KB |
| `preact` | `10.25.4` | UI Framework | PASS | 8 | 27.3 KB | 309 ms | 1.28 MB (23 ms) | 41.5 KB |
| `vue` | `3.5.13` | UI Framework | PASS | 6 | 126.4 KB | 314 ms | 1.32 MB (28 ms) | 140.2 KB |
| `zustand` | `5.0.3` | State Management | PASS | 16 | 225.3 KB | 316 ms | 1.35 MB (28 ms) | 239.7 KB |
| `lucide-react` | `0.469.0` | Icons (Tree-Shaken) | PASS | 14 | 810.8 KB | 264 ms | 1.48 MB (45 ms) | 825.0 KB |
| `echarts` | `5.6.0` | Charts (Subpath On-Demand) | PASS | 237 | 585.6 KB | 338 ms | 1.56 MB (41 ms) | 594.3 KB |
| `three` | `0.172.0` | 3D / WebGL | PASS | 3 | 687.8 KB | 367 ms | 1.44 MB (37 ms) | 702.0 KB |
| `marked` | `15.0.6` | Markdown | PASS | 2 | 37.5 KB | 256 ms | 1.28 MB (26 ms) | 51.3 KB |
| `highlight.js` | `11.11.1` | Syntax Highlighting | PASS | 4 | 27.5 KB | 250 ms | 1.28 MB (29 ms) | 41.5 KB |
| `katex` | `0.16.21` | Math + Fonts/CSS | PASS | 23 | 542.3 KB | 271 ms | 1.60 MB (36 ms) | 556.3 KB |
| `zod` | `3.24.1` | Validation | PASS | 2 | 60.2 KB | 244 ms | 1.28 MB (25 ms) | 74.2 KB |
| `date-fns` | `4.1.0` | Date Utilities | PASS | 38 | 29.1 KB | 256 ms | 1.29 MB (27 ms) | 42.5 KB |
| `d3` | `7.9.0` | Data Visualization | PASS | 83 | 288.0 KB | 269 ms | 1.39 MB (34 ms) | 300.9 KB |
| `immer` | `10.1.1` | Immutable State | PASS | 2 | 12.9 KB | 266 ms | 1.27 MB (32 ms) | 26.8 KB |
| `clsx` | `2.1.1` | Utilities | PASS | 2 | 0.6 KB | 277 ms | 1.27 MB (27 ms) | 14.4 KB |
| `@tanstack/react-table` | `8.20.6` | Data Grid / Table | PASS | 15 | 281.5 KB | 278 ms | 1.36 MB (33 ms) | 296.2 KB |

## How On-Demand Tree-Shaking Works

- `potto` scans your actual ES imports with embedded `oxc_parser` and mirrors only referenced subpaths and named exports into `.potto/pkg/` + `potto.lock`.
- Barrel re-export modules (such as `lucide-react` and `echarts/charts`) are pruned automatically at sync time, keeping mirrored payloads and final `.app` / Web bundles tiny.
- Downloaded ESM modules are cached globally across projects (`~/Library/Caches/potto/pkg` on macOS, `%LOCALAPPDATA%\potto\pkg` on Windows; override via `POTTO_CACHE_DIR`).

## Known Non-Goals

- Native Node.js C++ addons (`node-gyp`, `sharp`, `better-sqlite3`, `node-pty`) cannot run inside WebView JS engines; use built-in `potto:sys` (`db`, `fs`, `exec`, `net`) instead.
- Build-time CSS compilers are intentionally excluded from `potto` core; use native CSS for new apps, or opt into the standalone `potto-tailwind` companion when migrating an existing Tailwind app.
