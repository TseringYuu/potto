pub mod contracts;
pub mod spec;
pub mod static_audit;
pub mod visual_diff;

use crate::cli::client;
use crate::core::deps;
use crate::core::manifest::AppManifest;
use crate::core::policy::PermissionPolicy;
use crate::core::snapshot::SnapshotStore;
use crate::host::SessionCommand;
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use spec::{
    compute_source_sha256, load_verdict, match_allow, parse_ignore_rect, parse_viewport,
    resolve_profile, save_verdict, validate_spec, ExemptedFinding, Finding, PerfMetrics, Severity,
    Verdict, VerifyProfile, VerifySpecFile, VerifySummary, ViewportSummary,
};
use std::path::PathBuf;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

pub use spec::assert_verified_for_pack;

#[derive(Debug, Clone)]
pub struct VerifyOptions {
    pub app_dir: PathBuf,
    pub profile: Option<String>,
    pub static_only: bool,
    pub fuzz_steps: Option<usize>,
    pub fuzz_seed: Option<u64>,
    pub screenshot: Option<String>,
    pub initial_screenshot: Option<String>,
    pub baseline: Option<PathBuf>,
    pub max_diff_pct: Option<f64>,
    pub diff_out: Option<PathBuf>,
    pub verdict_out: Option<PathBuf>,
    pub wait_ms: Option<u64>,
    pub fresh_storage: Option<bool>,
    pub viewports: Vec<String>,
}

pub fn run_verify(opts: VerifyOptions) -> Result<Verdict> {
    let started = Instant::now();
    let app_dir = opts
        .app_dir
        .canonicalize()
        .with_context(|| format!("app directory not found: {}", opts.app_dir.display()))?;

    let manifest = AppManifest::load_from_dir(&app_dir)?;
    let _ = crate::core::plugin_host::run_precompile_plugins(&app_dir, &manifest, "verify")?;
    let _policy = PermissionPolicy::from_config(&app_dir, &manifest.permissions)?;
    let spec_file = VerifySpecFile::load_optional(&app_dir)?;
    let profile = resolve_profile(opts.profile.as_deref(), &spec_file, &manifest)?;
    let allows = spec_file.all_allows();

    let prev_verdict = load_verdict(&app_dir);
    let mut source_sha256 = compute_source_sha256(&app_dir)?;

    let mut raw_findings: Vec<Finding> = Vec::new();
    let mut checks_total = 0usize;
    let mut snapshot_id: Option<String> = None;
    let mut contract_outcomes = Vec::new();
    let mut fuzz_outcome = None;
    let mut perf_metrics: Option<PerfMetrics> = None;
    let mut viewport_summaries: Vec<ViewportSummary> = Vec::new();
    let mut visual_diff_outcome: Option<visual_diff::VisualDiffOutcome> = None;

    let baseline_path: Option<PathBuf> = opts.baseline.clone().or_else(|| {
        spec_file.verify.baseline.as_deref().map(|b| {
            let p = PathBuf::from(b);
            if p.is_absolute() {
                p
            } else {
                app_dir.join(p)
            }
        })
    });
    let effective_initial_screenshot: Option<String> = opts
        .initial_screenshot
        .clone()
        .or_else(|| spec_file.verify.initial_screenshot.clone());
    let effective_screenshot: Option<String> = opts.screenshot.clone().or_else(|| {
        baseline_path.as_ref().map(|_| {
            app_dir
                .join(".potto/verify-latest.png")
                .to_string_lossy()
                .into_owned()
        })
    });

    // Layer 0: Static validation of potto.verify.toml (predicates, action ops, viewports, duplicate names)
    let spec_findings = validate_spec(&spec_file);
    let has_spec_errors = !spec_findings.is_empty();
    checks_total += 1;
    raw_findings.extend(spec_findings);

    // Layer 1: Static AST / CSP / Permissions / Offline Dependency / Local Asset Proofs
    let static_res = static_audit::run_static_audit(&app_dir, &manifest, profile)?;
    checks_total += static_res.checks_run;
    raw_findings.extend(static_res.findings);

    // Layer 2 & 3: Headless Native WebView Invariants, Declarative Contracts, Optional Seeded Fuzz
    let mut saved_initial_screenshot: Option<String> = None;
    let mut saved_screenshot: Option<String> = None;
    let mut collected_mask_rects: Vec<(u32, u32, u32, u32)> = Vec::new();
    for raw_rect in &spec_file.verify.ignore_rects {
        if let Ok(r) = parse_ignore_rect(raw_rect) {
            collected_mask_rects.push(r);
        }
    }
    if !opts.static_only && !static_res.has_syntax_errors && !has_spec_errors {
        let _ = deps::ensure_synced(&app_dir, &manifest, false)?;
        let snap = SnapshotStore::new(&app_dir).capture()?;
        snapshot_id = Some(snap.id);

        // Hermetic storage isolation is DEFAULT ON for `potto verify` (incognito WebView +
        // isolated temp SQLite/$DATA sandbox) so repeated verifications are strictly idempotent.
        let use_fresh = opts
            .fresh_storage
            .or(spec_file.verify.fresh_storage)
            .unwrap_or(true);
        let _ephemeral_guard = if use_fresh {
            Some(client::EphemeralVerifySession::spawn(&app_dir)?)
        } else {
            None
        };

        let (eval_rep, _) = client::ensure_session_and_send(&app_dir, true, SessionCommand::Eval)?;
        if !eval_rep.ok {
            raw_findings.push(Finding {
                rule: "runtime.boot_failed".into(),
                severity: Severity::Blocker,
                layer: "runtime".into(),
                file: None,
                line: None,
                col: None,
                selector: None,
                viewport: None,
                message: eval_rep
                    .error
                    .unwrap_or_else(|| "headless eval failed to boot".into()),
                hint: Some("Check app.toml entry and console/runtime boot errors.".into()),
            });
        } else {
            // Wait for any in-flight startup `potto:sys` IPC calls (e.g. SQLite schema/seeding or
            // `$DATA` hydration in useEffect) to settle so initial inspect & contracts never race.
            wait_for_bootstrap_ipc_quiescence(&app_dir);

            // Optional selector readiness gate (`[verify] wait_for`) for async SPAs or top-level
            // HTTP sidecar redirects (e.g. `window.location.replace(sidecarUrl)`) so the initial
            // DOM audit waits until the target app shell is mounted instead of sampling mid-boot.
            if let Some(ref wait_sel) = spec_file.verify.wait_for {
                let max_ms = spec_file
                    .verify
                    .wait_for_ms
                    .or(spec_file.verify.ensure_timeout_ms)
                    .unwrap_or(10_000)
                    .min(30_000);
                let deadline = Instant::now() + std::time::Duration::from_millis(max_ms);
                let sel_js = serde_json::to_string(wait_sel).unwrap_or_else(|_| "\"body\"".into());
                let js = format!(
                    "return Boolean(document.querySelector({sel_js}) || (window.__pottoInspect && window.__pottoInspect.resolveTarget({sel_js})));"
                );
                while Instant::now() < deadline {
                    if let Ok((rep, _)) = client::ensure_session_and_send(
                        &app_dir,
                        true,
                        SessionCommand::Act {
                            action: json!({ "op": "eval_js", "code": js }),
                        },
                    ) {
                        if rep.ok && rep.data.get("value").and_then(Value::as_bool) == Some(true) {
                            break;
                        }
                    }
                    std::thread::sleep(std::time::Duration::from_millis(60));
                }
            }

            // Optional settle delay (`--wait-ms` or `[verify] wait_ms`) so async bootstrap /
            // splash fades / debounced canvas layouts settle before the first inspect & screenshot.
            let settle_ms = opts
                .wait_ms
                .or(spec_file.verify.wait_ms)
                .unwrap_or(0)
                .min(15_000);
            if settle_ms > 0 {
                let mut remaining = settle_ms;
                while remaining > 0 {
                    let chunk = remaining.min(5000);
                    let _ = client::ensure_session_and_send(
                        &app_dir,
                        true,
                        SessionCommand::Act {
                            action: json!({ "op": "wait_ms", "ms": chunk }),
                        },
                    );
                    remaining -= chunk;
                }
            }

            // Determine target viewports:
            // - CLI `--viewport` overrides `potto.verify.toml` `[verify] viewports`.
            // - Default tests the app's declared `[window]` size, PLUS `(min_width, min_height)` when
            //   `resizable = true` and `min_width`/`min_height` are explicitly promised in `app.toml`
            //   (except in `migrated` profile).
            let default_vp = (manifest.window.width, manifest.window.height);
            let raw_vps: &[String] = if !opts.viewports.is_empty() {
                &opts.viewports
            } else {
                &spec_file.verify.viewports
            };
            let mut viewports: Vec<(u32, u32)> = Vec::new();
            for raw_vp in raw_vps {
                viewports.push(parse_viewport(raw_vp)?);
            }
            if viewports.is_empty() {
                viewports.push(default_vp);
                if profile != VerifyProfile::Migrated
                    && manifest.window.resizable
                    && AppManifest::has_explicit_min_window_size(&app_dir)
                {
                    let min_vp = (manifest.window.min_width, manifest.window.min_height);
                    if min_vp != default_vp {
                        viewports.push(min_vp);
                    }
                }
            }

            let resized = viewports.len() > 1 || viewports[0] != default_vp;
            for (vp_idx, &(vw, vh)) in viewports.iter().enumerate() {
                if resized {
                    let _ = client::ensure_session_and_send(
                        &app_dir,
                        true,
                        SessionCommand::Act {
                            action: json!({ "op": "resize", "width": vw, "height": vh }),
                        },
                    )?;
                    // Let WebView ResizeObserver, CSS media queries, and rAF settle after window resize.
                    let _ = client::ensure_session_and_send(
                        &app_dir,
                        true,
                        SessionCommand::Act {
                            action: json!({
                                "op": "eval_js",
                                "code": "await new Promise((r) => { const t = setTimeout(r, 90); requestAnimationFrame(() => requestAnimationFrame(() => { clearTimeout(t); r(); })); }); return true;"
                            }),
                        },
                    );
                }
                let initial_shot_arg = if vp_idx == 0 {
                    effective_initial_screenshot.clone().or_else(|| {
                        if spec_file.contract.is_empty() {
                            effective_screenshot.clone()
                        } else {
                            None
                        }
                    })
                } else {
                    None
                };
                let (insp_rep, _) = client::ensure_session_and_send(
                    &app_dir,
                    true,
                    SessionCommand::Inspect {
                        screenshot: initial_shot_arg.clone(),
                    },
                )?;
                if vp_idx == 0
                    && initial_shot_arg.is_some()
                    && insp_rep.ok
                    && insp_rep.data.get("screenshot_error").is_none()
                {
                    let resolved_path = insp_rep
                        .data
                        .get("screenshot_path")
                        .or_else(|| insp_rep.data.get("screenshot"))
                        .and_then(Value::as_str)
                        .map(String::from)
                        .or(initial_shot_arg);
                    if effective_initial_screenshot.is_some() {
                        saved_initial_screenshot = resolved_path.clone();
                    }
                    if spec_file.contract.is_empty() && effective_screenshot.is_some() {
                        saved_screenshot = resolved_path;
                    }
                }
                if vp_idx == 0 && insp_rep.ok {
                    if let Some(pv) = insp_rep.data.get("perf") {
                        if let Ok(parsed) = serde_json::from_value::<PerfMetrics>(pv.clone()) {
                            evaluate_perf_budgets(
                                &parsed,
                                spec_file.verify.max_dom_nodes,
                                spec_file.verify.max_load_ms,
                                &mut checks_total,
                                &mut raw_findings,
                            );
                            perf_metrics = Some(parsed);
                        }
                    }
                }
                let vp_label = format!("{vw}x{vh}");
                // 8 core runtime checks per viewport: runtime errors, resource/stylesheet loads,
                // empty root, broken images, overlaps, overflow/clipping, placeholder leaks, media/canvas
                checks_total += 8;
                let before_vp_findings = raw_findings.len();
                if !insp_rep.ok {
                    raw_findings.push(Finding {
                        rule: "runtime.inspect_failed".into(),
                        severity: Severity::Blocker,
                        layer: "runtime".into(),
                        file: None,
                        line: None,
                        col: None,
                        selector: None,
                        viewport: Some(vp_label.clone()),
                        message: insp_rep.error.unwrap_or_else(|| "inspect failed".into()),
                        hint: None,
                    });
                } else {
                    collect_runtime_findings(&insp_rep.data, &vp_label, profile, &mut raw_findings);
                }
                let vp_slice = &raw_findings[before_vp_findings..];
                viewport_summaries.push(ViewportSummary {
                    viewport: vp_label,
                    dom_nodes: insp_rep
                        .data
                        .get("perf")
                        .and_then(|p| p.get("dom_nodes"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as usize,
                    viewport_overflow_x: insp_rep
                        .data
                        .get("window")
                        .and_then(|w| w.get("viewport_overflow_x"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                    blockers: vp_slice
                        .iter()
                        .filter(|f| f.severity == Severity::Blocker)
                        .count(),
                    advisories: vp_slice
                        .iter()
                        .filter(|f| f.severity == Severity::Advisory)
                        .count(),
                    canvases: insp_rep
                        .data
                        .get("canvases")
                        .and_then(Value::as_array)
                        .map(Vec::len)
                        .unwrap_or(0),
                    broken_images: insp_rep
                        .data
                        .get("broken_images")
                        .and_then(Value::as_array)
                        .map(Vec::len)
                        .unwrap_or(0),
                });
            }

            if resized {
                let _ = client::ensure_session_and_send(
                    &app_dir,
                    true,
                    SessionCommand::Act {
                        action: json!({
                            "op": "resize",
                            "width": default_vp.0,
                            "height": default_vp.1,
                        }),
                    },
                );
                let _ = client::ensure_session_and_send(
                    &app_dir,
                    true,
                    SessionCommand::Act {
                        action: json!({
                            "op": "eval_js",
                            "code": "await new Promise((r) => { const t = setTimeout(r, 90); requestAnimationFrame(() => requestAnimationFrame(() => { clearTimeout(t); r(); })); }); return true;"
                        }),
                    },
                );
            }

            // Layer 3: Declarative Behavioral Contracts (`[[contract]]` in potto.verify.toml)
            let default_ensure_timeout = spec_file.verify.ensure_timeout_ms.unwrap_or(500);
            for contract in &spec_file.contract {
                checks_total += 1;
                if let Some(ref vp_str) = contract.viewport {
                    let (cw, ch) = parse_viewport(vp_str)?;
                    let _ = client::ensure_session_and_send(
                        &app_dir,
                        true,
                        SessionCommand::Act {
                            action: json!({ "op": "resize", "width": cw, "height": ch }),
                        },
                    )?;
                }
                let outcome = contracts::run_contract(&app_dir, contract, default_ensure_timeout)?;
                if let Some(ref c_shot) = contract.screenshot {
                    let _ = client::ensure_session_and_send(
                        &app_dir,
                        true,
                        SessionCommand::Inspect {
                            screenshot: Some(c_shot.clone()),
                        },
                    );
                }
                if !outcome.ok {
                    raw_findings.push(Finding {
                        rule: format!("contract.{}", contract.name),
                        severity: Severity::Blocker,
                        layer: "contract".into(),
                        file: Some(spec::VERIFY_SPEC_FILE.into()),
                        line: None,
                        col: None,
                        selector: Some(contract.name.clone()),
                        viewport: contract.viewport.clone(),
                        message: outcome
                            .error
                            .clone()
                            .unwrap_or_else(|| format!("contract '{}' failed at {}", contract.name, outcome.stage)),
                        hint: Some("Inspect contract requires/ensures actual values and fix implementation or spec.".into()),
                    });
                }
                contract_outcomes.push(outcome);
                if contract.viewport.is_some() {
                    let _ = client::ensure_session_and_send(
                        &app_dir,
                        true,
                        SessionCommand::Act {
                            action: json!({
                                "op": "resize",
                                "width": default_vp.0,
                                "height": default_vp.1,
                            }),
                        },
                    );
                }
            }

            // Capture post-contract screenshot so --screenshot / --baseline shows the verified interactive UI
            if !spec_file.contract.is_empty() {
                if let Some(ref shot) = effective_screenshot {
                    if let Ok((shot_rep, _)) = client::ensure_session_and_send(
                        &app_dir,
                        true,
                        SessionCommand::Inspect {
                            screenshot: Some(shot.clone()),
                        },
                    ) {
                        if shot_rep.ok && shot_rep.data.get("screenshot_error").is_none() {
                            saved_screenshot = shot_rep
                                .data
                                .get("screenshot_path")
                                .or_else(|| shot_rep.data.get("screenshot"))
                                .and_then(Value::as_str)
                                .map(String::from)
                                .or_else(|| Some(shot.clone()));
                        }
                    }
                }
            }

            // Collect dynamic `mask_selectors` bounding rects in exact PNG pixel coordinates
            if baseline_path.is_some() && !spec_file.verify.mask_selectors.is_empty() {
                if let Ok(sels_js) = serde_json::to_string(&spec_file.verify.mask_selectors) {
                    if let Ok((rep, _)) = client::ensure_session_and_send(
                        &app_dir,
                        true,
                        SessionCommand::Act {
                            action: json!({
                                "op": "eval_js",
                                "code": format!("return window.__pottoInspect?.getMaskRects ? window.__pottoInspect.getMaskRects({sels_js}) : null;")
                            }),
                        },
                    ) {
                        if let Some(val) = rep.data.get("value") {
                            let vw = val
                                .get("vw")
                                .and_then(Value::as_f64)
                                .unwrap_or(1.0)
                                .max(1.0);
                            let vh = val
                                .get("vh")
                                .and_then(Value::as_f64)
                                .unwrap_or(1.0)
                                .max(1.0);
                            let fallback_dpr = val
                                .get("dpr")
                                .and_then(Value::as_f64)
                                .unwrap_or(1.0)
                                .max(1.0);
                            let (sx, sy) = saved_screenshot
                                .as_deref()
                                .and_then(|p| {
                                    visual_diff::png_dimensions(std::path::Path::new(p)).ok()
                                })
                                .map(|(pw, ph)| (pw as f64 / vw, ph as f64 / vh))
                                .unwrap_or((fallback_dpr, fallback_dpr));
                            if let Some(arr) = val.get("rects").and_then(Value::as_array) {
                                for item in arr {
                                    if let Some(nums) = item.as_array() {
                                        if nums.len() == 4 {
                                            let pad = 2.0 * sx.max(sy);
                                            let x = ((nums[0].as_f64().unwrap_or(0.0) * sx) - pad)
                                                .max(0.0)
                                                .floor()
                                                as u32;
                                            let y = ((nums[1].as_f64().unwrap_or(0.0) * sy) - pad)
                                                .max(0.0)
                                                .floor()
                                                as u32;
                                            let w = ((nums[2].as_f64().unwrap_or(0.0) * sx)
                                                + 2.0 * pad)
                                                .ceil()
                                                as u32;
                                            let h = ((nums[3].as_f64().unwrap_or(0.0) * sy)
                                                + 2.0 * pad)
                                                .ceil()
                                                as u32;
                                            if w > 0 && h > 0 {
                                                collected_mask_rects.push((x, y, w, h));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            // Layer 3.1: Blank/Solid-Color Screenshot Guard (catches CSS opacity:0 / opaque white-screen covers)
            let check_blank_shot = spec_file
                .verify
                .check_blank_screenshot
                .unwrap_or(profile != VerifyProfile::Migrated);
            if check_blank_shot {
                let mut temp_blank_shot: Option<PathBuf> = None;
                let shot_to_check: Option<PathBuf> = saved_screenshot
                    .as_deref()
                    .or(saved_initial_screenshot.as_deref())
                    .map(PathBuf::from)
                    .filter(|p| p.is_file())
                    .or_else(|| {
                        let tmp = std::env::temp_dir()
                            .join(format!("potto-blank-probe-{}.png", uuid::Uuid::new_v4()));
                        let tmp_str = tmp.to_string_lossy().into_owned();
                        if let Ok((shot_rep, _)) = client::ensure_session_and_send(
                            &app_dir,
                            true,
                            SessionCommand::Inspect {
                                screenshot: Some(tmp_str),
                            },
                        ) {
                            if shot_rep.ok
                                && shot_rep.data.get("screenshot_error").is_none()
                                && tmp.is_file()
                            {
                                temp_blank_shot = Some(tmp.clone());
                                return Some(tmp);
                            }
                        }
                        None
                    });
                if let Some(ref p) = shot_to_check {
                    checks_total += 1;
                    if let Ok(false) = visual_diff::check_png_non_blank(p) {
                        raw_findings.push(Finding {
                            rule: "ui.blank_screenshot".into(),
                            severity: Severity::Blocker,
                            layer: "runtime".into(),
                            file: if temp_blank_shot.is_some() {
                                None
                            } else {
                                Some(p.to_string_lossy().into_owned())
                            },
                            line: None,
                            col: None,
                            selector: Some("body".into()),
                            viewport: None,
                            message: "Captured screenshot rendered as a uniform solid single-color blank screen".into(),
                            hint: Some("Check for full-screen opaque overlays, root opacity: 0, or failed initial paint.".into()),
                        });
                    }
                }
                if let Some(tmp) = temp_blank_shot {
                    let _ = std::fs::remove_file(tmp);
                }
            }

            // Optional Layer 3.2: Screenshot Visual Regression Diff against `--baseline`
            if let Some(ref base_png) = baseline_path {
                checks_total += 1;
                let max_pct = opts
                    .max_diff_pct
                    .or(spec_file.verify.max_diff_pct)
                    .unwrap_or(1.0);
                if !base_png.is_file() {
                    raw_findings.push(Finding {
                        rule: "ui.visual_baseline_missing".into(),
                        severity: Severity::Blocker,
                        layer: "runtime".into(),
                        file: Some(base_png.to_string_lossy().into_owned()),
                        line: None,
                        col: None,
                        selector: None,
                        viewport: None,
                        message: format!(
                            "Visual baseline PNG does not exist: {}",
                            base_png.display()
                        ),
                        hint: Some(format!(
                            "Capture a baseline first with: potto verify --screenshot {}",
                            base_png.display()
                        )),
                    });
                } else if let Some(ref actual_png) = saved_screenshot {
                    let diff_res = visual_diff::compare_png_files_with_masks(
                        base_png,
                        std::path::Path::new(actual_png),
                        max_pct,
                        opts.diff_out.as_deref(),
                        &collected_mask_rects,
                    )?;
                    if !diff_res.ok {
                        raw_findings.push(Finding {
                            rule: "ui.visual_regression".into(),
                            severity: Severity::Blocker,
                            layer: "runtime".into(),
                            file: Some(actual_png.clone()),
                            line: None,
                            col: None,
                            selector: None,
                            viewport: None,
                            message: if !diff_res.dimensions_match {
                                format!(
                                    "Screenshot dimensions changed: baseline {}x{} vs actual {}x{}",
                                    diff_res.baseline_width,
                                    diff_res.baseline_height,
                                    diff_res.actual_width,
                                    diff_res.actual_height
                                )
                            } else {
                                format!(
                                    "Visual diff {:.2}% ({} changed px) exceeded max_diff_pct {:.2}%",
                                    diff_res.diff_pct, diff_res.changed_pixels, diff_res.max_diff_pct
                                )
                            },
                            hint: Some("Inspect screenshot or pass --diff-out <png>, or update the baseline PNG if this visual change is intentional.".into()),
                        });
                    }
                    visual_diff_outcome = Some(diff_res);
                } else {
                    raw_findings.push(Finding {
                        rule: "ui.visual_capture_failed".into(),
                        severity: Severity::Blocker,
                        layer: "runtime".into(),
                        file: None,
                        line: None,
                        col: None,
                        selector: None,
                        viewport: None,
                        message: "Failed to capture current PNG screenshot for visual baseline comparison".into(),
                        hint: Some("Ensure headless WebView rendered cleanly before comparing against --baseline.".into()),
                    });
                }
            }

            // Optional Layer 3.5: Seeded Interactive Fuzzing (`--fuzz N`)
            let fuzz_n = opts.fuzz_steps.or(spec_file.verify.fuzz_steps).unwrap_or(0);
            if fuzz_n > 0 {
                checks_total += 1;
                let seed = opts.fuzz_seed.or(spec_file.verify.fuzz_seed).unwrap_or(42);
                let res = contracts::run_fuzz(&app_dir, fuzz_n, seed, profile)?;
                if let Some(ref ce) = res.counterexample {
                    raw_findings.push(ce.clone());
                }
                fuzz_outcome = Some(res);
            }
        }
    }

    // Apply auditable `[[allow]]` exemptions cleanly
    let mut blockers = Vec::new();
    let mut advisories = Vec::new();
    let mut exempted = Vec::new();

    for f in raw_findings {
        if let Some(rule) = match_allow(&f, &allows) {
            exempted.push(ExemptedFinding {
                finding: f,
                allow_rule: rule.rule.clone(),
                reason: if rule.reason.is_empty() {
                    "Exempted in potto.verify.toml".into()
                } else {
                    rule.reason.clone()
                },
            });
            continue;
        }
        match f.severity {
            Severity::Blocker => blockers.push(f),
            Severity::Advisory => advisories.push(f),
        }
    }

    let contracts_total = contract_outcomes.len();
    let contracts_passed = contract_outcomes.iter().filter(|c| c.ok).count();
    let failed_unique_rules: std::collections::BTreeSet<(&str, Option<&str>)> = blockers
        .iter()
        .map(|b| (b.rule.as_str(), b.viewport.as_deref()))
        .collect();
    let checks_passed = checks_total.saturating_sub(failed_unique_rules.len());
    let ok = blockers.is_empty();

    let regression = prev_verdict
        .as_ref()
        .map(|v| v.ok && (!v.static_only || opts.static_only))
        .unwrap_or(false)
        && !ok;
    let snapshots = SnapshotStore::new(&app_dir);
    if let (true, Some(id)) = (ok, &snapshot_id) {
        snapshots.mark_verified(id)?;
    }
    let rollback_hint = regression.then(|| {
        let good = snapshots.verified().or_else(|| {
            // A verdict of potto 0.9.0 or older, which did not mark the snapshot.
            let id = prev_verdict.as_ref()?.snapshot_id.as_ref()?;
            snapshots.list().ok()?.into_iter().find(|meta| &meta.id == id)
        });
        match good {
            Some(good) => format!(
                "Previously passing verdict regressed. Run `potto rollback \"{}\" {}` to restore the version that passed; the current one is kept as a snapshot.",
                app_dir.display(),
                good.id
            ),
            None => "Previously passing verdict regressed. There is no snapshot of the version that passed.".into(),
        }
    });

    let timestamp_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    // Re-hash after writing any in-app screenshot/diff so `potto verify --screenshot shot.png &&
    // potto pack --verified` never treats verify's own PNG outputs as a source edit.
    let wrote_contract_shot = spec_file.contract.iter().any(|c| c.screenshot.is_some());
    if saved_screenshot.is_some()
        || saved_initial_screenshot.is_some()
        || wrote_contract_shot
        || opts.diff_out.is_some()
    {
        if let Ok(refreshed) = compute_source_sha256(&app_dir) {
            source_sha256 = refreshed;
        }
    }

    let verdict = Verdict {
        schema: 1,
        ok,
        app_id: manifest.id,
        profile,
        static_only: opts.static_only,
        source_sha256,
        timestamp_unix,
        duration_ms: started.elapsed().as_millis(),
        summary: VerifySummary {
            checks_total,
            checks_passed,
            blockers: blockers.len(),
            advisories: advisories.len(),
            exempted: exempted.len(),
            contracts_total,
            contracts_passed,
            fuzz_steps: fuzz_outcome.as_ref().map(|f| f.steps_executed).unwrap_or(0),
        },
        perf: perf_metrics,
        viewports: viewport_summaries,
        visual_diff: visual_diff_outcome,
        blockers,
        advisories,
        exempted,
        contracts: contract_outcomes,
        fuzz: fuzz_outcome,
        regression,
        rollback_hint,
        snapshot_id,
        initial_screenshot: saved_initial_screenshot,
        screenshot: saved_screenshot,
    };

    let _ = save_verdict(&app_dir, &verdict, opts.verdict_out.as_deref())?;
    Ok(verdict)
}

fn collect_runtime_findings(
    report: &Value,
    viewport: &str,
    profile: VerifyProfile,
    out: &mut Vec<Finding>,
) {
    // 0. Native WebView renderer crash observability (`webViewWebContentProcessDidTerminate:`)
    if let Some(crashes) = report.get("renderer_crashes").and_then(Value::as_array) {
        for c in crashes {
            if let Some(msg) = c.as_str() {
                out.push(Finding {
                    rule: "runtime.renderer_crashed".into(),
                    severity: Severity::Blocker,
                    layer: "runtime".into(),
                    file: None,
                    line: None,
                    col: None,
                    selector: None,
                    viewport: Some(viewport.into()),
                    message: msg.to_string(),
                    hint: Some(
                        "Reduce WebGL/2D canvas texture allocations, Retina backing-store sizes, or unbounded memory growth."
                            .into(),
                    ),
                });
            }
        }
    }

    // 1. Runtime / Resource / Console Errors
    if let Some(errs) = report.get("errors").and_then(Value::as_array) {
        for err in errs {
            let stage = err
                .get("stage")
                .and_then(Value::as_str)
                .unwrap_or("runtime");
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("runtime error")
                .to_string();
            let file = err
                .get("file")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(String::from);
            let line = err
                .get("line")
                .and_then(Value::as_u64)
                .filter(|&n| n > 0)
                .map(|n| n as usize);
            let col = err
                .get("col")
                .and_then(Value::as_u64)
                .filter(|&n| n > 0)
                .map(|n| n as usize);

            match stage {
                "runtime" => {
                    let lower = msg.to_ascii_lowercase();
                    let hint = if lower.contains("unsafe-eval")
                        || lower.contains("evalerror")
                        || lower.contains("refused to evaluate a string")
                    {
                        "Potto enforces strict zero-eval CSP (`script-src 'self'`). Use a CSP-safe module/polyfill (e.g. precompiled templates/AST evaluator instead of `new Function`/`eval`)."
                    } else {
                        "Fix the uncaught JS exception or unhandled promise rejection."
                    };
                    out.push(Finding {
                        rule: "runtime.uncaught_error".into(),
                        severity: Severity::Blocker,
                        layer: "runtime".into(),
                        file,
                        line,
                        col,
                        selector: None,
                        viewport: Some(viewport.into()),
                        message: msg,
                        hint: Some(hint.into()),
                    });
                }
                "resource"
                    if err.get("kind").and_then(Value::as_str) == Some("ContentSecurityPolicy") =>
                {
                    out.push(Finding {
                        rule: "runtime.blocked_by_app_csp".into(),
                        severity: if profile == VerifyProfile::Strict {
                            Severity::Blocker
                        } else {
                            Severity::Advisory
                        },
                        layer: "runtime".into(),
                        file,
                        line,
                        col,
                        selector: None,
                        viewport: Some(viewport.into()),
                        message: msg,
                        hint: Some("Potto applies the <meta http-equiv=\"Content-Security-Policy\"> of the page on top of its own. Allow this source there, or remove the tag if it was written for another platform.".into()),
                    });
                }
                "resource" => {
                    let is_local = file
                        .as_deref()
                        .map(|u| {
                            u.starts_with("potto://")
                                || u.starts_with("https://potto.")
                                || u.starts_with('/')
                                || u.starts_with("./")
                        })
                        .unwrap_or(true);
                    let severity = if is_local || profile == VerifyProfile::Strict {
                        Severity::Blocker
                    } else {
                        Severity::Advisory
                    };
                    out.push(Finding {
                        rule: if is_local {
                            "runtime.missing_local_resource".into()
                        } else {
                            "runtime.external_resource_failed".into()
                        },
                        severity,
                        layer: "runtime".into(),
                        file,
                        line,
                        col,
                        selector: None,
                        viewport: Some(viewport.into()),
                        message: msg,
                        hint: if is_local {
                            Some("Ensure the referenced local asset exists in your app directory.".into())
                        } else {
                            Some("External resource failed to load (Advisory in migrated/standard; bundle locally for offline reliability).".into())
                        },
                    });
                }
                _ => {
                    // `console.error`: Advisory in migrated & standard; Blocker in strict.
                    // ALSO promote fatal JS error types (`EvalError`/`TypeError`/`ReferenceError`/
                    // `SyntaxError`) to Blocker when the page is effectively blank/unmounted so
                    // framework-caught crash white-screens never return a false `ok: true`.
                    let dom_nodes = report
                        .get("perf")
                        .and_then(|p| p.get("dom_nodes"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let interactive_empty = report
                        .get("interactive_targets")
                        .and_then(Value::as_array)
                        .map(|a| a.is_empty())
                        .unwrap_or(true);
                    let has_empty_root = report
                        .get("layout_issues")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter().any(|li| {
                                li.get("code").and_then(Value::as_str) == Some("EMPTY_ROOT")
                            })
                        })
                        .unwrap_or(false);
                    let is_fatal_js_err = msg.contains("EvalError:")
                        || msg.contains("TypeError:")
                        || msg.contains("ReferenceError:")
                        || msg.contains("SyntaxError:");
                    let blank_crash = (has_empty_root || (dom_nodes <= 40 && interactive_empty))
                        && is_fatal_js_err;
                    let severity = if profile == VerifyProfile::Strict || blank_crash {
                        Severity::Blocker
                    } else {
                        Severity::Advisory
                    };
                    out.push(Finding {
                        rule: "runtime.console_error".into(),
                        severity,
                        layer: "runtime".into(),
                        file,
                        line,
                        col,
                        selector: None,
                        viewport: Some(viewport.into()),
                        message: msg,
                        hint: Some(if blank_crash {
                            "Fatal JS error logged via console.error while page root rendered blank/empty.".into()
                        } else {
                            "Logged via console.error (Advisory in migrated/standard; Blocker only in strict).".into()
                        }),
                    });
                }
            }
        }
    }

    // 1b. Protocol-level 4xx/5xx local & package requests captured by Rust custom scheme handler
    // (gives exact failing module URLs even when WKWebView only logs generic "Load failed").
    if let Some(failed) = report.get("failed_requests").and_then(Value::as_array) {
        let already_reported: std::collections::BTreeSet<String> = out
            .iter()
            .filter(|f| f.rule == "runtime.missing_local_resource")
            .filter_map(|f| f.file.clone())
            .collect();
        for req in failed {
            let status = req.get("status").and_then(Value::as_u64).unwrap_or(404);
            let Some(path) = req.get("path").and_then(Value::as_str) else {
                continue;
            };
            let clean_path = path.split(['?', '#']).next().unwrap_or(path);
            let is_css = clean_path.to_ascii_lowercase().ends_with(".css");
            if is_css {
                out.push(Finding {
                    rule: "runtime.stylesheet_failed".into(),
                    severity: Severity::Blocker,
                    layer: "runtime".into(),
                    file: Some(path.to_string()),
                    line: None,
                    col: None,
                    selector: Some("link".into()),
                    viewport: Some(viewport.into()),
                    message: format!("Local stylesheet request failed with HTTP {status}: {path}"),
                    hint: Some("Verify the stylesheet file exists and is valid CSS.".into()),
                });
            }
            if already_reported
                .iter()
                .any(|u| u == path || u.ends_with(path))
            {
                continue;
            }
            out.push(Finding {
                rule: "runtime.missing_local_resource".into(),
                severity: Severity::Blocker,
                layer: "runtime".into(),
                file: Some(path.to_string()),
                line: None,
                col: None,
                selector: None,
                viewport: Some(viewport.into()),
                message: format!("Local/package request failed with HTTP {status}: {path}"),
                hint: Some("Check that this local file or mirrored package asset exists and fix the broken import/URL.".into()),
            });
        }
    }

    // 2. Layout & Geometry Invariants (overlay-aware & profile-calibrated!)
    if let Some(issues) = report.get("layout_issues").and_then(Value::as_array) {
        for issue in issues {
            let code = issue.get("code").and_then(Value::as_str).unwrap_or("");
            match code {
                "EMPTY_ROOT" => {
                    out.push(Finding {
                        rule: "ui.empty_root".into(),
                        severity: Severity::Blocker,
                        layer: "runtime".into(),
                        file: None,
                        line: None,
                        col: None,
                        selector: Some("body".into()),
                        viewport: Some(viewport.into()),
                        message: "Document body rendered no visible elements or text".into(),
                        hint: Some(
                            "Verify your entry script mounted UI cleanly without crashing.".into(),
                        ),
                    });
                }
                "ELEMENT_OVERLAP" => {
                    // Intentional floating overlays/modals/toolbars are NEVER blockers in any profile!
                    if issue.get("intentional_overlay").and_then(Value::as_bool) == Some(true) {
                        continue;
                    }
                    let sels = issue
                        .get("selectors")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter_map(Value::as_str)
                                .collect::<Vec<_>>()
                                .join(" <-> ")
                        })
                        .unwrap_or_default();
                    let area = issue
                        .get("overlap_area_px")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let severity = match profile {
                        VerifyProfile::Migrated => Severity::Advisory,
                        VerifyProfile::Standard | VerifyProfile::Strict => Severity::Blocker,
                    };
                    out.push(Finding {
                        rule: "ui.no_overlap".into(),
                        severity,
                        layer: "runtime".into(),
                        file: None,
                        line: None,
                        col: None,
                        selector: if sels.is_empty() { None } else { Some(sels.clone()) },
                        viewport: Some(viewport.into()),
                        message: format!(
                            "Interactive controls overlap by {area} px² ({sels})"
                        ),
                        hint: Some("Adjust layout spacing, or mark intentional floating overlays with `position: fixed`/z-index or `[[allow]]` in potto.verify.toml.".into()),
                    });
                }
                "TITLEBAR_OCCLUSION" => {
                    let tag = issue
                        .get("tag")
                        .and_then(Value::as_str)
                        .unwrap_or("control");
                    let sel = issue
                        .get("selector")
                        .and_then(Value::as_str)
                        .map(String::from)
                        .or_else(|| {
                            issue
                                .get("id")
                                .and_then(Value::as_str)
                                .map(|i| format!("#{i}"))
                        })
                        .unwrap_or_else(|| tag.to_string());
                    let rect = issue
                        .get("rect")
                        .map(|r| r.to_string())
                        .unwrap_or_else(|| "[0,0,0,0]".into());
                    let severity = match profile {
                        VerifyProfile::Migrated => Severity::Advisory,
                        VerifyProfile::Standard | VerifyProfile::Strict => Severity::Blocker,
                    };
                    out.push(Finding {
                        rule: "ui.titlebar_occlusion".into(),
                        severity,
                        layer: "runtime".into(),
                        file: None,
                        line: None,
                        col: None,
                        selector: Some(sel.clone()),
                        viewport: Some(viewport.into()),
                        message: format!(
                            "Interactive control `{sel}` at {rect} collides with overlay titlebar traffic-light zone (0..76 × 0..34)"
                        ),
                        hint: Some(
                            "Pad top controls by `var(--potto-titlebar-safe-left, 78px)` (or `var(--potto-titlebar-safe-top, 38px)`), or set `titlebar = \"native\"` in app.toml."
                                .into(),
                        ),
                    });
                }
                "VIEWPORT_OVERFLOW" => {
                    let px = issue
                        .get("overflow_px")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let axis = issue.get("axis").and_then(Value::as_str).unwrap_or("x");
                    let clipped_by = issue.get("clipped_by").and_then(Value::as_str);
                    let tag = issue
                        .get("tag")
                        .and_then(Value::as_str)
                        .unwrap_or("element");
                    let sel = issue
                        .get("selector")
                        .and_then(Value::as_str)
                        .map(String::from)
                        .or_else(|| {
                            issue
                                .get("id")
                                .and_then(Value::as_str)
                                .map(|i| format!("#{i}"))
                        })
                        .unwrap_or_else(|| tag.to_string());
                    let severity = match profile {
                        VerifyProfile::Migrated => Severity::Advisory,
                        VerifyProfile::Standard | VerifyProfile::Strict => Severity::Blocker,
                    };
                    let (message, hint) = match (axis, clipped_by) {
                        ("y", Some(parent)) => (
                            format!("Element `{sel}` overflows container `{parent}` vertically by {px}px (clipped by overflow: hidden)"),
                            "Allow vertical scrolling (`overflow-y: auto`), set `min-height: 0` on flex/grid children, or fit content inside container height.",
                        ),
                        ("y", None) => (
                            format!("Element `{sel}` overflows fixed desktop viewport vertically by {px}px"),
                            "Allow vertical scrolling (`overflow-y: auto`), constrain `<canvas>`/flex children with `min-height: 0`, or increase window height.",
                        ),
                        (_, Some(parent)) => (
                            format!("Element `{sel}` overflows container `{parent}` horizontally by {px}px (clipped by overflow: hidden)"),
                            "Allow horizontal scrolling (`overflow-x: auto`), wrap controls (`flex-wrap: wrap`), or reduce width.",
                        ),
                        _ => (
                            format!("Element `{sel}` overflows viewport horizontally by {px}px"),
                            "Wrap in an overflow-x scroll container or fit within viewport width.",
                        ),
                    };
                    out.push(Finding {
                        rule: "ui.no_overflow".into(),
                        severity,
                        layer: "runtime".into(),
                        file: None,
                        line: None,
                        col: None,
                        selector: Some(sel),
                        viewport: Some(viewport.into()),
                        message,
                        hint: Some(hint.into()),
                    });
                }
                "TEXT_TRUNCATION" => {
                    let txt = issue.get("text").and_then(Value::as_str).unwrap_or("");
                    let tag = issue
                        .get("tag")
                        .and_then(Value::as_str)
                        .unwrap_or("element");
                    let sel = issue.get("selector").and_then(Value::as_str).unwrap_or(tag);
                    let severity = match profile {
                        VerifyProfile::Migrated => Severity::Advisory,
                        VerifyProfile::Standard | VerifyProfile::Strict => Severity::Blocker,
                    };
                    out.push(Finding {
                        rule: "ui.no_text_truncation".into(),
                        severity,
                        layer: "runtime".into(),
                        file: None,
                        line: None,
                        col: None,
                        selector: Some(sel.into()),
                        viewport: Some(viewport.into()),
                        message: format!("Clipped text in `{sel}`: \"{txt}\""),
                        hint: Some("Give the container more space, allow wrapping, or set `text-overflow: ellipsis` / `data-potto-ellipsis-ok`.".into()),
                    });
                }
                "ZERO_SIZE_VISIBLE" => {
                    let tag = issue
                        .get("tag")
                        .and_then(Value::as_str)
                        .unwrap_or("element");
                    let sel = issue
                        .get("selector")
                        .and_then(Value::as_str)
                        .map(String::from)
                        .or_else(|| {
                            issue
                                .get("id")
                                .and_then(Value::as_str)
                                .map(|i| format!("#{i}"))
                        })
                        .unwrap_or_else(|| tag.to_string());
                    let severity = match profile {
                        VerifyProfile::Strict => Severity::Blocker,
                        VerifyProfile::Migrated | VerifyProfile::Standard => Severity::Advisory,
                    };
                    out.push(Finding {
                        rule: "ui.zero_size_visible".into(),
                        severity,
                        layer: "runtime".into(),
                        file: None,
                        line: None,
                        col: None,
                        selector: Some(sel.clone()),
                        viewport: Some(viewport.into()),
                        message: format!("Visible interactive/media element `{sel}` rendered with 0 width or height"),
                        hint: Some("Check CSS flex/grid sizing or hide inactive panels with `display: none`.".into()),
                    });
                }
                "BROKEN_IMAGE" => {
                    let sel = issue
                        .get("selector")
                        .and_then(Value::as_str)
                        .unwrap_or("img");
                    let src = issue.get("src").and_then(Value::as_str).unwrap_or("");
                    let severity = match profile {
                        VerifyProfile::Migrated => Severity::Advisory,
                        VerifyProfile::Standard | VerifyProfile::Strict => Severity::Blocker,
                    };
                    out.push(Finding {
                        rule: "ui.broken_image".into(),
                        severity,
                        layer: "runtime".into(),
                        file: if src.is_empty() { None } else { Some(src.to_string()) },
                        line: None,
                        col: None,
                        selector: Some(sel.into()),
                        viewport: Some(viewport.into()),
                        message: format!("Visible image `{sel}` failed to decode (naturalWidth == 0): {src}"),
                        hint: Some("Verify image path/bytes, declare dynamic asset folders in `[build].raw_dirs`, or mark intentional placeholders with `data-potto-ignore-image`.".into()),
                    });
                }
                "STYLESHEET_FAILED" => {
                    let href = issue.get("href").and_then(Value::as_str).unwrap_or("");
                    let already = out.iter().any(|f| {
                        f.rule == "runtime.stylesheet_failed"
                            && f.file
                                .as_deref()
                                .map(|p| href.ends_with(p) || p.ends_with(href))
                                .unwrap_or(false)
                    });
                    if already {
                        continue;
                    }
                    let sel = issue
                        .get("selector")
                        .and_then(Value::as_str)
                        .unwrap_or("link");
                    out.push(Finding {
                        rule: "runtime.stylesheet_failed".into(),
                        severity: Severity::Blocker,
                        layer: "runtime".into(),
                        file: if href.is_empty() {
                            None
                        } else {
                            Some(href.to_string())
                        },
                        line: None,
                        col: None,
                        selector: Some(sel.into()),
                        viewport: Some(viewport.into()),
                        message: format!("Local stylesheet failed to load: {href}"),
                        hint: Some("Verify the stylesheet file exists and is valid CSS.".into()),
                    });
                }
                "FONT_LOAD_FAILED" => {
                    let family = issue
                        .get("family")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown");
                    let severity = match profile {
                        VerifyProfile::Strict => Severity::Blocker,
                        VerifyProfile::Migrated | VerifyProfile::Standard => Severity::Advisory,
                    };
                    out.push(Finding {
                        rule: "ui.font_load_failed".into(),
                        severity,
                        layer: "runtime".into(),
                        file: None,
                        line: None,
                        col: None,
                        selector: Some(family.into()),
                        viewport: Some(viewport.into()),
                        message: format!("Web font face `{family}` failed to load"),
                        hint: Some("Bundle `.woff2` fonts locally or verify `potto sync` mirrored CSS font URLs.".into()),
                    });
                }
                "PLACEHOLDER_LEAK" => {
                    let sel = issue
                        .get("selector")
                        .and_then(Value::as_str)
                        .unwrap_or("element");
                    let token = issue
                        .get("token")
                        .and_then(Value::as_str)
                        .unwrap_or("undefined");
                    let txt = issue.get("text").and_then(Value::as_str).unwrap_or("");
                    let severity = match profile {
                        VerifyProfile::Migrated => Severity::Advisory,
                        VerifyProfile::Standard | VerifyProfile::Strict => Severity::Blocker,
                    };
                    out.push(Finding {
                        rule: "ui.placeholder_leak".into(),
                        severity,
                        layer: "runtime".into(),
                        file: None,
                        line: None,
                        col: None,
                        selector: Some(sel.into()),
                        viewport: Some(viewport.into()),
                        message: format!("Unintended JS value `{token}` rendered in `{sel}`: \"{txt}\""),
                        hint: Some("Guard missing/NaN values before rendering, or mark intentional technical strings with `data-potto-ignore-text`.".into()),
                    });
                }
                _ => {}
            }
        }
    }

    // 3. Whole-viewport horizontal overflow (`window.viewport_overflow_x`)
    let vp_ov_x = report
        .get("window")
        .and_then(|w| w.get("viewport_overflow_x"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if vp_ov_x > 4 {
        let severity = match profile {
            VerifyProfile::Migrated => Severity::Advisory,
            VerifyProfile::Standard | VerifyProfile::Strict => Severity::Blocker,
        };
        out.push(Finding {
            rule: "ui.viewport_overflow_x".into(),
            severity,
            layer: "runtime".into(),
            file: None,
            line: None,
            col: None,
            selector: Some("html".into()),
            viewport: Some(viewport.into()),
            message: format!("Document overflows viewport horizontally by {vp_ov_x}px at {viewport}"),
            hint: Some("Eliminate wide fixed-width blocks or add responsive breakpoints / overflow-x containers.".into()),
        });
    }

    // 4. Blank visible `<canvas>` check (Advisory in standard/migrated, Blocker in strict)
    if let Some(canvases) = report.get("canvases").and_then(Value::as_array) {
        for c in canvases {
            let non_blank = c.get("non_blank").and_then(Value::as_bool);
            let rect = c.get("rect").and_then(Value::as_array);
            let (cw, ch) = rect
                .filter(|r| r.len() == 4)
                .map(|r| (r[2].as_u64().unwrap_or(0), r[3].as_u64().unwrap_or(0)))
                .unwrap_or((0, 0));
            if non_blank == Some(false) && cw >= 32 && ch >= 32 {
                let sel = c
                    .get("selector")
                    .and_then(Value::as_str)
                    .unwrap_or("canvas");
                let severity = match profile {
                    VerifyProfile::Strict => Severity::Blocker,
                    VerifyProfile::Migrated | VerifyProfile::Standard => Severity::Advisory,
                };
                out.push(Finding {
                    rule: "ui.blank_canvas".into(),
                    severity,
                    layer: "runtime".into(),
                    file: None,
                    line: None,
                    col: None,
                    selector: Some(sel.into()),
                    viewport: Some(viewport.into()),
                    message: format!("Visible canvas `{sel}` ({cw}x{ch}) rendered completely blank"),
                    hint: Some("Verify chart/WebGL draw calls completed or exempt intentional blank drawing canvases via [[allow]].".into()),
                });
            }
        }
    }
}

fn evaluate_perf_budgets(
    perf: &PerfMetrics,
    max_dom_nodes: Option<usize>,
    max_load_ms: Option<u64>,
    checks_total: &mut usize,
    out: &mut Vec<Finding>,
) {
    if let Some(limit) = max_dom_nodes {
        *checks_total += 1;
        if perf.dom_nodes > limit {
            out.push(Finding {
                rule: "perf.dom_budget".into(),
                severity: Severity::Blocker,
                layer: "runtime".into(),
                file: None,
                line: None,
                col: None,
                selector: None,
                viewport: None,
                message: format!("DOM node count {} exceeded max_dom_nodes budget {limit}", perf.dom_nodes),
                hint: Some("Virtualize long lists or increase [verify] max_dom_nodes in potto.verify.toml.".into()),
            });
        }
    } else if perf.dom_nodes > 5000 {
        out.push(Finding {
            rule: "perf.dom_nodes_high".into(),
            severity: Severity::Advisory,
            layer: "runtime".into(),
            file: None,
            line: None,
            col: None,
            selector: None,
            viewport: None,
            message: format!(
                "High DOM node count ({}) may affect frame times",
                perf.dom_nodes
            ),
            hint: Some(
                "Consider list virtualization if scrolling feels heavy (Advisory only).".into(),
            ),
        });
    }

    if let (Some(limit), Some(load_ms)) = (max_load_ms, perf.load_ms) {
        *checks_total += 1;
        if load_ms > limit {
            out.push(Finding {
                rule: "perf.load_budget".into(),
                severity: Severity::Blocker,
                layer: "runtime".into(),
                file: None,
                line: None,
                col: None,
                selector: None,
                viewport: None,
                message: format!("Initial page load {load_ms}ms exceeded max_load_ms budget {limit}ms"),
                hint: Some("Reduce synchronous boot work or adjust [verify] max_load_ms in potto.verify.toml.".into()),
            });
        }
    }
}

fn wait_for_bootstrap_ipc_quiescence(app_dir: &std::path::Path) {
    let deadline = Instant::now() + std::time::Duration::from_millis(3000);
    let probe = r#"return window.__pottoInternal?.rpcStats ? window.__pottoInternal.rpcStats() : { pending: 0, total: 0, quietMs: 999999 };"#;
    let mut first = true;
    while Instant::now() < deadline {
        let Ok((rep, _)) = client::ensure_session_and_send(
            app_dir,
            true,
            SessionCommand::Act {
                action: json!({ "op": "eval_js", "code": probe }),
            },
        ) else {
            return;
        };
        let val = rep.data.get("value");
        let pending = val
            .and_then(|v| v.get("pending"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let total = val
            .and_then(|v| v.get("total"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let quiet_ms = val
            .and_then(|v| v.get("quietMs"))
            .and_then(Value::as_u64)
            .unwrap_or(999_999);
        if pending == 0 && (total == 0 || quiet_ms >= 100) {
            if first && total == 0 {
                first = false;
                std::thread::sleep(std::time::Duration::from_millis(35));
                continue;
            }
            return;
        }
        first = false;
        std::thread::sleep(std::time::Duration::from_millis(35));
    }
}

pub fn bail_if_failed(verdict: &Verdict) -> Result<()> {
    if !verdict.ok {
        bail!(
            "potto verify failed ({} blocker(s), {} advisory, {}/{} contracts passed)",
            verdict.summary.blockers,
            verdict.summary.advisories,
            verdict.summary.contracts_passed,
            verdict.summary.contracts_total
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_findings_profile_matrix_covers_all_media_layout_and_error_rules() {
        let report = json!({
            "window": { "width": 390, "height": 844, "viewport_overflow_x": 42 },
            "perf": { "dom_nodes": 120, "load_ms": 30 },
            "errors": [
                { "stage": "runtime", "message": "ReferenceError: foo is not defined", "file": "app.js", "line": 3, "col": 5 },
                { "stage": "resource", "message": "404", "file": "potto://app/missing.png" },
                { "stage": "resource", "message": "CDN timeout", "file": "https://cdn.example.com/x.png" },
                { "stage": "resource", "kind": "ContentSecurityPolicy", "message": "blocked eval", "file": "" },
                { "stage": "console", "message": "React hydration note" }
            ],
            "failed_requests": [
                { "status": 404, "path": "/missing.png" },
                { "status": 404, "path": "/__pkg__/missing-chunk.mjs" }
            ],
            "canvases": [
                { "selector": "#chart-dead", "rect": [0, 0, 300, 200], "non_blank": false },
                { "selector": "#tiny-spacer", "rect": [0, 0, 16, 16], "non_blank": false },
                { "selector": "#chart-live", "rect": [0, 0, 300, 200], "non_blank": true }
            ],
            "layout_issues": [
                { "code": "ELEMENT_OVERLAP", "selectors": ["#a", "#b"], "intentional_overlay": false, "overlap_area_px": 200 },
                { "code": "ELEMENT_OVERLAP", "selectors": ["#modal", "#bg"], "intentional_overlay": true, "overlap_area_px": 5000 },
                { "code": "TITLEBAR_OCCLUSION", "tag": "button", "selector": "#btn-prev", "rect": [18, 12, 30, 32] },
                { "code": "VIEWPORT_OVERFLOW", "axis": "y", "clipped_by": "div.gallery-wrap", "tag": "button", "selector": "#skip-btn", "overflow_px": 36 },
                { "code": "BROKEN_IMAGE", "selector": "#hero-img", "src": "./broken.png" },
                { "code": "STYLESHEET_FAILED", "selector": "link", "href": "potto://app/bad.css" },
                { "code": "FONT_LOAD_FAILED", "family": "Inter" },
                { "code": "PLACEHOLDER_LEAK", "selector": "#kpi-pct", "token": "undefined", "text": "undefined%" },
                { "code": "TEXT_TRUNCATION", "tag": "span", "selector": ".badge-title", "text": "Long clipped label" },
                { "code": "ZERO_SIZE_VISIBLE", "tag": "button", "selector": "#collapsed-btn" }
            ],
            "interactive_targets": [{ "ref": "@e1" }]
        });

        let mut std_out = Vec::new();
        collect_runtime_findings(&report, "390x844", VerifyProfile::Standard, &mut std_out);

        // Intentional overlay must NEVER appear
        assert!(!std_out.iter().any(|f| f.message.contains("#modal")));
        // Duplicate /missing.png from resource + failed_requests must be deduplicated; missing-chunk.mjs reported
        assert_eq!(
            std_out
                .iter()
                .filter(|f| f.rule == "runtime.missing_local_resource")
                .count(),
            2
        );
        // Blockers in Standard: uncaught_error, missing_local_resource(x2), real overlap, titlebar_occlusion, no_overflow, viewport_overflow_x, no_text_truncation, broken_image, stylesheet_failed, placeholder_leak
        for rule in [
            "runtime.uncaught_error",
            "runtime.missing_local_resource",
            "ui.no_overlap",
            "ui.titlebar_occlusion",
            "ui.no_overflow",
            "ui.viewport_overflow_x",
            "ui.no_text_truncation",
            "ui.broken_image",
            "runtime.stylesheet_failed",
            "ui.placeholder_leak",
        ] {
            assert!(
                std_out
                    .iter()
                    .any(|f| f.rule == rule && f.severity == Severity::Blocker),
                "expected Blocker for {rule} in Standard, got: {std_out:?}"
            );
        }
        // Advisories in Standard: external_resource_failed, console_error, font_load_failed, zero_size_visible, blank_canvas (only #chart-dead, not #tiny-spacer!)
        assert_eq!(
            std_out
                .iter()
                .filter(|f| f.rule == "ui.blank_canvas")
                .count(),
            1
        );
        assert_eq!(
            std_out
                .iter()
                .find(|f| f.rule == "ui.no_text_truncation")
                .unwrap()
                .selector
                .as_deref(),
            Some(".badge-title")
        );
        for rule in [
            "runtime.external_resource_failed",
            "runtime.blocked_by_app_csp",
            "runtime.console_error",
            "ui.font_load_failed",
            "ui.zero_size_visible",
            "ui.blank_canvas",
        ] {
            assert!(
                std_out
                    .iter()
                    .any(|f| f.rule == rule && f.severity == Severity::Advisory),
                "expected Advisory for {rule} in Standard"
            );
        }

        // Strict promotes ALL advisories to Blocker
        let mut strict_out = Vec::new();
        collect_runtime_findings(&report, "390x844", VerifyProfile::Strict, &mut strict_out);
        assert!(strict_out.iter().all(|f| f.severity == Severity::Blocker));

        // Migrated softens layout/media rules to Advisory, while keeping uncaught/stylesheet/missing_local Blocker
        let mut mig_out = Vec::new();
        collect_runtime_findings(&report, "390x844", VerifyProfile::Migrated, &mut mig_out);
        for rule in [
            "ui.no_overlap",
            "ui.titlebar_occlusion",
            "ui.no_overflow",
            "ui.viewport_overflow_x",
            "ui.no_text_truncation",
            "ui.broken_image",
            "ui.placeholder_leak",
        ] {
            assert!(mig_out
                .iter()
                .any(|f| f.rule == rule && f.severity == Severity::Advisory));
        }
        for rule in [
            "runtime.uncaught_error",
            "runtime.stylesheet_failed",
            "runtime.missing_local_resource",
        ] {
            assert!(mig_out
                .iter()
                .any(|f| f.rule == rule && f.severity == Severity::Blocker));
        }
    }

    #[test]
    fn promotes_blank_screen_console_typeerror_to_blocker_even_in_migrated() {
        let report = json!({
            "perf": { "dom_nodes": 12 },
            "interactive_targets": [],
            "layout_issues": [{ "code": "EMPTY_ROOT" }],
            "errors": [
                { "stage": "console", "message": "TypeError: Cannot read properties of undefined (reading 'map')" }
            ]
        });
        let mut out = Vec::new();
        collect_runtime_findings(&report, "1280x720", VerifyProfile::Migrated, &mut out);
        assert!(out
            .iter()
            .any(|f| f.rule == "runtime.console_error" && f.severity == Severity::Blocker));
        assert!(out
            .iter()
            .any(|f| f.rule == "ui.empty_root" && f.severity == Severity::Blocker));
    }

    #[test]
    fn evaluate_perf_budgets_checks_dom_and_load_limits() {
        let perf = PerfMetrics {
            dom_nodes: 5200,
            load_ms: Some(900),
            dom_content_loaded_ms: Some(400),
            first_paint_ms: Some(500),
            js_heap_mb: Some(42.0),
        };
        let mut checks = 0;
        let mut out = Vec::new();
        evaluate_perf_budgets(&perf, None, None, &mut checks, &mut out);
        assert_eq!(checks, 0);
        assert!(out
            .iter()
            .any(|f| f.rule == "perf.dom_nodes_high" && f.severity == Severity::Advisory));

        out.clear();
        evaluate_perf_budgets(&perf, Some(3000), Some(500), &mut checks, &mut out);
        assert_eq!(checks, 2);
        assert!(out
            .iter()
            .any(|f| f.rule == "perf.dom_budget" && f.severity == Severity::Blocker));
        assert!(out
            .iter()
            .any(|f| f.rule == "perf.load_budget" && f.severity == Severity::Blocker));
    }
}
