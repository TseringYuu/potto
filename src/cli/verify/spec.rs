use crate::core::manifest::AppManifest;
use crate::core::IGNORED_DIRS;
use anyhow::{anyhow, bail, Context, Result};
use glob::Pattern;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};

pub const VERIFY_SPEC_FILE: &str = "potto.verify.toml";
pub const VERDICT_REL_PATH: &str = ".potto/verdict.json";

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum VerifyProfile {
    Migrated,
    #[default]
    Standard,
    Strict,
}

impl VerifyProfile {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "migrated" => Ok(Self::Migrated),
            "standard" => Ok(Self::Standard),
            "strict" => Ok(Self::Strict),
            other => {
                bail!("unknown verify profile '{other}'; expected migrated, standard, or strict")
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Blocker,
    Advisory,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerifySpecFile {
    #[serde(default)]
    pub verify: VerifySection,
    #[serde(default)]
    pub allow: Vec<AllowRule>,
    #[serde(default)]
    pub contract: Vec<ContractSpec>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerifySection {
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default)]
    pub viewports: Vec<String>,
    #[serde(default)]
    pub fuzz_steps: Option<usize>,
    #[serde(default)]
    pub fuzz_seed: Option<u64>,
    #[serde(default)]
    pub max_dom_nodes: Option<usize>,
    #[serde(default)]
    pub max_load_ms: Option<u64>,
    #[serde(default)]
    pub baseline: Option<String>,
    #[serde(default)]
    pub initial_screenshot: Option<String>,
    #[serde(default)]
    pub max_diff_pct: Option<f64>,
    #[serde(default)]
    pub mask_selectors: Vec<String>,
    #[serde(default)]
    pub ignore_rects: Vec<String>,
    #[serde(default)]
    pub wait_ms: Option<u64>,
    /// Optional CSS selector to poll for before the initial DOM inspect (useful for async SPAs or top-level HTTP sidecar redirects).
    #[serde(default)]
    pub wait_for: Option<String>,
    /// Maximum time (ms) to wait for `[verify] wait_for` (defaults to `ensure_timeout_ms` or 10000ms, capped at 30000ms).
    #[serde(default)]
    pub wait_for_ms: Option<u64>,
    /// Auto-poll timeout (ms) when a contract's `ensures` or `requires` waits on async UI updates.
    #[serde(default)]
    pub ensure_timeout_ms: Option<u64>,
    /// When true (default in standard/strict), flags solid single-color screenshots as `ui.blank_screenshot`.
    #[serde(default)]
    pub check_blank_screenshot: Option<bool>,
    /// When true (default), `potto verify` runs inside an isolated incognito WebView +
    /// temporary SQLite/`$DATA` sandbox so repeated runs are strictly idempotent.
    #[serde(default)]
    pub fresh_storage: Option<bool>,
    #[serde(default)]
    pub allow: Vec<AllowRule>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AllowRule {
    pub rule: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub selector: Option<String>,
    #[serde(default)]
    pub reason: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContractSpec {
    pub name: String,
    #[serde(default)]
    pub viewport: Option<String>,
    /// Optional CSS selector to poll for before evaluating `requires` (for async DB/IPC startup).
    #[serde(default)]
    pub wait_for: Option<String>,
    #[serde(default)]
    pub wait_for_ms: Option<u64>,
    #[serde(default)]
    pub ensure_timeout_ms: Option<u64>,
    #[serde(default)]
    pub screenshot: Option<String>,
    #[serde(default)]
    pub requires: Vec<String>,
    #[serde(default)]
    pub actions: Vec<ContractAction>,
    #[serde(default)]
    pub ensures: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ContractAction {
    #[serde(alias = "act")]
    pub op: String,
    #[serde(default, alias = "selector")]
    pub target: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub value: Option<String>,
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub hold_ms: Option<u64>,
    #[serde(default)]
    pub dx: Option<i64>,
    #[serde(default)]
    pub dy: Option<i64>,
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
    #[serde(default)]
    pub ms: Option<u64>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default, alias = "script")]
    pub code: Option<String>,
    #[serde(default)]
    pub append: Option<bool>,
    #[serde(default)]
    pub x: Option<f64>,
    #[serde(default)]
    pub y: Option<f64>,
    #[serde(default)]
    pub at: Option<String>,
    #[serde(default)]
    pub pointer: Option<bool>,
    #[serde(default)]
    pub from: Option<String>,
    #[serde(default)]
    pub to: Option<String>,
    #[serde(default)]
    pub from_x: Option<f64>,
    #[serde(default)]
    pub from_y: Option<f64>,
    #[serde(default)]
    pub to_x: Option<f64>,
    #[serde(default)]
    pub to_y: Option<f64>,
    #[serde(default)]
    pub steps: Option<u32>,
    #[serde(default)]
    pub predicate: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Finding {
    pub rule: String,
    pub severity: Severity,
    pub layer: String, // "static" | "runtime" | "contract" | "fuzz"
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub col: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub viewport: Option<String>,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExemptedFinding {
    pub finding: Finding,
    pub allow_rule: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PredicateOutcome {
    pub predicate: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actual: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContractOutcome {
    pub name: String,
    pub ok: bool,
    pub stage: String, // "passed" | "requires" | "actions" | "ensures"
    pub duration_ms: u128,
    pub requires: Vec<PredicateOutcome>,
    pub actions_executed: usize,
    pub ensures: Vec<PredicateOutcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FuzzStepRecord {
    pub step: usize,
    pub op: String,
    pub target: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FuzzOutcome {
    pub ok: bool,
    pub seed: u64,
    pub steps_requested: usize,
    pub steps_executed: usize,
    pub duration_ms: u128,
    pub trace: Vec<FuzzStepRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counterexample: Option<Finding>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifySummary {
    pub checks_total: usize,
    pub checks_passed: usize,
    pub blockers: usize,
    pub advisories: usize,
    pub exempted: usize,
    pub contracts_total: usize,
    pub contracts_passed: usize,
    pub fuzz_steps: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PerfMetrics {
    pub dom_nodes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub load_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dom_content_loaded_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_paint_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub js_heap_mb: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ViewportSummary {
    pub viewport: String,
    pub dom_nodes: usize,
    pub viewport_overflow_x: u64,
    pub blockers: usize,
    pub advisories: usize,
    pub canvases: usize,
    pub broken_images: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Verdict {
    pub schema: u32,
    pub ok: bool,
    pub app_id: String,
    pub profile: VerifyProfile,
    pub static_only: bool,
    pub source_sha256: String,
    pub timestamp_unix: u64,
    pub duration_ms: u128,
    pub summary: VerifySummary,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub perf: Option<PerfMetrics>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub viewports: Vec<ViewportSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visual_diff: Option<crate::cli::verify::visual_diff::VisualDiffOutcome>,
    pub blockers: Vec<Finding>,
    pub advisories: Vec<Finding>,
    pub exempted: Vec<ExemptedFinding>,
    pub contracts: Vec<ContractOutcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fuzz: Option<FuzzOutcome>,
    pub regression: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rollback_hint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub initial_screenshot: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub screenshot: Option<String>,
}

impl VerifySpecFile {
    pub fn load_optional(app_dir: &Path) -> Result<Self> {
        let path = app_dir.join(VERIFY_SPEC_FILE);
        if !path.is_file() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let parsed: Self =
            toml::from_str(&raw).map_err(|e| anyhow!("invalid TOML in {}: {e}", path.display()))?;
        Ok(parsed)
    }

    pub fn all_allows(&self) -> Vec<AllowRule> {
        let mut out = self.allow.clone();
        out.extend(self.verify.allow.clone());
        out
    }
}

pub fn resolve_profile(
    cli_override: Option<&str>,
    spec: &VerifySpecFile,
    manifest: &AppManifest,
) -> Result<VerifyProfile> {
    if let Some(raw) = cli_override {
        return VerifyProfile::parse(raw);
    }
    if let Some(ref raw) = spec.verify.profile {
        return VerifyProfile::parse(raw);
    }
    if let Some(ref raw) = manifest.verify.profile {
        return VerifyProfile::parse(raw);
    }
    Ok(VerifyProfile::Standard)
}

pub fn parse_viewport(raw: &str) -> Result<(u32, u32)> {
    let trimmed = raw.trim();
    let (w_str, h_str) = trimmed
        .split_once('x')
        .or_else(|| trimmed.split_once('X'))
        .ok_or_else(|| {
            anyhow!("invalid viewport '{raw}'; expected <width>x<height> e.g. 1280x720")
        })?;
    let w: u32 = w_str
        .trim()
        .parse()
        .with_context(|| format!("invalid viewport width in '{raw}'"))?;
    let h: u32 = h_str
        .trim()
        .parse()
        .with_context(|| format!("invalid viewport height in '{raw}'"))?;
    if w < 200 || h < 200 {
        bail!("viewport '{raw}' is too small (minimum 200x200)");
    }
    Ok((w, h))
}

pub fn parse_ignore_rect(raw: &str) -> Result<(u32, u32, u32, u32)> {
    let parts: Vec<&str> = raw.split(',').map(str::trim).collect();
    if parts.len() != 4 {
        bail!("invalid ignore_rect '{raw}'; expected 'x,y,w,h' (e.g. '1100,0,180,40')");
    }
    let x: u32 = parts[0]
        .parse()
        .with_context(|| format!("invalid x in ignore_rect '{raw}'"))?;
    let y: u32 = parts[1]
        .parse()
        .with_context(|| format!("invalid y in ignore_rect '{raw}'"))?;
    let w: u32 = parts[2]
        .parse()
        .with_context(|| format!("invalid width in ignore_rect '{raw}'"))?;
    let h: u32 = parts[3]
        .parse()
        .with_context(|| format!("invalid height in ignore_rect '{raw}'"))?;
    Ok((x, y, w, h))
}

pub fn validate_spec(spec: &VerifySpecFile) -> Vec<Finding> {
    let mut findings = Vec::new();
    let mut push_err = |selector: Option<String>, message: String, hint: &str| {
        findings.push(Finding {
            rule: "spec.invalid_contract".into(),
            severity: Severity::Blocker,
            layer: "static".into(),
            file: Some(VERIFY_SPEC_FILE.into()),
            line: None,
            col: None,
            selector,
            viewport: None,
            message,
            hint: Some(hint.into()),
        });
    };

    for vp in &spec.verify.viewports {
        if let Err(e) = parse_viewport(vp) {
            push_err(
                Some(vp.clone()),
                e.to_string(),
                "Use '<width>x<height>' with dimensions >= 200x200.",
            );
        }
    }
    for rect in &spec.verify.ignore_rects {
        if let Err(e) = parse_ignore_rect(rect) {
            push_err(
                Some(rect.clone()),
                e.to_string(),
                "Use 'x,y,w,h' non-negative pixel integers.",
            );
        }
    }
    let mut seen_names = std::collections::BTreeSet::new();
    for c in &spec.contract {
        if c.name.trim().is_empty() {
            push_err(
                None,
                "Contract has empty `name`".into(),
                "Provide a unique non-empty name for each [[contract]].",
            );
        } else if !seen_names.insert(c.name.clone()) {
            push_err(
                Some(c.name.clone()),
                format!("Duplicate contract name '{}'", c.name),
                "Rename duplicate [[contract]] entries so every contract has a unique name.",
            );
        }
        if let Some(ref vp) = c.viewport {
            if let Err(e) = parse_viewport(vp) {
                push_err(
                    Some(c.name.clone()),
                    format!("contract '{}': {e}", c.name),
                    "Use '<width>x<height>' >= 200x200.",
                );
            }
        }
        for pred in &c.requires {
            if let Err(e) = crate::cli::verify::contracts::parse_predicate(pred) {
                push_err(
                    Some(c.name.clone()),
                    format!("contract '{}' invalid requires predicate: {e}", c.name),
                    "Check potto.verify.toml predicate syntax.",
                );
            }
        }
        for pred in &c.ensures {
            if let Err(e) = crate::cli::verify::contracts::parse_predicate(pred) {
                push_err(
                    Some(c.name.clone()),
                    format!("contract '{}' invalid ensures predicate: {e}", c.name),
                    "Check potto.verify.toml predicate syntax.",
                );
            }
        }
        for (idx, act) in c.actions.iter().enumerate() {
            if let Err(e) = crate::cli::verify::contracts::validate_action(act) {
                push_err(
                    Some(c.name.clone()),
                    format!(
                        "contract '{}' action #{} ({}): {e}",
                        c.name,
                        idx + 1,
                        act.op
                    ),
                    "Check supported contract action ops and required fields.",
                );
            }
        }
    }
    findings
}

pub fn match_allow<'a>(finding: &Finding, allows: &'a [AllowRule]) -> Option<&'a AllowRule> {
    for allow in allows {
        let rule_match = allow.rule == "*"
            || allow.rule == finding.rule
            || Pattern::new(&allow.rule)
                .map(|p| p.matches(&finding.rule))
                .unwrap_or(false);
        if !rule_match {
            continue;
        }
        if let Some(ref pat) = allow.path {
            let Some(ref f) = finding.file else {
                continue;
            };
            let path_match = f == pat
                || f.contains(pat.as_str())
                || Pattern::new(pat).map(|p| p.matches(f)).unwrap_or(false);
            if !path_match {
                continue;
            }
        }
        if let Some(ref sel_pat) = allow.selector {
            let glob = Pattern::new(sel_pat).ok();
            let sel_hit = finding
                .selector
                .as_deref()
                .map(|s| {
                    s == sel_pat
                        || s.contains(sel_pat.as_str())
                        || glob.as_ref().map(|p| p.matches(s)).unwrap_or(false)
                })
                .unwrap_or(false)
                || finding.message.contains(sel_pat.as_str());
            if !sel_hit {
                continue;
            }
        }
        return Some(allow);
    }
    None
}

/// Computes a deterministic SHA-256 fingerprint across all user-controlled app source files
/// (excluding `.potto/`, `dist/`, `node_modules/`, generated verdict receipts, and runtime
/// writable subdirectories declared in `[permissions].fs_write` such as `./data`).
pub fn compute_source_sha256(app_dir: &Path) -> Result<String> {
    let runtime_write_prefixes = collect_in_app_fs_write_prefixes(app_dir);
    let mut rels = Vec::new();
    collect_source_files(app_dir, app_dir, &runtime_write_prefixes, &mut rels)?;
    rels.sort();

    let mut hasher = Sha256::new();
    for rel in rels {
        hasher.update(rel.as_bytes());
        hasher.update([0u8]);
        let bytes = fs::read(app_dir.join(&rel))?;
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(&bytes);
        hasher.update([0xffu8]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn collect_in_app_fs_write_prefixes(app_dir: &Path) -> Vec<String> {
    let Ok(raw) = fs::read_to_string(app_dir.join("app.toml")) else {
        return Vec::new();
    };
    let Ok(manifest) = toml::from_str::<AppManifest>(&raw) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in &manifest.permissions.fs_write {
        let t = entry.trim();
        if t.is_empty() || t.starts_with('$') || t.starts_with('~') || t.starts_with('/') {
            continue;
        }
        let norm = t
            .replace('\\', "/")
            .trim_start_matches("./")
            .trim_start_matches('/')
            .trim_end_matches('/')
            .to_string();
        if !norm.is_empty() && norm != "." && !norm.contains("..") {
            out.push(norm);
        }
    }
    out
}

fn is_under_prefix(rel_posix: &str, prefixes: &[String]) -> bool {
    prefixes
        .iter()
        .any(|p| rel_posix == p || rel_posix.starts_with(&format!("{p}/")))
}

fn collect_source_files(
    root: &Path,
    dir: &Path,
    excluded_prefixes: &[String],
    out: &mut Vec<String>,
) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let rel_posix = path
            .strip_prefix(root)
            .ok()
            .map(|r| r.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        if !rel_posix.is_empty() && is_under_prefix(&rel_posix, excluded_prefixes) {
            continue;
        }
        if path.is_dir() {
            if IGNORED_DIRS.contains(&name_str.as_ref()) {
                continue;
            }
            collect_source_files(root, &path, excluded_prefixes, out)?;
        } else if path.is_file() {
            if matches!(name_str.as_ref(), ".DS_Store" | "potto.verdict.json")
                || name_str.starts_with("._")
            {
                continue;
            }
            if !rel_posix.is_empty() {
                out.push(rel_posix);
            }
        }
    }
    Ok(())
}

pub fn verdict_path(app_dir: &Path) -> PathBuf {
    app_dir.join(VERDICT_REL_PATH)
}

pub fn load_verdict(app_dir: &Path) -> Option<Verdict> {
    let raw = fs::read_to_string(verdict_path(app_dir)).ok()?;
    serde_json::from_str(&raw).ok()
}

pub fn save_verdict(
    app_dir: &Path,
    verdict: &Verdict,
    extra_out: Option<&Path>,
) -> Result<PathBuf> {
    let dst = verdict_path(app_dir);
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    let body = serde_json::to_string_pretty(verdict)?;
    fs::write(&dst, &body)?;
    if let Some(extra) = extra_out {
        if let Some(parent) = extra.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        fs::write(extra, &body)?;
    }
    Ok(dst)
}

/// Enforces `potto pack --verified`: requires a passing `.potto/verdict.json` whose
/// `source_sha256` matches the current workspace files exactly.
pub fn assert_verified_for_pack(app_dir: &Path) -> Result<Verdict> {
    let Some(verdict) = load_verdict(app_dir) else {
        bail!(
            "No verification verdict found at {}. Run `potto verify {}` first (or omit `--verified` to pack without gating).",
            verdict_path(app_dir).display(),
            app_dir.display()
        );
    };
    if !verdict.ok {
        bail!(
            "Last `potto verify` verdict failed ({} blocker(s), {}/{} contracts passed). Fix issues and re-run `potto verify` before packing with `--verified`.",
            verdict.summary.blockers,
            verdict.summary.contracts_passed,
            verdict.summary.contracts_total
        );
    }
    let current_sha = compute_source_sha256(app_dir)?;
    if verdict.source_sha256 != current_sha {
        bail!(
            "Verification verdict is stale (source files changed since last `potto verify`). Re-run `potto verify {}` to refresh the verdict.",
            app_dir.display()
        );
    }
    Ok(verdict)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn allow_rule_matches_rule_path_and_selector() {
        let f = Finding {
            rule: "ui.no_overlap".into(),
            severity: Severity::Blocker,
            layer: "runtime".into(),
            file: None,
            line: None,
            col: None,
            selector: Some(".floating-toolbar".into()),
            viewport: Some("1280x720".into()),
            message: "Overlap between .floating-toolbar and #btn-run".into(),
            hint: None,
        };
        let allows = vec![AllowRule {
            rule: "ui.no_overlap".into(),
            path: None,
            selector: Some(".floating-toolbar".into()),
            reason: "Intentional floating toolbar".into(),
        }];
        let hit = match_allow(&f, &allows).expect("should match");
        assert_eq!(hit.reason, "Intentional floating toolbar");
    }

    #[test]
    fn verdict_hash_invalidates_when_source_changes() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("potto-verdict-test-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("app.toml"), "id = \"dev.potto.v\"\nname = \"V\"\n").unwrap();
        fs::write(dir.join("index.html"), "<h1>ok</h1>").unwrap();

        let sha1 = compute_source_sha256(&dir).unwrap();
        let v = Verdict {
            schema: 1,
            ok: true,
            app_id: "dev.potto.v".into(),
            profile: VerifyProfile::Standard,
            static_only: true,
            source_sha256: sha1.clone(),
            timestamp_unix: 1,
            duration_ms: 5,
            summary: VerifySummary {
                checks_total: 4,
                checks_passed: 4,
                blockers: 0,
                advisories: 0,
                exempted: 0,
                contracts_total: 0,
                contracts_passed: 0,
                fuzz_steps: 0,
            },
            perf: None,
            viewports: vec![],
            visual_diff: None,
            blockers: vec![],
            advisories: vec![],
            exempted: vec![],
            contracts: vec![],
            fuzz: None,
            regression: false,
            rollback_hint: None,
            snapshot_id: None,
            initial_screenshot: None,
            screenshot: None,
        };
        save_verdict(&dir, &v, None).unwrap();
        assert!(assert_verified_for_pack(&dir).is_ok());

        // Editing a file invalidates the bound verdict immediately.
        fs::write(dir.join("index.html"), "<h1>changed</h1>").unwrap();
        let err = assert_verified_for_pack(&dir).unwrap_err().to_string();
        assert!(err.contains("stale"), "unexpected error: {err}");

        // Runtime writes into declared `[permissions].fs_write` subdirs must NOT stale the verdict.
        fs::write(
            dir.join("app.toml"),
            "id = \"dev.potto.v\"\nname = \"V\"\n[permissions]\nfs_write = [\"./data\"]\n",
        )
        .unwrap();
        let sha_with_data = compute_source_sha256(&dir).unwrap();
        fs::create_dir_all(dir.join("data")).unwrap();
        fs::write(dir.join("data/state.json"), "{\"count\": 1}").unwrap();
        assert_eq!(sha_with_data, compute_source_sha256(&dir).unwrap());

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn parses_potto_verify_toml_with_contracts_and_allows() {
        let raw = r##"
[verify]
profile = "migrated"
viewports = ["1280x800"]

[[allow]]
rule = "csp.no_dynamic_eval"
path = "src/legacy.js"
reason = "Fallback parser unused under Web CSP"

[[contract]]
name = "counter_increments"
requires = ["exists('#count')", "number('#count') == 0"]
actions = [
  { op = "click", target = "#inc" },
  { op = "wait_ms", ms = 20 },
]
ensures = ["number('#count') == prev_number('#count') + 1", "runtime_errors == 0"]
"##;
        let parsed: VerifySpecFile = toml::from_str(raw).unwrap();
        assert_eq!(parsed.verify.profile.as_deref(), Some("migrated"));
        assert_eq!(parsed.allow.len(), 1);
        assert_eq!(parsed.contract.len(), 1);
        assert_eq!(parsed.contract[0].actions.len(), 2);
        assert_eq!(parsed.contract[0].ensures.len(), 2);
    }

    #[test]
    fn parse_viewport_and_ignore_rect_enforce_bounds() {
        assert_eq!(parse_viewport("1280x720").unwrap(), (1280, 720));
        assert_eq!(parse_viewport(" 1440X900 ").unwrap(), (1440, 900));
        assert!(parse_viewport("199x720").is_err());
        assert!(parse_viewport("1280x100").is_err());
        assert!(parse_viewport("1280").is_err());
        assert!(parse_viewport("abcxdef").is_err());

        assert_eq!(
            parse_ignore_rect("10, 20, 300, 40").unwrap(),
            (10, 20, 300, 40)
        );
        assert!(parse_ignore_rect("10,20,30").is_err());
        assert!(parse_ignore_rect("-1,0,10,10").is_err());
        assert!(parse_ignore_rect("a,b,c,d").is_err());
    }

    #[test]
    fn resolve_profile_precedence_cli_then_spec_then_manifest_then_default() {
        let mut manifest: AppManifest = toml::from_str(
            r#"
            id = "com.example.test"
            name = "Test"
            version = "0.1.0"
            "#,
        )
        .unwrap();
        let mut spec = VerifySpecFile::default();
        assert_eq!(
            resolve_profile(None, &spec, &manifest).unwrap(),
            VerifyProfile::Standard
        );

        manifest.verify.profile = Some("migrated".into());
        assert_eq!(
            resolve_profile(None, &spec, &manifest).unwrap(),
            VerifyProfile::Migrated
        );

        spec.verify.profile = Some("strict".into());
        assert_eq!(
            resolve_profile(None, &spec, &manifest).unwrap(),
            VerifyProfile::Strict
        );

        assert_eq!(
            resolve_profile(Some("migrated"), &spec, &manifest).unwrap(),
            VerifyProfile::Migrated
        );
        assert!(resolve_profile(Some("ultra"), &spec, &manifest).is_err());
    }

    #[test]
    fn match_allow_supports_wildcards_path_globs_and_rejects_mismatches() {
        let f = Finding {
            rule: "ui.no_text_truncation".into(),
            severity: Severity::Blocker,
            layer: "runtime".into(),
            file: Some("src/views/Table.tsx".into()),
            line: Some(12),
            col: Some(4),
            selector: Some(".cell-ellipsis".into()),
            viewport: Some("1280x720".into()),
            message: "Clipped text in `.cell-ellipsis`".into(),
            hint: None,
        };
        let wrong_rule = vec![AllowRule {
            rule: "csp.*".into(),
            path: None,
            selector: None,
            reason: "nope".into(),
        }];
        assert!(match_allow(&f, &wrong_rule).is_none());

        let wrong_path = vec![AllowRule {
            rule: "ui.*".into(),
            path: Some("src/other/*.tsx".into()),
            selector: None,
            reason: "wrong dir".into(),
        }];
        assert!(match_allow(&f, &wrong_path).is_none());

        let wildcard_hit = vec![AllowRule {
            rule: "ui.*".into(),
            path: Some("src/views/*.tsx".into()),
            selector: Some(".cell-ellipsis".into()),
            reason: "intentional truncation".into(),
        }];
        assert_eq!(
            match_allow(&f, &wildcard_hit).unwrap().reason,
            "intentional truncation"
        );
    }

    #[test]
    fn validate_spec_catches_duplicates_bad_predicates_bad_actions_and_bad_viewports() {
        let bad_toml = r##"
[verify]
viewports = ["100x100"]
ignore_rects = ["1,2,3"]

[[contract]]
name = "dup"
requires = ["contains('#x', 'y')"]
actions = [
  { op = "teleport", target = "#x" },
  { op = "assert", predicate = "bogus_pred" },
  { op = "wait_for" },
  { op = "click" },
]
ensures = ["canvas_non_blank"]

[[contract]]
name = "dup"
viewport = "badvp"
actions = [{ op = "resize", width = 800 }]
ensures = ["runtime_errors == 0"]
"##;
        let parsed: VerifySpecFile = toml::from_str(bad_toml).unwrap();
        let findings = validate_spec(&parsed);
        assert!(
            findings.len() >= 9,
            "expected >=9 spec findings, got {}: {:?}",
            findings.len(),
            findings
        );
        assert!(findings
            .iter()
            .all(|f| f.rule == "spec.invalid_contract" && f.severity == Severity::Blocker));
        assert!(findings
            .iter()
            .any(|f| f.message.contains("Duplicate contract name 'dup'")));
        assert!(findings.iter().any(|f| f.message.contains("teleport")));
        assert!(findings.iter().any(|f| f.message.contains("ignore_rect")));

        // Valid rich spec produces 0 findings
        let good_toml = r##"
[verify]
viewports = ["1280x800", "390x844"]
ignore_rects = ["0,0,120,30"]
mask_selectors = [".clock"]

[[contract]]
name = "full_flow"
requires = ["exists('#btn')", "clickable('#btn')"]
actions = [
  { op = "click", target = "#btn" },
  { op = "wait_for", target = "#toast", timeout_ms = 2000 },
  { op = "assert", predicate = "visible('#toast')" },
  { op = "eval_js", script = "return 1;" },
]
ensures = ["has_class('#btn', 'active')", "failed_requests == 0", "runtime_errors == 0"]
"##;
        let good: VerifySpecFile = toml::from_str(good_toml).unwrap();
        assert!(
            validate_spec(&good).is_empty(),
            "unexpected findings: {:?}",
            validate_spec(&good)
        );
    }

    #[test]
    fn assert_verified_for_pack_rejects_missing_and_failed_verdicts() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("potto-pack-gate-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("app.toml"), "id = \"dev.potto.g\"\nname = \"G\"\n").unwrap();

        assert!(assert_verified_for_pack(&dir)
            .unwrap_err()
            .to_string()
            .contains("No verification verdict"));

        let sha = compute_source_sha256(&dir).unwrap();
        let failed = Verdict {
            schema: 1,
            ok: false,
            app_id: "dev.potto.g".into(),
            profile: VerifyProfile::Standard,
            static_only: false,
            source_sha256: sha,
            timestamp_unix: 1,
            duration_ms: 10,
            summary: VerifySummary {
                checks_total: 5,
                checks_passed: 4,
                blockers: 1,
                advisories: 0,
                exempted: 0,
                contracts_total: 1,
                contracts_passed: 0,
                fuzz_steps: 0,
            },
            perf: None,
            viewports: vec![],
            visual_diff: None,
            blockers: vec![],
            advisories: vec![],
            exempted: vec![],
            contracts: vec![],
            fuzz: None,
            regression: false,
            rollback_hint: None,
            snapshot_id: None,
            initial_screenshot: None,
            screenshot: None,
        };
        save_verdict(&dir, &failed, None).unwrap();
        assert!(assert_verified_for_pack(&dir)
            .unwrap_err()
            .to_string()
            .contains("verdict failed"));
        let _ = fs::remove_dir_all(dir);
    }
}
