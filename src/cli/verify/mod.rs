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
    compute_source_sha256, load_verdict, match_allow, parse_viewport, resolve_profile,
    save_verdict, ExemptedFinding, Finding, PerfMetrics, Severity, Verdict, VerifyProfile,
    VerifySpecFile, VerifySummary,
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
    pub baseline: Option<PathBuf>,
    pub max_diff_pct: Option<f64>,
    pub diff_out: Option<PathBuf>,
    pub verdict_out: Option<PathBuf>,
    pub wait_ms: Option<u64>,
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
    let mut visual_diff_outcome: Option<visual_diff::VisualDiffOutcome> = None;

    let baseline_path: Option<PathBuf> = opts.baseline.clone().or_else(|| {
        spec_file.verify.baseline.as_deref().map(|b| {
            let p = PathBuf::from(b);
            if p.is_absolute() { p } else { app_dir.join(p) }
        })
    });
    let effective_screenshot: Option<String> = opts.screenshot.clone().or_else(|| {
        baseline_path.as_ref().map(|_| {
            app_dir
                .join(".potto/verify-latest.png")
                .to_string_lossy()
                .into_owned()
        })
    });

    // Layer 1: Static AST / CSP / Permissions / Offline Dependency Proofs
    let static_res = static_audit::run_static_audit(&app_dir, &manifest, profile)?;
    checks_total += static_res.checks_run;
    raw_findings.extend(static_res.findings);

    // Layer 2 & 3: Headless Native WebView Invariants, Declarative Contracts, Optional Seeded Fuzz
    let mut saved_screenshot: Option<String> = None;
    if !opts.static_only && !static_res.has_syntax_errors {
        let _ = deps::ensure_synced(&app_dir, &manifest, false)?;
        let snap = SnapshotStore::new(&app_dir).capture()?;
        snapshot_id = Some(snap.id);

        let (eval_rep, _) =
            client::ensure_session_and_send(&app_dir, true, SessionCommand::Eval)?;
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
            // Optional settle delay (`--wait-ms` or `[verify] wait_ms`) so async bootstrap /
            // splash fades / debounced canvas layouts settle before the first inspect & screenshot.
            let settle_ms = opts.wait_ms.or(spec_file.verify.wait_ms).unwrap_or(0).min(15_000);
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
            // - Default is ONLY the app's own declared [window] dimensions (zero surprise mobile overflow on desktop apps!).
            let default_vp = (manifest.window.width, manifest.window.height);
            let mut viewports: Vec<(u32, u32)> = Vec::new();
            for raw_vp in &spec_file.verify.viewports {
                viewports.push(parse_viewport(raw_vp)?);
            }
            if viewports.is_empty() {
                viewports.push(default_vp);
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
                }
                let shot_arg = if vp_idx == 0 && spec_file.contract.is_empty() {
                    effective_screenshot.clone()
                } else {
                    None
                };
                let (insp_rep, _) = client::ensure_session_and_send(
                    &app_dir,
                    true,
                    SessionCommand::Inspect {
                        screenshot: shot_arg.clone(),
                    },
                )?;
                if vp_idx == 0
                    && shot_arg.is_some()
                    && insp_rep.ok
                    && insp_rep.data.get("screenshot_error").is_none()
                {
                    saved_screenshot = insp_rep
                        .data
                        .get("screenshot_path")
                        .or_else(|| insp_rep.data.get("screenshot"))
                        .and_then(Value::as_str)
                        .map(String::from)
                        .or(shot_arg);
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
                // 5 core runtime checks per viewport: runtime errors, resource loads, empty root, overlaps, overflow/clipping
                checks_total += 5;
                if !insp_rep.ok {
                    raw_findings.push(Finding {
                        rule: "runtime.inspect_failed".into(),
                        severity: Severity::Blocker,
                        layer: "runtime".into(),
                        file: None,
                        line: None,
                        col: None,
                        selector: None,
                        viewport: Some(vp_label),
                        message: insp_rep
                            .error
                            .unwrap_or_else(|| "inspect failed".into()),
                        hint: None,
                    });
                } else {
                    collect_runtime_findings(&insp_rep.data, &vp_label, profile, &mut raw_findings);
                }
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
            }

            // Layer 3: Declarative Behavioral Contracts (`[[contract]]` in potto.verify.toml)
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
                let outcome = contracts::run_contract(&app_dir, contract)?;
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
                        message: format!("Visual baseline PNG does not exist: {}", base_png.display()),
                        hint: Some(format!(
                            "Capture a baseline first with: potto verify --screenshot {}",
                            base_png.display()
                        )),
                    });
                } else if let Some(ref actual_png) = saved_screenshot {
                    let diff_res = visual_diff::compare_png_files(
                        base_png,
                        std::path::Path::new(actual_png),
                        max_pct,
                        opts.diff_out.as_deref(),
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
    let failed_unique_rules: std::collections::BTreeSet<&str> =
        blockers.iter().map(|b| b.rule.as_str()).collect();
    let checks_passed = checks_total.saturating_sub(failed_unique_rules.len());
    let ok = blockers.is_empty();

    let regression = prev_verdict
        .as_ref()
        .map(|v| v.ok && (!v.static_only || opts.static_only))
        .unwrap_or(false)
        && !ok;
    let rollback_hint = if regression {
        Some("Previously passing verdict regressed. Run `potto rollback` to restore the last verified snapshot.".into())
    } else {
        None
    };

    let timestamp_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    // Re-hash after writing any in-app screenshot so `potto verify --screenshot shot.png &&
    // potto pack --verified` never treats verify's own screenshot output as a source edit.
    if saved_screenshot.is_some() {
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
        visual_diff: visual_diff_outcome,
        blockers,
        advisories,
        exempted,
        contracts: contract_outcomes,
        fuzz: fuzz_outcome,
        regression,
        rollback_hint,
        snapshot_id,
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
    // 1. Runtime / Resource / Console Errors
    if let Some(errs) = report.get("errors").and_then(Value::as_array) {
        for err in errs {
            let stage = err.get("stage").and_then(Value::as_str).unwrap_or("runtime");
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
            let line = err.get("line").and_then(Value::as_u64).filter(|&n| n > 0).map(|n| n as usize);
            let col = err.get("col").and_then(Value::as_u64).filter(|&n| n > 0).map(|n| n as usize);

            match stage {
                "runtime" => {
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
                        hint: Some("Fix the uncaught JS exception or unhandled promise rejection.".into()),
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
                            a.iter()
                                .any(|li| li.get("code").and_then(Value::as_str) == Some("EMPTY_ROOT"))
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
            if already_reported.iter().any(|u| u == path || u.ends_with(path)) {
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
                        hint: Some("Verify your entry script mounted UI cleanly without crashing.".into()),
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
                    let area = issue.get("overlap_area_px").and_then(Value::as_u64).unwrap_or(0);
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
                "VIEWPORT_OVERFLOW" => {
                    let px = issue.get("overflow_px").and_then(Value::as_u64).unwrap_or(0);
                    let tag = issue.get("tag").and_then(Value::as_str).unwrap_or("element");
                    let id = issue.get("id").and_then(Value::as_str);
                    let sel = id.map(|i| format!("#{i}")).unwrap_or_else(|| tag.to_string());
                    let severity = match profile {
                        VerifyProfile::Strict => Severity::Blocker,
                        VerifyProfile::Migrated | VerifyProfile::Standard => Severity::Advisory,
                    };
                    out.push(Finding {
                        rule: "ui.no_overflow".into(),
                        severity,
                        layer: "runtime".into(),
                        file: None,
                        line: None,
                        col: None,
                        selector: Some(sel.clone()),
                        viewport: Some(viewport.into()),
                        message: format!("Element `{sel}` overflows viewport horizontally by {px}px"),
                        hint: Some("Wrap in an overflow-x scroll container or fit within viewport width.".into()),
                    });
                }
                "TEXT_TRUNCATION" => {
                    let txt = issue.get("text").and_then(Value::as_str).unwrap_or("");
                    let tag = issue.get("tag").and_then(Value::as_str).unwrap_or("element");
                    let severity = match profile {
                        VerifyProfile::Strict => Severity::Blocker,
                        VerifyProfile::Migrated | VerifyProfile::Standard => Severity::Advisory,
                    };
                    out.push(Finding {
                        rule: "ui.no_text_truncation".into(),
                        severity,
                        layer: "runtime".into(),
                        file: None,
                        line: None,
                        col: None,
                        selector: Some(tag.into()),
                        viewport: Some(viewport.into()),
                        message: format!("Clipped text in <{tag}>: \"{txt}\""),
                        hint: Some("Give the container more space, allow wrapping, or set `text-overflow: ellipsis` / `data-potto-ellipsis-ok`.".into()),
                    });
                }
                "ZERO_SIZE_VISIBLE" => {
                    let tag = issue.get("tag").and_then(Value::as_str).unwrap_or("element");
                    let id = issue.get("id").and_then(Value::as_str);
                    let sel = id.map(|i| format!("#{i}")).unwrap_or_else(|| tag.to_string());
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
                _ => {}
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
            message: format!("High DOM node count ({}) may affect frame times", perf.dom_nodes),
            hint: Some("Consider list virtualization if scrolling feels heavy (Advisory only).".into()),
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
