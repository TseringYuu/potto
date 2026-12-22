use super::export_name_str;
use oxc_allocator::Allocator;
use oxc_ast::ast::{
    BindingPattern, Declaration, ExportDefaultDeclarationKind, Expression,
    ImportDeclarationSpecifier, LogicalOperator, Statement, StaticMemberExpression,
};
use oxc_ast_visit::Visit;
use oxc_parser::Parser;
use oxc_span::SourceType;
use std::collections::{BTreeSet, HashMap, HashSet};

#[derive(Default)]
struct ModExports {
    named: HashSet<String>,
    star_targets: Vec<String>,
    has_default: bool,
    default_reexport_from: Option<String>,
    default_local_ident: Option<String>,
    default_cjs_ns_ident: Option<String>,
}

impl DefaultExportLookup for ModExports {
    fn has_def(&self) -> bool {
        self.has_default
    }
    fn def_reexport_target(&self) -> Option<&str> {
        self.default_reexport_from.as_deref()
    }
}

/// Generic CJS-to-ESM named export bridge across mirrored `/__pkg__/*.mjs` modules.
/// Detects any `import { X } from "/__pkg__/target.mjs"` where `target.mjs` (and its
/// `export *` chain) omits static export `X` due to dynamic CJS `Object.keys().forEach(...)`
/// re-exports while still exporting `default`, and synthesizes non-colliding named exports
/// from the full CJS namespace `G` (before `G.default ?? G` unwraps function defaults).
pub fn patch_missing_cjs_named_exports(
    js_modules: &mut HashMap<String, String>,
    extra_demanded: &HashMap<String, BTreeSet<String>>,
) -> usize {
    let mut info: HashMap<String, ModExports> = HashMap::new();
    let mut demanded: HashMap<String, BTreeSet<String>> = extra_demanded.clone();

    for (fname, src) in js_modules.iter() {
        let allocator = Allocator::default();
        let parsed = Parser::new(&allocator, src, SourceType::mjs()).parse();
        let mut me = ModExports::default();
        let mut default_ns_map: HashMap<String, String> = HashMap::new();
        let mut imported_ns_targets: HashMap<String, String> = HashMap::new();

        for stmt in &parsed.program.body {
            match stmt {
                Statement::VariableDeclaration(var_decl) => {
                    for d in &var_decl.declarations {
                        if let BindingPattern::BindingIdentifier(id) = &d.id {
                            if let Some(ns) = extract_cjs_default_ns(d.init.as_ref()) {
                                default_ns_map.insert(id.name.to_string(), ns);
                            }
                        }
                    }
                }
                Statement::ImportDeclaration(decl) => {
                    if let Some(target) = decl.source.value.as_str().strip_prefix("/__pkg__/") {
                        if let Some(specs) = &decl.specifiers {
                            for s in specs {
                                match s {
                                    ImportDeclarationSpecifier::ImportSpecifier(named) => {
                                        let imp = export_name_str(&named.imported);
                                        if imp != "default" {
                                            demanded
                                                .entry(target.to_string())
                                                .or_default()
                                                .insert(imp);
                                        }
                                    }
                                    ImportDeclarationSpecifier::ImportNamespaceSpecifier(ns) => {
                                        imported_ns_targets
                                            .insert(ns.local.name.to_string(), target.to_string());
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
                Statement::ExportAllDeclaration(decl) => {
                    if let Some(exported) = &decl.exported {
                        me.named.insert(export_name_str(exported));
                    } else if let Some(target) =
                        decl.source.value.as_str().strip_prefix("/__pkg__/")
                    {
                        me.star_targets.push(target.to_string());
                    }
                }
                Statement::ExportDefaultDeclaration(decl) => {
                    me.has_default = true;
                    if let ExportDefaultDeclarationKind::Identifier(id) = &decl.declaration {
                        me.default_local_ident = Some(id.name.to_string());
                    }
                }
                Statement::ExportNamedDeclaration(decl) => {
                    if let Some(ref d) = decl.declaration {
                        collect_decl_names(d, &mut me.named);
                    }
                    let src_target = decl
                        .source
                        .as_ref()
                        .and_then(|s| s.value.as_str().strip_prefix("/__pkg__/"))
                        .map(String::from);
                    for s in &decl.specifiers {
                        let exp = export_name_str(&s.exported);
                        if exp == "default" {
                            me.has_default = true;
                            if let Some(ref t) = src_target {
                                me.default_reexport_from = Some(t.clone());
                            } else {
                                me.default_local_ident = Some(export_name_str(&s.local));
                            }
                        } else {
                            me.named.insert(exp);
                        }
                    }
                }
                _ => {}
            }
        }
        if !imported_ns_targets.is_empty() {
            let mut ns_visitor = NsMemberCollector {
                ns_targets: &imported_ns_targets,
                demanded: &mut demanded,
            };
            ns_visitor.visit_program(&parsed.program);
        }
        if let Some(ref local_def) = me.default_local_ident {
            if let Some(ns) = default_ns_map.get(local_def) {
                me.default_cjs_ns_ident = Some(ns.clone());
            }
        }
        info.insert(fname.clone(), me);
    }

    fn has_real_default_export(
        fname: &str,
        info: &HashMap<String, ModExports>,
        visited: &mut HashSet<String>,
    ) -> bool {
        if !visited.insert(fname.to_string()) {
            return false;
        }
        let Some(me) = info.get(fname) else {
            return true; // Unknown external target: do not strip conservatively
        };
        if !me.has_default {
            return false;
        }
        if let Some(ref target) = me.default_reexport_from {
            return has_real_default_export(target, info, visited);
        }
        true
    }

    fn has_named_export(
        fname: &str,
        name: &str,
        info: &HashMap<String, ModExports>,
        visited: &mut HashSet<String>,
    ) -> bool {
        if !visited.insert(fname.to_string()) {
            return false;
        }
        let Some(me) = info.get(fname) else {
            return false;
        };
        if me.named.contains(name) {
            return true;
        }
        for star in &me.star_targets {
            if has_named_export(star, name, info, visited) {
                return true;
            }
        }
        false
    }

    let mut patched_count = 0usize;

    // 0a. Strip invalid `export { default } from "/__pkg__/target.mjs"` when `target.mjs`
    //     has no `default` export (e.g. `esm.sh` wrapper stubs for named-only bundles like `recharts@2.12.5`),
    //     preventing fatal `SyntaxError: Export 'default' is not defined` in WebKit/V8.
    let invalid_default_reexporters: Vec<String> = info
        .iter()
        .filter_map(|(fname, me)| {
            let target = me.default_reexport_from.as_ref()?;
            if !has_real_default_export(target, &info, &mut HashSet::new()) {
                Some(fname.clone())
            } else {
                None
            }
        })
        .collect();
    for fname in invalid_default_reexporters {
        if let Some(code) = js_modules.get_mut(&fname) {
            let stripped = strip_invalid_default_reexports(code, &info);
            if stripped != *code {
                *code = stripped;
                patched_count += 1;
                if let Some(me) = info.get_mut(&fname) {
                    me.has_default = false;
                    me.default_reexport_from = None;
                }
            }
        }
    }

    // 0. Fix esm.sh CJS require() namespace helper so dynamically attached CJS exports
    //    on `m.default` are visible on `require(pkg)` alongside static ESM exports.
    const ESM_CJS_HELPER: &str = "c=m=>Object.assign({__esModule:true},m)";
    const ESM_CJS_HELPER_FIXED: &str = "c=m=>Object.assign({__esModule:true},m&&m.default&&(typeof m.default===\"object\"||typeof m.default===\"function\")?m.default:{},m)";
    for code in js_modules.values_mut() {
        if code.contains(ESM_CJS_HELPER) {
            *code = code.replace(ESM_CJS_HELPER, ESM_CJS_HELPER_FIXED);
            patched_count += 1;
        }
    }

    let mut patched_inner_exports: HashMap<String, HashSet<String>> = HashMap::new();

    for (target, names) in demanded {
        let Some(me) = info.get(&target) else {
            continue;
        };
        if !me.has_default {
            continue;
        }
        let missing: Vec<String> = names
            .into_iter()
            .filter(|n| {
                is_valid_js_ident(n) && !has_named_export(&target, n, &info, &mut HashSet::new())
            })
            .collect();
        if missing.is_empty() {
            continue;
        }

        if let Some(ref inner) = me.default_reexport_from {
            let inner_ns_info = if me.star_targets.iter().any(|s| s == inner) {
                info.get(inner).and_then(|im| {
                    im.default_cjs_ns_ident
                        .as_ref()
                        .map(|ns| (ns.clone(), im.default_local_ident.clone()))
                })
            } else {
                None
            };
            if let Some((ns, local_def)) = inner_ns_info {
                let already = patched_inner_exports.entry(inner.clone()).or_default();
                let to_add: Vec<String> = missing
                    .into_iter()
                    .filter(|n| already.insert(n.clone()))
                    .collect();
                if !to_add.is_empty() {
                    if let Some(code) = js_modules.get_mut(inner) {
                        let mut bridge =
                            String::from("\n/* potto CJS named-export bridge (ns) */\n");
                        for name in &to_add {
                            if let Some(ref ld) = local_def {
                                bridge.push_str(&format!(
                                    "const __potto_cjs_exp_{name} = {ns}?.{name} ?? {ld}?.{name};\nexport {{ __potto_cjs_exp_{name} as {name} }};\n"
                                ));
                            } else {
                                bridge.push_str(&format!(
                                    "const __potto_cjs_exp_{name} = {ns}?.{name};\nexport {{ __potto_cjs_exp_{name} as {name} }};\n"
                                ));
                            }
                        }
                        code.push_str(&bridge);
                        patched_count += to_add.len();
                    }
                }
            } else if let Some(code) = js_modules.get_mut(&target) {
                let mut bridge = format!(
                    "\n/* potto CJS named-export bridge */\nimport __potto_cjs_def from \"/__pkg__/{inner}\";\n"
                );
                for name in &missing {
                    bridge.push_str(&format!(
                        "const __potto_cjs_exp_{name} = __potto_cjs_def?.{name};\nexport {{ __potto_cjs_exp_{name} as {name} }};\n"
                    ));
                }
                code.push_str(&bridge);
                patched_count += missing.len();
            }
        } else if let Some(ref local_def) = me.default_local_ident {
            let already = patched_inner_exports.entry(target.clone()).or_default();
            let to_add: Vec<String> = missing
                .into_iter()
                .filter(|n| already.insert(n.clone()))
                .collect();
            if !to_add.is_empty() {
                if let Some(code) = js_modules.get_mut(&target) {
                    let mut bridge = String::from("\n/* potto CJS named-export bridge */\n");
                    for name in &to_add {
                        if let Some(ref ns) = me.default_cjs_ns_ident {
                            bridge.push_str(&format!(
                                "const __potto_cjs_exp_{name} = {ns}?.{name} ?? {local_def}?.{name};\nexport {{ __potto_cjs_exp_{name} as {name} }};\n"
                            ));
                        } else {
                            bridge.push_str(&format!(
                                "const __potto_cjs_exp_{name} = {local_def}?.{name};\nexport {{ __potto_cjs_exp_{name} as {name} }};\n"
                            ));
                        }
                    }
                    code.push_str(&bridge);
                    patched_count += to_add.len();
                }
            }
        }
    }
    patched_count
}

fn strip_invalid_default_reexports<T>(src: &str, info: &HashMap<String, T>) -> String
where
    T: DefaultExportLookup,
{
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, src, SourceType::mjs()).parse();
    let mut edits: Vec<(usize, usize, String)> = Vec::new();

    for stmt in &parsed.program.body {
        if let Statement::ExportNamedDeclaration(decl) = stmt {
            let Some(ref source_lit) = decl.source else {
                continue;
            };
            let Some(target) = source_lit.value.as_str().strip_prefix("/__pkg__/") else {
                continue;
            };
            if target_has_default(target, info, &mut HashSet::new()) {
                continue;
            }
            let has_default_spec = decl.specifiers.iter().any(|s| {
                export_name_str(&s.exported) == "default" || export_name_str(&s.local) == "default"
            });
            if !has_default_spec {
                continue;
            }
            let kept: Vec<String> = decl
                .specifiers
                .iter()
                .filter(|s| {
                    export_name_str(&s.exported) != "default"
                        && export_name_str(&s.local) != "default"
                })
                .map(|s| {
                    let loc = export_name_str(&s.local);
                    let exp = export_name_str(&s.exported);
                    if loc == exp {
                        loc
                    } else {
                        format!("{loc} as {exp}")
                    }
                })
                .collect();
            let repl = if kept.is_empty() {
                "/* potto stripped invalid default re-export */".to_string()
            } else {
                let src_q = serde_json::to_string(source_lit.value.as_str())
                    .unwrap_or_else(|_| format!("\"{}\"", source_lit.value));
                format!("export {{ {} }} from {src_q};", kept.join(", "))
            };
            let s = decl.span.start as usize;
            let e = decl.span.end as usize;
            if e <= src.len() && s < e {
                edits.push((s, e, repl));
            }
        }
    }

    if edits.is_empty() {
        return src.to_string();
    }
    edits.sort_by_key(|a| std::cmp::Reverse(a.0));
    let mut out = src.to_string();
    for (s, e, rep) in edits {
        out.replace_range(s..e, &rep);
    }
    out
}

trait DefaultExportLookup {
    fn has_def(&self) -> bool;
    fn def_reexport_target(&self) -> Option<&str>;
}

fn target_has_default<T: DefaultExportLookup>(
    fname: &str,
    info: &HashMap<String, T>,
    visited: &mut HashSet<String>,
) -> bool {
    if !visited.insert(fname.to_string()) {
        return false;
    }
    let Some(me) = info.get(fname) else {
        return true;
    };
    if !me.has_def() {
        return false;
    }
    if let Some(t) = me.def_reexport_target() {
        return target_has_default(t, info, visited);
    }
    true
}

struct NsMemberCollector<'a> {
    ns_targets: &'a HashMap<String, String>,
    demanded: &'a mut HashMap<String, BTreeSet<String>>,
}

impl<'a, 'b> Visit<'b> for NsMemberCollector<'a> {
    fn visit_static_member_expression(&mut self, expr: &StaticMemberExpression<'b>) {
        if let Expression::Identifier(id) = expr.object.without_parentheses() {
            if let Some(target) = self.ns_targets.get(id.name.as_str()) {
                let prop = expr.property.name.as_str();
                if prop != "default" && prop != "__esModule" && prop != "then" {
                    self.demanded
                        .entry(target.clone())
                        .or_default()
                        .insert(prop.to_string());
                }
            }
        }
        oxc_ast_visit::walk::walk_static_member_expression(self, expr);
    }
}

fn extract_cjs_default_ns(init: Option<&Expression<'_>>) -> Option<String> {
    let expr = init?.without_parentheses();
    if let Expression::LogicalExpression(log) = expr {
        if matches!(
            log.operator,
            LogicalOperator::Coalesce | LogicalOperator::Or
        ) {
            if let (Expression::StaticMemberExpression(mem), Expression::Identifier(rhs)) = (
                log.left.without_parentheses(),
                log.right.without_parentheses(),
            ) {
                if mem.property.name == "default" {
                    if let Expression::Identifier(lhs) = mem.object.without_parentheses() {
                        if lhs.name == rhs.name {
                            return Some(lhs.name.to_string());
                        }
                    }
                }
            }
        }
    }
    None
}

fn collect_decl_names(decl: &Declaration<'_>, out: &mut HashSet<String>) {
    match decl {
        Declaration::VariableDeclaration(v) => {
            for d in &v.declarations {
                if let BindingPattern::BindingIdentifier(id) = &d.id {
                    out.insert(id.name.to_string());
                }
            }
        }
        Declaration::FunctionDeclaration(f) => {
            if let Some(id) = &f.id {
                out.insert(id.name.to_string());
            }
        }
        Declaration::ClassDeclaration(c) => {
            if let Some(id) = &c.id {
                out.insert(id.name.to_string());
            }
        }
        _ => {}
    }
}

fn is_valid_js_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_' || first == '$')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bridges_missing_cjs_dynamic_named_exports_automatically() {
        let mut mods = HashMap::new();
        mods.insert(
            "consumer.mjs".into(),
            "import { generate, presetPalettes } from \"/__pkg__/colors-wrap.mjs\";\nconsole.log(generate, presetPalettes);\n".into(),
        );
        mods.insert(
            "colors-wrap.mjs".into(),
            "export * from \"/__pkg__/colors-inner.mjs\";\nexport { default } from \"/__pkg__/colors-inner.mjs\";\n".into(),
        );
        mods.insert(
            "colors-inner.mjs".into(),
            "const def = { generate: () => {}, presetPalettes: { blue: [] } };\nexport const generate = def.generate;\nexport { def as default };\n".into(),
        );
        let patched = patch_missing_cjs_named_exports(&mut mods, &HashMap::new());
        assert_eq!(patched, 1);
        assert!(mods["colors-wrap.mjs"].contains("__potto_cjs_def?.presetPalettes"));
        assert!(mods["colors-wrap.mjs"].contains("as presetPalettes"));
        assert!(!mods["colors-wrap.mjs"].contains("as generate"));
    }

    #[test]
    fn bridges_cjs_named_exports_via_full_namespace_when_default_is_function() {
        let mut mods = HashMap::new();
        mods.insert(
            "rc-input-number.mjs".into(),
            "import getDec, { toFixed } from \"/__pkg__/mini-wrap.mjs\";\nconsole.log(getDec, toFixed);\n".into(),
        );
        mods.insert(
            "mini-wrap.mjs".into(),
            "export * from \"/__pkg__/mini-inner.mjs\";\nexport { default } from \"/__pkg__/mini-inner.mjs\";\n".into(),
        );
        mods.insert(
            "mini-inner.mjs".into(),
            "var G = { default: () => 1, toFixed: () => '1.0' }, Kt = G.default ?? G;\nexport { Kt as default };\n".into(),
        );
        let patched = patch_missing_cjs_named_exports(&mut mods, &HashMap::new());
        assert_eq!(patched, 1);
        assert!(
            mods["mini-inner.mjs"].contains("G?.toFixed ?? Kt?.toFixed"),
            "expected inner CJS namespace bridge, got: {}",
            mods["mini-inner.mjs"]
        );
        assert!(mods["mini-inner.mjs"].contains("export { __potto_cjs_exp_toFixed as toFixed };"));
    }

    #[test]
    fn bridges_user_app_demanded_named_exports_on_default_only_cjs_pkg() {
        let mut mods = HashMap::new();
        mods.insert(
            "crypto-js.mjs".into(),
            "const C = { MD5: () => 'ok', SHA256: () => 'ok' };\nexport default C;\n".into(),
        );
        let mut user_demanded = HashMap::new();
        user_demanded.insert(
            "crypto-js.mjs".into(),
            BTreeSet::from(["MD5".into(), "SHA256".into()]),
        );
        let patched = patch_missing_cjs_named_exports(&mut mods, &user_demanded);
        assert_eq!(patched, 2);
        assert!(mods["crypto-js.mjs"].contains("export { __potto_cjs_exp_MD5 as MD5 };"));
        assert!(mods["crypto-js.mjs"].contains("export { __potto_cjs_exp_SHA256 as SHA256 };"));
    }

    #[test]
    fn bridges_namespace_import_member_accesses_on_cjs_modules() {
        let mut mods = HashMap::new();
        mods.insert(
            "mcp-auth.mjs".into(),
            "import * as t from \"/__pkg__/zod-v4.mjs\";\nexport const s = t.lazy(() => t.union([t.string()]));\n".into(),
        );
        mods.insert(
            "zod-v4.mjs".into(),
            "const Z = { lazy: () => {}, union: () => {}, string: () => {} };\nexport default Z;\n"
                .into(),
        );
        let patched = patch_missing_cjs_named_exports(&mut mods, &HashMap::new());
        assert_eq!(patched, 3);
        assert!(mods["zod-v4.mjs"].contains("export { __potto_cjs_exp_lazy as lazy };"));
        assert!(mods["zod-v4.mjs"].contains("export { __potto_cjs_exp_union as union };"));
        assert!(mods["zod-v4.mjs"].contains("export { __potto_cjs_exp_string as string };"));
    }

    #[test]
    fn strips_invalid_default_reexport_when_target_lacks_default() {
        let mut mods = HashMap::new();
        mods.insert(
            "recharts-stub.mjs".into(),
            "export * from \"/__pkg__/recharts-inner.mjs\";\nexport { default } from \"/__pkg__/recharts-inner.mjs\";\n".into(),
        );
        mods.insert(
            "recharts-inner.mjs".into(),
            "export const LineChart = () => null;\nexport const BarChart = () => null;\n".into(),
        );
        let patched = patch_missing_cjs_named_exports(&mut mods, &HashMap::new());
        assert_eq!(patched, 1);
        assert!(!mods["recharts-stub.mjs"].contains("export { default }"));
        assert!(
            mods["recharts-stub.mjs"].contains("export * from \"/__pkg__/recharts-inner.mjs\";")
        );
    }
}
