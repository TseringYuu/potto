# Open-Source Compatibility Matrix

> Measured live on `Darwin arm64` with `potto 0.11.0` (2026-12-31) — **Zero Node.js**, real headless WebView execution (`potto verify`), declarative `[[contract]]` assertions, and `--verified` macOS `.app` + static Web packaging.
>
> Result: **22/22 packages passed** end-to-end. Re-run anytime via `python3 scripts/run-compat-matrix.py --write-doc`.

| Package | Version | Category | Status | Mirrored Modules | `.potto/pkg` | `verify` | macOS `.app` | Web Output |
| :--- | :--- | :--- | :---: | ---: | ---: | ---: | ---: | ---: |
| `react + react-dom` | `19.0.0` | UI Framework | PASS | 13 | 224.5 KB | 590 ms | 1.62 MB (95 ms) | 248.4 KB |
| `preact` | `10.25.4` | UI Framework | PASS | 8 | 27.3 KB | 509 ms | 1.55 MB (132 ms) | 51.1 KB |
| `vue` | `3.5.13` | UI Framework | PASS | 6 | 126.4 KB | 511 ms | 1.59 MB (78 ms) | 149.8 KB |
| `zustand` | `5.0.3` | State Management | PASS | 17 | 225.6 KB | 528 ms | 1.62 MB (73 ms) | 249.6 KB |
| `lucide-react` | `0.469.0` | Icons (Tree-Shaken) | PASS | 21 | 228.9 KB | 432 ms | 1.62 MB (80 ms) | 252.7 KB |
| `echarts` | `5.6.0` | Charts (Subpath On-Demand) | PASS | 237 | 585.6 KB | 593 ms | 1.83 MB (104 ms) | 603.9 KB |
| `three` | `0.172.0` | 3D / WebGL | PASS | 3 | 687.8 KB | 613 ms | 1.71 MB (150 ms) | 711.6 KB |
| `marked` | `15.0.6` | Markdown | PASS | 2 | 37.5 KB | 446 ms | 1.55 MB (76 ms) | 60.9 KB |
| `highlight.js` | `11.11.1` | Syntax Highlighting | PASS | 4 | 27.5 KB | 443 ms | 1.55 MB (72 ms) | 51.1 KB |
| `katex` | `0.16.21` | Math + Fonts/CSS | PASS | 23 | 542.3 KB | 470 ms | 1.87 MB (86 ms) | 565.9 KB |
| `zod` | `3.24.1` | Validation | PASS | 2 | 60.2 KB | 442 ms | 1.55 MB (84 ms) | 83.8 KB |
| `date-fns` | `4.1.0` | Date Utilities | PASS | 38 | 29.1 KB | 430 ms | 1.56 MB (82 ms) | 52.1 KB |
| `d3` | `7.9.0` | Data Visualization | PASS | 62 | 285.6 KB | 519 ms | 1.65 MB (95 ms) | 308.2 KB |
| `immer` | `10.1.1` | Immutable State | PASS | 2 | 12.9 KB | 572 ms | 1.54 MB (78 ms) | 36.3 KB |
| `clsx` | `2.1.1` | Utilities | PASS | 2 | 0.6 KB | 611 ms | 1.54 MB (60 ms) | 23.9 KB |
| `@tanstack/react-table` | `8.20.6` | Data Grid / Table | PASS | 16 | 281.8 KB | 611 ms | 1.63 MB (112 ms) | 306.1 KB |
| `pixi.js` | `8.8.1` | 2D WebGL Game Engine | PASS | 591 | 1018.8 KB | 1119 ms | 2.06 MB (219 ms) | 1025.1 KB |
| `phaser` | `3.88.2` | 2D HTML5 Game Framework | PASS | 6 | 1204.5 KB | 741 ms | 1.86 MB (96 ms) | 1228.1 KB |
| `matter-js` | `0.20.0` | 2D Rigid-Body Physics | PASS | 2 | 84.5 KB | 624 ms | 1.57 MB (85 ms) | 108.1 KB |
| `gsap` | `3.12.7` | Timeline Animation | PASS | 2 | 69.0 KB | 470 ms | 1.57 MB (79 ms) | 92.4 KB |
| `kaplay` | `3001.0.19` | Arcade 2D Game Engine | PASS | 2 | 184.1 KB | 886 ms | 1.61 MB (98 ms) | 207.7 KB |
| `canvas-confetti` | `1.9.3` | 2D Canvas Particles | PASS | 2 | 10.7 KB | 476 ms | 1.54 MB (71 ms) | 34.3 KB |

## How On-Demand Tree-Shaking Works

- `potto` scans your actual ES imports with embedded `oxc_parser` and mirrors only referenced subpaths and named exports into `.potto/pkg/` + `potto.lock`.
- Barrel re-export modules (such as `lucide-react` and `echarts/charts`) are pruned automatically at sync time, keeping mirrored payloads and final `.app` / Web bundles tiny.
- Downloaded ESM modules are cached globally across projects (`~/Library/Caches/potto/pkg` on macOS, `%LOCALAPPDATA%\potto\pkg` on Windows; override via `POTTO_CACHE_DIR`).

## Known Non-Goals

- Native Node.js C++ addons (`node-gyp`, `sharp`, `better-sqlite3`, `node-pty`) cannot run inside WebView JS engines; use built-in `potto:sys` (`db`, `fs`, `exec`, `net`) instead.
- Build-time CSS compilers are intentionally excluded from `potto` core; use native CSS for new apps, or attach an optional external `[plugins]` precompiler (see `examples/plugins/potto-plugin-tailwind` for a reference demo) when migrating an existing Tailwind app.
