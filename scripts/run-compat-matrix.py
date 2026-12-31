#!/usr/bin/env python3
"""
Automated zero-Node compatibility matrix runner for potto.
For each popular npm package, creates a real minimal app, runs:
  1. `potto sync --json`
  2. `potto verify --json` (real headless WebView + behavioral [[contract]])
  3. `potto pack --target macos --json`
  4. `potto pack --target web --json`
  5. `potto stop`
And optionally writes a truthful, measured Markdown table to docs/compatibility.md.
"""
import argparse
import datetime
import json
import os
import platform
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

CASES = [
    {
        "pkg": "react + react-dom",
        "version": "19.0.0",
        "category": "UI Framework",
        "deps": {"react": "19.0.0", "react-dom": "19.0.0"},
        "jsx": "react",
        "entry": "index.html",
        "files": {
            "index.html": '<!doctype html><html><head><meta charset="utf-8"><title>React</title></head><body><div id="root"></div><script type="module" src="./main.tsx"></script></body></html>',
            "main.tsx": '''import { useState } from "react";
import { createRoot } from "react-dom/client";
function App() {
  const [n, setN] = useState(1);
  return <main><span id="val">{n}</span><button id="btn" onClick={() => setN(n + 1)}>+1</button></main>;
}
createRoot(document.getElementById("root")!).render(<App />);
''',
        },
        "contract": '''[[contract]]
name = "react_state_update"
requires = ["number('#val') == 1"]
actions = [{ op = "click", target = "#btn" }, { op = "wait_ms", ms = 20 }]
ensures = ["number('#val') == 2", "runtime_errors == 0"]
''',
    },
    {
        "pkg": "preact",
        "version": "10.25.4",
        "category": "UI Framework",
        "deps": {"preact": "10.25.4"},
        "jsx": "preact",
        "entry": "index.html",
        "files": {
            "index.html": '<!doctype html><html><head><meta charset="utf-8"><title>Preact</title></head><body><div id="root"></div><script type="module" src="./main.tsx"></script></body></html>',
            "main.tsx": '''import { render } from "preact";
import { useState } from "preact/hooks";
function App() {
  const [n, setN] = useState(10);
  return <main><span id="val">{n}</span><button id="btn" onClick={() => setN(n + 5)}>+5</button></main>;
}
render(<App />, document.getElementById("root")!);
''',
        },
        "contract": '''[[contract]]
name = "preact_state_update"
requires = ["number('#val') == 10"]
actions = [{ op = "click", target = "#btn" }, { op = "wait_ms", ms = 20 }]
ensures = ["number('#val') == 15", "runtime_errors == 0"]
''',
    },
    {
        "pkg": "vue",
        "version": "3.5.13",
        "category": "UI Framework",
        "deps": {"vue": "3.5.13"},
        "entry": "index.html",
        "files": {
            "index.html": '<!doctype html><html><head><meta charset="utf-8"><title>Vue</title></head><body><div id="app"></div><script type="module" src="./main.ts"></script></body></html>',
            "main.ts": '''import { createApp, h, ref } from "vue";
createApp({
  setup() {
    const count = ref(3);
    return () => h("main", [
      h("span", { id: "val" }, String(count.value)),
      h("button", { id: "btn", onClick: () => count.value++ }, "Inc"),
    ]);
  },
}).mount("#app");
''',
        },
        "contract": '''[[contract]]
name = "vue_reactive_render"
requires = ["number('#val') == 3"]
actions = [{ op = "click", target = "#btn" }, { op = "wait_ms", ms = 20 }]
ensures = ["number('#val') == 4", "runtime_errors == 0"]
''',
    },
    {
        "pkg": "zustand",
        "version": "5.0.3",
        "category": "State Management",
        "deps": {"react": "19.0.0", "react-dom": "19.0.0", "zustand": "5.0.3"},
        "jsx": "react",
        "entry": "index.html",
        "files": {
            "index.html": '<!doctype html><html><head><meta charset="utf-8"><title>Zustand</title></head><body><div id="root"></div><script type="module" src="./main.tsx"></script></body></html>',
            "main.tsx": '''import { createRoot } from "react-dom/client";
import { create } from "zustand";
const useStore = create<{ n: number; inc: () => void }>((set) => ({ n: 7, inc: () => set((s) => ({ n: s.n + 1 })) }));
function App() {
  const { n, inc } = useStore();
  return <main><span id="val">{n}</span><button id="btn" onClick={inc}>Inc</button></main>;
}
createRoot(document.getElementById("root")!).render(<App />);
''',
        },
        "contract": '''[[contract]]
name = "zustand_store_update"
requires = ["number('#val') == 7"]
actions = [{ op = "click", target = "#btn" }, { op = "wait_ms", ms = 20 }]
ensures = ["number('#val') == 8", "runtime_errors == 0"]
''',
    },
    {
        "pkg": "lucide-react",
        "version": "0.469.0",
        "category": "Icons (Tree-Shaken)",
        "deps": {"react": "19.0.0", "react-dom": "19.0.0", "lucide-react": "0.469.0"},
        "jsx": "react",
        "entry": "index.html",
        "files": {
            "index.html": '<!doctype html><html><head><meta charset="utf-8"><title>Lucide</title></head><body><div id="root"></div><script type="module" src="./main.tsx"></script></body></html>',
            "main.tsx": '''import { createRoot } from "react-dom/client";
import { Check, Sparkles } from "lucide-react";
createRoot(document.getElementById("root")!).render(
  <main id="icons"><Sparkles size={24} /><Check size={24} /><span id="ok">icons-ready</span></main>
);
''',
        },
        "contract": '''[[contract]]
name = "lucide_svg_icons"
requires = ["exists('#icons svg')", "text('#ok') contains 'icons-ready'"]
ensures = ["count('#icons svg') == 2", "runtime_errors == 0"]
''',
    },
    {
        "pkg": "echarts",
        "version": "5.6.0",
        "category": "Charts (Subpath On-Demand)",
        "deps": {"echarts": "5.6.0"},
        "entry": "index.html",
        "files": {
            "index.html": '<!doctype html><html><head><meta charset="utf-8"><title>ECharts</title></head><body style="margin:0"><div id="chart" style="width:420px;height:260px"></div><script type="module" src="./main.ts"></script></body></html>',
            "main.ts": '''import * as echarts from "echarts/core";
import { BarChart } from "echarts/charts";
import { GridComponent } from "echarts/components";
import { CanvasRenderer } from "echarts/renderers";
echarts.use([BarChart, GridComponent, CanvasRenderer]);
const chart = echarts.init(document.getElementById("chart")!);
chart.setOption({ animation: false, xAxis: { type: "category", data: ["A", "B", "C"] }, yAxis: { type: "value" }, series: [{ type: "bar", data: [12, 28, 19] }] });
''',
        },
        "contract": '''[[contract]]
name = "echarts_canvas_render"
requires = ["exists('#chart canvas')"]
ensures = ["canvas_non_blank('#chart canvas')", "runtime_errors == 0"]
''',
    },
    {
        "pkg": "three",
        "version": "0.172.0",
        "category": "3D / WebGL",
        "deps": {"three": "0.172.0"},
        "entry": "index.html",
        "files": {
            "index.html": '<!doctype html><html><head><meta charset="utf-8"><title>Three</title></head><body style="margin:0"><div id="stage"></div><script type="module" src="./main.ts"></script></body></html>',
            "main.ts": '''import { BoxGeometry, Mesh, MeshBasicMaterial, PerspectiveCamera, Scene, WebGLRenderer } from "three";
const scene = new Scene();
const cam = new PerspectiveCamera(50, 400 / 300, 0.1, 100);
cam.position.z = 3;
const renderer = new WebGLRenderer({ antialias: true, preserveDrawingBuffer: true });
renderer.setSize(400, 300);
renderer.setClearColor(0x101828, 1);
document.getElementById("stage")!.appendChild(renderer.domElement);
const cube = new Mesh(new BoxGeometry(1.2, 1.2, 1.2), new MeshBasicMaterial({ color: 0x6366f1 }));
cube.rotation.set(0.5, 0.7, 0);
scene.add(cube);
renderer.render(scene, cam);
''',
        },
        "contract": '''[[contract]]
name = "three_webgl_render"
requires = ["exists('#stage canvas')"]
ensures = ["canvas_non_blank('#stage canvas')", "runtime_errors == 0"]
''',
    },
    {
        "pkg": "marked",
        "version": "15.0.6",
        "category": "Markdown",
        "deps": {"marked": "15.0.6"},
        "entry": "index.html",
        "files": {
            "index.html": '<!doctype html><html><head><meta charset="utf-8"><title>Marked</title></head><body><article id="out"></article><script type="module" src="./main.ts"></script></body></html>',
            "main.ts": '''import { marked } from "marked";
document.getElementById("out")!.innerHTML = marked.parse("# Hello Potto\\n\\n- fast\\n- zero-node") as string;
''',
        },
        "contract": '''[[contract]]
name = "marked_html_output"
requires = ["exists('#out h1')"]
ensures = ["text('#out h1') contains 'Hello Potto'", "count('#out li') == 2", "runtime_errors == 0"]
''',
    },
    {
        "pkg": "highlight.js",
        "version": "11.11.1",
        "category": "Syntax Highlighting",
        "deps": {"highlight.js": "11.11.1"},
        "entry": "index.html",
        "files": {
            "index.html": '<!doctype html><html><head><meta charset="utf-8"><title>HLJS</title></head><body><pre><code id="code"></code></pre><script type="module" src="./main.ts"></script></body></html>',
            "main.ts": '''import hljs from "highlight.js/lib/core";
import javascript from "highlight.js/lib/languages/javascript";
hljs.registerLanguage("javascript", javascript);
const res = hljs.highlight("const potto = 42;", { language: "javascript" });
document.getElementById("code")!.innerHTML = res.value;
''',
        },
        "contract": '''[[contract]]
name = "hljs_tokenizes_js"
requires = ["exists('#code .hljs-keyword')"]
ensures = ["text('#code .hljs-number') == '42'", "runtime_errors == 0"]
''',
    },
    {
        "pkg": "katex",
        "version": "0.16.21",
        "category": "Math + Fonts/CSS",
        "deps": {"katex": "0.16.21"},
        "entry": "index.html",
        "files": {
            "index.html": '<!doctype html><html><head><meta charset="utf-8"><title>KaTeX</title></head><body><div id="math"></div><script type="module" src="./main.ts"></script></body></html>',
            "main.ts": '''import katex from "katex";
import "katex/dist/katex.min.css";
katex.render("E = mc^2", document.getElementById("math")!, { throwOnError: false });
''',
        },
        "contract": '''[[contract]]
name = "katex_renders_formula"
requires = ["exists('#math .katex')"]
ensures = ["text('#math') contains 'mc'", "runtime_errors == 0"]
''',
    },
    {
        "pkg": "zod",
        "version": "3.24.1",
        "category": "Validation",
        "deps": {"zod": "3.24.1"},
        "entry": "index.html",
        "files": {
            "index.html": '<!doctype html><html><head><meta charset="utf-8"><title>Zod</title></head><body><div id="out"></div><script type="module" src="./main.ts"></script></body></html>',
            "main.ts": '''import { z } from "zod";
const Schema = z.object({ name: z.string().min(2), stars: z.number().int().positive() });
const ok = Schema.safeParse({ name: "potto", stars: 10000 }).success;
const bad = Schema.safeParse({ name: "x", stars: -1 }).success;
document.getElementById("out")!.textContent = `${ok}:${bad}`;
''',
        },
        "contract": '''[[contract]]
name = "zod_validates_schema"
requires = ["exists('#out')"]
ensures = ["text('#out') == 'true:false'", "runtime_errors == 0"]
''',
    },
    {
        "pkg": "date-fns",
        "version": "4.1.0",
        "category": "Date Utilities",
        "deps": {"date-fns": "4.1.0"},
        "entry": "index.html",
        "files": {
            "index.html": '<!doctype html><html><head><meta charset="utf-8"><title>date-fns</title></head><body><div id="out"></div><script type="module" src="./main.ts"></script></body></html>',
            "main.ts": '''import { addDays, format } from "date-fns";
const dt = addDays(new Date(2026, 0, 1), 9);
document.getElementById("out")!.textContent = format(dt, "yyyy-MM-dd");
''',
        },
        "contract": '''[[contract]]
name = "date_fns_formats"
requires = ["exists('#out')"]
ensures = ["text('#out') == '2026-01-10'", "runtime_errors == 0"]
''',
    },
    {
        "pkg": "d3",
        "version": "7.9.0",
        "category": "Data Visualization",
        "deps": {"d3": "7.9.0"},
        "entry": "index.html",
        "files": {
            "index.html": '<!doctype html><html><head><meta charset="utf-8"><title>D3</title></head><body><svg id="viz" width="300" height="120"></svg><script type="module" src="./main.ts"></script></body></html>',
            "main.ts": '''import { scaleLinear, select } from "d3";
const y = scaleLinear().domain([0, 100]).range([0, 100]);
select("#viz").selectAll("rect").data([20, 60, 90]).join("rect")
  .attr("x", (_, i) => i * 60).attr("y", (d) => 110 - y(d)).attr("width", 40).attr("height", (d) => y(d)).attr("fill", "#6366f1");
''',
        },
        "contract": '''[[contract]]
name = "d3_renders_svg_bars"
requires = ["exists('#viz rect')"]
ensures = ["count('#viz rect') == 3", "runtime_errors == 0"]
''',
    },
    {
        "pkg": "immer",
        "version": "10.1.1",
        "category": "Immutable State",
        "deps": {"immer": "10.1.1"},
        "entry": "index.html",
        "files": {
            "index.html": '<!doctype html><html><head><meta charset="utf-8"><title>Immer</title></head><body><div id="out"></div><script type="module" src="./main.ts"></script></body></html>',
            "main.ts": '''import { produce } from "immer";
const base = { count: 1, items: ["a"] };
const next = produce(base, (d) => { d.count += 4; d.items.push("b"); });
document.getElementById("out")!.textContent = `${base.count}-${next.count}-${next.items.length}`;
''',
        },
        "contract": '''[[contract]]
name = "immer_immutable_produce"
requires = ["exists('#out')"]
ensures = ["text('#out') == '1-5-2'", "runtime_errors == 0"]
''',
    },
    {
        "pkg": "clsx",
        "version": "2.1.1",
        "category": "Utilities",
        "deps": {"clsx": "2.1.1"},
        "entry": "index.html",
        "files": {
            "index.html": '<!doctype html><html><head><meta charset="utf-8"><title>clsx</title></head><body><div id="out"></div><script type="module" src="./main.ts"></script></body></html>',
            "main.ts": '''import clsx from "clsx";
document.getElementById("out")!.textContent = clsx("btn", { active: true, hidden: false }, ["lg"]);
''',
        },
        "contract": '''[[contract]]
name = "clsx_builds_classes"
requires = ["exists('#out')"]
ensures = ["text('#out') == 'btn active lg'", "runtime_errors == 0"]
''',
    },
    {
        "pkg": "@tanstack/react-table",
        "version": "8.20.6",
        "category": "Data Grid / Table",
        "deps": {"react": "19.0.0", "react-dom": "19.0.0", "@tanstack/react-table": "8.20.6"},
        "jsx": "react",
        "entry": "index.html",
        "files": {
            "index.html": '<!doctype html><html><head><meta charset="utf-8"><title>TanStack Table</title></head><body><div id="root"></div><script type="module" src="./main.tsx"></script></body></html>',
            "main.tsx": '''import { createRoot } from "react-dom/client";
import { flexRender, getCoreRowModel, useReactTable } from "@tanstack/react-table";
const data = [{ id: 1, name: "Alpha" }, { id: 2, name: "Beta" }, { id: 3, name: "Gamma" }];
const columns = [{ accessorKey: "name", header: "Name" }];
function App() {
  const table = useReactTable({ data, columns, getCoreRowModel: getCoreRowModel() });
  return (
    <table id="tbl">
      <tbody>
        {table.getRowModel().rows.map((r) => (
          <tr key={r.id}>{r.getVisibleCells().map((c) => <td key={c.id}>{flexRender(c.column.columnDef.cell, c.getContext())}</td>)}</tr>
        ))}
      </tbody>
    </table>
  );
}
createRoot(document.getElementById("root")!).render(<App />);
''',
        },
        "contract": '''[[contract]]
name = "tanstack_table_rows"
requires = ["exists('#tbl tr')"]
ensures = ["count('#tbl tr') == 3", "text('#tbl') contains 'Gamma'", "runtime_errors == 0"]
''',
    },
    {
        "pkg": "pixi.js",
        "version": "8.8.1",
        "category": "2D WebGL Game Engine",
        "deps": {"pixi.js": "8.8.1"},
        "entry": "index.html",
        "files": {
            "index.html": '<!doctype html><html><head><meta charset="utf-8"><title>PixiJS 8</title></head><body style="margin:0"><div id="stage"></div><span id="status">boot</span><script type="module" src="./main.ts"></script></body></html>',
            "main.ts": '''import { Application, Graphics } from "pixi.js";
const app = new Application();
await app.init({ width: 360, height: 240, background: "#0f172a", preference: "webgl", preserveDrawingBuffer: true });
document.getElementById("stage")!.appendChild(app.canvas);
const g = new Graphics().roundRect(40, 40, 180, 110, 16).fill(0x38bdf8);
app.stage.addChild(g);
app.render();
document.getElementById("status")!.textContent = "pixi-ready";
''',
        },
        "contract": '''[[contract]]
name = "pixi8_webgl_zero_eval_render"
requires = ["text('#status') == 'pixi-ready'", "exists('#stage canvas')"]
ensures = ["canvas_non_blank('#stage canvas')", "runtime_errors == 0"]
''',
    },
    {
        "pkg": "phaser",
        "version": "3.88.2",
        "category": "2D HTML5 Game Framework",
        "deps": {"phaser": "3.88.2"},
        "entry": "index.html",
        "files": {
            "index.html": '<!doctype html><html><head><meta charset="utf-8"><title>Phaser 3</title></head><body style="margin:0"><div id="game"></div><span id="status">boot</span><script type="module" src="./main.ts"></script></body></html>',
            "main.ts": '''import Phaser from "phaser";
new Phaser.Game({
  type: Phaser.CANVAS,
  parent: "game",
  width: 360,
  height: 220,
  backgroundColor: "#1e1b4b",
  banner: false,
  audio: { noAudio: true },
  scene: {
    create(this: any) {
      const g = this.add.graphics();
      g.fillStyle(0xf59e0b, 1);
      g.fillRoundedRect(50, 40, 160, 100, 14);
      this.game.loop.step(performance.now());
      document.getElementById("status")!.textContent = "phaser-ready";
    },
  },
});
''',
        },
        "contract": '''[[contract]]
name = "phaser_scene_render"
requires = ["text('#status') == 'phaser-ready'", "exists('#game canvas')"]
ensures = ["canvas_non_blank('#game canvas')", "runtime_errors == 0"]
''',
    },
    {
        "pkg": "matter-js",
        "version": "0.20.0",
        "category": "2D Rigid-Body Physics",
        "deps": {"matter-js": "0.20.0"},
        "entry": "index.html",
        "files": {
            "index.html": '<!doctype html><html><head><meta charset="utf-8"><title>Matter.js</title></head><body><span id="vy">0</span><script type="module" src="./main.ts"></script></body></html>',
            "main.ts": '''import Matter from "matter-js";
const engine = Matter.Engine.create();
const box = Matter.Bodies.rectangle(100, 20, 40, 40);
const floor = Matter.Bodies.rectangle(100, 240, 300, 20, { isStatic: true });
Matter.Composite.add(engine.world, [box, floor]);
for (let i = 0; i < 15; i++) Matter.Engine.update(engine, 16.67);
document.getElementById("vy")!.textContent = String(Math.round(box.position.y));
''',
        },
        "contract": '''[[contract]]
name = "matter_gravity_step"
requires = ["exists('#vy')"]
ensures = ["number('#vy') > 25", "runtime_errors == 0"]
''',
    },
    {
        "pkg": "gsap",
        "version": "3.12.7",
        "category": "Timeline Animation",
        "deps": {"gsap": "3.12.7"},
        "entry": "index.html",
        "files": {
            "index.html": '<!doctype html><html><head><meta charset="utf-8"><title>GSAP</title></head><body><div id="box">0</div><script type="module" src="./main.ts"></script></body></html>',
            "main.ts": '''import gsap from "gsap";
const state = { score: 0 };
const tween = gsap.to(state, {
  score: 100,
  duration: 0.2,
  paused: true,
  onUpdate: () => {
    document.getElementById("box")!.textContent = String(Math.round(state.score));
  },
});
tween.progress(1);
''',
        },
        "contract": '''[[contract]]
name = "gsap_tween_progress"
requires = ["exists('#box')"]
ensures = ["number('#box') == 100", "runtime_errors == 0"]
''',
    },
    {
        "pkg": "kaplay",
        "version": "3001.0.19",
        "category": "Arcade 2D Game Engine",
        "deps": {"kaplay": "3001.0.19"},
        "entry": "index.html",
        "files": {
            "index.html": '<!doctype html><html><head><meta charset="utf-8"><title>KAPLAY</title></head><body style="margin:0"><canvas id="arcade" width="320" height="200"></canvas><span id="status">boot</span><script type="module" src="./main.ts"></script></body></html>',
            "main.ts": '''import kaplay from "kaplay";
const k = kaplay({ canvas: document.getElementById("arcade") as HTMLCanvasElement, width: 320, height: 200, background: [15, 23, 42] });
k.add([k.pos(40, 40), k.rect(140, 90), k.color(16, 185, 129)]);
document.getElementById("status")!.textContent = "kaplay-ready";
''',
        },
        "contract": '''[[contract]]
name = "kaplay_canvas_boot"
requires = ["text('#status') == 'kaplay-ready'", "exists('#arcade')"]
actions = [{ op = "wait_ms", ms = 60 }]
ensures = ["runtime_errors == 0"]
''',
    },
    {
        "pkg": "canvas-confetti",
        "version": "1.9.3",
        "category": "2D Canvas Particles",
        "deps": {"canvas-confetti": "1.9.3"},
        "entry": "index.html",
        "files": {
            "index.html": '<!doctype html><html><head><meta charset="utf-8"><title>Confetti</title></head><body style="margin:0"><canvas id="fx" width="320" height="220" style="width:320px;height:220px;background:#0f172a"></canvas><span id="status">boot</span><script type="module" src="./main.ts"></script></body></html>',
            "main.ts": '''import confetti from "canvas-confetti";
const fire = confetti.create(document.getElementById("fx") as HTMLCanvasElement, { resize: false, useWorker: false });
fire({ particleCount: 40, spread: 70, origin: { y: 0.6 } });
setTimeout(() => { document.getElementById("status")!.textContent = "fx-fired"; }, 40);
''',
        },
        "contract": '''[[contract]]
name = "confetti_canvas_particles"
requires = ["text('#status') == 'fx-fired'"]
ensures = ["canvas_non_blank('#fx')", "runtime_errors == 0"]
''',
    },
]


def run_json(cmd, timeout=90):
    t0 = time.monotonic()
    p = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout)
    ms = int((time.monotonic() - t0) * 1000)
    data = None
    out = p.stdout.strip()
    if out:
        try:
            data = json.loads(out)
        except Exception:
            data = {"raw_stdout": out[:500]}
    return p.returncode, ms, data, p.stderr.strip()


def run_case(potto_bin: Path, runtime_bin: Path, case: dict) -> dict:
    slug = case["pkg"].replace("@", "").replace("/", "-").replace(" ", "-").replace("+", "-")
    tmp = Path(tempfile.mkdtemp(prefix=f"potto-compat-{slug}-"))
    try:
        deps_lines = "\n".join(f'"{k}" = "{v}"' for k, v in case["deps"].items())
        build_sec = f'\n[build]\njsx_import_source = "{case["jsx"]}"\n' if case.get("jsx") else ""
        app_toml = f'''schema = 1
id = "dev.potto.compat.{slug.replace('-', '_')}"
name = "Compat {slug}"
entry = "{case['entry']}"

[window]
width = 800
height = 500
{build_sec}
[deps]
{deps_lines}
'''
        (tmp / "app.toml").write_text(app_toml, encoding="utf-8")
        for rel, content in case["files"].items():
            dst = tmp / rel
            dst.parent.mkdir(parents=True, exist_ok=True)
            dst.write_text(content, encoding="utf-8")
        (tmp / "potto.verify.toml").write_text(
            f'[verify]\nprofile = "standard"\n\n{case["contract"]}', encoding="utf-8"
        )

        # 1. sync
        rc_sync, sync_ms, sync_json, sync_err = run_json([str(potto_bin), "sync", str(tmp), "--json"])
        if rc_sync != 0 or not (sync_json and sync_json.get("ok")):
            return {
                "pkg": case["pkg"],
                "version": case["version"],
                "category": case["category"],
                "status": "FAIL (sync)",
                "error": sync_err or str(sync_json),
            }

        # 2. verify (headless WKWebView + contract)
        rc_ver, ver_ms, ver_json, ver_err = run_json([str(potto_bin), "verify", str(tmp), "--json"])
        subprocess.run([str(potto_bin), "stop", str(tmp), "--json"], capture_output=True)
        if rc_ver != 0 or not (ver_json and ver_json.get("ok")):
            return {
                "pkg": case["pkg"],
                "version": case["version"],
                "category": case["category"],
                "status": "FAIL (verify)",
                "sync_ms": sync_ms,
                "verify_ms": ver_ms,
                "error": ver_err or json.dumps((ver_json or {}).get("blockers", []))[:300],
            }

        # 3. pack native desktop (macos or windows) & web
        desktop_target = "windows" if platform.system() == "Windows" else "macos"
        rc_mac, mac_ms, mac_json, mac_err = run_json(
            [str(potto_bin), "pack", str(tmp), "--target", desktop_target, "--runtime", str(runtime_bin), "--verified", "--json"]
        )
        rc_web, web_ms, web_json, web_err = run_json(
            [str(potto_bin), "pack", str(tmp), "--target", "web", "--verified", "--json"]
        )
        if rc_mac != 0 or rc_web != 0:
            return {
                "pkg": case["pkg"],
                "version": case["version"],
                "category": case["category"],
                "status": "FAIL (pack)",
                "error": mac_err or web_err,
            }

        sync_info = sync_json.get("sync", {})
        return {
            "pkg": case["pkg"],
            "version": case["version"],
            "category": case["category"],
            "status": "PASS",
            "modules": sync_info.get("module_count", 0),
            "pkg_kb": round(sync_info.get("total_bytes", 0) / 1024.0, 1),
            "sync_ms": sync_info.get("duration_ms", sync_ms),
            "verify_ms": ver_json.get("duration_ms", ver_ms),
            "macos_mb": round(
                (mac_json.get("bundle_bytes") or mac_json.get("exe_bytes") or mac_json.get("total_bytes") or 0)
                / (1024.0 * 1024.0),
                2,
            ),
            "macos_pack_ms": mac_json.get("duration_ms", mac_ms),
            "web_kb": round(web_json.get("total_bytes", 0) / 1024.0, 1),
            "web_pack_ms": web_json.get("duration_ms", web_ms),
        }
    finally:
        subprocess.run([str(potto_bin), "stop", str(tmp), "--json"], capture_output=True)
        shutil.rmtree(tmp, ignore_errors=True)


def render_markdown(results: list, potto_ver: str) -> str:
    passed = sum(1 for r in results if r["status"] == "PASS")
    today = datetime.date.today().isoformat()
    arch = f"{platform.system()} {platform.machine()}"
    desktop_label = "Windows `.exe`" if platform.system() == "Windows" else "macOS `.app`"
    lines = [
        "# Open-Source Compatibility Matrix",
        "",
        f"> Measured live on `{arch}` with `potto {potto_ver}` ({today}) — **Zero Node.js**, real headless WebView execution (`potto verify`), declarative `[[contract]]` assertions, and `--verified` {desktop_label} + static Web packaging.",
        f">",
        f"> Result: **{passed}/{len(results)} packages passed** end-to-end. Re-run anytime via `python3 scripts/run-compat-matrix.py --write-doc`.",
        "",
        f"| Package | Version | Category | Status | Mirrored Modules | `.potto/pkg` | `verify` | {desktop_label} | Web Output |",
        "| :--- | :--- | :--- | :---: | ---: | ---: | ---: | ---: | ---: |",
    ]
    for r in results:
        if r["status"] == "PASS":
            lines.append(
                f"| `{r['pkg']}` | `{r['version']}` | {r['category']} | PASS | {r['modules']} | {r['pkg_kb']:.1f} KB | {r['verify_ms']} ms | {r['macos_mb']:.2f} MB ({r['macos_pack_ms']} ms) | {r['web_kb']:.1f} KB |"
            )
        else:
            err = (r.get("error") or "").replace("|", "/").replace("\n", " ")[:120]
            lines.append(
                f"| `{r['pkg']}` | `{r['version']}` | {r['category']} | {r['status']} | — | — | — | — | `{err}` |"
            )
    lines.extend([
        "",
        "## How On-Demand Tree-Shaking Works",
        "",
        "- `potto` scans your actual ES imports with embedded `oxc_parser` and mirrors only referenced subpaths and named exports into `.potto/pkg/` + `potto.lock`.",
        "- Barrel re-export modules (such as `lucide-react` and `echarts/charts`) are pruned automatically at sync time, keeping mirrored payloads and final `.app` / Web bundles tiny.",
        "- Downloaded ESM modules are cached globally across projects (`~/Library/Caches/potto/pkg` on macOS, `%LOCALAPPDATA%\\potto\\pkg` on Windows; override via `POTTO_CACHE_DIR`).",
        "",
        "## Known Non-Goals",
        "",
        "- Native Node.js C++ addons (`node-gyp`, `sharp`, `better-sqlite3`, `node-pty`) cannot run inside WebView JS engines; use built-in `potto:sys` (`db`, `fs`, `exec`, `net`) instead.",
        "- Build-time CSS compilers are intentionally excluded from `potto` core; use native CSS for new apps, or attach an optional external `[plugins]` precompiler (see `examples/plugins/potto-plugin-tailwind` for a reference demo) when migrating an existing Tailwind app.",
        "",
    ])
    return "\n".join(lines)


def main():
    parser = argparse.ArgumentParser()
    default_ext = ".exe" if platform.system() == "Windows" else ""
    parser.add_argument("--potto", default=f"./target/release/potto{default_ext}")
    parser.add_argument("--runtime", default=f"./target/release/potto-runtime{default_ext}")
    parser.add_argument("--write-doc", action="store_true")
    parser.add_argument("--json-out", default="")
    args = parser.parse_args()

    potto_bin = Path(args.potto).resolve()
    runtime_bin = Path(args.runtime).resolve()
    ver_out = subprocess.check_output([str(potto_bin), "--version"], text=True).strip()
    potto_ver = ver_out.replace("potto ", "")

    results = []
    for case in CASES:
        print(f"[compat] testing {case['pkg']}@{case['version']} ...", flush=True)
        res = run_case(potto_bin, runtime_bin, case)
        results.append(res)
        if res["status"] == "PASS":
            print(
                f"  PASS  modules={res['modules']} pkg={res['pkg_kb']}KB verify={res['verify_ms']}ms macos={res['macos_mb']}MB web={res['web_kb']}KB",
                flush=True,
            )
        else:
            print(f"  {res['status']}  {res.get('error', '')[:160]}", flush=True)

    if args.json_out:
        Path(args.json_out).write_text(json.dumps(results, indent=2), encoding="utf-8")

    md = render_markdown(results, potto_ver)
    if args.write_doc:
        doc_path = Path("docs/compatibility.md")
        doc_path.parent.mkdir(parents=True, exist_ok=True)
        doc_path.write_text(md, encoding="utf-8")
        print(f"[compat] wrote {doc_path}", flush=True)
    else:
        print("\n" + md)

    failed = [r for r in results if r["status"] != "PASS"]
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
