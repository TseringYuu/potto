use crate::cli::client;
use crate::core::deps;
use crate::core::manifest::AppManifest;
use crate::core::policy::PermissionPolicy;
use crate::core::snapshot::SnapshotStore;
use crate::core::transpiler::{self, TranspileConfig};
use crate::host::SessionCommand;
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Map, Value};
use std::fs;
use std::io;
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

/// Edits a file and tries out the result. When it does not work, an atomic patch leaves the app as
/// it was, whatever the reason.
pub fn apply_patch(req: PatchRequest) -> Result<Value> {
    let app_dir = req.app_dir.canonicalize()?;
    let edit = Edit::plan(&app_dir, &req)?;
    let store = SnapshotStore::new(&app_dir);
    let before = store.capture()?;

    let failure = match try_edit(&app_dir, &edit, &store, req.inspect) {
        Ok(mut answer) => {
            answer.insert("previous_snapshot".into(), json!(before.id));
            return Ok(Value::Object(answer));
        }
        Err(failure) => failure,
    };
    let mut answer = Map::new();
    answer.insert("ok".into(), json!(false));
    answer.insert("stage".into(), json!(failure.stage));
    answer.insert("rolled_back".into(), json!(false));
    answer.insert("snapshot_id".into(), json!(before.id));
    answer.extend(failure.details);
    if req.atomic {
        // The snapshot has what else has changed, for example `potto.lock`. The file itself can be
        // one that snapshots leave out.
        let restored = store.restore(&before.id).map_err(anyhow::Error::from);
        match restored.and_then(|_| Ok(edit.undo()?)) {
            Ok(()) => {
                answer.insert("rolled_back".into(), json!(true));
                answer.insert("restored".into(), json!(before.id));
                let _ = client::send_if_running(&app_dir, SessionCommand::Eval);
            }
            Err(error) => {
                answer.insert("rollback_error".into(), json!(error.to_string()));
            }
        }
    }
    Ok(Value::Object(answer))
}

struct Edit {
    path: PathBuf,
    /// `None` for a new file.
    before: Option<Vec<u8>>,
    after: String,
}

impl Edit {
    fn plan(app_dir: &Path, req: &PatchRequest) -> Result<Self> {
        let rel = Path::new(&req.file);
        if req.file.trim().is_empty()
            || rel.is_absolute()
            || rel.components().any(|c| matches!(c, Component::ParentDir))
        {
            bail!(
                "patch --file '{}' must be a safe relative path inside app dir",
                req.file
            );
        }
        let path = app_dir.join(rel);
        let before = match fs::read(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            result => Some(result.with_context(|| format!("failed to read '{}'", req.file))?),
        };
        if let Some(content) = &req.content {
            return Ok(Self {
                path,
                before,
                after: content.clone(),
            });
        }
        let target = req
            .target
            .as_deref()
            .ok_or_else(|| anyhow!("patch requires either --content or --target + --replace"))?;
        let replace = req
            .replace
            .as_deref()
            .ok_or_else(|| anyhow!("patch --target requires --replace"))?;
        let bytes = before
            .as_deref()
            .ok_or_else(|| anyhow!("failed to read '{}': there is no such file", req.file))?;
        let text = std::str::from_utf8(bytes)
            .with_context(|| format!("'{}' is not a text file", req.file))?;
        if !text.contains(target) {
            bail!("target text not found in '{}'", req.file);
        }
        let after = text.replacen(target, replace, 1);
        Ok(Self {
            path,
            before,
            after,
        })
    }

    fn apply(&self) -> io::Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&self.path, &self.after)
    }

    fn undo(&self) -> io::Result<()> {
        match &self.before {
            Some(before) if fs::read(&self.path).is_ok_and(|now| &now == before) => Ok(()),
            Some(before) => fs::write(&self.path, before),
            None => match fs::remove_file(&self.path) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
                _ => Ok(()),
            },
        }
    }
}

/// The step that did not work, and what `potto patch` tells about it.
struct Failure {
    stage: &'static str,
    details: Map<String, Value>,
}

impl Failure {
    fn new(stage: &'static str, details: Value) -> Self {
        let details = match details {
            Value::Object(details) => details,
            _ => Map::new(),
        };
        Self { stage, details }
    }
}

/// For errors of a step that ends the patch: `result.map_err(at("deps"))?`.
fn at<E: Into<anyhow::Error>>(stage: &'static str) -> impl Fn(E) -> Failure {
    move |error| Failure::new(stage, json!({ "error": format!("{:#}", error.into()) }))
}

fn try_edit(
    app_dir: &Path,
    edit: &Edit,
    store: &SnapshotStore,
    inspect: bool,
) -> Result<Map<String, Value>, Failure> {
    edit.apply().map_err(at("write"))?;

    // What can be checked without the WebView
    let manifest = AppManifest::load_from_dir(app_dir).map_err(at("manifest"))?;
    PermissionPolicy::from_config(app_dir, &manifest.permissions).map_err(at("manifest"))?;
    deps::ensure_synced(app_dir, &manifest, false).map_err(at("deps"))?;
    let cfg = TranspileConfig::from_manifest(app_dir, &manifest);
    let diagnostics = transpiler::check_app_scripts(app_dir, &cfg).map_err(at("syntax"))?;
    if !diagnostics.is_empty() {
        return Err(Failure::new(
            "syntax",
            json!({ "diagnostics": diagnostics }),
        ));
    }

    // The app in its session
    let (eval, cold_start) = client::ensure_session_and_send(app_dir, true, SessionCommand::Eval)
        .map_err(at("runtime"))?;
    let error_count = eval.data["runtime_error_count"].as_u64().unwrap_or(0);
    if !eval.ok || error_count > 0 {
        let report = client::send_if_running(app_dir, SessionCommand::Inspect { screenshot: None });
        return Err(Failure::new(
            "runtime",
            json!({
                "runtime_error_count": error_count,
                "error": eval.error,
                "diagnostics": report.ok().flatten().map(|reply| reply.data),
            }),
        ));
    }
    let mut report = None;
    if inspect {
        let command = SessionCommand::Inspect { screenshot: None };
        let (reply, _) =
            client::ensure_session_and_send(app_dir, true, command).map_err(at("inspect"))?;
        if !reply.ok || reply.data["ok"] != json!(true) {
            return Err(Failure::new(
                "inspect",
                json!({ "error": reply.error, "inspect": reply.data }),
            ));
        }
        report = Some(reply.data);
    }

    let snapshot = store.capture().map_err(at("snapshot"))?;
    let mut answer = Map::new();
    answer.insert("ok".into(), json!(true));
    answer.insert("rolled_back".into(), json!(false));
    answer.insert("snapshot_id".into(), json!(snapshot.id));
    answer.insert("cold_start".into(), json!(cold_start));
    answer.insert("duration_ms".into(), eval.data["duration_ms"].clone());
    answer.insert("inspect".into(), json!(report));
    Ok(answer)
}
