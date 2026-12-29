use crate::cli::verify::spec::{Finding, Severity, VerifyProfile};
use crate::core::deps::{self, PKG_SUBDIR};
use crate::core::import_scan;
use crate::core::manifest::{AppManifest, ClipboardPermission};
use crate::core::pack_graph;
use crate::core::policy::PermissionPolicy;
use crate::core::transpiler::{self, TranspileConfig};
use crate::core::IGNORED_DIRS;
use anyhow::Result;
use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Argument, CallExpression, Expression, ImportDeclarationSpecifier, MemberExpression,
    NewExpression, Statement,
};
use oxc_ast_visit::Visit;
use oxc_parser::Parser;
use oxc_span::SourceType;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

#[derive(Debug, Default)]
pub struct StaticAuditResult {
    pub checks_run: usize,
    pub has_syntax_errors: bool,
    pub findings: Vec<Finding>,
}

/// Runs Layer 1 static proofs over `app_dir` using `potto`'s embedded `oxc_parser`:
/// 1. `syntax.oxc` — TS/TSX/JS/JSX syntax & transpile validity (always Blocker)
/// 2. `csp.no_dynamic_eval` — `eval()`, `new Function()`, string `setTimeout`/`setInterval`
///    (user code: Blocker in standard/strict, Advisory in migrated; `.potto/pkg/`: always Advisory)
/// 3. `permissions.undeclared_api` — `potto.*` / `potto:sys` calls vs `app.toml [permissions]`
///    (Blocker in standard/strict, Advisory in migrated)
/// 4. `deps.unlocked_import` — bare ESM imports missing from `app.toml [deps]` / `potto.lock` / importmap
///    (Blocker in standard/strict, Advisory in migrated)
pub fn run_static_audit(
    app_dir: &Path,
    manifest: &AppManifest,
    profile: VerifyProfile,
) -> Result<StaticAuditResult> {
    let mut out = StaticAuditResult {
        checks_run: 7,
        ..Default::default()
    };
    let policy = PermissionPolicy::from_config(app_dir, &manifest.permissions).ok();

    // 1. Syntax & JSX/TS transpile check via oxc
    let cfg = TranspileConfig::from_manifest(app_dir, manifest);
    let syntax_errors = transpiler::check_app_scripts(app_dir, &cfg)?;
    if !syntax_errors.is_empty() {
        out.has_syntax_errors = true;
        for d in syntax_errors {
            out.findings.push(Finding {
                rule: "syntax.oxc".into(),
                severity: Severity::Blocker,
                layer: "static".into(),
                file: Some(d.file),
                line: Some(d.line),
                col: Some(d.col),
                selector: None,
                viewport: None,
                message: d.message,
                hint: Some("Fix the JS/TS/JSX/TSX syntax error reported by oxc.".into()),
            });
        }
    }

    // Collect user script files (excluding IGNORED_DIRS and [build].raw_dirs)
    let mut script_files = Vec::new();
    collect_user_scripts(app_dir, app_dir, manifest, &mut script_files)?;
    script_files.sort();

    let user_policy_severity = match profile {
        VerifyProfile::Migrated => Severity::Advisory,
        VerifyProfile::Standard | VerifyProfile::Strict => Severity::Blocker,
    };

    // 2 & 3. AST walk on user scripts for CSP dynamic eval, undeclared `potto:sys` API calls,
    //        and broken relative local imports.
    for rel in &script_files {
        let full = app_dir.join(rel);
        let Ok(source) = fs::read_to_string(&full) else {
            continue;
        };
        audit_script_ast(
            app_dir,
            rel,
            &source,
            source_type_for(Path::new(rel)),
            manifest,
            policy.as_ref(),
            user_policy_severity,
            false,
            &mut out.findings,
        );
    }

    // Also inspect entry HTML for missing local `<script src>` / `<link href>` assets & inline scripts
    if !manifest.is_js_entry() {
        let entry_rel = manifest
            .entry
            .trim_start_matches("./")
            .trim_start_matches('/');
        let entry_path = app_dir.join(entry_rel);
        if let Ok(html) = fs::read_to_string(&entry_path) {
            audit_html_local_assets(
                app_dir,
                entry_rel,
                &html,
                user_policy_severity,
                &mut out.findings,
            );
            for (idx, block) in extract_html_scripts(&html).into_iter().enumerate() {
                let label = format!("{entry_rel}#script-{}", idx + 1);
                audit_script_ast(
                    app_dir,
                    &label,
                    &block,
                    SourceType::mjs(),
                    manifest,
                    policy.as_ref(),
                    user_policy_severity,
                    false,
                    &mut out.findings,
                );
            }
        }
    }

    // Scan mirrored `.potto/pkg/` third-party modules ONLY as non-blocking Advisory for dynamic eval
    let pkg_dir = app_dir.join(PKG_SUBDIR);
    if pkg_dir.is_dir() {
        if let Ok(rd) = fs::read_dir(&pkg_dir) {
            for entry in rd.flatten() {
                let path = entry.path();
                if path.is_file() && transpiler::is_script_path(&path) {
                    let rel = format!("{PKG_SUBDIR}/{}", entry.file_name().to_string_lossy());
                    if let Ok(source) = fs::read_to_string(&path) {
                        // Fast pre-filter to avoid parsing giant vendor files that have no eval/Function
                        if source.contains("eval(") || source.contains("Function(") {
                            audit_script_ast(
                                app_dir,
                                &rel,
                                &source,
                                SourceType::mjs(),
                                manifest,
                                policy.as_ref(),
                                Severity::Advisory,
                                true,
                                &mut out.findings,
                            );
                        }
                    }
                }
            }
        }
    }

    // 4. Bare ESM specifier completeness proof (`deps.unlocked_import`) + dynamic asset warnings,
    //    scoped to reachable app files so unreferenced Electron/Node scripts never cause noise.
    let reach_report =
        pack_graph::collect_reachable_files_with_warnings(app_dir, manifest).unwrap_or_default();
    for warn in &reach_report.warnings {
        out.findings.push(Finding {
            rule: "pack.unreferenced_local_asset".into(),
            severity: Severity::Advisory,
            layer: "static".into(),
            file: Some("app.toml".into()),
            line: None,
            col: None,
            selector: None,
            viewport: None,
            message: warn.clone(),
            hint: Some("Add dynamically loaded asset folders to `[build].raw_dirs` or `[build].include` in app.toml.".into()),
        });
    }
    let reachable_files = reach_report.files;
    let import_scan = if !reachable_files.is_empty() {
        import_scan::scan_specific_files(app_dir, &reachable_files, &manifest.build.raw_dirs)?
    } else {
        import_scan::scan_app_imports_excluding(app_dir, &manifest.build.raw_dirs)?
    };
    let lock_imports: BTreeSet<String> = deps::load_lock(app_dir)
        .map(|l| l.imports.keys().cloned().collect())
        .unwrap_or_default();
    let html_importmap_keys = read_html_importmap_keys(app_dir, manifest);

    for spec in import_scan.imports.keys() {
        if spec == "potto:sys" || spec.starts_with("virtual:") || spec.starts_with("~icons/") {
            continue;
        }
        let covered_by_deps = import_scan::match_dep_for_specifier(spec, &manifest.deps).is_some();
        let covered_by_lock = lock_imports.contains(spec);
        let covered_by_map = html_importmap_keys.contains(spec)
            || html_importmap_keys
                .iter()
                .any(|k| k.ends_with('/') && spec.starts_with(k.as_str()));

        if !covered_by_deps && !covered_by_lock && !covered_by_map {
            out.findings.push(Finding {
                rule: "deps.unlocked_import".into(),
                severity: user_policy_severity,
                layer: "static".into(),
                file: Some("app.toml".into()),
                line: None,
                col: None,
                selector: Some(spec.clone()),
                viewport: None,
                message: format!(
                    "Bare ESM import '{spec}' is not declared in app.toml [deps], potto.lock, or an HTML importmap"
                ),
                hint: Some(format!("Run `potto add {spec}` to lock it offline without Node.js.")),
            });
        }
    }

    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn audit_script_ast(
    app_dir: &Path,
    rel_file: &str,
    source: &str,
    source_type: SourceType,
    manifest: &AppManifest,
    policy: Option<&PermissionPolicy>,
    severity: Severity,
    vendor_only_eval: bool,
    findings: &mut Vec<Finding>,
) {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, source_type).parse();
    if !parsed.errors.is_empty() {
        return;
    }

    // Track local aliases imported from `"potto:sys"`, e.g.:
    //   import sys from "potto:sys"         -> root alias "sys"
    //   import * as p from "potto:sys"      -> root alias "p"
    //   import { fs, db as myDb } from "potto:sys" -> ns alias "fs"->"fs", "myDb"->"db"
    let mut root_aliases: BTreeSet<String> = BTreeSet::new();
    root_aliases.insert("potto".to_string());
    let mut ns_aliases: BTreeMap<String, String> = BTreeMap::new();

    if !vendor_only_eval {
        for stmt in &parsed.program.body {
            match stmt {
                Statement::ImportDeclaration(decl) => {
                    let spec = decl.source.value.as_str();
                    let has_plugins = crate::core::plugin_host::has_enabled_plugins(manifest);
                    if !decl.import_kind.is_type() {
                        if is_unsupported_bundler_module(spec, has_plugins) {
                            let (line, col) = line_col(source, decl.span.start as usize);
                            findings.push(Finding {
                                rule: "deps.unsupported_bundler_module".into(),
                                severity: Severity::Blocker,
                                layer: "static".into(),
                                file: Some(rel_file.to_string()),
                                line: Some(line),
                                col: Some(col),
                                selector: Some(spec.to_string()),
                                viewport: None,
                                message: format!(
                                    "Unsupported bundler-only module import '{spec}' cannot execute in potto's zero-Node WebView"
                                ),
                                hint: Some("Use standard ESM/TSX or attach an external precompile plugin under `[plugins]` in app.toml.".into()),
                            });
                        } else if (spec.starts_with("./") || spec.starts_with("../"))
                            && !relative_import_exists(app_dir, rel_file, spec)
                        {
                            let (line, col) = line_col(source, decl.span.start as usize);
                            findings.push(Finding {
                                rule: "static.missing_local_import".into(),
                                severity,
                                layer: "static".into(),
                                file: Some(rel_file.to_string()),
                                line: Some(line),
                                col: Some(col),
                                selector: Some(spec.to_string()),
                                viewport: None,
                                message: format!("Relative import '{spec}' in {rel_file} does not resolve to an existing local file"),
                                hint: Some("Check spelling, file extension, or create the target module before running headless verify.".into()),
                            });
                        }
                    }
                    if spec == "potto:sys" {
                        if let Some(specs) = &decl.specifiers {
                            for spec in specs {
                                match spec {
                                    ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => {
                                        root_aliases.insert(s.local.name.to_string());
                                    }
                                    ImportDeclarationSpecifier::ImportNamespaceSpecifier(s) => {
                                        root_aliases.insert(s.local.name.to_string());
                                    }
                                    ImportDeclarationSpecifier::ImportSpecifier(s) => {
                                        let imported = s.imported.name().to_string();
                                        let local = s.local.name.to_string();
                                        ns_aliases.insert(local, imported);
                                    }
                                }
                            }
                        }
                    }
                }
                Statement::ExportNamedDeclaration(decl) if !decl.export_kind.is_type() => {
                    if let Some(ref src) = decl.source {
                        let spec = src.value.as_str();
                        let has_plugins = crate::core::plugin_host::has_enabled_plugins(manifest);
                        if is_unsupported_bundler_module(spec, has_plugins) {
                            let (line, col) = line_col(source, decl.span.start as usize);
                            findings.push(Finding {
                                rule: "deps.unsupported_bundler_module".into(),
                                severity: Severity::Blocker,
                                layer: "static".into(),
                                file: Some(rel_file.to_string()),
                                line: Some(line),
                                col: Some(col),
                                selector: Some(spec.to_string()),
                                viewport: None,
                                message: format!("Unsupported bundler-only re-export '{spec}' cannot execute in potto's zero-Node WebView"),
                                hint: Some("Replace bundler-only re-exports with standard ESM or an external `[plugins]` precompiler.".into()),
                            });
                        } else if (spec.starts_with("./") || spec.starts_with("../"))
                            && !relative_import_exists(app_dir, rel_file, spec)
                        {
                            let (line, col) = line_col(source, decl.span.start as usize);
                            findings.push(Finding {
                                rule: "static.missing_local_import".into(),
                                severity,
                                layer: "static".into(),
                                file: Some(rel_file.to_string()),
                                line: Some(line),
                                col: Some(col),
                                selector: Some(spec.to_string()),
                                viewport: None,
                                message: format!("Relative re-export '{spec}' in {rel_file} does not resolve to an existing local file"),
                                hint: Some("Fix the broken relative re-export path.".into()),
                            });
                        }
                    }
                }
                Statement::ExportAllDeclaration(decl) if !decl.export_kind.is_type() => {
                    let spec = decl.source.value.as_str();
                    let has_plugins = crate::core::plugin_host::has_enabled_plugins(manifest);
                    if is_unsupported_bundler_module(spec, has_plugins) {
                        let (line, col) = line_col(source, decl.span.start as usize);
                        findings.push(Finding {
                            rule: "deps.unsupported_bundler_module".into(),
                            severity: Severity::Blocker,
                            layer: "static".into(),
                            file: Some(rel_file.to_string()),
                            line: Some(line),
                            col: Some(col),
                            selector: Some(spec.to_string()),
                            viewport: None,
                            message: format!("Unsupported bundler-only re-export '{spec}' cannot execute in potto's zero-Node WebView"),
                            hint: Some("Replace bundler-only re-exports with standard ESM or an external `[plugins]` precompiler.".into()),
                        });
                    }
                }
                _ => {}
            }
        }
    }

    let has_umd_module_guard = source.contains("typeof module");
    let mut visitor = StaticAstVisitor {
        rel_file,
        source,
        manifest,
        policy,
        severity,
        vendor_only_eval,
        has_umd_module_guard,
        reported_cjs: false,
        root_aliases,
        ns_aliases,
        reported_vendor_eval: false,
        findings,
    };
    visitor.visit_program(&parsed.program);
}

struct StaticAstVisitor<'s> {
    rel_file: &'s str,
    source: &'s str,
    manifest: &'s AppManifest,
    policy: Option<&'s PermissionPolicy>,
    severity: Severity,
    vendor_only_eval: bool,
    has_umd_module_guard: bool,
    reported_cjs: bool,
    root_aliases: BTreeSet<String>,
    ns_aliases: BTreeMap<String, String>,
    reported_vendor_eval: bool,
    findings: &'s mut Vec<Finding>,
}

impl<'s> StaticAstVisitor<'s> {
    fn push_eval_finding(&mut self, offset: usize, construct: &str) {
        if self.vendor_only_eval {
            if self.reported_vendor_eval {
                return;
            }
            self.reported_vendor_eval = true;
        }
        let (line, col) = line_col(self.source, offset);
        let hint = if self.vendor_only_eval {
            "Third-party package contains dynamic eval/Function (Advisory only; safe unless that branch runs under strict Web CSP)."
        } else {
            "Strict CSP in `potto pack --target web` blocks eval/new Function(). Replace with a pure parser or exempt via [[allow]] in potto.verify.toml if intentionally unused."
        };
        self.findings.push(Finding {
            rule: "csp.no_dynamic_eval".into(),
            severity: self.severity,
            layer: "static".into(),
            file: Some(self.rel_file.to_string()),
            line: Some(line),
            col: Some(col),
            selector: None,
            viewport: None,
            message: format!("Dynamic code execution `{construct}` detected"),
            hint: Some(hint.into()),
        });
    }

    fn check_potto_api_call(
        &mut self,
        ns: &str,
        method: &str,
        first_str_arg: Option<&str>,
        offset: usize,
    ) {
        let p = &self.manifest.permissions;
        // Static literal validation against PermissionPolicy for exec binaries & net hosts
        if let (Some(pol), Some(lit)) = (self.policy, first_str_arg) {
            if ns == "sidecar"
                && matches!(
                    method,
                    "start" | "stop" | "call" | "send" | "fetch" | "status"
                )
                && !self.manifest.sidecars.contains_key(lit)
            {
                let (line, col) = line_col(self.source, offset);
                self.findings.push(Finding {
                    rule: "permissions.undeclared_api".into(),
                    severity: self.severity,
                    layer: "static".into(),
                    file: Some(self.rel_file.to_string()),
                    line: Some(line),
                    col: Some(col),
                    selector: Some(format!("potto.sidecar.{method}({lit})")),
                    viewport: None,
                    message: format!(
                        "Calls `potto.sidecar.{method}('{lit}')` but `[sidecars.{lit}]` is not declared in app.toml"
                    ),
                    hint: Some(format!(
                        "Declare `[sidecars.{lit}]` with its platform binary paths in app.toml."
                    )),
                });
                return;
            }
            if ns == "exec" && matches!(method, "run" | "which" | "spawn") {
                if let Err(err) = pol.check_exec(lit) {
                    let (line, col) = line_col(self.source, offset);
                    self.findings.push(Finding {
                        rule: "permissions.undeclared_api".into(),
                        severity: self.severity,
                        layer: "static".into(),
                        file: Some(self.rel_file.to_string()),
                        line: Some(line),
                        col: Some(col),
                        selector: Some(format!("potto.exec.{method}({lit})")),
                        viewport: None,
                        message: format!(
                            "Static `potto.exec.{method}('{lit}')` violates [permissions].exec policy: {err}"
                        ),
                        hint: Some("Add the bare binary name to `[permissions].exec` in app.toml (shells are always blocked).".into()),
                    });
                    return;
                }
            }
            if ((ns == "net" && matches!(method, "fetch" | "fetchStream"))
                || (ns == "app" && method == "checkUpdate"))
                && (lit.starts_with("http://") || lit.starts_with("https://"))
            {
                if let Ok(parsed_url) = url::Url::parse(lit) {
                    if let Some(host) = parsed_url.host_str() {
                        if let Err(err) = pol.check_net_host(host) {
                            let (line, col) = line_col(self.source, offset);
                            self.findings.push(Finding {
                                rule: "permissions.undeclared_api".into(),
                                severity: self.severity,
                                layer: "static".into(),
                                file: Some(self.rel_file.to_string()),
                                line: Some(line),
                                col: Some(col),
                                selector: Some(format!("potto.{ns}.{method}({host})")),
                                viewport: None,
                                message: format!(
                                    "Static URL host '{host}' in `potto.{ns}.{method}()` is not granted in [permissions].net: {err}"
                                ),
                                hint: Some(format!("Add \"{host}\" (or matching wildcard) to `[permissions].net` in app.toml.")),
                            });
                            return;
                        }
                    }
                }
            }
        }
        let missing: Option<(&str, &str)> = match (ns, method) {
            ("fs", "readText" | "readBytes" | "list" | "glob" | "stat" | "exists" | "url" | "watch")
                if p.fs_read.is_empty() && !p.app_data =>
            {
                Some(("fs_read", "Add allowed read paths (e.g. `fs_read = [\"./data\"]` or `app_data = true`) to [permissions] in app.toml."))
            }
            ("pty", "spawn" | "write" | "resize" | "kill" | "list") if !p.pty.is_enabled() => {
                Some(("pty", "Enable `pty = true` (or `pty = [\"zsh\"]`) under [permissions] in app.toml."))
            }
            ("sidecar", "start" | "stop" | "call" | "send" | "fetch" | "status")
                if self.manifest.sidecars.is_empty() =>
            {
                Some(("sidecars", "Declare sidecar binaries under `[sidecars.<name>]` in app.toml."))
            }
            ("fs", "writeText" | "writeBytes" | "mkdir" | "rename" | "trash" | "remove")
                if p.fs_write.is_empty() && !p.app_data =>
            {
                Some(("fs_write", "Add allowed write paths (e.g. `fs_write = [\"./data\"]` or `app_data = true`) to [permissions] in app.toml."))
            }
            ("db", "exec" | "query" | "queryOne") if !p.db => {
                Some(("db", "Set `db = true` under [permissions] in app.toml."))
            }
            ("db", "queryExternal") if !p.db || (p.fs_read.is_empty() && !p.app_data) => {
                Some(("db + fs_read", "Set `db = true` and `fs_read = [...]` under [permissions] in app.toml."))
            }
            ("exec", "run" | "which" | "spawn" | "write" | "closeStdin" | "kill") if p.exec.is_empty() => {
                Some(("exec", "Declare allowed executable basenames in `exec = [...]` under [permissions] in app.toml."))
            }
            ("net", "fetch" | "fetchStream") if p.net.is_empty() => {
                Some(("net", "Declare allowed hosts/URLs in `net = [...]` under [permissions] in app.toml."))
            }
            ("app", "checkUpdate") if p.net.is_empty() => {
                Some(("net", "Declare update manifest host in `net = [...]` under [permissions] in app.toml."))
            }
            ("clipboard", "readText")
                if !matches!(p.clipboard, ClipboardPermission::Read | ClipboardPermission::ReadWrite) =>
            {
                Some(("clipboard = \"read\"|\"readwrite\"", "Enable clipboard read under [permissions] in app.toml."))
            }
            ("clipboard", "writeText")
                if !matches!(p.clipboard, ClipboardPermission::Write | ClipboardPermission::ReadWrite) =>
            {
                Some(("clipboard = \"write\"|\"readwrite\"", "Enable clipboard write under [permissions] in app.toml."))
            }
            ("events", "emit" | "on") if !p.events => {
                Some(("events", "Set `events = true` under [permissions] in app.toml."))
            }
            ("notify", "send") if !p.notify => {
                Some(("notify", "Set `notify = true` under [permissions] in app.toml."))
            }
            ("shortcut", "register") if !p.shortcut => {
                Some(("shortcut", "Set `shortcut = true` under [permissions] in app.toml."))
            }
            ("fs", "homeDir" | "dataDir")
                if self
                    .policy
                    .is_some_and(|policy| policy.check_paths_visible().is_err()) =>
            {
                Some(("fs_read", "Add a file, exec or pty permission to [permissions] in app.toml; without one, the app does not get to see directories of this machine."))
            }
            _ => None,
        };

        if let Some((perm_key, hint)) = missing {
            let (line, col) = line_col(self.source, offset);
            self.findings.push(Finding {
                rule: "permissions.undeclared_api".into(),
                severity: self.severity,
                layer: "static".into(),
                file: Some(self.rel_file.to_string()),
                line: Some(line),
                col: Some(col),
                selector: Some(format!("potto.{ns}.{method}")),
                viewport: None,
                message: format!(
                    "Calls `potto.{ns}.{method}()` but `[permissions].{perm_key}` is not granted in app.toml"
                ),
                hint: Some(hint.into()),
            });
        }
    }
}

impl<'a, 's> Visit<'a> for StaticAstVisitor<'s> {
    fn visit_static_member_expression(&mut self, expr: &oxc_ast::ast::StaticMemberExpression<'a>) {
        if !self.vendor_only_eval && !self.has_umd_module_guard && !self.reported_cjs {
            if let Expression::Identifier(obj) = &expr.object {
                if obj.name.as_str() == "module" && expr.property.name.as_str() == "exports" {
                    self.reported_cjs = true;
                    let (line, col) = line_col(self.source, expr.span.start as usize);
                    self.findings.push(Finding {
                        rule: "esm.commonjs_syntax".into(),
                        severity: self.severity,
                        layer: "static".into(),
                        file: Some(self.rel_file.to_string()),
                        line: Some(line),
                        col: Some(col),
                        selector: Some("module.exports".into()),
                        viewport: None,
                        message: "Unguarded CommonJS `module.exports` detected in browser ESM script".into(),
                        hint: Some("Convert to standard ES `export default` / `export { ... }` (or guard UMD wrappers with `typeof module !== \"undefined\"`).".into()),
                    });
                }
            }
        }
        oxc_ast_visit::walk::walk_static_member_expression(self, expr);
    }

    fn visit_new_expression(&mut self, expr: &NewExpression<'a>) {
        if let Expression::Identifier(id) = &expr.callee {
            if id.name.as_str() == "Function" {
                self.push_eval_finding(expr.span.start as usize, "new Function(...)");
            }
        } else if let Some(MemberExpression::StaticMemberExpression(mem)) =
            expr.callee.as_member_expression()
        {
            if mem.property.name.as_str() == "Function" {
                if let Expression::Identifier(obj) = &mem.object {
                    if matches!(obj.name.as_str(), "window" | "globalThis" | "self") {
                        self.push_eval_finding(
                            expr.span.start as usize,
                            &format!("new {}.Function(...)", obj.name),
                        );
                    }
                }
            }
        }
        oxc_ast_visit::walk::walk_new_expression(self, expr);
    }

    fn visit_call_expression(&mut self, expr: &CallExpression<'a>) {
        match &expr.callee {
            Expression::Identifier(id) => {
                let name = id.name.as_str();
                if name == "eval" {
                    self.push_eval_finding(expr.span.start as usize, "eval(...)");
                } else if name == "Function" {
                    self.push_eval_finding(expr.span.start as usize, "Function(...)");
                } else if matches!(name, "setTimeout" | "setInterval") {
                    if let Some(Argument::StringLiteral(_)) = expr.arguments.first() {
                        self.push_eval_finding(
                            expr.span.start as usize,
                            &format!("{name}(\"...\")"),
                        );
                    }
                }
            }
            _ => {
                if let Some(MemberExpression::StaticMemberExpression(mem)) =
                    expr.callee.as_member_expression()
                {
                    let method = mem.property.name.as_str();
                    if method == "eval" {
                        if let Expression::Identifier(obj) = &mem.object {
                            if matches!(obj.name.as_str(), "window" | "globalThis" | "self") {
                                self.push_eval_finding(
                                    expr.span.start as usize,
                                    &format!("{}.eval(...)", obj.name),
                                );
                            }
                        }
                    }

                    if !self.vendor_only_eval {
                        let first_str = expr.arguments.first().and_then(|arg| match arg {
                            Argument::StringLiteral(s) => Some(s.value.as_str()),
                            _ => None,
                        });
                        // Case A: `fs.writeText(...)` via `import { fs } from "potto:sys"`
                        if let Expression::Identifier(obj) = &mem.object {
                            if let Some(ns) = self.ns_aliases.get(obj.name.as_str()).cloned() {
                                self.check_potto_api_call(
                                    &ns,
                                    method,
                                    first_str,
                                    expr.span.start as usize,
                                );
                            }
                        }
                        // Case B: `potto.fs.writeText(...)` or `window.potto.fs.writeText(...)`
                        if let Some(MemberExpression::StaticMemberExpression(inner)) =
                            mem.object.as_member_expression()
                        {
                            let ns = inner.property.name.as_str();
                            let is_potto_root = match &inner.object {
                                Expression::Identifier(root_id) => {
                                    self.root_aliases.contains(root_id.name.as_str())
                                }
                                _ => inner
                                    .object
                                    .as_member_expression()
                                    .and_then(|m| match m {
                                        MemberExpression::StaticMemberExpression(w) => {
                                            Some(w.property.name.as_str() == "potto")
                                        }
                                        _ => None,
                                    })
                                    .unwrap_or(false),
                            };
                            if is_potto_root {
                                self.check_potto_api_call(
                                    ns,
                                    method,
                                    first_str,
                                    expr.span.start as usize,
                                );
                            }
                        }
                    }
                }
            }
        }
        oxc_ast_visit::walk::walk_call_expression(self, expr);
    }
}

fn collect_user_scripts(
    root: &Path,
    dir: &Path,
    manifest: &AppManifest,
    out: &mut Vec<String>,
) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if let Ok(rel) = path.strip_prefix(root) {
            if manifest.is_raw_path(rel) || manifest.is_sidecar_path(rel) {
                continue;
            }
        }
        if path.is_dir() {
            if IGNORED_DIRS.contains(&name_str.as_ref()) {
                continue;
            }
            collect_user_scripts(root, &path, manifest, out)?;
        } else if path.is_file() && transpiler::is_script_path(&path) {
            if name_str.starts_with("._")
                || name_str.contains(".test.")
                || name_str.contains(".spec.")
                || name_str.contains(".stories.")
                || name_str.ends_with(".d.ts")
            {
                continue;
            }
            if let Ok(rel) = path.strip_prefix(root) {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    Ok(())
}

fn extract_html_scripts(html: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let lower = html.to_ascii_lowercase();
    let mut pos = 0usize;
    while let Some(rel) = lower[pos..].find("<script") {
        let start = pos + rel;
        let Some(open_rel) = lower[start..].find('>') else {
            break;
        };
        let open_end = start + open_rel + 1;
        let open_tag = &lower[start..open_end];
        let Some(close_rel) = lower[open_end..].find("</script>") else {
            break;
        };
        let close_start = open_end + close_rel;
        if !open_tag.contains("src=")
            && !open_tag.contains("importmap")
            && !open_tag.contains("application/json")
            && !open_tag.contains("application/ld+json")
        {
            let body = html[open_end..close_start].trim();
            if !body.is_empty() {
                blocks.push(body.to_string());
            }
        }
        pos = close_start + "</script>".len();
    }
    blocks
}

fn read_html_importmap_keys(app_dir: &Path, manifest: &AppManifest) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    if manifest.is_js_entry() {
        return keys;
    }
    let entry_rel = manifest
        .entry
        .trim_start_matches("./")
        .trim_start_matches('/');
    let Ok(html) = fs::read_to_string(app_dir.join(entry_rel)) else {
        return keys;
    };
    let lower = html.to_ascii_lowercase();
    let mut pos = 0usize;
    while let Some(rel) = lower[pos..].find("<script") {
        let start = pos + rel;
        let Some(open_rel) = lower[start..].find('>') else {
            break;
        };
        let open_end = start + open_rel + 1;
        let open_tag = &lower[start..open_end];
        let Some(close_rel) = lower[open_end..].find("</script>") else {
            break;
        };
        let close_start = open_end + close_rel;
        if open_tag.contains("importmap") {
            if let Ok(val) =
                serde_json::from_str::<serde_json::Value>(html[open_end..close_start].trim())
            {
                if let Some(map) = val.get("imports").and_then(|v| v.as_object()) {
                    for k in map.keys() {
                        keys.insert(k.clone());
                    }
                }
            }
        }
        pos = close_start + "</script>".len();
    }
    keys
}

fn relative_import_exists(app_dir: &Path, importer_rel: &str, spec: &str) -> bool {
    let clean = spec.split(['?', '#']).next().unwrap_or(spec);
    if clean.is_empty() {
        return true;
    }
    let importer_file = importer_rel.split('#').next().unwrap_or(importer_rel);
    let base_dir = Path::new(importer_file)
        .parent()
        .map(|p| app_dir.join(p))
        .unwrap_or_else(|| app_dir.to_path_buf());
    let candidate = base_dir.join(clean);
    if candidate.is_file() {
        return true;
    }
    // NodeNext `.js`/`.jsx`/`.mjs` -> `.ts`/`.tsx`/`.mts` fallback
    if let Some(ext) = candidate.extension().and_then(|e| e.to_str()) {
        let mapped: &[&str] = match ext {
            "js" => &["ts", "tsx", "jsx"],
            "jsx" => &["tsx"],
            "mjs" => &["mts", "ts"],
            _ => &[],
        };
        for m in mapped {
            if candidate.with_extension(m).is_file() {
                return true;
            }
        }
    }
    for ext in ["ts", "tsx", "mts", "js", "jsx", "mjs", "css", "json"] {
        let mut os = candidate.as_os_str().to_os_string();
        os.push(".");
        os.push(ext);
        if Path::new(&os).is_file() {
            return true;
        }
    }
    if candidate.is_dir() {
        for idx in [
            "index.ts",
            "index.tsx",
            "index.js",
            "index.jsx",
            "index.mjs",
        ] {
            if candidate.join(idx).is_file() {
                return true;
            }
        }
    }
    false
}

fn audit_html_local_assets(
    app_dir: &Path,
    entry_rel: &str,
    html: &str,
    severity: Severity,
    findings: &mut Vec<Finding>,
) {
    let lower = html.to_ascii_lowercase();
    let entry_dir = Path::new(entry_rel)
        .parent()
        .map(|p| app_dir.join(p))
        .unwrap_or_else(|| app_dir.to_path_buf());
    let mut pos = 0usize;
    while let Some(rel_lt) = lower[pos..].find('<') {
        let start = pos + rel_lt;
        let Some(end_rel) = lower[start..].find('>') else {
            break;
        };
        let end = start + end_rel + 1;
        let tag_lower = &lower[start..end];
        let tag_raw = &html[start..end];
        pos = end;

        let is_script = tag_lower.starts_with("<script");
        let is_stylesheet = tag_lower.starts_with("<link") && tag_lower.contains("stylesheet");
        if !is_script && !is_stylesheet {
            continue;
        }
        let attr_name = if is_script { "src" } else { "href" };
        let Some(raw_val) = extract_html_attr(tag_raw, attr_name) else {
            continue;
        };
        let clean = raw_val.trim().split(['?', '#']).next().unwrap_or("");
        if clean.is_empty()
            || clean.starts_with("http://")
            || clean.starts_with("https://")
            || clean.starts_with("//")
            || clean.starts_with("data:")
            || clean.starts_with("blob:")
            || clean.starts_with("potto:")
            || clean.starts_with("/__pkg__/")
            || clean.starts_with("/__potto__/")
        {
            continue;
        }
        let target = if let Some(stripped) = clean.strip_prefix('/') {
            app_dir.join(stripped)
        } else {
            entry_dir.join(clean.trim_start_matches("./"))
        };
        let exists = target.is_file()
            || (is_script
                && target.extension().and_then(|e| e.to_str()) == Some("js")
                && (target.with_extension("ts").is_file()
                    || target.with_extension("tsx").is_file()));
        if !exists {
            let (line, col) = line_col(html, start);
            findings.push(Finding {
                rule: "static.missing_html_asset".into(),
                severity,
                layer: "static".into(),
                file: Some(entry_rel.to_string()),
                line: Some(line),
                col: Some(col),
                selector: Some(raw_val.to_string()),
                viewport: None,
                message: format!(
                    "Entry HTML references missing local {} '{}'",
                    if is_script { "script" } else { "stylesheet" },
                    raw_val
                ),
                hint: Some(
                    "Ensure the referenced file exists at that path relative to index.html.".into(),
                ),
            });
        }
    }
}

fn extract_html_attr<'a>(tag: &'a str, attr: &str) -> Option<&'a str> {
    let lower = tag.to_ascii_lowercase();
    for quote in ['"', '\''] {
        let needle = format!("{attr}={quote}");
        if let Some(idx) = lower.find(&needle) {
            let val_start = idx + needle.len();
            if let Some(end_rel) = tag[val_start..].find(quote) {
                return Some(&tag[val_start..val_start + end_rel]);
            }
        }
    }
    None
}

fn is_unsupported_bundler_module(spec: &str, vue_plugin_enabled: bool) -> bool {
    spec.starts_with("virtual:")
        || spec.starts_with("~icons/")
        || (!vue_plugin_enabled && spec.to_ascii_lowercase().ends_with(".vue"))
}

fn source_type_for(path: &Path) -> SourceType {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "ts" | "mts" => SourceType::ts(),
        "tsx" => SourceType::tsx(),
        "jsx" => SourceType::jsx(),
        _ => SourceType::mjs(),
    }
}

fn line_col(source: &str, offset: usize) -> (usize, usize) {
    let clamped = offset.min(source.len());
    let mut line = 1usize;
    let mut col = 1usize;
    for b in source.as_bytes()[..clamped].iter() {
        if *b == b'\n' {
            line += 1;
            col = 1;
        } else {
            col += 1;
        }
    }
    (line, col)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_app(label: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("potto-static-audit-{label}-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn catches_dynamic_eval_and_undeclared_permissions_in_standard_but_advisory_in_migrated() {
        let dir = temp_app("csp-perm");
        fs::write(
            dir.join("app.toml"),
            "id = \"dev.potto.t\"\nname = \"T\"\nentry = \"index.html\"\n",
        )
        .unwrap();
        fs::write(
            dir.join("index.html"),
            "<script type=\"module\" src=\"./main.js\"></script>",
        )
        .unwrap();
        fs::write(
            dir.join("main.js"),
            r#"
import { fs } from "potto:sys";
const fn = new Function("return 42");
await fs.writeText("./out.txt", String(fn()));
"#,
        )
        .unwrap();
        let manifest = AppManifest::load_from_dir(&dir).unwrap();

        let std_res = run_static_audit(&dir, &manifest, VerifyProfile::Standard).unwrap();
        assert!(std_res
            .findings
            .iter()
            .any(|f| f.rule == "csp.no_dynamic_eval" && f.severity == Severity::Blocker));
        assert!(std_res
            .findings
            .iter()
            .any(|f| f.rule == "permissions.undeclared_api" && f.severity == Severity::Blocker));

        let mig_res = run_static_audit(&dir, &manifest, VerifyProfile::Migrated).unwrap();
        assert!(mig_res
            .findings
            .iter()
            .all(|f| f.severity == Severity::Advisory));

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn third_party_pkg_eval_is_always_advisory_never_blocker() {
        let dir = temp_app("vendor-eval");
        fs::write(
            dir.join("app.toml"),
            "id = \"dev.potto.v\"\nname = \"V\"\nentry = \"index.html\"\n",
        )
        .unwrap();
        fs::write(dir.join("index.html"), "<h1>ok</h1>").unwrap();
        fs::create_dir_all(dir.join(".potto/pkg")).unwrap();
        fs::write(
            dir.join(".potto/pkg/ajv-1.mjs"),
            "export const g = new Function('return this')();\n",
        )
        .unwrap();

        let manifest = AppManifest::load_from_dir(&dir).unwrap();
        let res = run_static_audit(&dir, &manifest, VerifyProfile::Strict).unwrap();
        assert_eq!(res.findings.len(), 1);
        assert_eq!(res.findings[0].rule, "csp.no_dynamic_eval");
        assert_eq!(res.findings[0].severity, Severity::Advisory);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn flags_vue_sfc_and_virtual_modules_as_blocker_even_in_migrated_profile() {
        let dir = temp_app("vue-virtual");
        fs::write(
            dir.join("app.toml"),
            "id = \"dev.potto.vv\"\nname = \"VV\"\nentry = \"index.html\"\n",
        )
        .unwrap();
        fs::write(
            dir.join("index.html"),
            "<script type=\"module\" src=\"./main.ts\"></script>",
        )
        .unwrap();
        fs::write(
            dir.join("main.ts"),
            "import 'virtual:uno.css';\nimport App from './App.vue';\nconsole.log(App);\n",
        )
        .unwrap();

        let manifest = AppManifest::load_from_dir(&dir).unwrap();
        let res = run_static_audit(&dir, &manifest, VerifyProfile::Migrated).unwrap();
        let blockers: Vec<&Finding> = res
            .findings
            .iter()
            .filter(|f| {
                f.rule == "deps.unsupported_bundler_module" && f.severity == Severity::Blocker
            })
            .collect();
        assert_eq!(
            blockers.len(),
            2,
            "expected 2 blockers, got: {:?}",
            res.findings
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn ignores_domain_function_constructors_detects_cjs_and_scopes_unlocked_imports_to_reachable() {
        let dir = temp_app("v07-static");
        fs::create_dir_all(dir.join("src/main")).unwrap();
        fs::write(
            dir.join("app.toml"),
            "id = \"dev.potto.s7\"\nname = \"S7\"\nentry = \"index.html\"\n",
        )
        .unwrap();
        fs::write(
            dir.join("index.html"),
            "<script type=\"module\" src=\"./src/app.js\"></script>",
        )
        .unwrap();
        fs::write(
            dir.join("src/app.js"),
            "const onnx = { Function: class {} };\nconst fnObj = new onnx.Function();\nmodule.exports = fnObj;\n",
        )
        .unwrap();
        // Unreachable Electron main file importing an undeclared package must NOT trigger deps.unlocked_import
        fs::write(
            dir.join("src/main/electron-only.js"),
            "import updater from 'electron-updater';\nconsole.log(updater);\n",
        )
        .unwrap();

        let manifest = AppManifest::load_from_dir(&dir).unwrap();
        let res = run_static_audit(&dir, &manifest, VerifyProfile::Standard).unwrap();
        assert!(
            !res.findings.iter().any(|f| f.rule == "csp.no_dynamic_eval"),
            "new onnx.Function() must not trigger csp.no_dynamic_eval: {:?}",
            res.findings
        );
        assert!(
            res.findings
                .iter()
                .any(|f| f.rule == "esm.commonjs_syntax" && f.severity == Severity::Blocker),
            "expected esm.commonjs_syntax finding: {:?}",
            res.findings
        );
        assert!(
            !res.findings
                .iter()
                .any(|f| f.rule == "deps.unlocked_import"),
            "unreachable file must not trigger deps.unlocked_import: {:?}",
            res.findings
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn catches_missing_relative_imports_and_missing_html_assets_while_allowing_valid_resolutions() {
        let dir = temp_app("missing-local");
        fs::create_dir_all(dir.join("src/utils")).unwrap();
        fs::write(
            dir.join("app.toml"),
            "id = \"dev.potto.ml\"\nname = \"ML\"\nentry = \"index.html\"\n",
        )
        .unwrap();
        fs::write(
            dir.join("index.html"),
            r#"<!doctype html><html><head>
<link rel="stylesheet" href="./styles.css">
<link rel="stylesheet" href="./missing.css">
<link rel="stylesheet" href="https://cdn.example.com/ext.css">
</head><body>
<script type="module" src="./src/main.ts"></script>
<script type="module" src="./src/nope.js"></script>
</body></html>"#,
        )
        .unwrap();
        fs::write(dir.join("styles.css"), "body{}").unwrap();
        fs::write(dir.join("src/utils/index.ts"), "export const ok = 1;\n").unwrap();
        fs::write(dir.join("src/helper.ts"), "export const h = 2;\n").unwrap();
        fs::write(
            dir.join("src/main.ts"),
            r#"
import { ok } from "./utils";
import { h } from "./helper.js";
import type { Ghost } from "./does-not-exist-type";
import { bad } from "./missing-mod";
export { x } from "./ghost-reexport";
console.log(ok, h, bad);
"#,
        )
        .unwrap();

        let manifest = AppManifest::load_from_dir(&dir).unwrap();
        let res = run_static_audit(&dir, &manifest, VerifyProfile::Standard).unwrap();
        let missing_imports: Vec<&str> = res
            .findings
            .iter()
            .filter(|f| f.rule == "static.missing_local_import")
            .filter_map(|f| f.selector.as_deref())
            .collect();
        assert_eq!(missing_imports, vec!["./missing-mod", "./ghost-reexport"]);

        let missing_html: Vec<&str> = res
            .findings
            .iter()
            .filter(|f| f.rule == "static.missing_html_asset")
            .filter_map(|f| f.selector.as_deref())
            .collect();
        assert_eq!(missing_html, vec!["./missing.css", "./src/nope.js"]);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn enforces_static_literal_exec_programs_and_net_host_policies() {
        let dir = temp_app("static-exec-net");
        fs::write(
            dir.join("app.toml"),
            r#"
id = "dev.potto.en"
name = "EN"
entry = "index.html"
[permissions]
exec = ["git"]
net = ["api.github.com", "*.trusted.dev"]
app_data = true
db = true
clipboard = "read"
events = true
"#,
        )
        .unwrap();
        fs::write(
            dir.join("index.html"),
            "<script type=\"module\" src=\"./main.ts\"></script>",
        )
        .unwrap();
        fs::write(
            dir.join("main.ts"),
            r#"
import { exec, net, fs, db, clipboard, events, app } from "potto:sys";
await exec.run("git", ["--version"]);
await exec.run("ffmpeg", ["-version"]);
await exec.spawn("sh", ["-c", "ls"]);
await net.fetch("https://api.github.com/zen");
await net.fetch("https://sub.trusted.dev/ok");
await net.fetch("https://evil.attacker.io/leak");
await app.checkUpdate("https://unlisted.updates.io/latest.json");
await fs.readText("$DATA/cfg.json");
await fs.writeText("$DATA/cfg.json", "{}");
await db.query("SELECT 1");
await clipboard.readText();
await clipboard.writeText("denied");
await events.emit("ping", {});
"#,
        )
        .unwrap();

        let manifest = AppManifest::load_from_dir(&dir).unwrap();
        let res = run_static_audit(&dir, &manifest, VerifyProfile::Standard).unwrap();
        let perm_sels: Vec<&str> = res
            .findings
            .iter()
            .filter(|f| f.rule == "permissions.undeclared_api")
            .filter_map(|f| f.selector.as_deref())
            .collect();
        assert!(
            perm_sels.contains(&"potto.exec.run(ffmpeg)"),
            "got: {perm_sels:?}"
        );
        assert!(
            perm_sels.contains(&"potto.exec.spawn(sh)"),
            "got: {perm_sels:?}"
        );
        assert!(
            perm_sels.contains(&"potto.net.fetch(evil.attacker.io)"),
            "got: {perm_sels:?}"
        );
        assert!(
            perm_sels.contains(&"potto.app.checkUpdate(unlisted.updates.io)"),
            "got: {perm_sels:?}"
        );
        assert!(
            perm_sels.contains(&"potto.clipboard.writeText"),
            "got: {perm_sels:?}"
        );
        // Allowed calls must NOT be flagged
        assert!(!perm_sels.iter().any(|s| s.contains("git")
            || s.contains("github")
            || s.contains("trusted")
            || s.contains("fs.")
            || s.contains("db.")
            || s.contains("readText")
            || s.contains("events")));

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn notifications_shortcuts_and_local_paths_need_a_permission() {
        let dir = temp_app("static-notify");
        fs::write(
            dir.join("index.html"),
            "<script type=\"module\" src=\"./main.ts\"></script>",
        )
        .unwrap();
        fs::write(
            dir.join("main.ts"),
            r#"
import { fs, notify, shortcut } from "potto:sys";
await notify.send({ title: "Done" });
await shortcut.register("CmdOrCtrl+Shift+K", () => {});
await shortcut.unregister("CmdOrCtrl+Shift+K");
await fs.homeDir();
"#,
        )
        .unwrap();
        let undeclared = |permissions: &str| -> Vec<String> {
            let manifest: AppManifest = toml::from_str(&format!(
                "id = \"dev.potto.sn\"\nname = \"SN\"\nentry = \"index.html\"\n[permissions]\n{permissions}"
            ))
            .unwrap();
            run_static_audit(&dir, &manifest, VerifyProfile::Standard)
                .unwrap()
                .findings
                .into_iter()
                .filter(|f| f.rule == "permissions.undeclared_api")
                .filter_map(|f| f.selector)
                .collect()
        };
        assert_eq!(
            undeclared(""),
            [
                "potto.notify.send",
                "potto.shortcut.register",
                "potto.fs.homeDir"
            ]
        );
        assert!(undeclared("notify = true\nshortcut = true\napp_data = true").is_empty());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn detects_eval_variants_in_inline_html_and_aliased_potto_sys_imports() {
        let dir = temp_app("alias-inline");
        fs::write(
            dir.join("app.toml"),
            "id = \"dev.potto.ai\"\nname = \"AI\"\nentry = \"index.html\"\n",
        )
        .unwrap();
        fs::write(
            dir.join("index.html"),
            r#"<script type="module">
import * as sys from "potto:sys";
import { db as myDb } from "potto:sys";
setTimeout("alert(1)", 10);
setTimeout(() => {}, 10);
window.eval("1+1");
await myDb.exec("SELECT 1");
await sys.events.emit("x", {});
</script>"#,
        )
        .unwrap();

        let manifest = AppManifest::load_from_dir(&dir).unwrap();
        let res = run_static_audit(&dir, &manifest, VerifyProfile::Standard).unwrap();
        assert_eq!(
            res.findings
                .iter()
                .filter(|f| f.rule == "csp.no_dynamic_eval")
                .count(),
            2
        );
        assert_eq!(
            res.findings
                .iter()
                .filter(|f| f.rule == "permissions.undeclared_api")
                .count(),
            2
        );

        let _ = fs::remove_dir_all(dir);
    }
}
