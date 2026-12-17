use crate::host::SharedAppState;
use crate::sys::{required_str, SysResult};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::process::Command;

const DEFAULT_TIMEOUT_MS: u64 = 30_000;
const MAX_TIMEOUT_MS: u64 = 120_000;
const MAX_OUTPUT_BYTES: usize = 2 * 1024 * 1024;

pub async fn handle(state: &Arc<RwLock<SharedAppState>>, method: &str, params: &Value) -> SysResult {
    if method != "exec.run" {
        return Err(("UNKNOWN_METHOD", format!("unknown exec method '{method}'")));
    }

    let program = required_str(params, "program")?.to_string();
    let args: Vec<String> = params
        .get("args")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|v| v.as_str().map(String::from).unwrap_or_else(|| v.to_string()))
                .collect()
        })
        .unwrap_or_default();

    let timeout_ms = params
        .get("timeoutMs")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_TIMEOUT_MS)
        .clamp(100, MAX_TIMEOUT_MS);

    let cwd = {
        let guard = state
            .read()
            .map_err(|_| ("INTERNAL", "state lock poisoned".into()))?;
        guard
            .policy
            .check_exec(&program)
            .map_err(|e| ("PERMISSION_DENIED", e.to_string()))?;

        if let Some(raw_cwd) = params.get("cwd").and_then(Value::as_str) {
            guard
                .policy
                .check_fs_read(Path::new(raw_cwd))
                .map_err(|e| ("PERMISSION_DENIED", e.to_string()))?
        } else {
            guard.app_dir.clone()
        }
    };

    let started = Instant::now();
    let mut cmd = Command::new(&program);
    cmd.args(&args).current_dir(&cwd).kill_on_drop(true);

    let output = tokio::time::timeout(Duration::from_millis(timeout_ms), cmd.output())
        .await
        .map_err(|_| ("TIMEOUT", format!("exec '{program}' timed out after {timeout_ms}ms")))?
        .map_err(|e| ("IO_ERROR", format!("failed to spawn '{program}': {e}")))?;

    let stdout_truncated = output.stdout.len() > MAX_OUTPUT_BYTES;
    let stderr_truncated = output.stderr.len() > MAX_OUTPUT_BYTES;
    let stdout = String::from_utf8_lossy(
        &output.stdout[..output.stdout.len().min(MAX_OUTPUT_BYTES)],
    )
    .into_owned();
    let stderr = String::from_utf8_lossy(
        &output.stderr[..output.stderr.len().min(MAX_OUTPUT_BYTES)],
    )
    .into_owned();

    Ok(json!({
        "code": output.status.code().unwrap_or(-1),
        "ok": output.status.success(),
        "stdout": stdout,
        "stderr": stderr,
        "truncated": stdout_truncated || stderr_truncated,
        "durationMs": started.elapsed().as_millis(),
    }))
}
