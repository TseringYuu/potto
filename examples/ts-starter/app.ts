import { db } from "potto:sys";
import type { MetricItem } from "./format.ts";
import { StatusBadge, formatMetric } from "./format.ts";

interface NoteRow {
  id: number;
  body: string;
}

await db.exec("CREATE TABLE IF NOT EXISTS notes (id INTEGER PRIMARY KEY, body TEXT NOT NULL);");
const existing = (await db.query("SELECT id, body FROM notes ORDER BY id DESC LIMIT 5;")) as NoteRow[];
if (existing.length === 0) {
  await db.exec("INSERT INTO notes (body) VALUES (?);", ["Zero-Node TypeScript + bundled SQLite"]);
}
const notes = (await db.query("SELECT id, body FROM notes ORDER BY id DESC LIMIT 5;")) as NoteRow[];

const metrics: MetricItem[] = [
  { name: "Transpiler", value: 1, unit: "ms (embedded oxc)" },
  { name: "node_modules", value: 0, unit: "files" },
  { name: "Saved Notes", value: notes.length, unit: "rows (rusqlite)" },
];

document.body.style.cssText =
  "margin:0;min-height:100vh;background:#0e1116;color:#ecf1f8;font-family:-apple-system,BlinkMacSystemFont,sans-serif;display:grid;place-items:center;padding:28px;";

document.body.innerHTML = `
  <main style="width:100%;max-width:620px;display:grid;gap:16px;">
    <div style="display:inline-block;width:fit-content;padding:4px 10px;border-radius:999px;background:#192438;border:1px solid #2e456e;color:#8bb4ff;font-size:11px;letter-spacing:0.06em;">
      ${StatusBadge.Ready}
    </div>
    <h1 style="margin:0;font-size:26px;letter-spacing:-0.02em;">Pure TypeScript Entry — No index.html, No tsconfig, No Node</h1>
    <ul style="margin:0;padding:16px 18px;list-style:none;display:grid;gap:8px;background:#151922;border:1px solid #242b38;border-radius:10px;font-family:ui-monospace,Menlo,monospace;font-size:13px;">
      ${metrics.map((m) => `<li>• ${formatMetric(m)}</li>`).join("")}
    </ul>
    <section style="display:flex;gap:8px;">
      <input id="note-box" placeholder="Add a persistent SQLite note..." style="flex:1;padding:9px 12px;border-radius:8px;border:1px solid #2c3445;background:#0c0f14;color:#fff;font-size:13px;" />
      <button id="save-btn" type="button" style="padding:9px 16px;border-radius:8px;border:1px solid #4574f2;background:#3462e3;color:#fff;font-weight:500;cursor:pointer;">Save</button>
    </section>
    <p id="latest-note" style="margin:0;font-size:13px;color:#8ee89a;">Latest DB note: ${notes[0]?.body ?? ""}</p>
  </main>
`;

const input = document.getElementById("note-box") as HTMLInputElement;
const latest = document.getElementById("latest-note") as HTMLParagraphElement;
const btn = document.getElementById("save-btn") as HTMLButtonElement;

btn.addEventListener("click", async () => {
  const val = input.value.trim();
  if (!val) return;
  await db.exec("INSERT INTO notes (body) VALUES (?);", [val]);
  latest.textContent = `Latest DB note: ${val}`;
  input.value = "";
});
