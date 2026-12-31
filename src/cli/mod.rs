pub mod client;
pub mod init;
pub mod mcp;
pub mod migrate;
pub mod patch;
pub mod plugin;
pub mod serve;
pub mod verify;

use crate::cli::patch::{apply_patch, PatchRequest};
use crate::core::deps;
use crate::core::manifest::AppManifest;
use crate::core::policy::PermissionPolicy;
use crate::core::snapshot::SnapshotStore;
use crate::core::transpiler::{self, TranspileConfig};
use crate::host::session::SessionLock;
use crate::host::{socket_path_for_dir, window, SessionCommand};
use crate::pack::{run_pack, PackOptions};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub fn run(args: Vec<String>) -> Result<()> {
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print_help();
        return Ok(());
    }
    if matches!(args[0].as_str(), "-V" | "--version") {
        println!("potto {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    let sub = args[0].as_str();
    let rest = &args[1..];
    if rest.iter().any(|a| a == "-h" || a == "--help") {
        print_subcommand_help(sub);
        return Ok(());
    }
    match sub {
        "init" => cmd_init(rest),
        "add" => cmd_add(rest),
        "sync" => cmd_sync(rest),
        "check" => cmd_check(rest),
        "verify" => cmd_verify(rest),
        "eval" => cmd_eval(rest),
        "inspect" => cmd_inspect(rest),
        "act" => cmd_act(rest),
        "patch" => cmd_patch(rest),
        "rollback" => cmd_rollback(rest),
        "events" => cmd_events(rest),
        "pack" => cmd_pack(rest),
        "serve" => cmd_serve(rest),
        "migrate" => cmd_migrate(rest),
        "plugin" => cmd_plugin(rest),
        "mcp" => mcp::serve_stdio(),
        "dev" => cmd_dev(rest),
        "stop" => cmd_stop(rest),
        "__host" => cmd_internal_host(rest),
        other => bail!("unknown command '{other}'. Run 'potto --help'."),
    }
}

fn cmd_init(args: &[String]) -> Result<()> {
    let (mut dir, mut dir_set, mut template, mut name, mut app_id) = (
        PathBuf::from("."),
        false,
        init::InitTemplate::Minimal,
        None,
        None,
    );
    let (mut force, mut no_sync, mut json_mode, mut i) = (false, false, false, 0);
    while i < args.len() {
        match args[i].as_str() {
            "--template" | "-t" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| anyhow!("--template needs minimal|ts|react"))?;
                template = init::InitTemplate::parse(raw)?;
            }
            "--name" => {
                i += 1;
                name = Some(
                    args.get(i)
                        .ok_or_else(|| anyhow!("--name needs value"))?
                        .clone(),
                );
            }
            "--id" => {
                i += 1;
                app_id = Some(
                    args.get(i)
                        .ok_or_else(|| anyhow!("--id needs value"))?
                        .clone(),
                );
            }
            "--force" => force = true,
            "--no-sync" => no_sync = true,
            "--json" => json_mode = true,
            s if s.starts_with('-') => bail!("unknown flag '{s}' for init"),
            s if !dir_set => {
                dir = PathBuf::from(s);
                dir_set = true;
            }
            s => bail!("unexpected argument '{s}'"),
        }
        i += 1;
    }
    let out = init::run_init(init::InitOptions {
        dir,
        template,
        name,
        app_id,
        force,
        no_sync,
    })?;
    emit(&out, json_mode);
    Ok(())
}

fn cmd_add(args: &[String]) -> Result<()> {
    let mut dir = PathBuf::from(".");
    let mut json_mode = false;
    let mut specs = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dir" => {
                i += 1;
                dir = PathBuf::from(args.get(i).ok_or_else(|| anyhow!("--dir needs path"))?);
            }
            "--json" => json_mode = true,
            s if s.starts_with('-') => bail!("unknown flag '{s}' for add"),
            s => specs.push(s.to_string()),
        }
        i += 1;
    }
    let (added, report) = deps::add_deps_to_manifest(&dir, &specs)?;
    emit(
        &json!({ "ok": true, "added": added, "sync": report }),
        json_mode,
    );
    Ok(())
}

fn cmd_sync(args: &[String]) -> Result<()> {
    let (mut dir, mut force, mut json_mode, mut dir_set) =
        (PathBuf::from("."), false, false, false);
    for arg in args {
        match arg.as_str() {
            "--force" => force = true,
            "--json" => json_mode = true,
            s if s.starts_with('-') => bail!("unknown flag '{s}' for sync"),
            s if !dir_set => {
                dir = PathBuf::from(s);
                dir_set = true;
            }
            s => bail!("unexpected argument '{s}'"),
        }
    }
    let manifest = AppManifest::load_for_deps(&dir)?;
    let _ = crate::core::types_gen::ensure_sys_types(&dir);
    let (_, report) = deps::ensure_synced(&dir, &manifest, force)?;
    emit(&json!({ "ok": true, "sync": report }), json_mode);
    Ok(())
}

fn cmd_check(args: &[String]) -> Result<()> {
    let (dir, json_mode) = parse_dir_and_json(args)?;
    let manifest = AppManifest::load_from_dir(&dir)?;
    let _ = crate::core::types_gen::ensure_sys_types(&dir);
    let _ = crate::core::plugin_host::run_precompile_plugins(&dir, &manifest, "auto")?;
    let _policy = PermissionPolicy::from_config(&dir, &manifest.permissions)?;
    let cfg = TranspileConfig::from_manifest(&dir, &manifest);
    let syntax_errors = transpiler::check_app_scripts(&dir, &cfg)?;
    let reach = crate::core::pack_graph::collect_reachable_files_with_warnings(&dir, &manifest)?;
    let ok = syntax_errors.is_empty();
    emit(
        &json!({
            "ok": ok,
            "app_dir": dir.canonicalize().unwrap_or(dir),
            "manifest": manifest,
            "diagnostics": syntax_errors,
            "warnings": reach.warnings,
        }),
        json_mode,
    );
    if !ok {
        if json_mode {
            std::process::exit(1);
        }
        bail!(
            "{} syntax error(s) found in app scripts",
            syntax_errors.len()
        );
    }
    Ok(())
}

fn cmd_verify(args: &[String]) -> Result<()> {
    let (mut dir, mut dir_set, mut json_mode, mut static_only) =
        (PathBuf::from("."), false, false, false);
    let (
        mut profile,
        mut fuzz_steps,
        mut fuzz_seed,
        mut screenshot,
        mut initial_screenshot,
        mut verdict_out,
    ) = (None, None, None, None, None, None);
    let (mut baseline, mut max_diff_pct, mut diff_out, mut wait_ms, mut fresh_storage) =
        (None, None, None, None, None);
    let mut viewports: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--profile" => {
                i += 1;
                profile = Some(
                    args.get(i)
                        .ok_or_else(|| anyhow!("--profile needs value (migrated|standard|strict)"))?
                        .clone(),
                );
            }
            "--static-only" => static_only = true,
            "--fresh-storage" => fresh_storage = Some(true),
            "--keep-storage" => fresh_storage = Some(false),
            "--fuzz" => {
                i += 1;
                fuzz_steps = Some(
                    args.get(i)
                        .ok_or_else(|| anyhow!("--fuzz needs integer step count"))?
                        .parse()?,
                );
            }
            "--seed" | "--fuzz-seed" => {
                i += 1;
                fuzz_seed = Some(
                    args.get(i)
                        .ok_or_else(|| anyhow!("--seed needs integer"))?
                        .parse()?,
                );
            }
            "--viewport" | "--viewports" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| anyhow!("--viewport needs WxH (e.g. 375x812)"))?;
                for part in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    viewports.push(part.to_string());
                }
            }
            "--screenshot" => {
                i += 1;
                screenshot = Some(
                    args.get(i)
                        .ok_or_else(|| anyhow!("--screenshot needs path"))?
                        .clone(),
                );
            }
            "--initial-screenshot" => {
                i += 1;
                initial_screenshot = Some(
                    args.get(i)
                        .ok_or_else(|| anyhow!("--initial-screenshot needs path"))?
                        .clone(),
                );
            }
            "--baseline" => {
                i += 1;
                baseline = Some(PathBuf::from(
                    args.get(i)
                        .ok_or_else(|| anyhow!("--baseline needs PNG path"))?,
                ));
            }
            "--max-diff-pct" => {
                i += 1;
                max_diff_pct = Some(
                    args.get(i)
                        .ok_or_else(|| anyhow!("--max-diff-pct needs float percentage"))?
                        .parse()?,
                );
            }
            "--diff-out" => {
                i += 1;
                diff_out = Some(PathBuf::from(
                    args.get(i)
                        .ok_or_else(|| anyhow!("--diff-out needs PNG path"))?,
                ));
            }
            "--verdict" => {
                i += 1;
                verdict_out = Some(PathBuf::from(
                    args.get(i).ok_or_else(|| anyhow!("--verdict needs path"))?,
                ));
            }
            "--wait-ms" => {
                i += 1;
                wait_ms = Some(
                    args.get(i)
                        .ok_or_else(|| anyhow!("--wait-ms needs integer ms"))?
                        .parse()?,
                );
            }
            "--json" => json_mode = true,
            s if s.starts_with('-') => bail!("unknown flag '{s}' for verify"),
            s if !dir_set => {
                dir = PathBuf::from(s);
                dir_set = true;
            }
            s => bail!("unexpected argument '{s}'"),
        }
        i += 1;
    }
    let verdict = verify::run_verify(verify::VerifyOptions {
        app_dir: dir,
        profile,
        static_only,
        fuzz_steps,
        fuzz_seed,
        screenshot,
        initial_screenshot,
        baseline,
        max_diff_pct,
        diff_out,
        verdict_out,
        wait_ms,
        fresh_storage,
        viewports,
    })?;
    emit(&serde_json::to_value(&verdict)?, json_mode);
    if !verdict.ok {
        if json_mode {
            // Structured JSON verdict was already written cleanly to stdout; exit non-zero
            // without appending plain text that could break combined stdout/stderr JSON parsers.
            std::process::exit(1);
        }
        verify::bail_if_failed(&verdict)?;
    }
    Ok(())
}

fn cmd_eval(args: &[String]) -> Result<()> {
    let (mut dir, mut headless, mut json_mode, mut dir_set) =
        (PathBuf::from("."), true, false, false);
    for arg in args {
        match arg.as_str() {
            "--headless" => headless = true,
            "--visible" => headless = false,
            "--json" => json_mode = true,
            s if s.starts_with('-') => bail!("unknown flag '{s}' for eval"),
            s if !dir_set => {
                dir = PathBuf::from(s);
                dir_set = true;
            }
            s => bail!("unexpected argument '{s}'"),
        }
    }
    let manifest = AppManifest::load_from_dir(&dir)?;
    let _ = crate::core::plugin_host::run_precompile_plugins(&dir, &manifest, "auto")?;
    let _policy = PermissionPolicy::from_config(&dir, &manifest.permissions)?;
    let (_, sync_report) = deps::ensure_synced(&dir, &manifest, false)?;
    let cfg = TranspileConfig::from_manifest(&dir, &manifest);
    let syntax_errors = transpiler::check_app_scripts(&dir, &cfg)?;
    if !syntax_errors.is_empty() {
        emit(
            &json!({ "ok": false, "stage": "syntax", "diagnostics": syntax_errors }),
            json_mode,
        );
        if json_mode {
            std::process::exit(1);
        }
        bail!("{} syntax error(s) blocked eval", syntax_errors.len());
    }
    let snap = SnapshotStore::new(&dir).capture()?;
    let (reply, cold_start) =
        client::ensure_session_and_send(&dir, headless, SessionCommand::Eval)?;
    if !reply.ok {
        emit(
            &json!({ "ok": false, "snapshot_id": snap.id, "cold_start": cold_start, "error": reply.error }),
            json_mode,
        );
        if json_mode {
            std::process::exit(1);
        }
        bail!("{}", reply.error.unwrap_or_else(|| "eval failed".into()));
    }
    emit(
        &json!({
            "ok": true, "app_id": manifest.id, "snapshot_id": snap.id, "cold_start": cold_start,
            "duration_ms": reply.data["duration_ms"], "reload_epoch": reply.data["reload_epoch"],
            "runtime_error_count": reply.data["runtime_error_count"],
            "sync": sync_report,
        }),
        json_mode,
    );
    Ok(())
}

fn cmd_inspect(args: &[String]) -> Result<()> {
    let (mut dir, mut dir_set, mut json_mode, mut screenshot, mut wait_ms) =
        (PathBuf::from("."), false, false, None, 0u64);
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => json_mode = true,
            "--screenshot" => {
                i += 1;
                screenshot = Some(
                    args.get(i)
                        .ok_or_else(|| anyhow!("--screenshot needs path"))?
                        .clone(),
                );
            }
            "--wait-ms" => {
                i += 1;
                wait_ms = args
                    .get(i)
                    .ok_or_else(|| anyhow!("--wait-ms needs integer ms"))?
                    .parse()?;
            }
            s if s.starts_with('-') => bail!("unknown flag '{s}' for inspect"),
            s if !dir_set => {
                dir = PathBuf::from(s);
                dir_set = true;
            }
            s => bail!("unexpected argument '{s}'"),
        }
        i += 1;
    }
    let mut rem = wait_ms.min(30_000);
    while rem > 0 {
        let chunk = rem.min(4000);
        let _ = client::ensure_session_and_send(
            &dir,
            true,
            SessionCommand::Act {
                action: json!({ "op": "wait_ms", "ms": chunk }),
            },
        )?;
        rem -= chunk;
    }
    let (reply, _) =
        client::ensure_session_and_send(&dir, true, SessionCommand::Inspect { screenshot })?;
    if !reply.ok {
        bail!("{}", reply.error.unwrap_or_else(|| "inspect failed".into()));
    }
    emit(&reply.data, json_mode);
    Ok(())
}

fn cmd_act(args: &[String]) -> Result<()> {
    let (
        mut dir,
        mut json_mode,
        mut hold_ms,
        mut cancel_dialog,
        mut click_at,
        mut pointer_mode,
        mut steps,
        mut pos,
        mut i,
    ) = (
        PathBuf::from("."),
        false,
        0u64,
        false,
        None::<String>,
        false,
        8u32,
        Vec::new(),
        0,
    );
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                println!(
                    "USAGE:\n  potto act [--dir <dir>] click (<@ref|css> | --at <x,y>) [--pointer] [--json]\n  potto act [--dir <dir>] pointer-click (<@ref|css> | --at <x,y>) [--json]\n  potto act [--dir <dir>] drag <from-sel|x,y> <to-sel|x,y> [--steps <n>] [--json]\n  potto act [--dir <dir>] type|set <@ref|css> <text> [--json]\n  potto act [--dir <dir>] key <key|chord> [target] [--hold-ms <ms>] [--json]\n  potto act [--dir <dir>] scroll <dx> <dy> [target] [--json]\n  potto act [--dir <dir>] resize <w> <h> [--json]\n  potto act [--dir <dir>] mock-dialog (<path> | --cancel) [--json]\n  potto act [--dir <dir>] eval-js <expr-or-async-body> [--json]"
                );
                return Ok(());
            }
            "--dir" => {
                i += 1;
                dir = PathBuf::from(args.get(i).ok_or_else(|| anyhow!("--dir needs path"))?);
            }
            "--hold-ms" => {
                i += 1;
                hold_ms = args
                    .get(i)
                    .ok_or_else(|| anyhow!("--hold-ms needs integer"))?
                    .parse()?;
            }
            "--at" => {
                i += 1;
                click_at = Some(
                    args.get(i)
                        .ok_or_else(|| anyhow!("--at needs x,y"))?
                        .clone(),
                );
            }
            "--steps" => {
                i += 1;
                steps = args
                    .get(i)
                    .ok_or_else(|| anyhow!("--steps needs integer"))?
                    .parse()?;
            }
            "--pointer" => pointer_mode = true,
            "--cancel" => cancel_dialog = true,
            "--json" => json_mode = true,
            s => pos.push(s.to_string()),
        }
        i += 1;
    }
    if pos.is_empty() {
        bail!("usage: potto act [--dir <dir>] <click|pointer-click|drag|type|set|key|scroll|resize|mock-dialog|eval-js> ...");
    }
    let action = match pos[0].as_str() {
        "click" | "pointer-click" | "pointer_click" => {
            let is_ptr = pointer_mode || pos[0] != "click";
            let op_name = if is_ptr { "pointer_click" } else { "click" };
            if let Some(ref at_raw) = click_at {
                let (xs, ys) = at_raw
                    .split_once(',')
                    .ok_or_else(|| anyhow!("--at expects x,y (e.g. --at 320,240)"))?;
                let x: f64 = xs
                    .trim()
                    .parse()
                    .map_err(|_| anyhow!("invalid x in --at '{at_raw}'"))?;
                let y: f64 = ys
                    .trim()
                    .parse()
                    .map_err(|_| anyhow!("invalid y in --at '{at_raw}'"))?;
                json!({ "op": op_name, "x": x, "y": y })
            } else {
                json!({ "op": op_name, "target": pos.get(1).ok_or_else(|| anyhow!("click needs target or --at x,y"))?, "pointer": is_ptr })
            }
        }
        "drag" => {
            let from_raw = pos
                .get(1)
                .ok_or_else(|| anyhow!("drag needs <from> <to>"))?;
            let to_raw = pos
                .get(2)
                .ok_or_else(|| anyhow!("drag needs <from> <to>"))?;
            let parse_xy = |raw: &str| -> Option<(f64, f64)> {
                let (xs, ys) = raw.split_once(',')?;
                Some((xs.trim().parse().ok()?, ys.trim().parse().ok()?))
            };
            let mut obj = serde_json::Map::new();
            obj.insert("op".into(), json!("drag"));
            obj.insert("steps".into(), json!(steps));
            if let Some((fx, fy)) = parse_xy(from_raw) {
                obj.insert("from_x".into(), json!(fx));
                obj.insert("from_y".into(), json!(fy));
            } else {
                obj.insert("from".into(), json!(from_raw));
            }
            if let Some((tx, ty)) = parse_xy(to_raw) {
                obj.insert("to_x".into(), json!(tx));
                obj.insert("to_y".into(), json!(ty));
            } else {
                obj.insert("to".into(), json!(to_raw));
            }
            Value::Object(obj)
        }
        "type" | "set" => {
            json!({ "op": pos[0], "target": pos.get(1).ok_or_else(|| anyhow!("type/set needs target"))?, "text": pos.get(2).ok_or_else(|| anyhow!("type/set needs text"))? })
        }
        "key" => {
            json!({ "op": "key", "key": pos.get(1).ok_or_else(|| anyhow!("key needs key"))?, "target": pos.get(2), "hold_ms": hold_ms })
        }
        "scroll" => {
            json!({ "op": "scroll", "dx": pos.get(1).and_then(|s| s.parse::<i64>().ok()).unwrap_or(0), "dy": pos.get(2).and_then(|s| s.parse::<i64>().ok()).unwrap_or(0), "target": pos.get(3) })
        }
        "resize" => {
            json!({ "op": "resize", "width": pos.get(1).ok_or_else(|| anyhow!("resize needs w"))?.parse::<u32>()?, "height": pos.get(2).ok_or_else(|| anyhow!("resize needs h"))?.parse::<u32>()? })
        }
        "mock-dialog" => {
            if cancel_dialog {
                json!({ "op": "mock_dialog", "path": Value::Null })
            } else {
                let p = pos
                    .get(1)
                    .ok_or_else(|| anyhow!("mock-dialog needs <path> or --cancel"))?;
                json!({ "op": "mock_dialog", "path": p })
            }
        }
        "eval-js" => {
            json!({ "op": "eval_js", "code": pos.get(1).ok_or_else(|| anyhow!("eval-js needs code"))? })
        }
        other => bail!("unsupported act op '{other}'"),
    };
    let (reply, _) = client::ensure_session_and_send(&dir, true, SessionCommand::Act { action })?;
    if !reply.ok {
        bail!("{}", reply.error.unwrap_or_else(|| "act failed".into()));
    }
    emit(&reply.data, json_mode);
    Ok(())
}

fn cmd_patch(args: &[String]) -> Result<()> {
    let (mut dir, mut file, mut target, mut replace, mut content) =
        (PathBuf::from("."), String::new(), None, None, None);
    let (mut atomic, mut inspect, mut json_mode, mut dir_set, mut i) =
        (true, false, false, false, 0);
    while i < args.len() {
        match args[i].as_str() {
            "--file" => {
                i += 1;
                file = args
                    .get(i)
                    .ok_or_else(|| anyhow!("--file needs path"))?
                    .clone();
            }
            "--target" => {
                i += 1;
                target = Some(
                    args.get(i)
                        .ok_or_else(|| anyhow!("--target needs text"))?
                        .clone(),
                );
            }
            "--replace" => {
                i += 1;
                replace = Some(
                    args.get(i)
                        .ok_or_else(|| anyhow!("--replace needs text"))?
                        .clone(),
                );
            }
            "--content" => {
                i += 1;
                content = Some(
                    args.get(i)
                        .ok_or_else(|| anyhow!("--content needs text"))?
                        .clone(),
                );
            }
            "--content-file" => {
                i += 1;
                let p = args
                    .get(i)
                    .ok_or_else(|| anyhow!("--content-file needs path"))?;
                content = Some(std::fs::read_to_string(p)?);
            }
            "--no-atomic" => atomic = false,
            "--atomic" => atomic = true,
            "--inspect" => inspect = true,
            "--json" => json_mode = true,
            s if s.starts_with('-') => bail!("unknown flag '{s}' for patch"),
            s if !dir_set => {
                dir = PathBuf::from(s);
                dir_set = true;
            }
            s => bail!("unexpected argument '{s}'"),
        }
        i += 1;
    }
    let out = apply_patch(PatchRequest {
        app_dir: dir,
        file,
        target,
        replace,
        content,
        atomic,
        inspect,
    })?;
    emit(&out, json_mode);
    if out["ok"] != json!(true) {
        if json_mode {
            std::process::exit(1);
        }
        let stage = out["stage"].as_str().unwrap_or("runtime");
        match out["rolled_back"].as_bool() {
            Some(true) => bail!("the patch failed ({stage}); the app is as it was before"),
            _ => bail!("the patch failed ({stage}); the app still has it"),
        }
    }
    Ok(())
}

fn cmd_rollback(args: &[String]) -> Result<()> {
    let (mut dir, mut snap_id, mut json_mode, mut pos) =
        (PathBuf::from("."), None, false, Vec::new());
    for a in args {
        if a == "--json" {
            json_mode = true;
        } else {
            pos.push(a.clone());
        }
    }
    if let Some(first) = pos.first() {
        if Path::new(first).is_dir() {
            dir = PathBuf::from(first);
            snap_id = pos.get(1).cloned();
        } else {
            snap_id = Some(first.clone());
        }
    }
    emit(&roll_back(&dir, snap_id.as_deref())?, json_mode);
    Ok(())
}

/// Restores a snapshot, by default the one before the current state, and shows it in the session of
/// the app if there is one.
fn roll_back(dir: &Path, id: Option<&str>) -> Result<Value> {
    let (restored, before) = SnapshotStore::new(dir).roll_back(id)?;
    let reload_error = match client::send_if_running(dir, SessionCommand::Eval) {
        Ok(Some(reply)) if !reply.ok => reply.error,
        Ok(_) => None,
        Err(error) => Some(error.to_string()),
    };
    let mut out = json!({ "ok": true, "restored": restored.id, "backup": before.id });
    if let Some(error) = reload_error {
        out["reload_error"] = json!(error);
    }
    Ok(out)
}

fn cmd_events(args: &[String]) -> Result<()> {
    let (mut dir, mut wait_ms, mut push, mut json_mode, mut dir_set, mut i) =
        (PathBuf::from("."), 0u64, None, false, false, 0);
    while i < args.len() {
        match args[i].as_str() {
            "--wait-ms" => {
                i += 1;
                wait_ms = args
                    .get(i)
                    .ok_or_else(|| anyhow!("--wait-ms needs integer"))?
                    .parse()?;
            }
            "--push" => {
                i += 1;
                push = Some(serde_json::from_str::<Value>(
                    args.get(i).ok_or_else(|| anyhow!("--push needs JSON"))?,
                )?);
            }
            "--json" => json_mode = true,
            s if s.starts_with('-') => bail!("unknown flag '{s}' for events"),
            s if !dir_set => {
                dir = PathBuf::from(s);
                dir_set = true;
            }
            s => bail!("unexpected argument '{s}'"),
        }
        i += 1;
    }
    let cmd = match push {
        Some(event) => SessionCommand::PushEvent { event },
        None => SessionCommand::Events { wait_ms },
    };
    let (rep, _) = client::ensure_session_and_send(&dir, true, cmd)?;
    if !rep.ok {
        bail!(rep.error.unwrap_or_else(|| "events failed".into()));
    }
    emit(&rep.data, json_mode);
    Ok(())
}

fn cmd_pack(args: &[String]) -> Result<()> {
    let (
        mut dir,
        mut target,
        mut out_dir,
        mut runtime_bin,
        mut sign_identity,
        mut notarize_profile,
    ) = (
        PathBuf::from("."),
        String::from("macos"),
        None,
        None,
        None,
        None,
    );
    let (
        mut verified,
        mut dmg,
        mut installer,
        mut download_runtime,
        mut json_mode,
        mut dir_set,
        mut i,
    ) = (false, false, false, false, false, false, 0);
    while i < args.len() {
        match args[i].as_str() {
            "--target" | "-t" => {
                i += 1;
                target = args
                    .get(i)
                    .ok_or_else(|| anyhow!("--target needs value"))?
                    .clone();
            }
            "--out" | "-o" => {
                i += 1;
                out_dir = Some(PathBuf::from(
                    args.get(i).ok_or_else(|| anyhow!("--out needs path"))?,
                ));
            }
            "--runtime" => {
                i += 1;
                runtime_bin = Some(PathBuf::from(
                    args.get(i).ok_or_else(|| anyhow!("--runtime needs path"))?,
                ));
            }
            "--sign" => {
                i += 1;
                sign_identity = Some(
                    args.get(i)
                        .ok_or_else(|| anyhow!("--sign needs identity"))?
                        .clone(),
                );
            }
            "--notarize" => {
                i += 1;
                notarize_profile = Some(
                    args.get(i)
                        .ok_or_else(|| anyhow!("--notarize needs Apple keychain profile name"))?
                        .clone(),
                );
            }
            "--dmg" => dmg = true,
            "--installer" => installer = true,
            "--download-runtime" => download_runtime = true,
            "--verified" => verified = true,
            "--json" => json_mode = true,
            s if s.starts_with('-') => bail!("unknown flag '{s}' for pack"),
            s if !dir_set => {
                dir = PathBuf::from(s);
                dir_set = true;
            }
            s => bail!("unexpected argument '{s}'"),
        }
        i += 1;
    }
    if verified {
        let canon = dir.canonicalize().unwrap_or_else(|_| dir.clone());
        verify::assert_verified_for_pack(&canon)?;
    }
    let out_dir = out_dir.unwrap_or_else(|| dir.join("dist"));
    let res = run_pack(PackOptions {
        app_dir: dir,
        target,
        out_dir,
        runtime_bin,
        sign_identity,
        dmg,
        notarize_profile,
        installer,
        download_runtime,
    })?;
    emit(&res, json_mode);
    Ok(())
}

fn cmd_serve(args: &[String]) -> Result<()> {
    let (mut dir, mut host, mut port, mut json_mode, mut dir_set, mut i) = (
        PathBuf::from("."),
        String::from("127.0.0.1"),
        4173u16,
        false,
        false,
        0,
    );
    while i < args.len() {
        match args[i].as_str() {
            "--host" => {
                i += 1;
                host = args
                    .get(i)
                    .ok_or_else(|| anyhow!("--host needs value"))?
                    .clone();
            }
            "--port" | "-p" => {
                i += 1;
                port = args
                    .get(i)
                    .ok_or_else(|| anyhow!("--port needs integer"))?
                    .parse()?;
            }
            "--json" => json_mode = true,
            s if s.starts_with('-') => bail!("unknown flag '{s}' for serve"),
            s if !dir_set => {
                dir = PathBuf::from(s);
                dir_set = true;
            }
            s => bail!("unexpected argument '{s}'"),
        }
        i += 1;
    }
    serve::run_serve(dir, host, port, json_mode)
}

fn cmd_migrate(args: &[String]) -> Result<()> {
    let (mut src_dir, mut out_dir, mut dry_run, mut no_sync, mut json_mode, mut src_set) =
        (PathBuf::from("."), None, false, false, false, false);
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--out" | "-o" => {
                i += 1;
                out_dir = Some(PathBuf::from(
                    args.get(i).ok_or_else(|| anyhow!("--out needs path"))?,
                ));
            }
            "--dry-run" => dry_run = true,
            "--no-sync" => no_sync = true,
            "--json" => json_mode = true,
            s if s.starts_with('-') => bail!("unknown flag '{s}' for migrate"),
            s if !src_set => {
                src_dir = PathBuf::from(s);
                src_set = true;
            }
            s => bail!("unexpected argument '{s}'"),
        }
        i += 1;
    }
    let report = migrate::run_migrate(migrate::MigrateOptions {
        src_dir,
        out_dir,
        dry_run,
        no_sync,
    })?;
    emit(&report, json_mode);
    Ok(())
}

fn cmd_plugin(args: &[String]) -> Result<()> {
    let json_mode = args.iter().any(|a| a == "--json");
    let out = plugin::run_plugin_cmd(args)?;
    emit(&out, json_mode);
    Ok(())
}

fn cmd_stop(args: &[String]) -> Result<()> {
    let (dir, json_mode) = parse_dir_and_json(args)?;
    let stopped = client::send_if_running(&dir, SessionCommand::Stop)?.is_some();
    emit(&json!({ "ok": true, "stopped": stopped }), json_mode);
    Ok(())
}

fn cmd_dev(args: &[String]) -> Result<()> {
    let (dir, _) = parse_dir_and_json(args)?;
    if let Ok(manifest) = AppManifest::load_from_dir(&dir) {
        let _ = crate::core::plugin_host::run_precompile_plugins(&dir, &manifest, "auto");
    }
    let sock = socket_path_for_dir(&dir);
    // An earlier session, such as the invisible one of `potto eval`, makes way for this one.
    if client::send_if_running(&dir, SessionCommand::Stop)?.is_some() {
        eprintln!("potto dev: ended the session that was already running for this app");
    }
    let _lock = SessionLock::acquire(&sock, Duration::from_secs(10))?.ok_or_else(|| {
        anyhow!("another potto session for this app is still running and does not end")
    })?;
    window::run_host(dir, Some(sock), false, true, false, None)
}

fn cmd_internal_host(args: &[String]) -> Result<()> {
    let (mut dir, mut sock, mut headless, mut incognito, mut data_dir, mut i) =
        (None, None, false, false, None, 0);
    while i < args.len() {
        match args[i].as_str() {
            "--dir" => {
                i += 1;
                dir = args.get(i).map(PathBuf::from);
            }
            "--socket" => {
                i += 1;
                sock = args.get(i).map(PathBuf::from);
            }
            "--headless" => headless = true,
            "--incognito" => incognito = true,
            "--data-dir" => {
                i += 1;
                data_dir = args.get(i).map(PathBuf::from);
            }
            _ => {}
        }
        i += 1;
    }
    // The sessions of `potto verify` have a data directory and a socket of their own.
    let _lock = match &sock {
        Some(sock) if data_dir.is_none() => {
            match SessionLock::acquire(sock, Duration::from_secs(10))? {
                Some(lock) => Some(lock),
                // Two commands started a session at the same time. The other one serves both.
                None => return Ok(()),
            }
        }
        _ => None,
    };
    window::run_host(
        dir.ok_or_else(|| anyhow!("__host missing --dir"))?,
        sock,
        headless,
        false,
        incognito,
        data_dir,
    )
}

fn parse_dir_and_json(args: &[String]) -> Result<(PathBuf, bool)> {
    let (mut dir, mut dir_set, mut json_mode) = (PathBuf::from("."), false, false);
    for arg in args {
        if arg == "--json" {
            json_mode = true;
        } else if arg.starts_with('-') {
            bail!("unknown flag '{arg}'");
        } else if !dir_set {
            dir = PathBuf::from(arg);
            dir_set = true;
        } else {
            bail!("unexpected argument '{arg}'");
        }
    }
    Ok((dir, json_mode))
}

fn emit(value: &Value, json_mode: bool) {
    println!(
        "{}",
        if json_mode {
            serde_json::to_string(value).unwrap_or_default()
        } else {
            serde_json::to_string_pretty(value).unwrap_or_default()
        }
    );
}

fn print_subcommand_help(sub: &str) {
    let usage = match sub {
        "init" => "USAGE: potto init [dir] [--template <minimal|ts|react>] [--name <title>] [--id <reverse.dns>] [--no-sync] [--force] [--json]\nScaffold a zero-Node potto app with native CSS, potto.verify.toml, and .potto/potto-sys.d.ts.",
        "add" => "USAGE: potto add [--dir <dir>] <pkg[@ver]> ... [--json]\nAdd npm ESM packages to app.toml [deps] and mirror them offline to .potto/pkg + potto.lock.",
        "sync" => "USAGE: potto sync [dir] [--force] [--json]\nSync app.toml [deps] with on-demand AST tree-shaking into .potto/pkg + potto.lock. --force accepts dependencies that have changed since potto.lock.",
        "check" => "USAGE: potto check [dir] [--json]\nValidate app.toml schema, permissions, and JS/JSX/TS/TSX syntax via embedded oxc.",
        "verify" => "USAGE: potto verify [dir] [--profile <migrated|standard|strict>] [--static-only] [--fresh-storage|--keep-storage] [--fuzz <n>] [--seed <u64>] [--screenshot <png>] [--baseline <png>] [--max-diff-pct <f64>] [--diff-out <png>] [--verdict <path>] [--json]\nRun contract-first static + hermetic headless runtime verification, perf probes, optional visual diff against a baseline PNG, and behavioral [[contract]] assertions; writes source-bound .potto/verdict.json.",
        "eval" => "USAGE: potto eval [dir] [--headless|--visible] [--json]\nSnapshot and hot-reload app in a persistent non-focus-stealing WebView session.",
        "inspect" => "USAGE: potto inspect [dir] [--screenshot <png>] [--wait-ms <ms>] [--json]\nRun Shadow-piercing DOM/ARIA/layout audit and optional native GPU PNG screenshot.",
        "act" => "USAGE:\n  potto act [--dir <dir>] click (<@ref|css> | --at <x,y>) [--pointer] [--json]\n  potto act [--dir <dir>] pointer-click (<@ref|css> | --at <x,y>) [--json]\n  potto act [--dir <dir>] drag <from-sel|x,y> <to-sel|x,y> [--steps <n>] [--json]\n  potto act [--dir <dir>] type|set <@ref|css> <text> [--json]\n  potto act [--dir <dir>] key <key|chord> [target] [--hold-ms <ms>] [--json]\n  potto act [--dir <dir>] scroll <dx> <dy> [target] [--json]\n  potto act [--dir <dir>] resize <w> <h> [--json]\n  potto act [--dir <dir>] mock-dialog (<path> | --cancel) [--json]\n  potto act [--dir <dir>] eval-js <expr-or-async-body> [--json]",
        "patch" => "USAGE: potto patch [dir] --file <rel> (--target <s> --replace <s> | --content <s> | --content-file <p>) [--atomic|--no-atomic] [--inspect] [--json]\nAtomically edit a file with optional hot-reload/inspect and automatic rollback on failure.",
        "rollback" => "USAGE: potto rollback [dir] [snapshot_id] [--json]\nRestore a snapshot, by default the one before the current state, and hot-reload. The current state is kept as a snapshot too: `backup` in the output is its id.",
        "events" => "USAGE: potto events [dir] [--wait-ms <ms> | --push <json>] [--json]\nDrain GUI -> Agent events or push an Agent -> GUI event.",
        "pack" => "USAGE: potto pack [dir] --target <macos|windows|web> [-o <dir>] [--runtime <bin>] [--sign <id>] [--dmg] [--notarize <profile>] [--installer] [--download-runtime] [--verified] [--json]\nZero-compiler packaging into standalone macOS .app/.dmg, Windows .exe/.zip/NSIS, or static Web (use --verified to require a fresh passing potto verify verdict).",
        "serve" => "USAGE: potto serve [dir] [--port <4173>] [--host <127.0.0.1>] [--json]\nZero-Node local HTTP/1.1 static Web preview server with SPA fallback.",
        "migrate" => "USAGE: potto migrate [src-dir] [--out <dst-dir>] [--dry-run] [--no-sync] [--json]\nMigrate a Node.js + Vite + React/Preact/Vue app to zero-Node potto and emit structured todos.",
        "plugin" => "USAGE: potto plugin <search [query] | list | install <name|path> [--save --dir <dir>] | remove <name> | run [dir]> [--json]\nDiscover, install, list, and run zero-Node companion precompiler plugins (tailwind, sass, vue, or custom).",
        "mcp" => "USAGE: potto mcp\nStart the JSON-RPC 2.0 MCP server over stdio.",
        "dev" => "USAGE: potto dev [dir]\nLaunch a visible native window with automatic file-change hot-reload.",
        "stop" => "USAGE: potto stop [dir] [--json]\nStop the background potto __host session daemon for this app directory.",
        _ => {
            print_help();
            return;
        }
    };
    println!("{usage}");
}

fn print_help() {
    println!(
        "potto {} — Zero-Node, content-agnostic Agent-Native desktop runtime

USAGE:
  potto init     [dir] [--template <minimal|ts|react>] [--name <title>] [--json]
  potto add      [--dir <dir>] <pkg[@ver]> ... [--json]
  potto sync     [dir] [--force] [--json]
  potto check    [dir] [--json]
  potto verify   [dir] [--profile <migrated|standard|strict>] [--static-only] [--fuzz <n>] [--json]
  potto eval     [dir] [--headless|--visible] [--json]
  potto inspect  [dir] [--screenshot <png>] [--wait-ms <ms>] [--json]
  potto act      [--dir <dir>] <click|type|key|scroll|resize|mock-dialog|eval-js> ... [--json]
  potto patch    [dir] --file <rel> (--target <s> --replace <s> | --content <s>) [--atomic] [--inspect] [--json]
  potto rollback [dir] [snapshot_id] [--json]
  potto events   [dir] [--wait-ms <ms> | --push <json>] [--json]
  potto pack     [dir] --target <macos|windows|web> [-o <dir>] [--sign <id>] [--verified] [--json]
  potto serve    [dir] [--port <4173>] [--host <127.0.0.1>] [--json]
  potto migrate  [src-dir] [--out <dst-dir>] [--dry-run] [--no-sync] [--json]
  potto plugin   <search|list|install|remove|run> ... [--json]
  potto mcp
  potto dev      [dir]
  potto stop     [dir] [--json]",
        env!("CARGO_PKG_VERSION")
    );
}
