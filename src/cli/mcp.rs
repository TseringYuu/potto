use crate::cli::client;
use crate::cli::init::{run_init, InitOptions, InitTemplate};
use crate::cli::migrate::{run_migrate, MigrateOptions};
use crate::cli::patch::{apply_patch, PatchRequest};
use crate::cli::verify::{self, VerifyOptions};
use crate::core::deps;
use crate::core::manifest::AppManifest;
use crate::core::policy::PermissionPolicy;
use crate::core::snapshot::SnapshotStore;
use crate::core::transpiler::{self, TranspileConfig};
use crate::host::SessionCommand;
use crate::pack::{run_pack, PackOptions};
use anyhow::Result;
use base64::Engine;
use serde_json::{json, Value};
use std::io::{self, BufRead, Write};
use std::path::PathBuf;

const PROTOCOL_VERSION: &str = "2024-11-05";

pub fn serve_stdio() -> Result<()> {
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();

    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let Ok(req) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if let Some(resp) = handle_jsonrpc(&req) {
            let s = serde_json::to_string(&resp)?;
            writeln!(stdout, "{s}")?;
            stdout.flush()?;
        }
    }
    Ok(())
}

pub fn handle_jsonrpc(req: &Value) -> Option<Value> {
    let id = req.get("id").cloned();
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    let params = req.get("params").cloned().unwrap_or(Value::Null);

    // Notifications (no id) require no response.
    if id.is_none() || method.starts_with("notifications/") {
        return None;
    }
    let id = id.unwrap();

    let result = match method {
        "initialize" => Ok(json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "potto", "version": env!("CARGO_PKG_VERSION") }
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tool_definitions() })),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            Ok(call_tool(name, &args))
        }
        _ => Err((-32601, format!("method not found: {method}"))),
    };

    Some(match result {
        Ok(res) => json!({ "jsonrpc": "2.0", "id": id, "result": res }),
        Err((code, msg)) => {
            json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": msg } })
        }
    })
}

fn call_tool(name: &str, args: &Value) -> Value {
    let outcome = match name {
        "potto_init" => tool_init(args),
        "potto_add" => tool_add(args),
        "potto_sync" => tool_sync(args),
        "potto_check" => tool_check(args),
        "potto_verify" => tool_verify(args),
        "potto_eval" => tool_eval(args),
        "potto_inspect" => return tool_inspect(args),
        "potto_act" => tool_act(args),
        "potto_patch" => tool_patch(args),
        "potto_rollback" => tool_rollback(args),
        "potto_events" => tool_events(args),
        "potto_pack" => tool_pack(args),
        "potto_migrate" => tool_migrate(args),
        "potto_plugin" => tool_plugin(args),
        _ => Err(anyhow::anyhow!("unknown tool '{name}'")),
    };
    match outcome {
        Ok(val) => text_result(&val, false),
        Err(err) => text_result(&json!({ "ok": false, "error": err.to_string() }), true),
    }
}

fn dir_arg(args: &Value) -> PathBuf {
    PathBuf::from(args.get("dir").and_then(Value::as_str).unwrap_or("."))
}

fn tool_init(args: &Value) -> Result<Value> {
    let template = match args.get("template").and_then(Value::as_str) {
        Some(raw) => InitTemplate::parse(raw)?,
        None => InitTemplate::Minimal,
    };
    run_init(InitOptions {
        dir: dir_arg(args),
        template,
        name: args.get("name").and_then(Value::as_str).map(String::from),
        app_id: args.get("id").and_then(Value::as_str).map(String::from),
        force: args.get("force").and_then(Value::as_bool).unwrap_or(false),
        no_sync: args
            .get("no_sync")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

fn tool_add(args: &Value) -> Result<Value> {
    let dir = dir_arg(args);
    let specs: Vec<String> = args
        .get("packages")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    let (added, report) = deps::add_deps_to_manifest(&dir, &specs)?;
    Ok(json!({ "ok": true, "added": added, "sync": report }))
}

fn tool_sync(args: &Value) -> Result<Value> {
    let dir = dir_arg(args);
    let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
    let m = AppManifest::load_for_deps(&dir)?;
    let (_, report) = deps::ensure_synced(&dir, &m, force)?;
    Ok(json!({ "ok": true, "sync": report }))
}

fn tool_check(args: &Value) -> Result<Value> {
    let dir = dir_arg(args);
    let m = AppManifest::load_from_dir(&dir)?;
    let _ = crate::core::plugin_host::run_precompile_plugins(&dir, &m, "auto")?;
    let _p = PermissionPolicy::from_config(&dir, &m.permissions)?;
    let cfg = TranspileConfig::from_manifest(&dir, &m);
    let diagnostics = transpiler::check_app_scripts(&dir, &cfg)?;
    let reach = crate::core::pack_graph::collect_reachable_files_with_warnings(&dir, &m)?;
    Ok(
        json!({ "ok": diagnostics.is_empty(), "manifest": m, "diagnostics": diagnostics, "warnings": reach.warnings }),
    )
}

fn tool_verify(args: &Value) -> Result<Value> {
    let verdict = verify::run_verify(VerifyOptions {
        app_dir: dir_arg(args),
        profile: args
            .get("profile")
            .and_then(Value::as_str)
            .map(String::from),
        static_only: args
            .get("static_only")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        fuzz_steps: args.get("fuzz").and_then(Value::as_u64).map(|n| n as usize),
        fuzz_seed: args.get("seed").and_then(Value::as_u64),
        screenshot: args
            .get("screenshot")
            .and_then(Value::as_str)
            .map(String::from),
        initial_screenshot: args
            .get("initial_screenshot")
            .and_then(Value::as_str)
            .map(String::from),
        baseline: args
            .get("baseline")
            .and_then(Value::as_str)
            .map(PathBuf::from),
        max_diff_pct: args.get("max_diff_pct").and_then(Value::as_f64),
        diff_out: args
            .get("diff_out")
            .and_then(Value::as_str)
            .map(PathBuf::from),
        verdict_out: args
            .get("verdict")
            .and_then(Value::as_str)
            .map(PathBuf::from),
        wait_ms: args.get("wait_ms").and_then(Value::as_u64),
        fresh_storage: args.get("fresh_storage").and_then(Value::as_bool),
        viewports: args
            .get("viewports")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default(),
    })?;
    Ok(serde_json::to_value(verdict)?)
}

fn tool_eval(args: &Value) -> Result<Value> {
    let dir = dir_arg(args);
    let headless = args
        .get("headless")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let m = AppManifest::load_from_dir(&dir)?;
    let _ = crate::core::plugin_host::run_precompile_plugins(&dir, &m, "auto")?;
    let _p = PermissionPolicy::from_config(&dir, &m.permissions)?;
    let (_, sync_report) = deps::ensure_synced(&dir, &m, false)?;
    let cfg = TranspileConfig::from_manifest(&dir, &m);
    let diagnostics = transpiler::check_app_scripts(&dir, &cfg)?;
    if !diagnostics.is_empty() {
        return Ok(json!({ "ok": false, "stage": "syntax", "diagnostics": diagnostics }));
    }
    let snap = SnapshotStore::new(&dir).capture()?;
    let (rep, cold) = client::ensure_session_and_send(&dir, headless, SessionCommand::Eval)?;
    Ok(json!({
        "ok": rep.ok, "app_id": m.id, "snapshot_id": snap.id, "cold_start": cold,
        "error": rep.error, "data": rep.data, "sync": sync_report,
    }))
}

fn tool_inspect(args: &Value) -> Value {
    let dir = dir_arg(args);
    let wait_ms = args
        .get("wait_ms")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(30_000);
    let include_img = args
        .get("include_image")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let screenshot = args
        .get("screenshot")
        .and_then(Value::as_str)
        .map(String::from)
        .or_else(|| {
            if include_img {
                Some(
                    std::env::temp_dir()
                        .join(format!("potto-mcp-{}.png", uuid::Uuid::new_v4().simple()))
                        .to_string_lossy()
                        .into_owned(),
                )
            } else {
                None
            }
        });

    let mut rem = wait_ms;
    while rem > 0 {
        let chunk = rem.min(4000);
        if let Err(e) = client::ensure_session_and_send(
            &dir,
            true,
            SessionCommand::Act {
                action: json!({ "op": "wait_ms", "ms": chunk }),
            },
        ) {
            return text_result(&json!({ "ok": false, "error": e.to_string() }), true);
        }
        rem -= chunk;
    }

    let res = client::ensure_session_and_send(
        &dir,
        true,
        SessionCommand::Inspect {
            screenshot: screenshot.clone(),
        },
    );
    match res {
        Ok((rep, _)) if rep.ok => {
            let mut content = vec![json!({
                "type": "text",
                "text": serde_json::to_string_pretty(&rep.data).unwrap_or_default()
            })];
            if include_img {
                if let Some(p) = screenshot {
                    if let Ok(bytes) = std::fs::read(&p) {
                        let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
                        content
                            .push(json!({ "type": "image", "data": b64, "mimeType": "image/png" }));
                    }
                }
            }
            json!({ "content": content, "isError": false })
        }
        Ok((rep, _)) => text_result(&json!({ "ok": false, "error": rep.error }), true),
        Err(e) => text_result(&json!({ "ok": false, "error": e.to_string() }), true),
    }
}

fn tool_act(args: &Value) -> Result<Value> {
    let dir = dir_arg(args);
    let action = args.get("action").cloned().unwrap_or_else(|| args.clone());
    let (rep, _) = client::ensure_session_and_send(&dir, true, SessionCommand::Act { action })?;
    if !rep.ok {
        anyhow::bail!("{}", rep.error.unwrap_or_else(|| "act failed".into()));
    }
    Ok(rep.data)
}

fn tool_patch(args: &Value) -> Result<Value> {
    apply_patch(PatchRequest {
        app_dir: dir_arg(args),
        file: args
            .get("file")
            .and_then(Value::as_str)
            .unwrap_or("")
            .into(),
        target: args.get("target").and_then(Value::as_str).map(String::from),
        replace: args
            .get("replace")
            .and_then(Value::as_str)
            .map(String::from),
        content: args
            .get("content")
            .and_then(Value::as_str)
            .map(String::from),
        atomic: args.get("atomic").and_then(Value::as_bool).unwrap_or(true),
        inspect: args
            .get("inspect")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

fn tool_rollback(args: &Value) -> Result<Value> {
    let dir = dir_arg(args);
    crate::cli::roll_back(&dir, args.get("snapshot_id").and_then(Value::as_str))
}

fn tool_events(args: &Value) -> Result<Value> {
    let dir = dir_arg(args);
    if let Some(evt) = args.get("push") {
        let (rep, _) = client::ensure_session_and_send(
            &dir,
            true,
            SessionCommand::PushEvent { event: evt.clone() },
        )?;
        return Ok(rep.data);
    }
    let wait_ms = args.get("wait_ms").and_then(Value::as_u64).unwrap_or(0);
    let (rep, _) = client::ensure_session_and_send(&dir, true, SessionCommand::Events { wait_ms })?;
    Ok(rep.data)
}

fn tool_pack(args: &Value) -> Result<Value> {
    let dir = dir_arg(args);
    if args
        .get("verified")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let canon = dir.canonicalize().unwrap_or_else(|_| dir.clone());
        verify::assert_verified_for_pack(&canon)?;
    }
    let target = args
        .get("target")
        .and_then(Value::as_str)
        .unwrap_or("macos")
        .to_string();
    let out_dir = args
        .get("out")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .unwrap_or_else(|| dir.join("dist"));
    run_pack(PackOptions {
        app_dir: dir,
        target,
        out_dir,
        runtime_bin: args
            .get("runtime")
            .and_then(Value::as_str)
            .map(PathBuf::from),
        sign_identity: args.get("sign").and_then(Value::as_str).map(String::from),
        dmg: args.get("dmg").and_then(Value::as_bool).unwrap_or(false),
        notarize_profile: args
            .get("notarize")
            .and_then(Value::as_str)
            .map(String::from),
        installer: args
            .get("installer")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        download_runtime: args
            .get("download_runtime")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

fn tool_migrate(args: &Value) -> Result<Value> {
    let src_dir = dir_arg(args);
    let out_dir = args.get("out").and_then(Value::as_str).map(PathBuf::from);
    let dry_run = args
        .get("dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let no_sync = args
        .get("no_sync")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    run_migrate(MigrateOptions {
        src_dir,
        out_dir,
        dry_run,
        no_sync,
    })
}

fn tool_plugin(args: &Value) -> Result<Value> {
    let action = args.get("action").and_then(Value::as_str).unwrap_or("list");
    let mut cli_args = vec![action.to_string()];
    if let Some(q) = args.get("query").and_then(Value::as_str) {
        if !q.is_empty() {
            cli_args.push(q.to_string());
        }
    }
    if let Some(name) = args.get("name").and_then(Value::as_str) {
        if !name.is_empty() {
            cli_args.push(name.to_string());
        }
    }
    if let Some(dir) = args.get("dir").and_then(Value::as_str) {
        if action == "install" {
            cli_args.push("--dir".into());
            cli_args.push(dir.to_string());
        } else if action == "run" {
            cli_args.push(dir.to_string());
        }
    }
    if args.get("save").and_then(Value::as_bool).unwrap_or(false) && action == "install" {
        cli_args.push("--save".into());
    }
    crate::cli::plugin::run_plugin_cmd(&cli_args)
}

fn text_result(val: &Value, is_error: bool) -> Value {
    json!({
        "content": [{ "type": "text", "text": serde_json::to_string_pretty(val).unwrap_or_default() }],
        "isError": is_error,
    })
}

fn tool_definitions() -> Value {
    json!([
        { "name": "potto_init", "description": "Scaffold a new zero-Node potto app (minimal|ts|react) using native CSS, starter potto.verify.toml, and auto-generated .potto/potto-sys.d.ts.", "inputSchema": { "type": "object", "properties": { "dir": { "type": "string" }, "template": { "type": "string", "enum": ["minimal", "ts", "react"] }, "name": { "type": "string" }, "id": { "type": "string" }, "no_sync": { "type": "boolean" }, "force": { "type": "boolean" } } } },
        { "name": "potto_add", "description": "Add npm ESM packages to app.toml [deps] and mirror them offline to .potto/pkg + potto.lock (zero Node.js).", "inputSchema": { "type": "object", "properties": { "dir": { "type": "string" }, "packages": { "type": "array", "items": { "type": "string" } } }, "required": ["packages"] } },
        { "name": "potto_sync", "description": "Sync app.toml [deps] into offline .potto/pkg + potto.lock.", "inputSchema": { "type": "object", "properties": { "dir": { "type": "string" }, "force": { "type": "boolean" } } } },
        { "name": "potto_check", "description": "Validate app.toml schema, permissions, and JS/JSX/TS/TSX syntax.", "inputSchema": { "type": "object", "properties": { "dir": { "type": "string" } } } },
        { "name": "potto_verify", "description": "Run contract-first static + hermetic headless runtime verification (profiles: migrated|standard|strict), perf probes, optional visual diff against a baseline PNG, behavioral [[contract]] assertions, and emit a source-bound .potto/verdict.json receipt.", "inputSchema": { "type": "object", "properties": { "dir": { "type": "string" }, "profile": { "type": "string", "enum": ["migrated", "standard", "strict"] }, "static_only": { "type": "boolean" }, "fresh_storage": { "type": "boolean" }, "wait_ms": { "type": "integer" }, "fuzz": { "type": "integer" }, "seed": { "type": "integer" }, "screenshot": { "type": "string" }, "initial_screenshot": { "type": "string" }, "baseline": { "type": "string" }, "max_diff_pct": { "type": "number" }, "diff_out": { "type": "string" }, "verdict": { "type": "string" } } } },
        { "name": "potto_eval", "description": "Snapshot and hot-reload app in a persistent non-focus-stealing native WebView session.", "inputSchema": { "type": "object", "properties": { "dir": { "type": "string" }, "headless": { "type": "boolean" } } } },
        { "name": "potto_inspect", "description": "Run content-agnostic Shadow-piercing DOM/ARIA/geometry inspection and optional native GPU PNG screenshot.", "inputSchema": { "type": "object", "properties": { "dir": { "type": "string" }, "screenshot": { "type": "string" }, "wait_ms": { "type": "integer" }, "include_image": { "type": "boolean" } } } },
        { "name": "potto_act", "description": "Drive UI interaction (click, pointer_click, drag, type, key, scroll, resize, mock_dialog, eval_js) using @e refs or CSS selectors.", "inputSchema": { "type": "object", "properties": { "dir": { "type": "string" }, "action": { "type": "object" } }, "required": ["action"] } },
        { "name": "potto_patch", "description": "Atomically edit an app file, hot-reload, optionally inspect, and auto-rollback on errors.", "inputSchema": { "type": "object", "properties": { "dir": { "type": "string" }, "file": { "type": "string" }, "target": { "type": "string" }, "replace": { "type": "string" }, "content": { "type": "string" }, "atomic": { "type": "boolean" }, "inspect": { "type": "boolean" } }, "required": ["file"] } },
        { "name": "potto_rollback", "description": "Restore an app snapshot, by default the one before the current state, and hot-reload. The current state is kept as a snapshot too: `backup` in the result is its id.", "inputSchema": { "type": "object", "properties": { "dir": { "type": "string" }, "snapshot_id": { "type": "string" } } } },
        { "name": "potto_events", "description": "Drain GUI-to-Agent events or push an Agent-to-GUI event.", "inputSchema": { "type": "object", "properties": { "dir": { "type": "string" }, "wait_ms": { "type": "integer" }, "push": { "type": "object" } } } },
        { "name": "potto_pack", "description": "Package app with zero compiler into macOS .app/.dmg, Windows .exe/.zip/NSIS, or static Web (set verified=true to gate on a fresh passing potto_verify verdict).", "inputSchema": { "type": "object", "properties": { "dir": { "type": "string" }, "target": { "type": "string", "enum": ["macos", "windows", "web"] }, "out": { "type": "string" }, "sign": { "type": "string" }, "dmg": { "type": "boolean" }, "notarize": { "type": "string" }, "installer": { "type": "boolean" }, "download_runtime": { "type": "boolean" }, "verified": { "type": "boolean" } } } },
        { "name": "potto_migrate", "description": "Migrate an existing Node.js + Vite + React/Preact/Vue app into a zero-Node potto project (scaffolds app.toml, rewrites aliases/env/JSON/asset imports, hoists public/, syncs deps, and reports remaining todos).", "inputSchema": { "type": "object", "properties": { "dir": { "type": "string" }, "out": { "type": "string" }, "dry_run": { "type": "boolean" }, "no_sync": { "type": "boolean" } } } },
        { "name": "potto_plugin", "description": "Manage and run external user/community precompile plugins speaking the Potto JSON hook protocol (`--plugin-manifest` / `--plugin-run`). Potto ships no official plugins (see examples/plugins/potto-plugin-tailwind).", "inputSchema": { "type": "object", "properties": { "action": { "type": "string", "enum": ["search", "list", "install", "remove", "run"] }, "query": { "type": "string" }, "name": { "type": "string" }, "dir": { "type": "string" }, "save": { "type": "boolean" } }, "required": ["action"] } }
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_initialize_and_list_tools() {
        let init =
            handle_jsonrpc(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}))
                .unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "potto");

        let list = handle_jsonrpc(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).unwrap();
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 14);
    }
}
