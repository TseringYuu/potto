use crate::cli::client;
use crate::core::deps;
use crate::core::manifest::AppManifest;
use crate::core::policy::PermissionPolicy;
use crate::core::snapshot::SnapshotStore;
use crate::core::transpiler::{self, TranspileConfig};
use crate::host::SessionCommand;
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::fs;
use std::path::{Component, Path, PathBuf};

pub struct PatchRequest {
    pub app_dir: PathBuf,
    pub file: String,
    pub target: Option<String>,
    pub replace: Option<String>,
    pub content: Option<String>,
    pub atomic: bool,
    pub inspect: bool,
}

pub fn apply_patch(req: PatchRequest) -> Result<Value> {
    let app_dir = req.app_dir.canonicalize()?;
    let rel = Path::new(&req.file);
    if req.file.trim().is_empty()
        || rel.is_absolute()
        || rel.components().any(|c| matches!(c, Component::ParentDir))
    {
        bail!("patch --file '{}' must be a safe relative path inside app dir", req.file);
    }

    let store = SnapshotStore::new(&app_dir);
    let pre_snap = store.capture()?;
    let full_path = app_dir.join(rel);

    // Apply requested edit
    if let Some(full_content) = req.content {
        if let Some(parent) = full_path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&full_path, full_content)?;
    } else {
        let target = req
            .target
            .as_deref()
            .ok_or_else(|| anyhow!("patch requires either --content or --target + --replace"))?;
        let replace = req
            .replace
            .as_deref()
            .ok_or_else(|| anyhow!("patch --target requires --replace"))?;
        let existing = fs::read_to_string(&full_path)
            .map_err(|e| anyhow!("failed to read '{}': {e}", req.file))?;
        if !existing.contains(target) {
            bail!("target text not found in '{}'", req.file);
        }
        let updated = existing.replacen(target, replace, 1);
        fs::write(&full_path, updated)?;
    }

    // Stage 1: Validate manifest, policy, and JS/TS syntax before touching WebView
    let stage1 = AppManifest::load_from_dir(&app_dir).and_then(|m| {
        PermissionPolicy::from_config(&app_dir, &m.permissions)
            .map_err(|e| crate::core::manifest::ManifestError::Validation(e.to_string()))?;
        Ok(m)
    });
    let manifest = match stage1 {
        Ok(m) => m,
        Err(err) => {
            if req.atomic {
                let _ = store.restore(&pre_snap.id);
                let _ = client::send_if_running(&app_dir, SessionCommand::Eval);
                return Ok(json!({
                    "ok": false,
                    "rolled_back": true,
                    "restored": pre_snap.id,
                    "stage": "manifest",
                    "error": err.to_string(),
                }));
            }
            bail!("post-patch validation failed: {err}");
        }
    };

    let _ = deps::ensure_synced(&app_dir, &manifest, false)?;
    let cfg = TranspileConfig {
        jsx_import_source: manifest.effective_jsx_import_source(),
        ..Default::default()
    };
    let syntax_errors = transpiler::check_app_scripts(&app_dir, &cfg)?;
    if !syntax_errors.is_empty() {
        if req.atomic {
            let _ = store.restore(&pre_snap.id);
            return Ok(json!({
                "ok": false,
                "rolled_back": true,
                "restored": pre_snap.id,
                "stage": "syntax",
                "diagnostics": syntax_errors,
            }));
        }
        return Ok(json!({
            "ok": false,
            "rolled_back": false,
            "stage": "syntax",
            "diagnostics": syntax_errors,
        }));
    }

    // Stage 2: Eval in live session
    let (eval_rep, cold) = client::ensure_session_and_send(&app_dir, true, SessionCommand::Eval)?;
    let runtime_errs = eval_rep
        .data
        .get("runtime_error_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if !eval_rep.ok || runtime_errs > 0 {
        let diag_inspect = client::send_if_running(&app_dir, SessionCommand::Inspect { screenshot: None })
            .ok()
            .flatten()
            .map(|r| r.data);
        if req.atomic {
            let _ = store.restore(&pre_snap.id);
            let _ = client::send_if_running(&app_dir, SessionCommand::Eval);
            return Ok(json!({
                "ok": false,
                "rolled_back": true,
                "restored": pre_snap.id,
                "stage": "runtime",
                "runtime_error_count": runtime_errs,
                "error": eval_rep.error,
                "diagnostics": diag_inspect,
            }));
        }
        return Ok(json!({
            "ok": false,
            "rolled_back": false,
            "snapshot_id": pre_snap.id,
            "runtime_error_count": runtime_errs,
            "diagnostics": diag_inspect,
        }));
    }

    let inspect_report = if req.inspect {
        let (ins, _) = client::ensure_session_and_send(
            &app_dir,
            true,
            SessionCommand::Inspect { screenshot: None },
        )?;
        let ins_ok = ins.data.get("ok").and_then(Value::as_bool).unwrap_or(false);
        if req.atomic && !ins_ok {
            let _ = store.restore(&pre_snap.id);
            let _ = client::send_if_running(&app_dir, SessionCommand::Eval);
            return Ok(json!({
                "ok": false,
                "rolled_back": true,
                "restored": pre_snap.id,
                "stage": "inspect",
                "inspect": ins.data,
            }));
        }
        Some(ins.data)
    } else {
        None
    };

    let post_snap = store.capture()?;
    Ok(json!({
        "ok": true,
        "rolled_back": false,
        "previous_snapshot": pre_snap.id,
        "snapshot_id": post_snap.id,
        "cold_start": cold,
        "duration_ms": eval_rep.data["duration_ms"],
        "inspect": inspect_report,
    }))
}
