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
    NotExists(String),
    Visible(String),
    NotVisible(String),
    Clickable(String),
    HasClass(String, String, bool), // (sel, class, expected)
    ImgLoaded(String),
    Moved(String),
    TextContains(String, String),
    TextCmp(String, bool, String),     // (sel, is_eq, expected)
    TextCmpPrev(String, bool, String), // text(sel) == / != prev_text(prev_sel)
    ValueCmp(String, bool, String),
    AttrContains(String, String, String), // attr(sel, name) contains '...'
    AttrCmp(String, String, bool, String), // attr(sel, name) == / != '...'
    AttrCmpPrev(String, String, bool, String, String), // attr(sel, name) == / != prev_attr(psel, pname)
    StyleContains(String, String, String),
    StyleCmp(String, String, bool, String),
    StyleCmpPrev(String, String, bool, String, String),
    NumberCmpConst(String, CmpOp, f64),
    NumberCmpPrev(String, CmpOp, String, f64), // number(sel) op prev_number(prev_sel) + delta
    CountCmp(String, CmpOp, usize),
    CountCmpPrev(String, CmpOp, String, i64), // count(sel) op prev_count(prev_sel) + delta
    NoOverlap(String, String),
    CanvasNonBlank(String),
    RuntimeErrorsZero,
    ConsoleErrorsZero,
    FailedRequestsZero,
    NoOverflow,
    JsExpr(String),
    Negate(Box<ParsedPredicate>),
}

fn strip_negation_prefix(s: &str) -> Option<&str> {
    if let Some(rest) = s.strip_prefix('!') {
        return Some(rest.trim_start());
    }
    if s.len() > 3 && s[..3].eq_ignore_ascii_case("not") {
        let tail = &s[3..];
        if tail.starts_with(char::is_whitespace) || tail.starts_with('(') {
            return Some(tail.trim_start());
        }
    }
    None
}

pub fn parse_predicate(raw: &str) -> Result<ParsedPredicate> {
    let s = raw.trim();
    if s.is_empty() {
        bail!("empty predicate");
    }

    let compact = s.replace(' ', "");
    if s == "no_overflow" || compact == "layout_overflow==0" {
        return Ok(ParsedPredicate::NoOverflow);
    }
    if compact == "runtime_errors==0" {
        return Ok(ParsedPredicate::RuntimeErrorsZero);
    }
    if compact == "console_errors==0" || s == "no_console_errors" {
        return Ok(ParsedPredicate::ConsoleErrorsZero);
    }
    if compact == "failed_requests==0" || s == "no_failed_requests" {
        return Ok(ParsedPredicate::FailedRequestsZero);
    }

    // `!exists('#sel')`, `not visible('#sel')`, `!has_class('#sel', 'cls')`, `not clickable('#sel')`, etc.
    if let Some(inner) = strip_negation_prefix(s) {
        if inner.is_empty() {
            bail!("empty negated predicate: '{s}'");
        }
        return match parse_predicate(inner)? {
            ParsedPredicate::Exists(sel) => Ok(ParsedPredicate::NotExists(sel)),
            ParsedPredicate::NotExists(sel) => Ok(ParsedPredicate::Exists(sel)),
            ParsedPredicate::Visible(sel) => Ok(ParsedPredicate::NotVisible(sel)),
            ParsedPredicate::NotVisible(sel) => Ok(ParsedPredicate::Visible(sel)),
            ParsedPredicate::HasClass(sel, cls, exp) => {
                Ok(ParsedPredicate::HasClass(sel, cls, !exp))
            }
            ParsedPredicate::Negate(double_inner) => Ok(*double_inner),
            other => Ok(ParsedPredicate::Negate(Box::new(other))),
        };
    }
    if let Some(arg) = strip_call(s, "not_exists") {
        return Ok(ParsedPredicate::NotExists(unquote(arg)));
    }
    if let Some(arg) = strip_call(s, "not_visible") {
        return Ok(ParsedPredicate::NotVisible(unquote(arg)));
    }
    if let Some(arg) = strip_call(s, "exists") {
        return Ok(ParsedPredicate::Exists(unquote(arg)));
    }
    if let Some(prefix) = s.strip_suffix(" exists") {
        return Ok(ParsedPredicate::Exists(unquote(prefix.trim())));
    }
    if let Some(arg) = strip_call(s, "visible") {
        return Ok(ParsedPredicate::Visible(unquote(arg)));
    }
    if let Some(arg) = strip_call(s, "clickable") {
        return Ok(ParsedPredicate::Clickable(unquote(arg)));
    }
    if let Some(args) = strip_call(s, "has_class") {
        let (sel, cls) = split_two_args(args)
            .ok_or_else(|| anyhow!("has_class expects 2 args (selector, class): {s}"))?;
        return Ok(ParsedPredicate::HasClass(unquote(sel), unquote(cls), true));
    }
    if let Some(arg) = strip_call(s, "img_loaded") {
        return Ok(ParsedPredicate::ImgLoaded(unquote(arg)));
    }
    if let Some(arg) = strip_call(s, "moved") {
        return Ok(ParsedPredicate::Moved(unquote(arg)));
    }
    if s == "canvas_non_blank" {
        bail!(
            "canvas_non_blank requires a selector argument, e.g. \"canvas_non_blank('#canvas')\""
        );
    }
    if let Some(arg) = strip_call(s, "canvas_non_blank") {
        return Ok(ParsedPredicate::CanvasNonBlank(unquote(arg)));
    }
    if strip_call(s, "contains").is_some() {
        bail!(
            "unrecognized predicate '{s}'; use \"text('#selector') contains 'substring'\" instead"
        );
    }
    if let Some(arg) = strip_call(s, "js") {
        return Ok(ParsedPredicate::JsExpr(arg.trim().to_string()));
    }
    if let Some(args) = strip_call(s, "no_overlap") {
        let (a, b) = split_two_args(args)
            .ok_or_else(|| anyhow!("no_overlap expects 2 selector args: {s}"))?;
        return Ok(ParsedPredicate::NoOverlap(unquote(a), unquote(b)));
    }

    // `attr('#sel', 'data-x') == '10' | != '10' | contains 'x' | != prev_attr('#sel', 'data-x')`
    if let Some((args, rest)) = strip_call_prefix(s, "attr") {
        let (sel_raw, attr_raw) = split_two_args(args)
            .ok_or_else(|| anyhow!("attr expects 2 args (selector, attr_name): {s}"))?;
        let sel = unquote(sel_raw);
        let attr = unquote(attr_raw);
        let rest = rest.trim();
        if let Some(rhs) = rest.strip_prefix("contains") {
            return Ok(ParsedPredicate::AttrContains(
                sel,
                attr,
                unquote(rhs.trim()),
            ));
        }
        if let Some(rhs) = rest.strip_prefix("==") {
            let rhs_t = rhs.trim();
            if let Some(prev_args) = strip_call(rhs_t, "prev_attr") {
                let (ps, pa) = split_two_args(prev_args).ok_or_else(|| {
                    anyhow!("prev_attr expects 2 args (selector, attr_name): {s}")
                })?;
                return Ok(ParsedPredicate::AttrCmpPrev(
                    sel,
                    attr,
                    true,
                    unquote(ps),
                    unquote(pa),
                ));
            }
            return Ok(ParsedPredicate::AttrCmp(sel, attr, true, unquote(rhs_t)));
        }
        if let Some(rhs) = rest.strip_prefix("!=") {
            let rhs_t = rhs.trim();
            if let Some(prev_args) = strip_call(rhs_t, "prev_attr") {
                let (ps, pa) = split_two_args(prev_args).ok_or_else(|| {
                    anyhow!("prev_attr expects 2 args (selector, attr_name): {s}")
                })?;
                return Ok(ParsedPredicate::AttrCmpPrev(
                    sel,
                    attr,
                    false,
                    unquote(ps),
                    unquote(pa),
                ));
            }
            return Ok(ParsedPredicate::AttrCmp(sel, attr, false, unquote(rhs_t)));
        }
        bail!("unsupported operator after attr(...): '{rest}'");
    }

    // `style('#sel', 'background-color') == '...' | != prev_style('#sel', 'background-color') | contains '...'`
    if let Some((args, rest)) = strip_call_prefix(s, "style") {
        let (sel_raw, prop_raw) = split_two_args(args)
            .ok_or_else(|| anyhow!("style expects 2 args (selector, css_prop): {s}"))?;
        let sel = unquote(sel_raw);
        let prop = unquote(prop_raw);
        let rest = rest.trim();
        if let Some(rhs) = rest.strip_prefix("contains") {
            return Ok(ParsedPredicate::StyleContains(
                sel,
                prop,
                unquote(rhs.trim()),
            ));
        }
        if let Some(rhs) = rest.strip_prefix("==") {
            let rhs_t = rhs.trim();
            if let Some(prev_args) = strip_call(rhs_t, "prev_style") {
                let (ps, pp) = split_two_args(prev_args).ok_or_else(|| {
                    anyhow!("prev_style expects 2 args (selector, css_prop): {s}")
                })?;
                return Ok(ParsedPredicate::StyleCmpPrev(
                    sel,
                    prop,
                    true,
                    unquote(ps),
                    unquote(pp),
                ));
            }
            return Ok(ParsedPredicate::StyleCmp(sel, prop, true, unquote(rhs_t)));
        }
        if let Some(rhs) = rest.strip_prefix("!=") {
            let rhs_t = rhs.trim();
            if let Some(prev_args) = strip_call(rhs_t, "prev_style") {
                let (ps, pp) = split_two_args(prev_args).ok_or_else(|| {
                    anyhow!("prev_style expects 2 args (selector, css_prop): {s}")
                })?;
                return Ok(ParsedPredicate::StyleCmpPrev(
                    sel,
                    prop,
                    false,
                    unquote(ps),
                    unquote(pp),
                ));
            }
            return Ok(ParsedPredicate::StyleCmp(sel, prop, false, unquote(rhs_t)));
        }
        bail!("unsupported operator after style(...): '{rest}'");
    }

    // `text('#sel') contains 'foo'` / `== 'foo'` / `!= 'foo'` / `!= prev_text('#sel')`
    if let Some((arg, rest)) = strip_call_prefix(s, "text") {
        let sel = unquote(arg);
        let rest = rest.trim();
        if let Some(rhs) = rest.strip_prefix("contains") {
            return Ok(ParsedPredicate::TextContains(sel, unquote(rhs.trim())));
        }
        if let Some(rhs) = rest.strip_prefix("==") {
            let rhs_t = rhs.trim();
            if let Some(prev_arg) = strip_call(rhs_t, "prev_text") {
                return Ok(ParsedPredicate::TextCmpPrev(sel, true, unquote(prev_arg)));
            }
            return Ok(ParsedPredicate::TextCmp(sel, true, unquote(rhs_t)));
        }
        if let Some(rhs) = rest.strip_prefix("!=") {
            let rhs_t = rhs.trim();
            if let Some(prev_arg) = strip_call(rhs_t, "prev_text") {
                return Ok(ParsedPredicate::TextCmpPrev(sel, false, unquote(prev_arg)));
            }
            return Ok(ParsedPredicate::TextCmp(sel, false, unquote(rhs_t)));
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

    // `count('.row') >= 5` or `count('.row') == prev_count('.row') + 1`
    if let Some((arg, rest)) = strip_call_prefix(s, "count") {
        let sel = unquote(arg);
        let (op, rhs) = parse_cmp_op(rest.trim())
            .ok_or_else(|| anyhow!("expected comparison operator after count(...): {s}"))?;
        let rhs = rhs.trim();
        if let Some((prev_arg, tail)) = strip_call_prefix(rhs, "prev_count") {
            let prev_sel = unquote(prev_arg);
            let tail = tail.trim();
            let delta = if tail.is_empty() {
                0i64
            } else if let Some(add) = tail.strip_prefix('+') {
                add.trim()
                    .parse::<i64>()
                    .map_err(|_| anyhow!("invalid integer delta after '+': {s}"))?
            } else if let Some(sub) = tail.strip_prefix('-') {
                -sub.trim()
                    .parse::<i64>()
                    .map_err(|_| anyhow!("invalid integer delta after '-': {s}"))?
            } else {
                bail!("unexpected trailing tokens after prev_count(...): '{tail}'");
            };
            return Ok(ParsedPredicate::CountCmpPrev(sel, op, prev_sel, delta));
        }
        let n: usize = rhs
            .parse()
            .map_err(|_| anyhow!("expected integer or prev_count(...) in count comparison: {s}"))?;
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

#[derive(Default)]
struct PrevSnapshot {
    numbers: BTreeMap<String, f64>,
    counts: BTreeMap<String, usize>,
    texts: BTreeMap<String, String>,
    attrs: BTreeMap<(String, String), String>,
    styles: BTreeMap<(String, String), String>,
    rects: BTreeMap<String, (f64, f64)>,
}

pub fn validate_action(act: &ContractAction) -> Result<()> {
    match act.op.as_str() {
        "wait_for" | "wait-for" => {
            if act.target.is_none() && act.value.is_none() {
                bail!("wait_for action missing target selector");
            }
            Ok(())
        }
        "assert" => {
            let pred = act
                .predicate
                .as_deref()
                .or(act.value.as_deref())
                .ok_or_else(|| anyhow!("assert action missing predicate"))?;
            parse_predicate(pred)?;
            Ok(())
        }
        _ => {
            let _ = build_action_json(act)?;
            Ok(())
        }
    }
}

pub fn run_contract(
    app_dir: &Path,
    spec: &ContractSpec,
    default_ensure_timeout_ms: u64,
) -> Result<ContractOutcome> {
    let started = Instant::now();
    let mut requires_out = Vec::new();
    let mut ensures_out = Vec::new();
    let mut actions_executed = 0usize;
    let ensure_poll_ms = spec
        .ensure_timeout_ms
        .unwrap_or(default_ensure_timeout_ms)
        .min(10_000);

    // Parse all predicates & validate actions upfront so syntax errors in spec fail loudly.
    let mut parsed_req = Vec::with_capacity(spec.requires.len());
    for raw in &spec.requires {
        parsed_req.push((raw.clone(), parse_predicate(raw)?));
    }
    let mut parsed_ens = Vec::with_capacity(spec.ensures.len());
    for raw in &spec.ensures {
        parsed_ens.push((raw.clone(), parse_predicate(raw)?));
    }
    for act in &spec.actions {
        validate_action(act)?;
    }

    // 0. Optional `wait_for` selector polling before evaluating `requires` (for async startup/IPC)
    if let Some(ref wait_sel) = spec.wait_for {
        let max_ms = spec.wait_for_ms.unwrap_or(3000).min(15_000);
        let deadline = Instant::now() + std::time::Duration::from_millis(max_ms);
        let sel_js = serde_json::to_string(wait_sel)?;
        let mut found = false;
        while Instant::now() < deadline {
            let val = eval_in_page(
                app_dir,
                &format!("return Boolean(window.__pottoInspect?.resolveTarget({sel_js}));"),
            )?;
            if val.as_bool() == Some(true) {
                found = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(40));
        }
        if !found {
            return Ok(ContractOutcome {
                name: spec.name.clone(),
                ok: false,
                stage: "requires".into(),
                duration_ms: started.elapsed().as_millis(),
                requires: requires_out,
                actions_executed: 0,
                ensures: ensures_out,
                error: Some(format!(
                    "wait_for selector '{wait_sel}' did not appear within {max_ms}ms"
                )),
            });
        }
    }

    // 1. Evaluate requires (auto-poll up to wait_for_ms / default 2500ms if async hydration
    //    hasn't finished mounting yet — 0ms extra overhead when predicates pass immediately!)
    let empty_prev = PrevSnapshot::default();
    let req_wait_ms = spec.wait_for_ms.unwrap_or(2500).min(15_000);
    let req_deadline = Instant::now() + std::time::Duration::from_millis(req_wait_ms);
    for (raw, pred) in &parsed_req {
        let mut outcome = eval_predicate(app_dir, raw, pred, &empty_prev)?;
        while !outcome.ok && Instant::now() < req_deadline {
            std::thread::sleep(std::time::Duration::from_millis(40));
            outcome = eval_predicate(app_dir, raw, pred, &empty_prev)?;
        }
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

    // 2. Snapshot any `prev_*` / `moved(...)` targets BEFORE actions (from ensures AND inline asserts).
    let mut prev_num_sels = BTreeSet::new();
    let mut prev_cnt_sels = BTreeSet::new();
    let mut prev_txt_sels = BTreeSet::new();
    let mut prev_attr_keys = BTreeSet::new();
    let mut prev_style_keys = BTreeSet::new();
    let mut prev_rect_sels = BTreeSet::new();

    fn collect_prev_rec(
        pred: &ParsedPredicate,
        prev_num_sels: &mut BTreeSet<String>,
        prev_cnt_sels: &mut BTreeSet<String>,
        prev_txt_sels: &mut BTreeSet<String>,
        prev_attr_keys: &mut BTreeSet<(String, String)>,
        prev_style_keys: &mut BTreeSet<(String, String)>,
        prev_rect_sels: &mut BTreeSet<String>,
    ) {
        match pred {
            ParsedPredicate::NumberCmpPrev(_, _, prev_sel, _) => {
                prev_num_sels.insert(prev_sel.clone());
            }
            ParsedPredicate::CountCmpPrev(_, _, prev_sel, _) => {
                prev_cnt_sels.insert(prev_sel.clone());
            }
            ParsedPredicate::TextCmpPrev(_, _, prev_sel) => {
                prev_txt_sels.insert(prev_sel.clone());
            }
            ParsedPredicate::AttrCmpPrev(_, _, _, ps, pa) => {
                prev_attr_keys.insert((ps.clone(), pa.clone()));
            }
            ParsedPredicate::StyleCmpPrev(_, _, _, ps, pp) => {
                prev_style_keys.insert((ps.clone(), pp.clone()));
            }
            ParsedPredicate::Moved(sel) => {
                prev_rect_sels.insert(sel.clone());
            }
            ParsedPredicate::Negate(inner) => collect_prev_rec(
                inner,
                prev_num_sels,
                prev_cnt_sels,
                prev_txt_sels,
                prev_attr_keys,
                prev_style_keys,
                prev_rect_sels,
            ),
            _ => {}
        }
    }
    let mut collect_prev = |pred: &ParsedPredicate| {
        collect_prev_rec(
            pred,
            &mut prev_num_sels,
            &mut prev_cnt_sels,
            &mut prev_txt_sels,
            &mut prev_attr_keys,
            &mut prev_style_keys,
            &mut prev_rect_sels,
        );
    };
    for (_, pred) in &parsed_ens {
        collect_prev(pred);
    }
    for act in &spec.actions {
        if act.op == "assert" {
            if let Some(raw) = act.predicate.as_deref().or(act.value.as_deref()) {
                if let Ok(p) = parse_predicate(raw) {
                    collect_prev(&p);
                }
            }
        }
    }

    let mut prev = PrevSnapshot::default();
    for sel in prev_num_sels {
        if let Some(n) = read_selector_number(app_dir, &sel)? {
            prev.numbers.insert(sel, n);
        }
    }
    for sel in prev_cnt_sels {
        let n = read_selector_count(app_dir, &sel)?;
        prev.counts.insert(sel, n);
    }
    for sel in prev_txt_sels {
        if let Some(t) = read_selector_text(app_dir, &sel)? {
            prev.texts.insert(sel, t);
        }
    }
    for (sel, attr) in prev_attr_keys {
        if let Some(v) = read_selector_attr(app_dir, &sel, &attr)? {
            prev.attrs.insert((sel, attr), v);
        }
    }
    for (sel, prop) in prev_style_keys {
        if let Some(v) = read_selector_style(app_dir, &sel, &prop)? {
            prev.styles.insert((sel, prop), v);
        }
    }
    for sel in prev_rect_sels {
        if let Some(xy) = read_selector_rect_xy(app_dir, &sel)? {
            prev.rects.insert(sel, xy);
        }
    }

    // 3. Execute action sequence (including `wait_for` and inline `assert`)
    for act in &spec.actions {
        if act.op == "wait_for" || act.op == "wait-for" {
            let wait_sel = act
                .target
                .as_deref()
                .or(act.value.as_deref())
                .ok_or_else(|| anyhow!("wait_for action missing target selector"))?;
            let max_ms = act.timeout_ms.or(act.ms).unwrap_or(3000).min(15_000);
            let deadline = Instant::now() + std::time::Duration::from_millis(max_ms);
            let sel_js = serde_json::to_string(wait_sel)?;
            let mut found = false;
            while Instant::now() < deadline {
                let val = eval_in_page(
                    app_dir,
                    &format!("return Boolean(window.__pottoInspect?.resolveTarget({sel_js}));"),
                )?;
                if val.as_bool() == Some(true) {
                    found = true;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(40));
            }
            if !found {
                return Ok(ContractOutcome {
                    name: spec.name.clone(),
                    ok: false,
                    stage: "actions".into(),
                    duration_ms: started.elapsed().as_millis(),
                    requires: requires_out,
                    actions_executed,
                    ensures: ensures_out,
                    error: Some(format!(
                        "action #{} (wait_for) timed out waiting for '{wait_sel}' after {max_ms}ms",
                        actions_executed + 1
                    )),
                });
            }
            actions_executed += 1;
            continue;
        }
        if act.op == "assert" {
            let raw = act
                .predicate
                .as_deref()
                .or(act.value.as_deref())
                .ok_or_else(|| anyhow!("assert action missing predicate"))?;
            let pred = parse_predicate(raw)?;
            let poll_deadline = Instant::now() + std::time::Duration::from_millis(ensure_poll_ms);
            let mut outcome = eval_predicate(app_dir, raw, &pred, &prev)?;
            while !outcome.ok && Instant::now() < poll_deadline {
                std::thread::sleep(std::time::Duration::from_millis(40));
                outcome = eval_predicate(app_dir, raw, &pred, &prev)?;
            }
            if !outcome.ok {
                return Ok(ContractOutcome {
                    name: spec.name.clone(),
                    ok: false,
                    stage: "actions".into(),
                    duration_ms: started.elapsed().as_millis(),
                    requires: requires_out,
                    actions_executed,
                    ensures: ensures_out,
                    error: Some(format!(
                        "action #{} (assert) failed: {raw} (actual: {})",
                        actions_executed + 1,
                        outcome
                            .actual
                            .as_ref()
                            .map(|v| v.to_string())
                            .unwrap_or_else(|| "null".into())
                    )),
                });
            }
            actions_executed += 1;
            continue;
        }
        let payload = build_action_json(act)?;
        let (reply, _) = client::ensure_session_and_send(
            app_dir,
            true,
            SessionCommand::Act { action: payload },
        )?;
        if !reply.ok || reply.data.get("ok").and_then(Value::as_bool) == Some(false) {
            let err = reply
                .error
                .or_else(|| {
                    reply
                        .data
                        .get("error")
                        .and_then(Value::as_str)
                        .map(String::from)
                })
                .unwrap_or_else(|| "action execution failed".into());
            return Ok(ContractOutcome {
                name: spec.name.clone(),
                ok: false,
                stage: "actions".into(),
                duration_ms: started.elapsed().as_millis(),
                requires: requires_out,
                actions_executed,
                ensures: ensures_out,
                error: Some(format!(
                    "action #{} ({}) failed: {err}",
                    actions_executed + 1,
                    act.op
                )),
            });
        }
        actions_executed += 1;
    }

    // 4. Evaluate ensures (auto-poll up to `ensure_poll_ms` if async React/SQLite update is still settling;
    //    0ms extra cost when all predicates pass immediately!)
    let ens_deadline = Instant::now() + std::time::Duration::from_millis(ensure_poll_ms);
    let mut all_ens_ok = true;
    let mut first_err = None;
    for (raw, pred) in &parsed_ens {
        let mut outcome = eval_predicate(app_dir, raw, pred, &prev)?;
        while !outcome.ok && Instant::now() < ens_deadline {
            std::thread::sleep(std::time::Duration::from_millis(40));
            outcome = eval_predicate(app_dir, raw, pred, &prev)?;
        }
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

    let (base_rep, _) = client::ensure_session_and_send(
        app_dir,
        true,
        SessionCommand::Inspect { screenshot: None },
    )?;
    let known_runtime_errors = count_runtime_errors(&base_rep.data);
    let known_failed_reqs = count_failed_requests(&base_rep.data);
    let known_layout_sigs = collect_fuzz_layout_signatures(&base_rep.data);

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
                    message: insp
                        .error
                        .unwrap_or_else(|| "inspect failed during fuzzing".into()),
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
                    message: format!(
                        "Fuzz step #{step} ({op} {ref_id}) triggered runtime error: {latest_msg}"
                    ),
                    hint: Some(format!(
                        "Replay deterministically with `potto verify --fuzz {step} --seed {seed}`."
                    )),
                }),
            });
        }

        // Check newly introduced failed local/package requests (e.g., lazy route 404 or broken asset)
        let cur_failed_reqs = count_failed_requests(&post.data);
        if cur_failed_reqs > known_failed_reqs {
            let latest_path = post
                .data
                .get("failed_requests")
                .and_then(Value::as_array)
                .and_then(|arr| arr.last())
                .and_then(|r| r.get("path").and_then(Value::as_str))
                .unwrap_or("unknown")
                .to_string();
            return Ok(FuzzOutcome {
                ok: false,
                seed,
                steps_requested: steps,
                steps_executed: step,
                duration_ms: started.elapsed().as_millis(),
                trace,
                counterexample: Some(Finding {
                    rule: "fuzz.missing_resource".into(),
                    severity: Severity::Blocker,
                    layer: "fuzz".into(),
                    file: Some(latest_path.clone()),
                    line: None,
                    col: None,
                    selector: Some(ref_id.clone()),
                    viewport: None,
                    message: format!("Fuzz step #{step} ({op} {ref_id}) triggered failed resource request: {latest_path}"),
                    hint: Some(format!("Replay with `potto verify --fuzz {step} --seed {seed}`.")),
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
                    message: format!(
                        "Fuzz step #{step} ({op} {ref_id}) caused blank/empty root DOM"
                    ),
                    hint: Some(format!(
                        "Replay with `potto verify --fuzz {step} --seed {seed}`."
                    )),
                }),
            });
        }

        if profile != VerifyProfile::Migrated {
            if let Some((code, issue)) =
                find_new_fuzz_layout_blocker(&post.data, &known_layout_sigs)
            {
                let rule = if code == "ELEMENT_OVERLAP" {
                    "fuzz.layout_overlap"
                } else {
                    "fuzz.layout_regression"
                };
                let profile_flag = if profile == VerifyProfile::Strict {
                    "--profile strict "
                } else {
                    ""
                };
                return Ok(FuzzOutcome {
                    ok: false,
                    seed,
                    steps_requested: steps,
                    steps_executed: step,
                    duration_ms: started.elapsed().as_millis(),
                    trace,
                    counterexample: Some(Finding {
                        rule: rule.into(),
                        severity: Severity::Blocker,
                        layer: "fuzz".into(),
                        file: None,
                        line: None,
                        col: None,
                        selector: Some(ref_id.clone()),
                        viewport: None,
                        message: format!(
                            "Fuzz step #{step} ({op} {ref_id}) produced layout regression ({code}): {issue}"
                        ),
                        hint: Some(format!(
                            "Replay with `potto verify {profile_flag}--fuzz {step} --seed {seed}`."
                        )),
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

fn fuzz_layout_issue_signature(issue: &Value) -> Option<(&'static str, String)> {
    let code = issue.get("code").and_then(Value::as_str)?;
    match code {
        "ELEMENT_OVERLAP"
            if issue.get("intentional_overlay").and_then(Value::as_bool) != Some(true) =>
        {
            let sels = issue
                .get("selectors")
                .map(|v| v.to_string())
                .unwrap_or_default();
            Some(("ELEMENT_OVERLAP", format!("ELEMENT_OVERLAP:{sels}")))
        }
        "TITLEBAR_OCCLUSION" => {
            let sel = issue
                .get("selector")
                .and_then(Value::as_str)
                .unwrap_or_default();
            Some(("TITLEBAR_OCCLUSION", format!("TITLEBAR_OCCLUSION:{sel}")))
        }
        "VIEWPORT_OVERFLOW" => {
            let sel = issue
                .get("selector")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let axis = issue.get("axis").and_then(Value::as_str).unwrap_or("x");
            Some((
                "VIEWPORT_OVERFLOW",
                format!("VIEWPORT_OVERFLOW:{axis}:{sel}"),
            ))
        }
        _ => None,
    }
}

fn collect_fuzz_layout_signatures(report: &Value) -> BTreeSet<String> {
    report
        .get("layout_issues")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(fuzz_layout_issue_signature)
                .map(|(_, sig)| sig)
                .collect()
        })
        .unwrap_or_default()
}

fn find_new_fuzz_layout_blocker<'a>(
    report: &'a Value,
    baseline: &BTreeSet<String>,
) -> Option<(&'static str, &'a Value)> {
    let arr = report.get("layout_issues")?.as_array()?;
    for issue in arr {
        if let Some((code, sig)) = fuzz_layout_issue_signature(issue) {
            if !baseline.contains(&sig) {
                return Some((code, issue));
            }
        }
    }
    None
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
        let tag = item
            .get("tag")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let role = item
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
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
                    "target": act.target.as_deref().ok_or_else(|| anyhow!("click action missing target or x/y"))?,
                    "pointer": act.pointer.unwrap_or(false),
                }))
            }
        }
        "pointer_click" | "pointer-click" => {
            if let (Some(x), Some(y)) = (act.x, act.y) {
                Ok(json!({ "op": "pointer_click", "x": x, "y": y }))
            } else if let Some(ref at) = act.at {
                Ok(json!({ "op": "pointer_click", "at": at }))
            } else {
                Ok(json!({
                    "op": "pointer_click",
                    "target": act.target.as_deref().ok_or_else(|| anyhow!("pointer_click action missing target or x/y"))?,
                }))
            }
        }
        "drag" => Ok(json!({
            "op": "drag",
            "from": act.from.as_deref().or(act.target.as_deref()),
            "to": act.to.as_deref(),
            "from_x": act.from_x,
            "from_y": act.from_y,
            "to_x": act.to_x,
            "to_y": act.to_y,
            "steps": act.steps.unwrap_or(8),
        })),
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
            .or_else(|| {
                rep.data
                    .get("error")
                    .and_then(Value::as_str)
                    .map(String::from)
            })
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

fn count_failed_requests(data: &Value) -> usize {
    data.get("failed_requests")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0)
}

fn read_selector_count(app_dir: &Path, sel: &str) -> Result<usize> {
    let sel_js = serde_json::to_string(sel)?;
    let val = eval_in_page(
        app_dir,
        &format!(
            "return window.__pottoInspect?.queryAllDeep ? window.__pottoInspect.queryAllDeep({sel_js}).length : document.querySelectorAll({sel_js}).length;"
        ),
    )?;
    Ok(val.as_u64().unwrap_or(0) as usize)
}

fn read_selector_attr(app_dir: &Path, sel: &str, attr: &str) -> Result<Option<String>> {
    let sel_js = serde_json::to_string(sel)?;
    let attr_js = serde_json::to_string(attr)?;
    let val = eval_in_page(
        app_dir,
        &format!(
            "const el = window.__pottoInspect?.resolveTarget({sel_js}); return el ? el.getAttribute({attr_js}) : null;"
        ),
    )?;
    Ok(val.as_str().map(String::from))
}

fn read_selector_style(app_dir: &Path, sel: &str, prop: &str) -> Result<Option<String>> {
    let sel_js = serde_json::to_string(sel)?;
    let prop_js = serde_json::to_string(prop)?;
    let val = eval_in_page(
        app_dir,
        &format!(
            "const el = window.__pottoInspect?.resolveTarget({sel_js}); return el ? window.getComputedStyle(el).getPropertyValue({prop_js}).trim() : null;"
        ),
    )?;
    Ok(val.as_str().map(String::from))
}

fn read_selector_rect_xy(app_dir: &Path, sel: &str) -> Result<Option<(f64, f64)>> {
    let sel_js = serde_json::to_string(sel)?;
    let val = eval_in_page(
        app_dir,
        &format!(
            "const el = window.__pottoInspect?.resolveTarget({sel_js}); if (!el) return null; const r = el.getBoundingClientRect(); return [r.left, r.top];"
        ),
    )?;
    let Some(arr) = val.as_array() else {
        return Ok(None);
    };
    if arr.len() == 2 {
        if let (Some(x), Some(y)) = (arr[0].as_f64(), arr[1].as_f64()) {
            return Ok(Some((x, y)));
        }
    }
    Ok(None)
}

fn read_selector_text(app_dir: &Path, sel: &str) -> Result<Option<String>> {
    let sel_js = serde_json::to_string(sel)?;
    let val = eval_in_page(
        app_dir,
        &format!(
            r#"const el = window.__pottoInspect?.resolveTarget({sel_js});
return el ? String(el.innerText ?? el.textContent ?? "").replace(/\s+/g, " ").trim() : null;"#
        ),
    )?;
    Ok(val.as_str().map(String::from))
}

fn eval_predicate(
    app_dir: &Path,
    raw: &str,
    pred: &ParsedPredicate,
    prev: &PrevSnapshot,
) -> Result<PredicateOutcome> {
    match pred {
        ParsedPredicate::Exists(sel) => {
            let sel_js = serde_json::to_string(sel)?;
            let val = eval_in_page(
                app_dir,
                &format!("return Boolean(window.__pottoInspect?.resolveTarget({sel_js}));"),
            )?;
            let ok = val.as_bool().unwrap_or(false);
            Ok(PredicateOutcome {
                predicate: raw.into(),
                ok,
                actual: Some(val),
                error: None,
            })
        }
        ParsedPredicate::NotExists(sel) => {
            let sel_js = serde_json::to_string(sel)?;
            let val = eval_in_page(
                app_dir,
                &format!("return Boolean(window.__pottoInspect?.resolveTarget({sel_js}));"),
            )?;
            let exists = val.as_bool().unwrap_or(false);
            Ok(PredicateOutcome {
                predicate: raw.into(),
                ok: !exists,
                actual: Some(val),
                error: None,
            })
        }
        ParsedPredicate::Visible(sel) => {
            let sel_js = serde_json::to_string(sel)?;
            let val = eval_in_page(
                app_dir,
                &format!(
                    r#"const el = window.__pottoInspect?.resolveTarget({sel_js});
return Boolean(el && window.__pottoInspect?.isElementVisible(el));"#
                ),
            )?;
            let ok = val.as_bool().unwrap_or(false);
            Ok(PredicateOutcome {
                predicate: raw.into(),
                ok,
                actual: Some(val),
                error: None,
            })
        }
        ParsedPredicate::NotVisible(sel) => {
            let sel_js = serde_json::to_string(sel)?;
            let val = eval_in_page(
                app_dir,
                &format!(
                    r#"const el = window.__pottoInspect?.resolveTarget({sel_js});
return Boolean(el && window.__pottoInspect?.isElementVisible(el));"#
                ),
            )?;
            let vis = val.as_bool().unwrap_or(false);
            Ok(PredicateOutcome {
                predicate: raw.into(),
                ok: !vis,
                actual: Some(val),
                error: None,
            })
        }
        ParsedPredicate::Clickable(sel) => {
            let sel_js = serde_json::to_string(sel)?;
            let val = eval_in_page(
                app_dir,
                &format!(
                    r#"const el = window.__pottoInspect?.resolveTarget({sel_js});
if (!el) return {{ ok: false, reason: "not_found" }};
return window.__pottoInspect?.isElementClickable(el) ?? {{ ok: false, reason: "no_inspector" }};"#
                ),
            )?;
            let ok = val.get("ok").and_then(Value::as_bool).unwrap_or(false);
            Ok(PredicateOutcome {
                predicate: raw.into(),
                ok,
                actual: Some(val),
                error: None,
            })
        }
        ParsedPredicate::HasClass(sel, cls, expected) => {
            let sel_js = serde_json::to_string(sel)?;
            let cls_js = serde_json::to_string(cls)?;
            let val = eval_in_page(
                app_dir,
                &format!(
                    "const el = window.__pottoInspect?.resolveTarget({sel_js}); return Boolean(el && el.classList?.contains({cls_js}));"
                ),
            )?;
            let has = val.as_bool().unwrap_or(false);
            let ok = if *expected { has } else { !has };
            Ok(PredicateOutcome {
                predicate: raw.into(),
                ok,
                actual: Some(val),
                error: None,
            })
        }
        ParsedPredicate::ImgLoaded(sel) => {
            let sel_js = serde_json::to_string(sel)?;
            let val = eval_in_page(
                app_dir,
                &format!(
                    r#"const el = window.__pottoInspect?.resolveTarget({sel_js});
if (!el || el.tagName?.toLowerCase() !== "img") return {{ ok: false, reason: "not_img" }};
return {{ ok: Boolean(el.complete && el.naturalWidth > 0), complete: Boolean(el.complete), naturalWidth: el.naturalWidth || 0, naturalHeight: el.naturalHeight || 0 }};"#
                ),
            )?;
            let ok = val.get("ok").and_then(Value::as_bool).unwrap_or(false);
            Ok(PredicateOutcome {
                predicate: raw.into(),
                ok,
                actual: Some(val),
                error: None,
            })
        }
        ParsedPredicate::Moved(sel) => {
            let cur = read_selector_rect_xy(app_dir, sel)?;
            let old = prev.rects.get(sel).copied();
            match (cur, old) {
                (Some((cx, cy)), Some((ox, oy))) => {
                    let dist = ((cx - ox).powi(2) + (cy - oy).powi(2)).sqrt();
                    let ok = dist >= 2.0;
                    Ok(PredicateOutcome {
                        predicate: raw.into(),
                        ok,
                        actual: Some(
                            json!({ "prev": [ox, oy], "current": [cx, cy], "distance_px": (dist * 10.0).round() / 10.0 }),
                        ),
                        error: None,
                    })
                }
                (c, p) => Ok(PredicateOutcome {
                    predicate: raw.into(),
                    ok: false,
                    actual: Some(json!({ "prev": p, "current": c })),
                    error: Some(format!("missing bounding rect for moved({sel})")),
                }),
            }
        }
        ParsedPredicate::AttrContains(sel, attr, needle) => {
            let cur = read_selector_attr(app_dir, sel, attr)?;
            let ok = cur
                .as_deref()
                .map(|v| v.contains(needle.as_str()))
                .unwrap_or(false);
            Ok(PredicateOutcome {
                predicate: raw.into(),
                ok,
                actual: Some(json!(cur)),
                error: None,
            })
        }
        ParsedPredicate::AttrCmp(sel, attr, is_eq, expected) => {
            let cur = read_selector_attr(app_dir, sel, attr)?;
            let eq = cur
                .as_deref()
                .map(|v| v == expected.as_str())
                .unwrap_or(false);
            let ok = if *is_eq { eq } else { !eq };
            Ok(PredicateOutcome {
                predicate: raw.into(),
                ok,
                actual: Some(json!(cur)),
                error: None,
            })
        }
        ParsedPredicate::AttrCmpPrev(sel, attr, is_eq, psel, pattr) => {
            let cur = read_selector_attr(app_dir, sel, attr)?;
            let old = prev.attrs.get(&(psel.clone(), pattr.clone())).cloned();
            match (cur, old) {
                (Some(c), Some(p)) => {
                    let eq = c == p;
                    let ok = if *is_eq { eq } else { !eq };
                    Ok(PredicateOutcome {
                        predicate: raw.into(),
                        ok,
                        actual: Some(json!({ "current": c, "prev": p })),
                        error: None,
                    })
                }
                (c, p) => Ok(PredicateOutcome {
                    predicate: raw.into(),
                    ok: false,
                    actual: Some(json!({ "current": c, "prev": p })),
                    error: Some(format!(
                        "missing attr for {sel}[{attr}] or prev_attr({psel}, {pattr})"
                    )),
                }),
            }
        }
        ParsedPredicate::StyleContains(sel, prop, needle) => {
            let cur = read_selector_style(app_dir, sel, prop)?;
            let ok = cur
                .as_deref()
                .map(|v| v.contains(needle.as_str()))
                .unwrap_or(false);
            Ok(PredicateOutcome {
                predicate: raw.into(),
                ok,
                actual: Some(json!(cur)),
                error: None,
            })
        }
        ParsedPredicate::StyleCmp(sel, prop, is_eq, expected) => {
            let cur = read_selector_style(app_dir, sel, prop)?;
            let eq = cur
                .as_deref()
                .map(|v| v == expected.as_str())
                .unwrap_or(false);
            let ok = if *is_eq { eq } else { !eq };
            Ok(PredicateOutcome {
                predicate: raw.into(),
                ok,
                actual: Some(json!(cur)),
                error: None,
            })
        }
        ParsedPredicate::StyleCmpPrev(sel, prop, is_eq, psel, pprop) => {
            let cur = read_selector_style(app_dir, sel, prop)?;
            let old = prev.styles.get(&(psel.clone(), pprop.clone())).cloned();
            match (cur, old) {
                (Some(c), Some(p)) => {
                    let eq = c == p;
                    let ok = if *is_eq { eq } else { !eq };
                    Ok(PredicateOutcome {
                        predicate: raw.into(),
                        ok,
                        actual: Some(json!({ "current": c, "prev": p })),
                        error: None,
                    })
                }
                (c, p) => Ok(PredicateOutcome {
                    predicate: raw.into(),
                    ok: false,
                    actual: Some(json!({ "current": c, "prev": p })),
                    error: Some(format!(
                        "missing style for {sel}({prop}) or prev_style({psel}, {pprop})"
                    )),
                }),
            }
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
            let ok = val
                .as_str()
                .map(|t| t.contains(needle.as_str()))
                .unwrap_or(false);
            Ok(PredicateOutcome {
                predicate: raw.into(),
                ok,
                actual: Some(val),
                error: None,
            })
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
            let eq = val
                .as_str()
                .map(|t| t == expected.as_str())
                .unwrap_or(false);
            let ok = if *is_eq { eq } else { !eq };
            Ok(PredicateOutcome {
                predicate: raw.into(),
                ok,
                actual: Some(val),
                error: None,
            })
        }
        ParsedPredicate::TextCmpPrev(sel, is_eq, prev_sel) => {
            let cur = read_selector_text(app_dir, sel)?;
            let old = prev.texts.get(prev_sel);
            match (cur, old) {
                (Some(c), Some(p)) => {
                    let eq = c == *p;
                    let ok = if *is_eq { eq } else { !eq };
                    Ok(PredicateOutcome {
                        predicate: raw.into(),
                        ok,
                        actual: Some(json!({ "current": c, "prev": p })),
                        error: None,
                    })
                }
                (c, p) => Ok(PredicateOutcome {
                    predicate: raw.into(),
                    ok: false,
                    actual: Some(json!({ "current": c, "prev": p })),
                    error: Some(format!("missing text for {sel} or prev_text({prev_sel})")),
                }),
            }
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
            let eq = val
                .as_str()
                .map(|t| t == expected.as_str())
                .unwrap_or(false);
            let ok = if *is_eq { eq } else { !eq };
            Ok(PredicateOutcome {
                predicate: raw.into(),
                ok,
                actual: Some(val),
                error: None,
            })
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
            let old = prev.numbers.get(prev_sel).copied();
            match (cur, old) {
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
                    actual: Some(json!({ "current": cur, "prev": old })),
                    error: Some(format!(
                        "missing numeric value for {sel} or prev_number({prev_sel})"
                    )),
                }),
            }
        }
        ParsedPredicate::CountCmp(sel, op, rhs) => {
            let n = read_selector_count(app_dir, sel)?;
            let ok = op.eval_f64(n as f64, *rhs as f64);
            Ok(PredicateOutcome {
                predicate: raw.into(),
                ok,
                actual: Some(json!(n)),
                error: None,
            })
        }
        ParsedPredicate::CountCmpPrev(sel, op, prev_sel, delta) => {
            let cur = read_selector_count(app_dir, sel)?;
            match prev.counts.get(prev_sel).copied() {
                Some(p) => {
                    let expected = (p as i64) + delta;
                    let ok = op.eval_f64(cur as f64, expected as f64);
                    Ok(PredicateOutcome {
                        predicate: raw.into(),
                        ok,
                        actual: Some(json!({ "current": cur, "prev": p, "expected": expected })),
                        error: None,
                    })
                }
                None => Ok(PredicateOutcome {
                    predicate: raw.into(),
                    ok: false,
                    actual: Some(json!({ "current": cur, "prev": null })),
                    error: Some(format!("missing snapshot for prev_count({prev_sel})")),
                }),
            }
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
            Ok(PredicateOutcome {
                predicate: raw.into(),
                ok,
                actual: Some(val),
                error: None,
            })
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
            Ok(PredicateOutcome {
                predicate: raw.into(),
                ok,
                actual: Some(val),
                error: None,
            })
        }
        ParsedPredicate::RuntimeErrorsZero => {
            let val = eval_in_page(
                app_dir,
                r#"return (window.__pottoInternal?.getErrors() || []).filter((e) => e.stage === "runtime").length;"#,
            )?;
            let n = val.as_u64().unwrap_or(0);
            Ok(PredicateOutcome {
                predicate: raw.into(),
                ok: n == 0,
                actual: Some(json!(n)),
                error: None,
            })
        }
        ParsedPredicate::ConsoleErrorsZero => {
            let val = eval_in_page(
                app_dir,
                r#"return (window.__pottoInternal?.getErrors() || []).filter((e) => e.stage === "console").length;"#,
            )?;
            let n = val.as_u64().unwrap_or(0);
            Ok(PredicateOutcome {
                predicate: raw.into(),
                ok: n == 0,
                actual: Some(json!(n)),
                error: None,
            })
        }
        ParsedPredicate::FailedRequestsZero => {
            let (insp, _) = client::ensure_session_and_send(
                app_dir,
                true,
                SessionCommand::Inspect { screenshot: None },
            )?;
            let n = count_failed_requests(&insp.data) as u64;
            Ok(PredicateOutcome {
                predicate: raw.into(),
                ok: n == 0,
                actual: Some(json!(n)),
                error: None,
            })
        }
        ParsedPredicate::NoOverflow => {
            let (insp, _) = client::ensure_session_and_send(
                app_dir,
                true,
                SessionCommand::Inspect { screenshot: None },
            )?;
            let vp_x = insp
                .data
                .get("window")
                .and_then(|w| w.get("viewport_overflow_x"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let overflow_issues: Vec<Value> = insp
                .data
                .get("layout_issues")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter(|i| {
                            matches!(
                                i.get("code").and_then(Value::as_str),
                                Some("VIEWPORT_OVERFLOW" | "TITLEBAR_OCCLUSION")
                            )
                        })
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            let ok = vp_x <= 2 && overflow_issues.is_empty();
            Ok(PredicateOutcome {
                predicate: raw.into(),
                ok,
                actual: if ok {
                    Some(json!(0))
                } else {
                    Some(json!({
                        "viewport_overflow_x": vp_x,
                        "issues": overflow_issues,
                    }))
                },
                error: None,
            })
        }
        ParsedPredicate::JsExpr(expr) => {
            let val = eval_in_page(app_dir, &format!("return Boolean(({expr}));"))?;
            let ok = val.as_bool().unwrap_or(false);
            Ok(PredicateOutcome {
                predicate: raw.into(),
                ok,
                actual: Some(val),
                error: None,
            })
        }
        ParsedPredicate::Negate(inner) => {
            let sub = eval_predicate(app_dir, raw, inner, prev)?;
            Ok(PredicateOutcome {
                predicate: raw.into(),
                ok: !sub.ok,
                actual: sub.actual,
                error: sub.error,
            })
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
        assert_eq!(
            parse_predicate("exists('#btn')").unwrap(),
            ParsedPredicate::Exists("#btn".into())
        );
        assert_eq!(
            parse_predicate("#cell-E3 exists").unwrap(),
            ParsedPredicate::Exists("#cell-E3".into())
        );
        assert_eq!(
            parse_predicate("visible('#gl')").unwrap(),
            ParsedPredicate::Visible("#gl".into())
        );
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
        assert_eq!(
            parse_predicate("runtime_errors == 0").unwrap(),
            ParsedPredicate::RuntimeErrorsZero
        );
        assert_eq!(
            parse_predicate("no_overflow").unwrap(),
            ParsedPredicate::NoOverflow
        );
        assert_eq!(
            parse_predicate("!exists('#modal')").unwrap(),
            ParsedPredicate::NotExists("#modal".into())
        );
        assert_eq!(
            parse_predicate("not_exists('#modal')").unwrap(),
            ParsedPredicate::NotExists("#modal".into())
        );
        assert_eq!(
            parse_predicate("!visible('#drawer')").unwrap(),
            ParsedPredicate::NotVisible("#drawer".into())
        );
        assert_eq!(
            parse_predicate("not_visible('#drawer')").unwrap(),
            ParsedPredicate::NotVisible("#drawer".into())
        );
        assert_eq!(
            parse_predicate("count('.row') == prev_count('.row') + 2").unwrap(),
            ParsedPredicate::CountCmpPrev(".row".into(), CmpOp::Eq, ".row".into(), 2)
        );
        assert_eq!(
            parse_predicate("count('.row') == prev_count('.row') - 1").unwrap(),
            ParsedPredicate::CountCmpPrev(".row".into(), CmpOp::Eq, ".row".into(), -1)
        );
        assert_eq!(
            parse_predicate("text('#status') != prev_text('#status')").unwrap(),
            ParsedPredicate::TextCmpPrev("#status".into(), false, "#status".into())
        );
        let hint_err = parse_predicate("contains('#msg', 'ok')")
            .unwrap_err()
            .to_string();
        assert!(
            hint_err.contains("text('#selector') contains"),
            "got: {hint_err}"
        );
        let canvas_err = parse_predicate("canvas_non_blank").unwrap_err().to_string();
        assert!(
            canvas_err.contains("canvas_non_blank('#canvas')"),
            "got: {canvas_err}"
        );
    }

    #[test]
    fn parses_all_extended_v08_predicates_and_operators() {
        assert_eq!(
            parse_predicate("clickable('#submit')").unwrap(),
            ParsedPredicate::Clickable("#submit".into())
        );
        assert_eq!(
            parse_predicate("has_class('#root', 'dark')").unwrap(),
            ParsedPredicate::HasClass("#root".into(), "dark".into(), true)
        );
        assert_eq!(
            parse_predicate("!has_class('#modal', 'open')").unwrap(),
            ParsedPredicate::HasClass("#modal".into(), "open".into(), false)
        );
        assert_eq!(
            parse_predicate("not visible('#modal')").unwrap(),
            ParsedPredicate::NotVisible("#modal".into())
        );
        assert_eq!(
            parse_predicate("not exists('#spinner')").unwrap(),
            ParsedPredicate::NotExists("#spinner".into())
        );
        assert_eq!(
            parse_predicate("not has_class('#modal', 'open')").unwrap(),
            ParsedPredicate::HasClass("#modal".into(), "open".into(), false)
        );
        assert_eq!(
            parse_predicate("not clickable('#disabled-btn')").unwrap(),
            ParsedPredicate::Negate(Box::new(ParsedPredicate::Clickable("#disabled-btn".into())))
        );
        assert_eq!(
            parse_predicate("img_loaded('#hero-img')").unwrap(),
            ParsedPredicate::ImgLoaded("#hero-img".into())
        );
        assert_eq!(
            parse_predicate("moved('#node-1')").unwrap(),
            ParsedPredicate::Moved("#node-1".into())
        );
        assert_eq!(
            parse_predicate("failed_requests == 0").unwrap(),
            ParsedPredicate::FailedRequestsZero
        );
        assert_eq!(
            parse_predicate("no_failed_requests").unwrap(),
            ParsedPredicate::FailedRequestsZero
        );
        assert_eq!(
            parse_predicate("no_console_errors").unwrap(),
            ParsedPredicate::ConsoleErrorsZero
        );
        assert_eq!(
            parse_predicate("console_errors == 0").unwrap(),
            ParsedPredicate::ConsoleErrorsZero
        );
        assert_eq!(
            parse_predicate("layout_overflow == 0").unwrap(),
            ParsedPredicate::NoOverflow
        );
        assert_eq!(
            parse_predicate("js(window.__ready === true)").unwrap(),
            ParsedPredicate::JsExpr("window.__ready === true".into())
        );

        assert_eq!(
            parse_predicate("attr('#node', 'data-x') == '120'").unwrap(),
            ParsedPredicate::AttrCmp("#node".into(), "data-x".into(), true, "120".into())
        );
        assert_eq!(
            parse_predicate("attr('#node', 'data-state') != 'idle'").unwrap(),
            ParsedPredicate::AttrCmp("#node".into(), "data-state".into(), false, "idle".into())
        );
        assert_eq!(
            parse_predicate("attr('#link', 'href') contains 'docs'").unwrap(),
            ParsedPredicate::AttrContains("#link".into(), "href".into(), "docs".into())
        );
        assert_eq!(
            parse_predicate("attr('#node', 'data-x') != prev_attr('#node', 'data-x')").unwrap(),
            ParsedPredicate::AttrCmpPrev(
                "#node".into(),
                "data-x".into(),
                false,
                "#node".into(),
                "data-x".into()
            )
        );
        assert_eq!(
            parse_predicate("style('#box', 'display') == 'grid'").unwrap(),
            ParsedPredicate::StyleCmp("#box".into(), "display".into(), true, "grid".into())
        );
        assert_eq!(
            parse_predicate("style('#box', 'color') contains 'rgb'").unwrap(),
            ParsedPredicate::StyleContains("#box".into(), "color".into(), "rgb".into())
        );
        assert_eq!(
            parse_predicate(
                "style('#box', 'background-color') != prev_style('#box', 'background-color')"
            )
            .unwrap(),
            ParsedPredicate::StyleCmpPrev(
                "#box".into(),
                "background-color".into(),
                false,
                "#box".into(),
                "background-color".into()
            )
        );
        assert_eq!(
            parse_predicate("value('#qty') == '5'").unwrap(),
            ParsedPredicate::ValueCmp("#qty".into(), true, "5".into())
        );
        assert_eq!(
            parse_predicate("value('#qty') != '0'").unwrap(),
            ParsedPredicate::ValueCmp("#qty".into(), false, "0".into())
        );
        assert_eq!(
            parse_predicate("count('.item') >= 3").unwrap(),
            ParsedPredicate::CountCmp(".item".into(), CmpOp::Ge, 3)
        );
        assert_eq!(
            parse_predicate("count('.item') < prev_count('.item')").unwrap(),
            ParsedPredicate::CountCmpPrev(".item".into(), CmpOp::Lt, ".item".into(), 0)
        );
        assert_eq!(
            parse_predicate("number('#bal') <= prev_number('#bal') - 12.5").unwrap(),
            ParsedPredicate::NumberCmpPrev("#bal".into(), CmpOp::Le, "#bal".into(), -12.5)
        );
    }

    #[test]
    fn rejects_malformed_predicates_with_clear_errors() {
        for bad in [
            "",
            "   ",
            "unknown_fn('#a')",
            "has_class('#only_one_arg')",
            "!has_class('#only_one')",
            "no_overlap('#only_one')",
            "attr('#only_one') == 'x'",
            "attr('#a', 'k') ~= 'x'",
            "style('#only_one') == 'x'",
            "style('#a', 'color') >= 'x'",
            "text('#a') > 'x'",
            "value('#a') contains 'x'",
            "count('#a') == nope",
            "count('#a') == prev_count('#a') + nope",
            "count('#a') == prev_count('#a') * 2",
            "number('#a') == nope",
            "number('#a') == prev_number('#a') * 2",
        ] {
            assert!(
                parse_predicate(bad).is_err(),
                "expected error for predicate: {bad:?}"
            );
        }
    }

    #[test]
    fn cmp_op_handles_floating_point_tolerance() {
        assert!(CmpOp::Eq.eval_f64(10.0000001, 10.0));
        assert!(!CmpOp::Eq.eval_f64(10.01, 10.0));
        assert!(CmpOp::Ne.eval_f64(10.01, 10.0));
        assert!(CmpOp::Gt.eval_f64(5.0, 4.9));
        assert!(CmpOp::Ge.eval_f64(5.0, 5.0));
        assert!(CmpOp::Lt.eval_f64(4.9, 5.0));
        assert!(CmpOp::Le.eval_f64(5.0, 5.0));
    }

    #[test]
    fn validates_and_builds_all_contract_actions() {
        #[derive(serde::Deserialize)]
        struct Wrap {
            a: ContractAction,
        }
        let mk = |inline: &str| -> ContractAction {
            toml::from_str::<Wrap>(&format!("a = {{ {inline} }}"))
                .unwrap()
                .a
        };

        assert!(validate_action(&mk(r##"op = "click", target = "#btn""##)).is_ok());
        assert!(validate_action(&mk(r##"op = "click", x = 10.0, y = 20.0"##)).is_ok());
        assert!(validate_action(&mk(r##"op = "click", at = "10,20""##)).is_ok());
        assert!(validate_action(&mk(r##"op = "click""##)).is_err());

        assert!(validate_action(&mk(r##"op = "pointer_click", target = "#canvas""##)).is_ok());
        assert!(validate_action(&mk(r##"op = "pointer-click", x = 5.0, y = 5.0"##)).is_ok());
        assert!(validate_action(&mk(r##"op = "pointer_click""##)).is_err());

        assert!(validate_action(&mk(
            r##"op = "drag", target = "#a", to = "#b", steps = 10"##
        ))
        .is_ok());
        assert!(validate_action(&mk(r##"op = "type", target = "#in", text = "hi""##)).is_ok());
        assert!(validate_action(&mk(r##"op = "fill", target = "#in", value = "hi""##)).is_ok());
        assert!(validate_action(&mk(r##"op = "set", target = "#in", value = "42""##)).is_ok());
        assert!(validate_action(&mk(r##"op = "key", key = "Enter", hold_ms = 50"##)).is_ok());
        assert!(validate_action(&mk(r##"op = "key""##)).is_err());
        assert!(validate_action(&mk(r##"op = "scroll", dy = 200"##)).is_ok());
        assert!(validate_action(&mk(r##"op = "resize", width = 800, height = 600"##)).is_ok());
        assert!(validate_action(&mk(r##"op = "resize", width = 800"##)).is_err());
        assert!(validate_action(&mk(r##"op = "wait_ms", ms = 50"##)).is_ok());
        assert!(validate_action(&mk(
            r##"op = "wait_for", target = "#ready", timeout_ms = 1000"##
        ))
        .is_ok());
        assert!(validate_action(&mk(r##"op = "wait_for""##)).is_err());
        assert!(validate_action(&mk(r##"op = "assert", predicate = "exists('#ok')""##)).is_ok());
        assert!(validate_action(&mk(r##"op = "assert", predicate = "bad_pred""##)).is_err());
        assert!(validate_action(&mk(r##"op = "assert""##)).is_err());
        assert!(validate_action(&mk(r##"op = "eval_js", code = "return 1;""##)).is_ok());
        assert!(validate_action(&mk(r##"op = "eval_js", script = "return 1;""##)).is_ok());
        assert!(validate_action(&mk(r##"op = "eval_js""##)).is_err());
        assert!(validate_action(&mk(r##"op = "nonexistent""##)).is_err());
    }
}
