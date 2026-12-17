import { fs } from "potto:sys";

// User-defined Web Component with Shadow DOM (proving potto imposes zero UI lock-in
// while potto inspect cleanly pierces any user Shadow DOM).
class ShadowDemo extends HTMLElement {
  connectedCallback() {
    const root = this.attachShadow({ mode: "open" });
    const label = this.getAttribute("label") || "Shadow";
    root.innerHTML = `
      <style>
        .box {
          padding: 12px 16px;
          border-radius: 10px;
          background: #161c24;
          border: 1px dashed #344055;
          display: flex;
          justify-content: space-between;
          align-items: center;
          font-size: 13px;
          color: #a9b8d0;
        }
        button {
          padding: 5px 10px;
          border-radius: 6px;
          border: 1px solid #3a4a63;
          background: #1f2937;
          color: #e5edf8;
          cursor: pointer;
        }
      </style>
      <div class="box">
        <span id="shadow-text">${label}</span>
        <button id="shadow-btn" type="button">Ping Shadow</button>
      </div>
    `;
    const btn = root.getElementById("shadow-btn");
    const txt = root.getElementById("shadow-text");
    btn.addEventListener("click", () => {
      txt.textContent = "Shadow Clicked!";
    });
  }
}
customElements.define("potto-shadow-demo", ShadowDemo);

const statusEl = document.getElementById("fs-status");
try {
  const greeting = await fs.readText("./data/greeting.txt");
  statusEl.textContent = greeting.trim();
} catch (err) {
  statusEl.textContent = `fs.readText failed: ${err.message}`;
}

let count = 0;
const incBtn = document.getElementById("increment-btn");
incBtn.addEventListener("click", () => {
  count += 1;
  incBtn.textContent = `Count: ${count}`;
});

const denyBtn = document.getElementById("deny-btn");
const guardEl = document.getElementById("guard-result");
denyBtn.addEventListener("click", async () => {
  try {
    await fs.readText("../app.toml");
    guardEl.textContent = "UNEXPECTED ALLOW";
  } catch (err) {
    guardEl.textContent = `Blocked as expected: ${err.code || err.message}`;
  }
});
