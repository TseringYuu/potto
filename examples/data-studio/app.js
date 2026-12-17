import { clipboard, db, drop, events, fs } from "potto:sys";

let externalDbPath = null;
let lastRows = [];
let activeTable = "metrics";

const $ = (id) => document.getElementById(id);

async function seedDefaultDb() {
  await db.exec(`
    CREATE TABLE IF NOT EXISTS metrics (
      id INTEGER PRIMARY KEY,
      region TEXT NOT NULL,
      revenue REAL NOT NULL,
      growth_pct REAL NOT NULL,
      latency_ms INTEGER NOT NULL
    );
    CREATE TABLE IF NOT EXISTS releases (
      id INTEGER PRIMARY KEY,
      version TEXT NOT NULL,
      binary_mb REAL NOT NULL,
      cold_ms INTEGER NOT NULL,
      hot_ms INTEGER NOT NULL
    );
  `);
  const existing = await db.queryOne("SELECT COUNT(*) AS cnt FROM metrics;");
  if (!existing || existing.cnt === 0) {
    const seeds = [
      ["North America", 482.5, 18.4, 21],
      ["Europe West", 391.2, 14.9, 28],
      ["Asia Pacific", 548.8, 29.3, 19],
      ["Japan East", 274.0, 12.1, 16],
      ["South America", 163.4, 22.6, 44],
      ["Nordics", 219.7, 16.8, 24],
    ];
    for (const row of seeds) {
      await db.exec(
        "INSERT INTO metrics (region, revenue, growth_pct, latency_ms) VALUES (?, ?, ?, ?);",
        row
      );
    }
    await db.exec(
      "INSERT INTO releases (version, binary_mb, cold_ms, hot_ms) VALUES (?, ?, ?, ?);",
      ["v0.1.0-m1", 1.3, 174, 20]
    );
    await db.exec(
      "INSERT INTO releases (version, binary_mb, cold_ms, hot_ms) VALUES (?, ?, ?, ?);",
      ["v0.1.0-rc", 2.8, 168, 18]
    );
  }
}

async function queryDb(sql) {
  return externalDbPath ? db.queryExternal(externalDbPath, sql) : db.query(sql);
}

async function loadTables() {
  const rows = await queryDb(
    "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name;"
  );
  const ul = $("table-list");
  ul.innerHTML = "";
  for (const r of rows) {
    const li = document.createElement("li");
    const btn = document.createElement("button");
    btn.type = "button";
    btn.textContent = r.name;
    if (r.name === activeTable) btn.classList.add("active");
    btn.addEventListener("click", () => {
      activeTable = r.name;
      $("sql-input").value = `SELECT * FROM "${r.name}" LIMIT 100;`;
      loadTables();
      runQuery();
    });
    li.appendChild(btn);
    ul.appendChild(li);
  }
}

function renderChart(rows, cols) {
  const svg = $("chart-svg");
  const labelCol = cols.find((c) => typeof rows[0]?.[c] === "string") || cols[0];
  const numCol = cols.includes("revenue")
    ? "revenue"
    : cols.find((c) => typeof rows[0]?.[c] === "number" && c !== "id");
  if (!numCol || rows.length === 0) {
    svg.innerHTML = `<text x="12" y="70" fill="#6b758c" font-size="12">No numeric series in result</text>`;
    return;
  }
  const slice = rows.slice(0, 12);
  const maxVal = Math.max(...slice.map((r) => Math.max(0, Number(r[numCol]) || 0)), 1);
  const w = 760;
  const h = 130;
  const padL = 10;
  const padB = 24;
  const padT = 18;
  const plotH = h - padB - padT;
  const slot = (w - padL * 2) / slice.length;
  const barW = Math.max(12, Math.min(56, slot * 0.58));

  const parts = [`<line x1="${padL}" y1="${h - padB}" x2="${w - padL}" y2="${h - padB}" stroke="#263044" stroke-width="1"/>`];
  slice.forEach((r, idx) => {
    const val = Math.max(0, Number(r[numCol]) || 0);
    const bh = Math.max(2, (val / maxVal) * plotH);
    const cx = padL + idx * slot + slot / 2;
    const x = cx - barW / 2;
    const y = h - padB - bh;
    const lbl = String(r[labelCol] ?? idx).slice(0, 18);
    parts.push(`<rect x="${x.toFixed(1)}" y="${y.toFixed(1)}" width="${barW.toFixed(1)}" height="${bh.toFixed(1)}" rx="3" fill="#4f8cff"/>`);
    parts.push(`<text x="${cx.toFixed(1)}" y="${(y - 5).toFixed(1)}" text-anchor="middle" fill="#a8b8d8" font-size="10">${val}</text>`);
    parts.push(`<text x="${cx.toFixed(1)}" y="${h - 7}" text-anchor="middle" fill="#7e889e" font-size="10">${lbl}</text>`);
  });
  svg.innerHTML = parts.join("");
}

function renderTable(rows) {
  const head = $("result-head");
  const body = $("result-body");
  if (!rows.length) {
    head.innerHTML = "";
    body.innerHTML = `<tr><td colspan="4">0 rows returned</td></tr>`;
    renderChart([], []);
    return;
  }
  const cols = Object.keys(rows[0]);
  const numCols = new Set(cols.filter((c) => typeof rows[0][c] === "number"));
  head.innerHTML = `<tr>${cols.map((c) => `<th class="${numCols.has(c) ? "num" : ""}">${c}</th>`).join("")}</tr>`;
  body.innerHTML = rows
    .map(
      (r) =>
        `<tr>${cols
          .map((c) => `<td class="${numCols.has(c) ? "num" : ""}">${r[c] ?? "NULL"}</td>`)
          .join("")}</tr>`
    )
    .join("");
  renderChart(rows, cols);
}

async function runQuery() {
  const sql = $("sql-input").value.trim();
  if (!sql) return;
  const t0 = performance.now();
  try {
    const rows = await queryDb(sql);
    lastRows = rows;
    const cols = rows.length ? Object.keys(rows[0]).length : 0;
    $("kpi-rows").textContent = String(rows.length);
    $("kpi-cols").textContent = String(cols);
    $("kpi-ms").textContent = `${(performance.now() - t0).toFixed(1)} ms`;
    $("status-text").textContent = "Query OK";
    renderTable(rows);
  } catch (err) {
    $("status-text").textContent = `Error: ${err.message}`;
  }
}

$("run-btn").addEventListener("click", runQuery);

$("export-btn").addEventListener("click", async () => {
  if (!lastRows.length) return;
  const cols = Object.keys(lastRows[0]);
  const csv = [
    cols.join(","),
    ...lastRows.map((r) => cols.map((c) => JSON.stringify(r[c] ?? "")).join(",")),
  ].join("\n");
  const res = await fs.writeText("./exports/query-result.csv", csv);
  $("status-text").textContent = `Exported ${res.bytes} B to ./exports/query-result.csv`;
});

$("copy-btn").addEventListener("click", async () => {
  await clipboard.writeText(JSON.stringify(lastRows, null, 2));
  $("status-text").textContent = `Copied ${lastRows.length} rows to clipboard`;
});

$("agent-btn").addEventListener("click", async () => {
  const res = await events.emit("inspect_query", {
    db: externalDbPath || "state.db",
    sql: $("sql-input").value.trim(),
    rows: lastRows.length,
  });
  $("status-text").textContent = `Dispatched event #${res.seq} to Agent`;
});

drop.onFileDrop(async (paths) => {
  const sqlite = paths.find((p) => /\.(db|sqlite|sqlite3)$/i.test(p));
  if (!sqlite) return;
  externalDbPath = sqlite;
  $("db-badge").textContent = sqlite.split("/").pop();
  await loadTables();
  $("status-text").textContent = `Opened ${sqlite}`;
});

await seedDefaultDb();
await loadTables();
await runQuery();
