use crate::core::manifest::AppManifest;
use crate::core::plugin_host;
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::path::PathBuf;

pub fn run_plugin_cmd(args: &[String]) -> Result<Value> {
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        return Ok(json!({
            "usage": "potto plugin <search [query] | list | install <name|path> [--save --dir <dir>] | remove <name> | run [dir] [--hook precompile]> [--json]"
        }));
    }

    let sub = args[0].as_str();
    let rest = &args[1..];
    match sub {
        "search" => {
            let mut query = String::new();
            let mut remote = false;
            for a in rest {
                match a.as_str() {
                    "--json" => {}
                    "--remote" => remote = true,
                    s if s.starts_with('-') => bail!("unknown flag '{s}' for plugin search"),
                    s => {
                        if !query.is_empty() {
                            query.push(' ');
                        }
                        query.push_str(s);
                    }
                }
            }
            let idx = plugin_host::load_registry_index(remote)?;
            let q = query.trim().to_ascii_lowercase();
            let matches: Vec<Value> = idx
                .plugins
                .into_iter()
                .filter(|p| {
                    q.is_empty()
                        || p.name.to_ascii_lowercase().contains(&q)
                        || p.description.to_ascii_lowercase().contains(&q)
                        || p.triggers
                            .iter()
                            .any(|t| t.to_ascii_lowercase().contains(&q))
                })
                .map(|p| {
                    let installed_bin = plugin_host::resolve_plugin_binary(&p.name);
                    json!({
                        "name": p.name,
                        "binary": p.binary,
                        "version": p.version,
                        "format": p.format,
                        "official": p.official,
                        "hooks": p.hooks,
                        "description": p.description,
                        "skill_hint": p.skill_hint,
                        "triggers": p.triggers,
                        "installed": installed_bin.is_some(),
                        "installed_path": installed_bin.map(|b| b.to_string_lossy().into_owned()),
                    })
                })
                .collect();
            Ok(json!({
                "ok": true,
                "registry": idx.registry_url,
                "query": query,
                "count": matches.len(),
                "plugins": matches,
            }))
        }
        "list" | "ls" => {
            let plugins = plugin_host::list_installed_plugins();
            Ok(json!({
                "ok": true,
                "plugins_dir": plugin_host::plugins_root_dir().to_string_lossy(),
                "count": plugins.len(),
                "plugins": plugins,
            }))
        }
        "install" | "add" => {
            let mut target: Option<String> = None;
            let mut save = false;
            let mut dir = PathBuf::from(".");
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--json" => {}
                    "--save" => save = true,
                    "--dir" => {
                        i += 1;
                        dir =
                            PathBuf::from(rest.get(i).ok_or_else(|| anyhow!("--dir needs path"))?);
                        save = true;
                    }
                    s if s.starts_with('-') => bail!("unknown flag '{s}' for plugin install"),
                    s => {
                        if target.is_none() {
                            target = Some(s.to_string());
                        } else {
                            bail!("unexpected argument '{s}'");
                        }
                    }
                }
                i += 1;
            }
            let target = target.ok_or_else(|| {
                anyhow!("usage: potto plugin install <name|path> [--save] [--dir <app>]")
            })?;
            let save_dir = if save { Some(dir.as_path()) } else { None };
            plugin_host::install_plugin(&target, save_dir)
        }
        "remove" | "rm" | "uninstall" => {
            let name = rest
                .iter()
                .find(|a| !a.starts_with('-'))
                .ok_or_else(|| anyhow!("usage: potto plugin remove <name>"))?;
            let removed = plugin_host::remove_plugin(name)?;
            Ok(json!({ "ok": true, "name": name, "removed": removed }))
        }
        "run" => {
            let mut dir = PathBuf::from(".");
            let mut dir_set = false;
            let mut mode = "manual".to_string();
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--json" => {}
                    "--mode" => {
                        i += 1;
                        mode = rest
                            .get(i)
                            .ok_or_else(|| anyhow!("--mode needs value"))?
                            .clone();
                    }
                    "--hook" => {
                        i += 1;
                        let h = rest.get(i).ok_or_else(|| anyhow!("--hook needs value"))?;
                        if h != "precompile" {
                            bail!("unsupported plugin hook '{h}'; currently supported: precompile");
                        }
                    }
                    s if s.starts_with('-') => bail!("unknown flag '{s}' for plugin run"),
                    s if !dir_set => {
                        dir = PathBuf::from(s);
                        dir_set = true;
                    }
                    s => bail!("unexpected argument '{s}'"),
                }
                i += 1;
            }
            let canon = dir.canonicalize()?;
            let manifest = AppManifest::load_for_deps(&canon)?;
            let reports = plugin_host::run_precompile_plugins(&canon, &manifest, &mode)?;
            Ok(json!({
                "ok": true,
                "app_dir": canon.to_string_lossy(),
                "ran": reports.len(),
                "plugins": reports,
            }))
        }
        other => bail!(
            "unknown plugin subcommand '{other}'; expected search, list, install, remove, or run"
        ),
    }
}
