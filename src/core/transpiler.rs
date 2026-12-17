use oxc_allocator::Allocator;
use oxc_codegen::Codegen;
use oxc_parser::Parser;
use oxc_semantic::SemanticBuilder;
use oxc_span::SourceType;
use oxc_transformer::{TransformOptions, Transformer};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

const IGNORED_DIRS: &[&str] = &[".potto", ".git", "target", "dist", "node_modules"];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyntaxDiagnostic {
    pub file: String,
    pub line: usize,
    pub col: usize,
    pub message: String,
}

pub fn is_script_path(path: &Path) -> bool {
    matches!(
        ext_lower(path).as_str(),
        "js" | "mjs" | "ts" | "mts" | "tsx"
    )
}

pub fn is_ts_path(path: &Path) -> bool {
    matches!(ext_lower(path).as_str(), "ts" | "mts" | "tsx")
}

/// Validates JS/TS syntax with `oxc_parser` and strips TypeScript types (plus JSX for `.tsx`)
/// via `oxc_transformer` in < 1ms. Plain `.js`/`.mjs` passes through unchanged after syntax check.
pub fn transpile_source(rel_path: &Path, source: &str) -> Result<String, Vec<SyntaxDiagnostic>> {
    let file_label = rel_path.to_string_lossy().replace('\\', "/");
    let source_type = source_type_for(rel_path);
    let allocator = Allocator::default();

    let parsed = Parser::new(&allocator, source, source_type).parse();
    if !parsed.errors.is_empty() {
        let diags = parsed
            .errors
            .iter()
            .map(|err| diag_from_oxc(&file_label, source, err))
            .collect();
        return Err(diags);
    }

    if !is_ts_path(rel_path) {
        return Ok(source.to_string());
    }

    let mut program = parsed.program;
    let scoping = SemanticBuilder::new()
        .with_excess_capacity(2.0)
        .build(&program)
        .semantic
        .into_scoping();

    let options = TransformOptions::default();
    let ret = Transformer::new(&allocator, rel_path, &options).build_with_scoping(scoping, &mut program);
    if !ret.errors.is_empty() {
        let diags = ret
            .errors
            .iter()
            .map(|err| diag_from_oxc(&file_label, source, err))
            .collect();
        return Err(diags);
    }

    Ok(Codegen::new().build(&program).code)
}

/// Stage 1 static check across all user `.ts`/`.tsx`/`.mts`/`.js`/`.mjs` files in `app_dir`.
pub fn check_app_scripts(app_dir: &Path) -> anyhow::Result<Vec<SyntaxDiagnostic>> {
    let mut files = Vec::new();
    collect_scripts(app_dir, app_dir, &mut files)?;
    files.sort();

    let mut diagnostics = Vec::new();
    for rel in files {
        let full = app_dir.join(&rel);
        let source = fs::read_to_string(&full)?;
        if let Err(mut errs) = transpile_source(Path::new(&rel), &source) {
            diagnostics.append(&mut errs);
        }
    }
    Ok(diagnostics)
}

fn collect_scripts(root: &Path, dir: &Path, out: &mut Vec<String>) -> anyhow::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if path.is_dir() {
            if IGNORED_DIRS.contains(&name_str.as_ref()) {
                continue;
            }
            collect_scripts(root, &path, out)?;
        } else if path.is_file() && is_script_path(&path) {
            if let Ok(rel) = path.strip_prefix(root) {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    Ok(())
}

fn source_type_for(path: &Path) -> SourceType {
    match ext_lower(path).as_str() {
        "ts" | "mts" => SourceType::ts(),
        "tsx" => SourceType::tsx(),
        _ => SourceType::mjs(),
    }
}

fn ext_lower(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
}

fn diag_from_oxc(
    file: &str,
    source: &str,
    err: &oxc_diagnostics::OxcDiagnostic,
) -> SyntaxDiagnostic {
    let offset = err
        .labels
        .as_ref()
        .and_then(|labels| labels.first())
        .map(|l| l.offset())
        .unwrap_or(0);
    let (line, col) = byte_offset_to_line_col(source, offset);
    SyntaxDiagnostic {
        file: file.to_string(),
        line,
        col,
        message: err.message.to_string(),
    }
}

fn byte_offset_to_line_col(source: &str, offset: usize) -> (usize, usize) {
    let clamped = offset.min(source.len());
    let mut line = 1usize;
    let mut col = 1usize;
    for (idx, ch) in source.char_indices() {
        if idx >= clamped {
            break;
        }
        if ch == '\n' {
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

    #[test]
    fn strips_typescript_types_enums_and_generics() {
        let src = r#"
import type { Foo } from "./types.ts";
interface Row { id: number; name: string; }
enum Mode { Fast = "fast", Safe = "safe" }
const pick = <T,>(items: T[]): T | undefined => items[0];
const row: Row = { id: 1, name: Mode.Fast as string };
export const out = pick([row]);
"#;
        let js = transpile_source(Path::new("app.ts"), src).unwrap();
        assert!(!js.contains("interface Row"));
        assert!(!js.contains("import type"));
        assert!(js.contains("export const out = pick([row])"));
        assert!(js.contains("Fast"));
    }

    #[test]
    fn reports_exact_line_and_col_for_syntax_errors() {
        let src = "const a: number = 1;\nconst broken: string = ;\n";
        let errs = transpile_source(Path::new("broken.ts"), src).unwrap_err();
        assert!(!errs.is_empty());
        assert_eq!(errs[0].file, "broken.ts");
        assert_eq!(errs[0].line, 2);
        assert!(errs[0].col >= 20);
    }

    #[test]
    fn passes_valid_plain_js_through_unchanged() {
        let src = "export const x = 42;\n";
        let out = transpile_source(Path::new("plain.js"), src).unwrap();
        assert_eq!(out, src);
    }
}
