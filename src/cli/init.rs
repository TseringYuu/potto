use crate::core::deps;
use crate::core::manifest::{is_valid_app_id, AppManifest};
use crate::core::types_gen;
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InitTemplate {
    Minimal,
    Ts,
    React,
}

impl InitTemplate {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "minimal" | "vanilla" | "js" => Ok(Self::Minimal),
            "ts" | "typescript" => Ok(Self::Ts),
            "react" | "tsx" => Ok(Self::React),
            other => bail!("unknown template '{other}'; expected minimal, ts, or react"),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Minimal => "minimal",
            Self::Ts => "ts",
            Self::React => "react",
        }
    }
}

#[derive(Debug, Clone)]
pub struct InitOptions {
    pub dir: PathBuf,
    pub template: InitTemplate,
    pub name: Option<String>,
    pub app_id: Option<String>,
    pub force: bool,
    pub no_sync: bool,
}

pub fn run_init(opts: InitOptions) -> Result<Value> {
    let dir = &opts.dir;
    if dir.join("app.toml").exists() && !opts.force {
        bail!(
            "{} already contains app.toml (pass --force to overwrite)",
            dir.display()
        );
    }
    fs::create_dir_all(dir)?;

    let raw_folder = dir
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
        .unwrap_or("potto-app");

    let app_name = opts
        .name
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| humanize(raw_folder));

    let app_id = match opts.app_id {
        Some(ref id) if !id.trim().is_empty() => {
            if !is_valid_app_id(id) {
                bail!("invalid --id '{id}': use reverse-DNS ASCII segments like 'dev.example.app'");
            }
            id.clone()
        }
        _ => format!("dev.potto.{}", sanitize_segment(raw_folder)),
    };

    let mut files_created: Vec<String> = Vec::new();
    match opts.template {
        InitTemplate::Minimal => scaffold_minimal(dir, &app_id, &app_name, &mut files_created)?,
        InitTemplate::Ts => scaffold_ts(dir, &app_id, &app_name, &mut files_created)?,
        InitTemplate::React => scaffold_react(dir, &app_id, &app_name, &mut files_created)?,
    }
    write_tracked(dir, ".gitignore", STARTER_GITIGNORE, &mut files_created)?;

    let dts = types_gen::ensure_sys_types(dir)?;
    files_created.push(
        dts.strip_prefix(dir)
            .unwrap_or(&dts)
            .to_string_lossy()
            .replace('\\', "/"),
    );

    let mut sync_report: Value = Value::Null;
    if opts.template == InitTemplate::React && !opts.no_sync {
        let manifest = AppManifest::load_from_dir(dir)?;
        match deps::ensure_synced(dir, &manifest, false) {
            Ok((_, rep)) => sync_report = serde_json::to_value(rep)?,
            Err(e) => {
                sync_report =
                    json!({ "synced": false, "warning": format!("offline sync deferred: {e}") });
            }
        }
    }

    Ok(json!({
        "ok": true,
        "dir": dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf()),
        "template": opts.template.as_str(),
        "id": app_id,
        "name": app_name,
        "files": files_created,
        "sync": sync_report,
        "next_steps": [
            format!("potto verify {} --json", dir.display()),
            format!("potto dev {}", dir.display()),
            format!("potto pack {} --target macos", dir.display())
        ]
    }))
}

fn write_tracked(dir: &Path, rel: &str, content: &str, list: &mut Vec<String>) -> Result<()> {
    let full = dir.join(rel);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&full, content)?;
    list.push(rel.to_string());
    Ok(())
}

fn scaffold_minimal(dir: &Path, id: &str, name: &str, files: &mut Vec<String>) -> Result<()> {
    let toml_name = escape_toml_str(name);
    let html_name = escape_html(name);
    let app_toml = format!(
        r##"schema = 1
id = "{id}"
name = "{toml_name}"
version = "0.1.0"
entry = "index.html"

[window]
width = 960
height = 640
min_width = 480
min_height = 360
titlebar = "overlay"
background = "#0b0d12"
resizable = true

[permissions]
fs_read = []
fs_write = []
db = false
exec = []
net = []
clipboard = "none"
events = true
"##
    );
    write_tracked(dir, "app.toml", &app_toml, files)?;

    let html = format!(
        r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>{html_name}</title>
  <link rel="stylesheet" href="./styles.css" />
</head>
<body>
  <header class="titlebar" data-potto-drag-region>
    <span class="brand">{html_name}</span>
    <span class="badge" id="env-badge">desktop</span>
  </header>
  <main class="shell">
    <h1>{html_name}</h1>
    <p class="subtitle">Zero-Node native desktop &amp; static Web app built with potto.</p>
    <div class="counter-card">
      <span class="count-label">Interactions</span>
      <output id="count" class="count-value">0</output>
      <div class="actions">
        <button id="dec-btn" type="button" class="btn secondary">-1</button>
        <button id="inc-btn" type="button" class="btn primary">+1</button>
      </div>
    </div>
  </main>
  <script type="module" src="./app.js"></script>
</body>
</html>
"#
    );
    write_tracked(dir, "index.html", &html, files)?;
    write_tracked(dir, "styles.css", BASE_NATIVE_CSS, files)?;

    let js = r#"import { env } from "potto:sys";

const badge = document.getElementById("env-badge");
const out = document.getElementById("count");
const inc = document.getElementById("inc-btn");
const dec = document.getElementById("dec-btn");

if (badge) badge.textContent = env;

let count = 0;
const render = () => {
  if (out) out.textContent = String(count);
};

inc?.addEventListener("click", () => {
  count += 1;
  render();
});

dec?.addEventListener("click", () => {
  count -= 1;
  render();
});

render();
"#;
    write_tracked(dir, "app.js", js, files)?;
    write_tracked(dir, "potto.verify.toml", STARTER_VERIFY_TOML, files)?;
    Ok(())
}

fn scaffold_ts(dir: &Path, id: &str, name: &str, files: &mut Vec<String>) -> Result<()> {
    let toml_name = escape_toml_str(name);
    let html_name = escape_html(name);
    let tpl_name = escape_js_template(&html_name);
    let app_toml = format!(
        r##"schema = 1
id = "{id}"
name = "{toml_name}"
version = "0.1.0"
entry = "index.html"

[window]
width = 960
height = 640
min_width = 480
min_height = 360
titlebar = "overlay"
background = "#0b0d12"
resizable = true

[permissions]
fs_read = []
fs_write = []
db = false
exec = []
net = []
clipboard = "none"
events = true
"##
    );
    write_tracked(dir, "app.toml", &app_toml, files)?;

    let html = format!(
        r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>{html_name}</title>
  <link rel="stylesheet" href="./styles.css" />
</head>
<body>
  <div id="root"></div>
  <script type="module" src="./src/main.ts"></script>
</body>
</html>
"#
    );
    write_tracked(dir, "index.html", &html, files)?;
    write_tracked(dir, "styles.css", BASE_NATIVE_CSS, files)?;

    let main_ts = format!(
        r#"import {{ env }} from "potto:sys";

const root = document.getElementById("root")!;
let count = 0;

root.innerHTML = `
  <header class="titlebar" data-potto-drag-region>
    <span class="brand">{tpl_name}</span>
    <span class="badge" id="env-badge">${{env}}</span>
  </header>
  <main class="shell">
    <h1>{tpl_name}</h1>
    <p class="subtitle">TypeScript transpiled natively by potto (zero Node.js, zero bundler).</p>
    <div class="counter-card">
      <span class="count-label">Interactions</span>
      <output id="count" class="count-value">0</output>
      <div class="actions">
        <button id="dec-btn" type="button" class="btn secondary">-1</button>
        <button id="inc-btn" type="button" class="btn primary">+1</button>
      </div>
    </div>
  </main>
`;

const out = document.getElementById("count") as HTMLOutputElement;
const update = (delta: number): void => {{
  count += delta;
  out.textContent = String(count);
}};

document.getElementById("inc-btn")?.addEventListener("click", () => update(1));
document.getElementById("dec-btn")?.addEventListener("click", () => update(-1));
"#
    );
    write_tracked(dir, "src/main.ts", &main_ts, files)?;
    write_tracked(dir, "tsconfig.json", STARTER_TSCONFIG, files)?;
    write_tracked(dir, "potto.verify.toml", STARTER_VERIFY_TOML, files)?;
    Ok(())
}

fn scaffold_react(dir: &Path, id: &str, name: &str, files: &mut Vec<String>) -> Result<()> {
    let toml_name = escape_toml_str(name);
    let html_name = escape_html(name);
    let jsx_name = serde_json::to_string(name).unwrap_or_else(|_| "\"Potto App\"".into());
    let app_toml = format!(
        r##"schema = 1
id = "{id}"
name = "{toml_name}"
version = "0.1.0"
entry = "index.html"

[window]
width = 1024
height = 680
min_width = 480
min_height = 360
titlebar = "overlay"
background = "#0b0d12"
resizable = true

[build]
jsx_import_source = "react"

[deps]
react = "19.0.0"
react-dom = "19.0.0"

[permissions]
fs_read = []
fs_write = []
db = false
exec = []
net = []
clipboard = "none"
events = true
"##
    );
    write_tracked(dir, "app.toml", &app_toml, files)?;

    let html = format!(
        r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>{html_name}</title>
  <link rel="stylesheet" href="./styles.css" />
</head>
<body>
  <div id="root"></div>
  <script type="module" src="./src/main.tsx"></script>
</body>
</html>
"#
    );
    write_tracked(dir, "index.html", &html, files)?;
    write_tracked(dir, "styles.css", BASE_NATIVE_CSS, files)?;

    let main_tsx = format!(
        r#"import {{ useState }} from "react";
import {{ createRoot }} from "react-dom/client";
import {{ env }} from "potto:sys";

const APP_NAME = {jsx_name};

function App() {{
  const [count, setCount] = useState(0);

  return (
    <>
      <header className="titlebar" data-potto-drag-region="">
        <span className="brand">{{APP_NAME}}</span>
        <span className="badge" id="env-badge">{{env}}</span>
      </header>
      <main className="shell">
        <h1>{{APP_NAME}}</h1>
        <p className="subtitle">React 19 + TypeScript running natively in potto without Node.js.</p>
        <div className="counter-card">
          <span className="count-label">Interactions</span>
          <output id="count" className="count-value">{{count}}</output>
          <div className="actions">
            <button id="dec-btn" type="button" className="btn secondary" onClick={{() => setCount((c) => c - 1)}}>
              -1
            </button>
            <button id="inc-btn" type="button" className="btn primary" onClick={{() => setCount((c) => c + 1)}}>
              +1
            </button>
          </div>
        </div>
      </main>
    </>
  );
}}

createRoot(document.getElementById("root")!).render(<App />);
"#
    );
    write_tracked(dir, "src/main.tsx", &main_tsx, files)?;
    write_tracked(dir, "tsconfig.json", STARTER_TSCONFIG, files)?;
    write_tracked(dir, "potto.verify.toml", STARTER_VERIFY_TOML, files)?;
    Ok(())
}

fn escape_toml_str(input: &str) -> String {
    input
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

fn escape_html(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn escape_js_template(input: &str) -> String {
    input
        .replace('\\', "\\\\")
        .replace('`', "\\`")
        .replace("${", "\\${")
}

fn sanitize_segment(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-');
    if trimmed.is_empty() {
        "app".to_string()
    } else {
        trimmed.to_string()
    }
}

fn humanize(raw: &str) -> String {
    let words: Vec<String> = raw
        .split(['-', '_', ' '])
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().to_string() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect();
    if words.is_empty() {
        "Potto App".to_string()
    } else {
        words.join(" ")
    }
}

const BASE_NATIVE_CSS: &str = r#":root {
  --bg: #0b0d12;
  --surface: #141821;
  --border: rgba(255, 255, 255, 0.08);
  --text: #f3f5f8;
  --muted: #9aa4b2;
  --accent: #6366f1;
  --accent-hover: #4f46e5;
  --radius: 12px;
}

* {
  box-sizing: border-box;
}

html, body {
  margin: 0;
  height: 100%;
  background: var(--bg);
  color: var(--text);
  font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
  -webkit-font-smoothing: antialiased;
}

.titlebar {
  height: 40px;
  padding: 0 16px 0 var(--potto-titlebar-safe-left, 80px);
  display: flex;
  align-items: center;
  justify-content: space-between;
  border-bottom: 1px solid var(--border);
  user-select: none;
}

.brand {
  font-size: 13px;
  font-weight: 600;
  letter-spacing: 0.01em;
}

.badge {
  font-size: 11px;
  color: var(--muted);
  border: 1px solid var(--border);
  border-radius: 999px;
  padding: 2px 10px;
  text-transform: uppercase;
  letter-spacing: 0.06em;
}

.shell {
  max-width: 520px;
  margin: 64px auto 0;
  padding: 0 24px;
  text-align: center;
}

h1 {
  margin: 0 0 8px;
  font-size: 32px;
  font-weight: 700;
  letter-spacing: -0.02em;
}

.subtitle {
  margin: 0 0 32px;
  color: var(--muted);
  font-size: 14px;
  line-height: 1.5;
}

.counter-card {
  background: var(--surface);
  border: 1px solid var(--border);
  border-radius: var(--radius);
  padding: 28px 24px;
  display: flex;
  flex-direction: column;
  align-items: center;
  gap: 14px;
}

.count-label {
  font-size: 12px;
  color: var(--muted);
  text-transform: uppercase;
  letter-spacing: 0.08em;
}

.count-value {
  font-size: 44px;
  font-weight: 700;
  font-variant-numeric: tabular-nums;
}

.actions {
  display: flex;
  gap: 10px;
}

.btn {
  min-width: 88px;
  height: 36px;
  border-radius: 8px;
  border: 1px solid var(--border);
  font-size: 14px;
  font-weight: 600;
  cursor: pointer;
  color: var(--text);
}

.btn.primary {
  background: var(--accent);
  border-color: transparent;
}

.btn.primary:hover {
  background: var(--accent-hover);
}

.btn.secondary {
  background: transparent;
}

.btn.secondary:hover {
  background: rgba(255, 255, 255, 0.06);
}
"#;

const STARTER_TSCONFIG: &str = r#"{
  "compilerOptions": {
    "target": "ES2022",
    "module": "ESNext",
    "moduleResolution": "Bundler",
    "jsx": "react-jsx",
    "strict": true,
    "noEmit": true
  },
  "include": ["src", ".potto/potto-sys.d.ts"]
}
"#;

const STARTER_GITIGNORE: &str = ".potto/\ndist/\nscreenshots/\n.DS_Store\n";

const STARTER_VERIFY_TOML: &str = r##"[verify]
profile = "standard"

[[contract]]
name = "counter_increments"
requires = ["exists('#count')", "number('#count') == 0"]
actions = [
  { op = "click", target = "#inc-btn" },
  { op = "wait_ms", ms = 20 },
]
ensures = [
  "number('#count') == 1",
  "runtime_errors == 0",
]
"##;

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn scaffolds_minimal_and_ts_and_react_without_network() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        for (tmpl, expected_file) in [
            (InitTemplate::Minimal, "app.js"),
            (InitTemplate::Ts, "src/main.ts"),
            (InitTemplate::React, "src/main.tsx"),
        ] {
            let dir = std::env::temp_dir().join(format!("potto-init-{}-{nanos}", tmpl.as_str()));
            let out = run_init(InitOptions {
                dir: dir.clone(),
                template: tmpl,
                name: None,
                app_id: None,
                force: false,
                no_sync: true,
            })
            .unwrap();
            assert_eq!(out["ok"], true);
            assert!(dir.join("app.toml").is_file());
            assert!(dir.join(expected_file).is_file());
            assert!(dir.join(".potto/potto-sys.d.ts").is_file());
            assert!(dir.join("potto.verify.toml").is_file());
            // Manifest must validate cleanly immediately
            let manifest = AppManifest::load_from_dir(&dir).unwrap();
            assert_eq!(
                manifest.window_background_rgba(),
                Some((0x0b, 0x0d, 0x12, 0xff))
            );

            // Refuses overwrite without --force
            assert!(run_init(InitOptions {
                dir: dir.clone(),
                template: tmpl,
                name: None,
                app_id: None,
                force: false,
                no_sync: true,
            })
            .is_err());

            let _ = fs::remove_dir_all(&dir);
        }
    }
}
