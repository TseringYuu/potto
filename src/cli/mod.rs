pub mod client;

use crate::core::manifest::AppManifest;
use crate::core::policy::PermissionPolicy;
use crate::core::snapshot::SnapshotStore;
use crate::host::{socket_path_for_dir, window, SessionCommand};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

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
    match sub {
        "check" => cmd_check(rest),
        "eval" => cmd_eval(rest),
        "inspect" => cmd_inspect(rest),
        "act" => cmd_act(rest),
        "rollback" => cmd_rollback(rest),
        "stop" => cmd_stop(rest),
        "dev" => cmd_dev(rest),
        "__host" => cmd_internal_host(rest),
        other => bail!("unknown command '{other}'. Run 'potto --help'."),
    }
}

fn cmd_check(args: &[String]) -> Result<()> {
    let (dir, json_mode) = parse_dir_and_json(args)?;
    let manifest = AppManifest::load_from_dir(&dir)?;
    let _policy = PermissionPolicy::from_config(&dir, &manifest.permissions)?;
    let out = json!({
        "ok": true,
        "app_dir": dir.canonicalize().unwrap_or(dir),
        "manifest": manifest,
    });
    emit(&out, json_mode);
    Ok(())
}

fn cmd_eval(args: &[String]) -> Result<()> {
    let mut dir = PathBuf::from(".");
    let mut headless = true;
    let mut json_mode = false;
    let mut dir_set = false;

    for arg in args {
        match arg.as_str() {
            "--headless" => headless = true,
            "--visible" => headless = false,
            "--json" => json_mode = true,
            s if s.starts_with('-') => bail!("unknown flag '{s}' for eval"),
            s => {
                if !dir_set {
                    dir = PathBuf::from(s);
                    dir_set = true;
                } else {
                    bail!("unexpected positional argument '{s}'");
                }
            }
        }
    }

    let manifest = AppManifest::load_from_dir(&dir)?;
    let _policy = PermissionPolicy::from_config(&dir, &manifest.permissions)?;
    let snap = SnapshotStore::new(&dir).capture()?;

    let (reply, cold_start) = client::ensure_session_and_send(&dir, headless, SessionCommand::Eval)?;
    if !reply.ok {
        let out = json!({
            "ok": false,
            "snapshot_id": snap.id,
            "cold_start": cold_start,
            "error": reply.error,
        });
        emit(&out, json_mode);
        bail!("{}", reply.error.unwrap_or_else(|| "eval failed".into()));
    }

    let out = json!({
        "ok": true,
        "app_id": manifest.id,
        "snapshot_id": snap.id,
        "cold_start": cold_start,
        "duration_ms": reply.data["duration_ms"],
        "reload_epoch": reply.data["reload_epoch"],
        "runtime_error_count": reply.data["runtime_error_count"],
    });
    emit(&out, json_mode);
    Ok(())
}

fn cmd_inspect(args: &[String]) -> Result<()> {
    let mut dir = PathBuf::from(".");
    let mut dir_set = false;
    let mut json_mode = false;
    let mut screenshot: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => json_mode = true,
            "--screenshot" => {
                i += 1;
                let p = args.get(i).ok_or_else(|| anyhow!("--screenshot requires a file path"))?;
                screenshot = Some(p.clone());
            }
            s if s.starts_with('-') => bail!("unknown flag '{s}' for inspect"),
            s => {
                if !dir_set {
                    dir = PathBuf::from(s);
                    dir_set = true;
                } else {
                    bail!("unexpected positional argument '{s}'");
                }
            }
        }
        i += 1;
    }

    let (reply, _cold) = client::ensure_session_and_send(
        &dir,
        true,
        SessionCommand::Inspect { screenshot },
    )?;
    if !reply.ok {
        bail!("{}", reply.error.unwrap_or_else(|| "inspect failed".into()));
    }
    emit(&reply.data, json_mode);
    Ok(())
}

fn cmd_act(args: &[String]) -> Result<()> {
    let mut dir = PathBuf::from(".");
    let mut json_mode = false;
    let mut positional: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dir" => {
                i += 1;
                dir = PathBuf::from(args.get(i).ok_or_else(|| anyhow!("--dir requires a path"))?);
            }
            "--json" => json_mode = true,
            s => positional.push(s.to_string()),
        }
        i += 1;
    }
    if positional.is_empty() {
        bail!("usage: potto act [--dir <dir>] <click|type|key|scroll|resize|eval-js> ... [--json]");
    }
    let op = positional[0].as_str();
    let action = match op {
        "click" => {
            let target = positional.get(1).ok_or_else(|| anyhow!("click requires <target>"))?;
            json!({ "op": "click", "target": target })
        }
        "type" => {
            let target = positional.get(1).ok_or_else(|| anyhow!("type requires <target> <text>"))?;
            let text = positional.get(2).ok_or_else(|| anyhow!("type requires <target> <text>"))?;
            json!({ "op": "type", "target": target, "text": text })
        }
        "key" => {
            let key = positional.get(1).ok_or_else(|| anyhow!("key requires <key>"))?;
            let target = positional.get(2).cloned();
            json!({ "op": "key", "key": key, "target": target })
        }
        "scroll" => {
            let dx: i64 = positional.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);
            let dy: i64 = positional.get(2).and_then(|s| s.parse().ok()).unwrap_or(0);
            let target = positional.get(3).cloned();
            json!({ "op": "scroll", "dx": dx, "dy": dy, "target": target })
        }
        "resize" => {
            let w: u32 = positional.get(1).ok_or_else(|| anyhow!("resize requires <w> <h>"))?.parse()?;
            let h: u32 = positional.get(2).ok_or_else(|| anyhow!("resize requires <w> <h>"))?.parse()?;
            json!({ "op": "resize", "width": w, "height": h })
        }
        "eval-js" => {
            let code = positional.get(1).ok_or_else(|| anyhow!("eval-js requires <code>"))?;
            json!({ "op": "eval_js", "code": code })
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

fn cmd_rollback(args: &[String]) -> Result<()> {
    let mut dir = PathBuf::from(".");
    let mut snap_id: Option<String> = None;
    let mut json_mode = false;
    let mut pos = Vec::new();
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
    let store = SnapshotStore::new(&dir);
    let target_id = match snap_id {
        Some(id) => id,
        None => {
            let all = store.list()?;
            if all.len() < 2 {
                bail!("no previous snapshot to roll back to");
            }
            all[all.len() - 2].id.clone()
        }
    };
    let meta = store.restore(&target_id)?;
    let _ = client::send_if_running(&dir, SessionCommand::Eval)?;
    emit(&json!({ "ok": true, "restored": meta.id }), json_mode);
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
    let sock = socket_path_for_dir(&dir);
    window::run_host(dir, Some(sock), false)
}

fn cmd_internal_host(args: &[String]) -> Result<()> {
    let mut dir: Option<PathBuf> = None;
    let mut sock: Option<PathBuf> = None;
    let mut headless = false;
    let mut i = 0;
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
            _ => {}
        }
        i += 1;
    }
    let dir = dir.ok_or_else(|| anyhow!("__host missing --dir"))?;
    window::run_host(dir, sock, headless)
}

fn parse_dir_and_json(args: &[String]) -> Result<(PathBuf, bool)> {
    let mut dir = PathBuf::from(".");
    let mut dir_set = false;
    let mut json_mode = false;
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
    if json_mode {
        println!("{}", serde_json::to_string(value).unwrap_or_default());
    } else {
        println!(
            "{}",
            serde_json::to_string_pretty(value).unwrap_or_default()
        );
    }
}

fn print_help() {
    println!(
        "potto {} — Zero-Node, content-agnostic Agent-Native desktop runtime

USAGE:
  potto check    [dir] [--json]
  potto eval     [dir] [--headless|--visible] [--json]
  potto inspect  [dir] [--screenshot <png>] [--json]
  potto act      [--dir <dir>] <click|type|key|scroll|resize|eval-js> ... [--json]
  potto rollback [dir] [snapshot_id] [--json]
  potto dev      [dir]
  potto stop     [dir] [--json]",
        env!("CARGO_PKG_VERSION")
    );
}
