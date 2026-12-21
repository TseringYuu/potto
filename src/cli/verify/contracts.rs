use crate::cli::client;
use crate::cli::verify::spec::{
    ContractAction, ContractOutcome, ContractSpec, Finding, FuzzOutcome, FuzzStepRecord,
    PredicateOutcome, Severity, VerifyProfile,
};
use crate::host::SessionCommand;
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmpOp {
    Eq,
    Ne,
    Gt,
    Ge,
    Lt,
    Le,
}

impl CmpOp {
    fn eval_f64(self, lhs: f64, rhs: f64) -> bool {
        match self {
            Self::Eq => (lhs - rhs).abs() <= 1e-6,
            Self::Ne => (lhs - rhs).abs() > 1e-6,
            Self::Gt => lhs > rhs,
            Self::Ge => lhs >= rhs - 1e-6,
            Self::Lt => lhs < rhs,
            Self::Le => lhs <= rhs + 1e-6,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ParsedPredicate {
    Exists(String),
    Visible(String),
    TextContains(String, String),
    TextCmp(String, bool, String), // (sel, is_eq, expected)
    ValueCmp(String, bool, String),
    NumberCmpConst(String, CmpOp, f64),
    NumberCmpPrev(String, CmpOp, String, f64), // number(sel) op prev_number(prev_sel) + delta
    CountCmp(String, CmpOp, usize),
    NoOverlap(String, String),
    CanvasNonBlank(String),
    RuntimeErrorsZero,
    ConsoleErrorsZero,
    NoOverflow,
    JsExpr(String),
}

pub fn parse_predicate(raw: &str) -> Result<ParsedPredicate> {
    let s = raw.trim();
    if s.is_empty() {
        bail!("empty predicate");
    }

    if s == "no_overflow" || s == "layout_overflow == 0" {
        return Ok(ParsedPredicate::NoOverflow);
    }
    if s.replace(' ', "") == "runtime_errors==0" {
        return Ok(ParsedPredicate::RuntimeErrorsZero);
    }
    if s.replace(' ', "") == "console_errors==0" {
        return Ok(ParsedPredicate::ConsoleErrorsZero);
    }

    // `exists('#sel')` or `#sel exists`
    if let Some(arg) = strip_call(s, "exists") {
        return Ok(ParsedPredicate::Exists(unquote(arg)));
    }
    if let Some(prefix) = s.strip_suffix(" exists") {
        return Ok(ParsedPredicate::Exists(unquote(prefix.trim())));
    }
    if let Some(arg) = strip_call(s, "visible") {
        return Ok(ParsedPredicate::Visible(unquote(arg)));
    }
    if let Some(arg) = strip_call(s, "canvas_non_blank") {
        return Ok(ParsedPredicate::CanvasNonBlank(unquote(arg)));
    }
    if let Some(arg) = strip_call(s, "js") {
        return Ok(ParsedPredicate::JsExpr(arg.trim().to_string()));
    }
    if let Some(args) = strip_call(s, "no_overlap") {
        let (a, b) = split_two_args(args)
            .ok_or_else(|| anyhow!("no_overlap expects 2 selector args: {s}"))?;
        return Ok(ParsedPredicate::NoOverlap(unquote(a), unquote(b)));
    }

    // `text('#sel') contains 'foo'` / `== 'foo'` / `!= 'foo'`
    if let Some((arg, rest)) = strip_call_prefix(s, "text") {
        let sel = unquote(arg);
        let rest = rest.trim();
        if let Some(rhs) = rest.strip_prefix("contains") {
            return Ok(ParsedPredicate::TextContains(sel, unquote(rhs.trim())));
        }
        if let Some(rhs) = rest.strip_prefix("==") {
            return Ok(ParsedPredicate::TextCmp(sel, true, unquote(rhs.trim())));
        }
        if let Some(rhs) = rest.strip_prefix("!=") {
            return Ok(ParsedPredicate::TextCmp(sel, false, unquote(rhs.trim())));
        }
        bail!("unsupported operator after text(...): '{rest}'");
    }

    // `value('#sel') == '84'` / `!= '0'`
    if let Some((arg, rest)) = strip_call_prefix(s, "value") {
        let sel = unquote(arg);
        let rest = rest.trim();
        if let Some(rhs) = rest.strip_prefix("==") {
            return Ok(ParsedPredicate::ValueCmp(sel, true, unquote(rhs.trim())));
        }
        if let Some(rhs) = rest.strip_prefix("!=") {
            return Ok(ParsedPredicate::ValueCmp(sel, false, unquote(rhs.trim())));
        }
        bail!("unsupported operator after value(...): '{rest}'");
    }

    // `count('.row') >= 5`
    if let Some((arg, rest)) = strip_call_prefix(s, "count") {
        let sel = unquote(arg);
        let (op, rhs) = parse_cmp_op(rest.trim())
            .ok_or_else(|| anyhow!("expected comparison operator after count(...): {s}"))?;
        let n: usize = rhs
            .trim()
            .parse()
            .map_err(|_| anyhow!("expected integer in count comparison: {s}"))?;
        return Ok(ParsedPredicate::CountCmp(sel, op, n));
    }

    // `number('#total') == prev_number('#total') + 105` or `number('#total') > 0`
    if let Some((arg, rest)) = strip_call_prefix(s, "number") {
        let sel = unquote(arg);
        let (op, rhs) = parse_cmp_op(rest.trim())
            .ok_or_else(|| anyhow!("expected comparison operator after number(...): {s}"))?;
        let rhs = rhs.trim();
        if let Some((prev_arg, tail)) = strip_call_prefix(rhs, "prev_number") {
            let prev_sel = unquote(prev_arg);
            let tail = tail.trim();
            let delta = if tail.is_empty() {
                0.0
            } else if let Some(add) = tail.strip_prefix('+') {
                add.trim()
                    .parse::<f64>()
                    .map_err(|_| anyhow!("invalid delta after '+': {s}"))?
            } else if let Some(sub) = tail.strip_prefix('-') {
                -sub.trim()
                    .parse::<f64>()
                    .map_err(|_| anyhow!("invalid delta after '-': {s}"))?
            } else {
                bail!("unexpected trailing tokens after prev_number(...): '{tail}'");
            };
            return Ok(ParsedPredicate::NumberCmpPrev(sel, op, prev_sel, delta));
        }
        let val: f64 = rhs
            .parse()
            .map_err(|_| anyhow!("expected numeric constant in number comparison: {s}"))?;
        return Ok(ParsedPredicate::NumberCmpConst(sel, op, val));
    }

    bail!("unrecognized contract predicate: '{s}'")
}

pub fn run_contract(app_dir: &Path, spec: &ContractSpec) -> Result<ContractOutcome> {
    let started = Instant::now();
    let mut requires_out = Vec::new();
    let mut ensures_out = Vec::new();
    let mut actions_executed = 0usize;

    // Parse all predicates upfront so syntax errors in spec fail loudly.
    let mut parsed_req = Vec::with_capacity(spec.requires.len());
    for raw in &spec.requires {
        parsed_req.push((raw.clone(), parse_predicate(raw)?));
    }
    let mut parsed_ens = Vec::with_capacity(spec.ensures.len());
    for raw in &spec.ensures {
        parsed_ens.push((raw.clone(), parse_predicate(raw)?));
    }

    // 1. Evaluate requires
    let empty_prev = BTreeMap::new();
    for (raw, pred) in &parsed_req {
        let outcome = eval_predicate(app_dir, raw, pred, &empty_prev)?;
        let passed = outcome.ok;
        requires_out.push(outcome);
        if !passed {
            return Ok(ContractOutcome {
                name: spec.name.clone(),
                ok: false,
                stage: "requires".into(),
                duration_ms: started.elapsed().as_millis(),
                requires: requires_out,
                actions_executed: 0,
                ensures: ensures_out,
                error: Some(format!("precondition failed: {raw}")),
            });
        }
    }

    // 2. Snapshot any `prev_number(...)` targets BEFORE running actions (Rattle `old(x)`).
    let mut prev_selectors = BTreeSet::new();
    for (_, pred) in &parsed_ens {
        if let ParsedPredicate::NumberCmpPrev(_, _, prev_sel, _) = pred {
            prev_selectors.insert(prev_sel.clone());
        }
    }
    let mut prev_numbers = BTreeMap::new();
    for sel in prev_selectors {
        let val = read_selector_number(app_dir, &sel)?;
        if let Some(n) = val {
            prev_numbers.insert(sel, n);
        }
    }

    // 3. Execute action sequence
    for act in &spec.actions {
        let payload = build_action_json(act)?;
        let (reply, _) =
            client::ensure_session_and_send(app_dir, true, SessionCommand::Act { action: payload })?;
        if !reply.ok || reply.data.get("ok").and_then(Value::as_bool) == Some(false) {
            let err = reply
                .error
                .or_else(|| reply.data.get("error").and_then(Value::as_str).map(String::from))
                .unwrap_or_else(|| "action execution failed".into());
            return Ok(ContractOutcome {
                name: spec.name.clone(),
                ok: false,
                stage: "actions".into(),
                duration_ms: started.elapsed().as_millis(),
                requires: requires_out,
                actions_executed,
                ensures: ensures_out,
                error: Some(format!("action #{} ({}) failed: {err}", actions_executed + 1, act.op)),
            });
        }
        actions_executed += 1;
    }

    // 4. Evaluate ensures
    let mut all_ens_ok = true;
    let mut first_err = None;
    for (raw, pred) in &parsed_ens {
        let outcome = eval_predicate(app_dir, raw, pred, &prev_numbers)?;
        if !outcome.ok {
            all_ens_ok = false;
            if first_err.is_none() {
                first_err = Some(format!(
                    "postcondition failed: {raw} (actual: {})",
                    outcome
                        .actual
                        .as_ref()
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "null".into())
                ));
            }
        }
        ensures_out.push(outcome);
    }

    Ok(ContractOutcome {
        name: spec.name.clone(),
        ok: all_ens_ok,
        stage: if all_ens_ok { "passed" } else { "ensures" }.into(),
        duration_ms: started.elapsed().as_millis(),
        requires: requires_out,
        actions_executed,
        ensures: ensures_out,
        error: first_err,
    })
}

/// Deterministic seeded interactive fuzz explorer: exercises live `@e1..@eN` anchors
/// and asserts zero newly introduced runtime crashes / empty root / (in strict) overlaps.
pub fn run_fuzz(
    app_dir: &Path,
    steps: usize,
    seed: u64,
    profile: VerifyProfile,
) -> Result<FuzzOutcome> {
    let started = Instant::now();
    let mut rng = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut trace = Vec::new();

    let (base_rep, _) =
        client::ensure_session_and_send(app_dir, true, SessionCommand::Inspect { screenshot: None })?;
    let known_runtime_errors = count_runtime_errors(&base_rep.data);

    for step in 1..=steps {
        let (insp, _) = client::ensure_session_and_send(
            app_dir,
            true,
            SessionCommand::Inspect { screenshot: None },
        )?;
        if !insp.ok {
            return Ok(FuzzOutcome {
                ok: false,
                seed,
                steps_requested: steps,
                steps_executed: step - 1,
                duration_ms: started.elapsed().as_millis(),
                trace,
                counterexample: Some(Finding {
                    rule: "fuzz.inspect_failed".into(),
                    severity: Severity::Blocker,
                    layer: "fuzz".into(),
                    file: None,
                    line: None,
                    col: None,
                    selector: None,
                    viewport: None,
                    message: insp.error.unwrap_or_else(|| "inspect failed during fuzzing".into()),
                    hint: None,
                }),
            });
        }

        let candidates = extract_safe_fuzz_targets(&insp.data);
        if candidates.is_empty() {
            break;
        }
        let pick_idx = (next_u64(&mut rng) as usize) % candidates.len();
        let (ref_id, tag, role) = &candidates[pick_idx];

        let (op, action_json, val_opt) = if tag == "input" || role == "slider" {
            let v = match next_u64(&mut rng) % 3 {
                0 => "25",
                1 => "60",
                _ => "85",
            };
            (
                "set",
                json!({ "op": "set", "target": ref_id, "value": v }),
                Some(v.to_string()),
            )
        } else if tag == "textarea" {
            let v = "potto-fuzz";
            (
                "type",
                json!({ "op": "type", "target": ref_id, "text": v }),
                Some(v.to_string()),
            )
        } else {
            ("click", json!({ "op": "click", "target": ref_id }), None)
        };

        let _ = client::ensure_session_and_send(
            app_dir,
            true,
            SessionCommand::Act {
                action: action_json,
            },
        )?;
        trace.push(FuzzStepRecord {
            step,
            op: op.to_string(),
            target: ref_id.clone(),
            value: val_opt,
        });

        let (post, _) = client::ensure_session_and_send(
            app_dir,
            true,
            SessionCommand::Inspect { screenshot: None },
        )?;

        // Check newly introduced uncaught runtime error
        let cur_runtime_errors = count_runtime_errors(&post.data);
        if cur_runtime_errors > known_runtime_errors {
            let latest_msg = post
                .data
                .get("errors")
                .and_then(Value::as_array)
                .and_then(|arr| {
                    arr.iter()
                        .rev()
                        .find(|e| e.get("stage").and_then(Value::as_str) == Some("runtime"))
                })
                .and_then(|e| e.get("message").and_then(Value::as_str))
                .unwrap_or("Uncaught runtime exception during fuzzing")
                .to_string();
            return Ok(FuzzOutcome {
                ok: false,
                seed,
                steps_requested: steps,
                steps_executed: step,
                duration_ms: started.elapsed().as_millis(),
                trace,
                counterexample: Some(Finding {
                    rule: "fuzz.runtime_exception".into(),
                    severity: Severity::Blocker,
                    layer: "fuzz".into(),
                    file: None,
                    line: None,
                    col: None,
                    selector: Some(ref_id.clone()),
                    viewport: None,
                    message: format!("Fuzz step #{step} ({op} {ref_id}) triggered runtime error: {latest_msg}"),
                    hint: Some(format!("Replay deterministically with `potto verify --fuzz {step} --seed {seed}`.")),
                }),
            });
        }

        // Check empty root crash
        let empty_root = post
            .data
            .get("layout_issues")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .any(|i| i.get("code").and_then(Value::as_str) == Some("EMPTY_ROOT"))
            })
            .unwrap_or(false);
        if empty_root {
            return Ok(FuzzOutcome {
                ok: false,
                seed,
                steps_requested: steps,
                steps_executed: step,
                duration_ms: started.elapsed().as_millis(),
                trace,
                counterexample: Some(Finding {
                    rule: "fuzz.empty_root".into(),
                    severity: Severity::Blocker,
                    layer: "fuzz".into(),
                    file: None,
                    line: None,
                    col: None,
                    selector: Some(ref_id.clone()),
                    viewport: None,
                    message: format!("Fuzz step #{step} ({op} {ref_id}) caused blank/empty root DOM"),
                    hint: Some(format!("Replay with `potto verify --fuzz {step} --seed {seed}`.")),
                }),
            });
        }

        if profile == VerifyProfile::Strict {
            let bad_overlap = post
                .data
                .get("layout_issues")
                .and_then(Value::as_array)
                .and_then(|arr| {
                    arr.iter().find(|i| {
                        i.get("code").and_then(Value::as_str) == Some("ELEMENT_OVERLAP")
                            && i.get("intentional_overlay").and_then(Value::as_bool) != Some(true)
                    })
                });
            if let Some(ov) = bad_overlap {
                return Ok(FuzzOutcome {
                    ok: false,
                    seed,
                    steps_requested: steps,
                    steps_executed: step,
                    duration_ms: started.elapsed().as_millis(),
                    trace,
                    counterexample: Some(Finding {
                        rule: "fuzz.layout_overlap".into(),
                        severity: Severity::Blocker,
                        layer: "fuzz".into(),
                        file: None,
                        line: None,
                        col: None,
                        selector: Some(ref_id.clone()),
                        viewport: None,
                        message: format!(
                            "Fuzz step #{step} ({op} {ref_id}) produced interactive overlap: {ov}"
                        ),
                        hint: Some(format!("Replay with `potto verify --profile strict --fuzz {step} --seed {seed}`.")),
                    }),
                });
            }
        }
    }

    Ok(FuzzOutcome {
        ok: true,
        seed,
        steps_requested: steps,
        steps_executed: trace.len(),
        duration_ms: started.elapsed().as_millis(),
        trace,
        counterexample: None,
    })
}

fn next_u64(state: &mut u64) -> u64 {
    *state = state
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    *state
}

fn extract_safe_fuzz_targets(report: &Value) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    let Some(arr) = report.get("interactive_targets").and_then(Value::as_array) else {
        return out;
    };
    for item in arr {
        let Some(ref_id) = item.get("ref").and_then(Value::as_str) else {
            continue;
        };
        let tag = item.get("tag").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
        let role = item.get("role").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
        // Skip anchor links and file inputs to avoid navigating away or opening native OS file pickers
        if tag == "a" || tag == "select" {
            continue;
        }
        out.push((ref_id.to_string(), tag, role));
    }
    out
}

fn count_runtime_errors(report: &Value) -> usize {
    report
        .get("errors")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|e| e.get("stage").and_then(Value::as_str) == Some("runtime"))
                .count()
        })
        .unwrap_or(0)
}

fn build_action_json(act: &ContractAction) -> Result<Value> {
    match act.op.as_str() {
        "click" => {
            if let (Some(x), Some(y)) = (act.x, act.y) {
                Ok(json!({ "op": "click", "x": x, "y": y }))
            } else if let Some(ref at) = act.at {
                Ok(json!({ "op": "click", "at": at }))
            } else {
                Ok(json!({
                    "op": "click",
                    "target": act.target.as_deref().ok_or_else(|| anyhow!("click action missing target or x/y"))?
                }))
            }
        }
        "type" | "fill" => Ok(json!({
            "op": "type",
            "target": act.target.as_deref().ok_or_else(|| anyhow!("type/fill action missing target"))?,
            "text": act.text.as_deref().or(act.value.as_deref()).unwrap_or(""),
            "append": act.append.unwrap_or(false),
        })),
        "set" => Ok(json!({
            "op": "set",
            "target": act.target.as_deref().ok_or_else(|| anyhow!("set action missing target"))?,
            "value": act.value.as_deref().or(act.text.as_deref()).unwrap_or(""),
        })),
        "key" => Ok(json!({
            "op": "key",
            "key": act.key.as_deref().or(act.value.as_deref()).ok_or_else(|| anyhow!("key action missing key"))?,
            "target": act.target,
            "hold_ms": act.hold_ms.unwrap_or(0),
        })),
        "scroll" => Ok(json!({
            "op": "scroll",
            "dx": act.dx.unwrap_or(0),
            "dy": act.dy.unwrap_or(0),
            "target": act.target,
        })),
        "resize" => Ok(json!({
            "op": "resize",
            "width": act.width.ok_or_else(|| anyhow!("resize action missing width"))?,
            "height": act.height.ok_or_else(|| anyhow!("resize action missing height"))?,
        })),
        "wait_ms" | "wait" => Ok(json!({
            "op": "wait_ms",
            "ms": act.ms.unwrap_or(32),
        })),
        "eval_js" => Ok(json!({
            "op": "eval_js",
            "code": act.code.as_deref().ok_or_else(|| anyhow!("eval_js action missing code"))?,
        })),
        other => bail!("unsupported contract action op '{other}'"),
    }
}

fn eval_in_page(app_dir: &Path, js_body: &str) -> Result<Value> {
    let (rep, _) = client::ensure_session_and_send(
        app_dir,
        true,
        SessionCommand::Act {
            action: json!({ "op": "eval_js", "code": js_body }),
        },
    )?;
    if !rep.ok || rep.data.get("ok").and_then(Value::as_bool) == Some(false) {
        let msg = rep
            .error
            .or_else(|| rep.data.get("error").and_then(Value::as_str).map(String::from))
            .unwrap_or_else(|| "eval_js failed".into());
        bail!("{msg}");
    }
    Ok(rep.data.get("value").cloned().unwrap_or(Value::Null))
}

fn read_selector_number(app_dir: &Path, sel: &str) -> Result<Option<f64>> {
    let sel_js = serde_json::to_string(sel)?;
    let body = format!(
        r#"const el = window.__pottoInspect?.resolveTarget({sel_js});
if (!el) return null;
const raw = ("value" in el && (el.tagName === "INPUT" || el.tagName === "TEXTAREA" || el.tagName === "SELECT"))
  ? String(el.value ?? "")
  : String(el.innerText ?? el.textContent ?? "");
const m = raw.replace(/,/g, "").match(/-?\d+(?:\.\d+)?/);
return m ? Number(m[0]) : null;"#
    );
    let val = eval_in_page(app_dir, &body)?;
    Ok(val.as_f64())
}

fn eval_predicate(
    app_dir: &Path,
    raw: &str,
    pred: &ParsedPredicate,
    prev_numbers: &BTreeMap<String, f64>,
) -> Result<PredicateOutcome> {
    match pred {
        ParsedPredicate::Exists(sel) => {
            let sel_js = serde_json::to_string(sel)?;
            let val = eval_in_page(
                app_dir,
                &format!("return Boolean(window.__pottoInspect?.resolveTarget({sel_js}));"),
            )?;
            let ok = val.as_bool().unwrap_or(false);
            Ok(PredicateOutcome { predicate: raw.into(), ok, actual: Some(val), error: None })
        }
        ParsedPredicate::Visible(sel) => {
            let sel_js = serde_json::to_string(sel)?;
            let val = eval_in_page(
                app_dir,
                &format!(
                    r#"const el = window.__pottoInspect?.resolveTarget({sel_js});
if (!el) return false;
const st = window.getComputedStyle(el);
const r = el.getBoundingClientRect();
return st.display !== "none" && st.visibility !== "hidden" && parseFloat(st.opacity || "1") > 0 && r.width > 0 && r.height > 0;"#
                ),
            )?;
            let ok = val.as_bool().unwrap_or(false);
            Ok(PredicateOutcome { predicate: raw.into(), ok, actual: Some(val), error: None })
        }
        ParsedPredicate::TextContains(sel, needle) => {
            let sel_js = serde_json::to_string(sel)?;
            let val = eval_in_page(
                app_dir,
                &format!(
                    r#"const el = window.__pottoInspect?.resolveTarget({sel_js});
return el ? String(el.innerText ?? el.textContent ?? "").replace(/\s+/g, " ").trim() : null;"#
                ),
            )?;
            let ok = val.as_str().map(|t| t.contains(needle.as_str())).unwrap_or(false);
            Ok(PredicateOutcome { predicate: raw.into(), ok, actual: Some(val), error: None })
        }
        ParsedPredicate::TextCmp(sel, is_eq, expected) => {
            let sel_js = serde_json::to_string(sel)?;
            let val = eval_in_page(
                app_dir,
                &format!(
                    r#"const el = window.__pottoInspect?.resolveTarget({sel_js});
return el ? String(el.innerText ?? el.textContent ?? "").replace(/\s+/g, " ").trim() : null;"#
                ),
            )?;
            let eq = val.as_str().map(|t| t == expected.as_str()).unwrap_or(false);
            let ok = if *is_eq { eq } else { !eq };
            Ok(PredicateOutcome { predicate: raw.into(), ok, actual: Some(val), error: None })
        }
        ParsedPredicate::ValueCmp(sel, is_eq, expected) => {
            let sel_js = serde_json::to_string(sel)?;
            let val = eval_in_page(
                app_dir,
                &format!(
                    r#"const el = window.__pottoInspect?.resolveTarget({sel_js});
return (el && "value" in el) ? String(el.value ?? "") : null;"#
                ),
            )?;
            let eq = val.as_str().map(|t| t == expected.as_str()).unwrap_or(false);
            let ok = if *is_eq { eq } else { !eq };
            Ok(PredicateOutcome { predicate: raw.into(), ok, actual: Some(val), error: None })
        }
        ParsedPredicate::NumberCmpConst(sel, op, rhs) => {
            let cur = read_selector_number(app_dir, sel)?;
            let ok = cur.map(|n| op.eval_f64(n, *rhs)).unwrap_or(false);
            Ok(PredicateOutcome {
                predicate: raw.into(),
                ok,
                actual: cur.map(|n| json!(n)),
                error: if cur.is_none() {
                    Some(format!("no numeric value found in {sel}"))
                } else {
                    None
                },
            })
        }
        ParsedPredicate::NumberCmpPrev(sel, op, prev_sel, delta) => {
            let cur = read_selector_number(app_dir, sel)?;
            let prev = prev_numbers.get(prev_sel).copied();
            match (cur, prev) {
                (Some(c), Some(p)) => {
                    let expected = p + delta;
                    let ok = op.eval_f64(c, expected);
                    Ok(PredicateOutcome {
                        predicate: raw.into(),
                        ok,
                        actual: Some(json!({ "current": c, "prev": p, "expected": expected })),
                        error: None,
                    })
                }
                _ => Ok(PredicateOutcome {
                    predicate: raw.into(),
                    ok: false,
                    actual: Some(json!({ "current": cur, "prev": prev })),
                    error: Some(format!("missing numeric value for {sel} or prev_number({prev_sel})")),
                }),
            }
        }
        ParsedPredicate::CountCmp(sel, op, rhs) => {
            let sel_js = serde_json::to_string(sel)?;
            let val = eval_in_page(
                app_dir,
                &format!("return document.querySelectorAll({sel_js}).length;"),
            )?;
            let n = val.as_u64().unwrap_or(0) as usize;
            let ok = op.eval_f64(n as f64, *rhs as f64);
            Ok(PredicateOutcome { predicate: raw.into(), ok, actual: Some(json!(n)), error: None })
        }
        ParsedPredicate::NoOverlap(sel_a, sel_b) => {
            let a_js = serde_json::to_string(sel_a)?;
            let b_js = serde_json::to_string(sel_b)?;
            let val = eval_in_page(
                app_dir,
                &format!(
                    r#"const a = window.__pottoInspect?.resolveTarget({a_js});
const b = window.__pottoInspect?.resolveTarget({b_js});
if (!a || !b) return {{ ok: false, error: "target not found" }};
const ra = a.getBoundingClientRect();
const rb = b.getBoundingClientRect();
const ox = Math.max(0, Math.min(ra.right, rb.right) - Math.max(ra.left, rb.left));
const oy = Math.max(0, Math.min(ra.bottom, rb.bottom) - Math.max(ra.top, rb.top));
return {{ ok: !(ox > 4 && oy > 4), overlap_px: Math.round(ox * oy) }};"#
                ),
            )?;
            let ok = val.get("ok").and_then(Value::as_bool).unwrap_or(false);
            Ok(PredicateOutcome { predicate: raw.into(), ok, actual: Some(val), error: None })
        }
        ParsedPredicate::CanvasNonBlank(sel) => {
            let sel_js = serde_json::to_string(sel)?;
            let val = eval_in_page(
                app_dir,
                &format!(
                    r#"const c = window.__pottoInspect?.resolveTarget({sel_js});
if (!c || c.tagName?.toLowerCase() !== "canvas") return false;
const res = window.__pottoInspect?.probeCanvasNonBlank(c);
return res === true;"#
                ),
            )?;
            let ok = val.as_bool().unwrap_or(false);
            Ok(PredicateOutcome { predicate: raw.into(), ok, actual: Some(val), error: None })
        }
        ParsedPredicate::RuntimeErrorsZero => {
            let val = eval_in_page(
                app_dir,
                r#"return (window.__pottoInternal?.getErrors() || []).filter((e) => e.stage === "runtime").length;"#,
            )?;
            let n = val.as_u64().unwrap_or(0);
            Ok(PredicateOutcome { predicate: raw.into(), ok: n == 0, actual: Some(json!(n)), error: None })
        }
        ParsedPredicate::ConsoleErrorsZero => {
            let val = eval_in_page(
                app_dir,
                r#"return (window.__pottoInternal?.getErrors() || []).filter((e) => e.stage === "console").length;"#,
            )?;
            let n = val.as_u64().unwrap_or(0);
            Ok(PredicateOutcome { predicate: raw.into(), ok: n == 0, actual: Some(json!(n)), error: None })
        }
        ParsedPredicate::NoOverflow => {
            let val = eval_in_page(
                app_dir,
                r#"return Math.max(0, Math.round((document.documentElement?.scrollWidth || window.innerWidth) - window.innerWidth));"#,
            )?;
            let n = val.as_u64().unwrap_or(0);
            Ok(PredicateOutcome { predicate: raw.into(), ok: n == 0, actual: Some(json!(n)), error: None })
        }
        ParsedPredicate::JsExpr(expr) => {
            let val = eval_in_page(app_dir, &format!("return Boolean(({expr}));"))?;
            let ok = val.as_bool().unwrap_or(false);
            Ok(PredicateOutcome { predicate: raw.into(), ok, actual: Some(val), error: None })
        }
    }
}

fn strip_call<'a>(s: &'a str, name: &str) -> Option<&'a str> {
    let rest = s.strip_prefix(name)?.trim_start();
    let inside = rest.strip_prefix('(')?.strip_suffix(')')?;
    Some(inside.trim())
}

fn strip_call_prefix<'a>(s: &'a str, name: &str) -> Option<(&'a str, &'a str)> {
    let rest = s.strip_prefix(name)?.trim_start();
    let after_open = rest.strip_prefix('(')?;
    let mut in_quote: Option<char> = None;
    let mut depth = 1usize;
    for (i, ch) in after_open.char_indices() {
        if let Some(q) = in_quote {
            if ch == q {
                in_quote = None;
            }
            continue;
        }
        match ch {
            '\'' | '"' => in_quote = Some(ch),
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some((after_open[..i].trim(), &after_open[i + 1..]));
                }
            }
            _ => {}
        }
    }
    None
}

fn split_two_args(s: &str) -> Option<(&str, &str)> {
    let mut in_quote: Option<char> = None;
    for (i, ch) in s.char_indices() {
        if let Some(q) = in_quote {
            if ch == q {
                in_quote = None;
            }
            continue;
        }
        match ch {
            '\'' | '"' => in_quote = Some(ch),
            ',' => return Some((s[..i].trim(), s[i + 1..].trim())),
            _ => {}
        }
    }
    None
}

fn parse_cmp_op(s: &str) -> Option<(CmpOp, &str)> {
    for (sym, op) in [
        ("==", CmpOp::Eq),
        ("!=", CmpOp::Ne),
        (">=", CmpOp::Ge),
        ("<=", CmpOp::Le),
        (">", CmpOp::Gt),
        ("<", CmpOp::Lt),
    ] {
        if let Some(rest) = s.strip_prefix(sym) {
            return Some((op, rest));
        }
    }
    None
}

fn unquote(s: &str) -> String {
    let t = s.trim();
    if t.len() >= 2
        && ((t.starts_with('\'') && t.ends_with('\'')) || (t.starts_with('"') && t.ends_with('"')))
    {
        return t[1..t.len() - 1].to_string();
    }
    t.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_declarative_contract_predicates() {
        assert_eq!(parse_predicate("exists('#btn')").unwrap(), ParsedPredicate::Exists("#btn".into()));
        assert_eq!(parse_predicate("#cell-E3 exists").unwrap(), ParsedPredicate::Exists("#cell-E3".into()));
        assert_eq!(parse_predicate("visible('#gl')").unwrap(), ParsedPredicate::Visible("#gl".into()));
        assert_eq!(
            parse_predicate("text('#hud') contains '84%'").unwrap(),
            ParsedPredicate::TextContains("#hud".into(), "84%".into())
        );
        assert_eq!(
            parse_predicate("number('#total') == prev_number('#total') + 105").unwrap(),
            ParsedPredicate::NumberCmpPrev("#total".into(), CmpOp::Eq, "#total".into(), 105.0)
        );
        assert_eq!(
            parse_predicate("number('#total') > 0").unwrap(),
            ParsedPredicate::NumberCmpConst("#total".into(), CmpOp::Gt, 0.0)
        );
        assert_eq!(
            parse_predicate("no_overlap('#a', '#b')").unwrap(),
            ParsedPredicate::NoOverlap("#a".into(), "#b".into())
        );
        assert_eq!(
            parse_predicate("canvas_non_blank('#gl')").unwrap(),
            ParsedPredicate::CanvasNonBlank("#gl".into())
        );
        assert_eq!(parse_predicate("runtime_errors == 0").unwrap(), ParsedPredicate::RuntimeErrorsZero);
        assert_eq!(parse_predicate("no_overflow").unwrap(), ParsedPredicate::NoOverflow);
    }
}
