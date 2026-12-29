use serde_json::{Map, Value};
use std::collections::BTreeMap;

const POTTO_SYS_SPECIFIER: &str = "potto:sys";
const POTTO_SYS_URL: &str = "/__potto__/sys.js";

/// Injects only minimal head hooks (`CSP`, optional `<base>` for nested HTML entries,
/// `"potto:sys"` + locked `[deps]` importmap, `/__potto__/bridge.js`) without adding any
/// CSS rules or DOM nodes to the user's page body.
#[cfg(any(feature = "dev-cli", test))]
pub fn inject_runtime_head(
    raw_html: &str,
    app_origin: &str,
    extra_imports: &BTreeMap<String, String>,
) -> String {
    inject_runtime_head_with_entry(raw_html, app_origin, extra_imports, None)
}

#[cfg(any(feature = "dev-cli", test))]
pub fn inject_runtime_head_with_entry(
    raw_html: &str,
    app_origin: &str,
    extra_imports: &BTreeMap<String, String>,
    entry_rel: Option<&str>,
) -> String {
    inject_runtime_head_with_options(raw_html, app_origin, extra_imports, entry_rel, false)
}

pub fn inject_runtime_head_with_options(
    raw_html: &str,
    app_origin: &str,
    extra_imports: &BTreeMap<String, String>,
    entry_rel: Option<&str>,
    allow_loopback_sidecar: bool,
) -> String {
    let origin = app_origin.trim_end_matches('/');
    let mut resolved_imports = BTreeMap::new();
    resolved_imports.insert(
        POTTO_SYS_SPECIFIER.to_string(),
        format!("{origin}{POTTO_SYS_URL}"),
    );
    for (spec, target) in extra_imports {
        let full = if target.starts_with('/') {
            format!("{origin}{target}")
        } else {
            target.clone()
        };
        resolved_imports.insert(spec.clone(), full);
    }

    let csp = if allow_loopback_sidecar {
        "<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'self' data: blob:; script-src 'self' 'unsafe-inline' 'wasm-unsafe-eval' blob:; worker-src 'self' blob: data:; style-src 'self' 'unsafe-inline' data: blob:; img-src 'self' data: blob: http://127.0.0.1:*; font-src 'self' data: blob: http://127.0.0.1:*; media-src 'self' data: blob: http://127.0.0.1:*; frame-src 'self' data: blob: http://127.0.0.1:*; connect-src 'self' data: blob: http://127.0.0.1:* ws://127.0.0.1:*;\">"
    } else {
        "<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'self' data: blob:; script-src 'self' 'unsafe-inline' 'wasm-unsafe-eval' blob:; worker-src 'self' blob: data:; style-src 'self' 'unsafe-inline' data: blob:; img-src 'self' data: blob:; font-src 'self' data: blob:; media-src 'self' data: blob:; connect-src 'self' data: blob:;\">"
    };
    let bridge = "<script src=\"/__potto__/bridge.js\"></script>";

    // A policy the page brings along stays in force: it can only tighten the one above, and as
    // everything here goes first, it does not affect the bridge.
    let (html_after_map, had_importmap) = merge_existing_importmap(raw_html, &resolved_imports);
    let mut head_snippet = String::new();
    // For nested HTML entries (e.g. `src/renderer/index.html`) served at `/`,
    // inject `<base href="/src/renderer/">` so relative `./index.tsx` and `./favicon.ico` resolve cleanly.
    if let Some(entry) = entry_rel {
        let clean = entry.trim_start_matches("./").trim_start_matches('/');
        if let Some((dir, _)) = clean.rsplit_once('/') {
            if !dir.is_empty() && !html_after_map.to_ascii_lowercase().contains("<base ") {
                head_snippet.push_str(&format!("<base href=\"/{dir}/\">\n"));
            }
        }
    }
    head_snippet.push_str(csp);
    head_snippet.push('\n');
    if !had_importmap {
        let mut imports = Map::new();
        for (k, v) in &resolved_imports {
            imports.insert(k.clone(), Value::String(v.clone()));
        }
        let mut root = Map::new();
        root.insert("imports".into(), Value::Object(imports));
        let map_json = serde_json::to_string(&Value::Object(root)).unwrap_or_default();
        head_snippet.push_str(&format!("<script type=\"importmap\">{map_json}</script>\n"));
    }
    head_snippet.push_str(bridge);
    head_snippet.push('\n');

    if let Some(pos) = find_tag_end_case_insensitive(&html_after_map, "<head") {
        let mut out = String::with_capacity(html_after_map.len() + head_snippet.len() + 2);
        out.push_str(&html_after_map[..pos]);
        out.push('\n');
        out.push_str(&head_snippet);
        out.push_str(&html_after_map[pos..]);
        out
    } else if let Some(pos) = find_tag_end_case_insensitive(&html_after_map, "<html") {
        let mut out = String::with_capacity(html_after_map.len() + head_snippet.len() + 20);
        out.push_str(&html_after_map[..pos]);
        out.push_str("\n<head>\n");
        out.push_str(&head_snippet);
        out.push_str("</head>\n");
        out.push_str(&html_after_map[pos..]);
        out
    } else {
        format!(
            "<!doctype html>\n<html>\n<head>\n<meta charset=\"utf-8\">\n{head_snippet}</head>\n<body>\n{html_after_map}\n</body>\n</html>"
        )
    }
}

/// Generates a minimal, unstyled HTML5 shell when `app.toml` points directly to a JS/TS/JSX/TSX entry.
#[cfg(any(feature = "dev-cli", test))]
pub fn synthesize_js_entry_html(
    title: &str,
    entry_rel_path: &str,
    app_origin: &str,
    extra_imports: &BTreeMap<String, String>,
) -> String {
    synthesize_js_entry_html_with_options(title, entry_rel_path, app_origin, extra_imports, false)
}

pub fn synthesize_js_entry_html_with_options(
    title: &str,
    entry_rel_path: &str,
    app_origin: &str,
    extra_imports: &BTreeMap<String, String>,
    allow_loopback_sidecar: bool,
) -> String {
    let escaped_title = escape_html(title);
    let clean_entry = entry_rel_path
        .trim_start_matches("./")
        .trim_start_matches('/');
    let raw = format!(
        "<!doctype html>\n<html>\n<head>\n<meta charset=\"utf-8\">\n<title>{escaped_title}</title>\n</head>\n<body>\n<div id=\"root\"></div>\n<script type=\"module\" src=\"/{clean_entry}\"></script>\n</body>\n</html>"
    );
    inject_runtime_head_with_options(
        &raw,
        app_origin,
        extra_imports,
        None,
        allow_loopback_sidecar,
    )
}

/// Removes `<meta http-equiv="Content-Security-Policy" ...>` tags. For `potto migrate`: a policy
/// written for Electron or a dev server would block parts of the migrated app.
#[cfg(any(feature = "dev-cli", test))]
pub fn strip_csp_metas(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    if !lower.contains("content-security-policy") {
        return html.to_string();
    }
    let mut out = String::with_capacity(html.len());
    let mut cursor = 0usize;
    while let Some(rel) = lower[cursor..].find("<meta") {
        let start = cursor + rel;
        let after_tag = start + 5;
        let next_b = lower.as_bytes().get(after_tag).copied();
        if !matches!(next_b, Some(b' ' | b'\t' | b'\n' | b'\r' | b'/')) {
            out.push_str(&html[cursor..after_tag]);
            cursor = after_tag;
            continue;
        }
        // Find closing `>` respecting quoted attribute values
        let bytes = html.as_bytes();
        let mut i = after_tag;
        let mut quote: Option<u8> = None;
        let mut tag_end = None;
        while i < bytes.len() {
            let b = bytes[i];
            if let Some(q) = quote {
                if b == q {
                    quote = None;
                }
            } else if b == b'"' || b == b'\'' {
                quote = Some(b);
            } else if b == b'>' {
                tag_end = Some(i + 1);
                break;
            }
            i += 1;
        }
        let Some(end) = tag_end else {
            break;
        };
        let tag_lower = &lower[start..end];
        if tag_lower.contains("http-equiv") && tag_lower.contains("content-security-policy") {
            out.push_str(&html[cursor..start]);
            cursor = end;
        } else {
            out.push_str(&html[cursor..end]);
            cursor = end;
        }
    }
    out.push_str(&html[cursor..]);
    out
}

fn merge_existing_importmap(html: &str, additions: &BTreeMap<String, String>) -> (String, bool) {
    let lower = html.to_ascii_lowercase();
    let mut search_from = 0usize;
    while let Some(rel_start) = lower[search_from..].find("<script") {
        let start = search_from + rel_start;
        let Some(rel_open_end) = lower[start..].find('>') else {
            break;
        };
        let open_end = start + rel_open_end + 1;
        let open_tag = &lower[start..open_end];
        if open_tag.contains("importmap") {
            let Some(rel_close) = lower[open_end..].find("</script>") else {
                break;
            };
            let close_start = open_end + rel_close;
            let body = html[open_end..close_start].trim();
            if let Ok(mut parsed) = serde_json::from_str::<Value>(body) {
                if let Some(obj) = parsed.as_object_mut() {
                    let imports = obj
                        .entry("imports")
                        .or_insert_with(|| Value::Object(Map::new()));
                    if let Some(map) = imports.as_object_mut() {
                        for (k, v) in additions {
                            map.entry(k.clone())
                                .or_insert_with(|| Value::String(v.clone()));
                        }
                        if let Ok(serialized) = serde_json::to_string(&parsed) {
                            let mut out = String::with_capacity(html.len() + 128);
                            out.push_str(&html[..open_end]);
                            out.push_str(&serialized);
                            out.push_str(&html[close_start..]);
                            return (out, true);
                        }
                    }
                }
            }
        }
        search_from = open_end;
    }
    (html.to_string(), false)
}

fn find_tag_end_case_insensitive(html: &str, tag_prefix: &str) -> Option<usize> {
    let lower = html.to_ascii_lowercase();
    let mut offset = 0usize;
    while let Some(idx) = lower[offset..].find(tag_prefix) {
        let start = offset + idx;
        let after = start + tag_prefix.len();
        let next = lower.as_bytes().get(after).copied();
        if matches!(
            next,
            Some(b'>') | Some(b' ') | Some(b'\t') | Some(b'\n') | Some(b'\r')
        ) {
            if let Some(end_rel) = lower[after..].find('>') {
                return Some(after + end_rel + 1);
            }
        }
        offset = after;
    }
    None
}

fn escape_html(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn injects_importmap_deps_and_bridge_into_head_without_touching_body() {
        let raw = "<!doctype html><html><head><title>X</title></head><body><div id=\"root\">hi</div></body></html>";
        let mut deps = BTreeMap::new();
        deps.insert("three".into(), "/__pkg__/abc-three.mjs".into());
        let out = inject_runtime_head(raw, "potto://localhost", &deps);
        assert!(out.contains("\"potto:sys\":\"potto://localhost/__potto__/sys.js\""));
        assert!(out.contains("\"three\":\"potto://localhost/__pkg__/abc-three.mjs\""));
        assert!(out.contains("/__potto__/bridge.js"));
        assert!(out.contains("<body><div id=\"root\">hi</div></body>"));
        assert!(!out.contains("<style"));
    }

    #[test]
    fn merges_existing_user_importmap() {
        let raw = r#"<html><head><script type="importmap">{"imports":{"foo":"./lib/foo.js"}}</script></head><body></body></html>"#;
        let out = inject_runtime_head(raw, "https://potto.localhost", &BTreeMap::new());
        assert_eq!(out.matches("importmap").count(), 1);
        assert!(out.contains("\"foo\":\"./lib/foo.js\""));
        assert!(out.contains("\"potto:sys\":\"https://potto.localhost/__potto__/sys.js\""));
    }

    #[test]
    fn synthesizes_minimal_shell_for_js_entry() {
        let out = synthesize_js_entry_html(
            "My <App>",
            "./app.tsx",
            "potto://localhost",
            &BTreeMap::new(),
        );
        assert!(out.contains("<title>My &lt;App&gt;</title>"));
        assert!(out.contains("<script type=\"module\" src=\"/app.tsx\"></script>"));
        assert!(out.contains("potto:sys"));
        assert!(out.contains("'wasm-unsafe-eval'"));
        assert!(out.contains("worker-src 'self' blob: data:"));
    }

    #[test]
    fn injects_base_href_for_nested_html_entries() {
        let raw = "<!doctype html><html><head><title>App</title></head><body><script type=\"module\" src=\"./index.tsx\"></script></body></html>";
        let out = inject_runtime_head_with_entry(
            raw,
            "potto://localhost",
            &BTreeMap::new(),
            Some("src/renderer/index.html"),
        );
        assert!(out.contains("<base href=\"/src/renderer/\">"), "got: {out}");
        let root_out = inject_runtime_head_with_entry(
            raw,
            "potto://localhost",
            &BTreeMap::new(),
            Some("index.html"),
        );
        assert!(!root_out.contains("<base "));
    }

    #[test]
    fn keeps_the_policy_of_the_page_behind_the_bridge() {
        let raw = "<!doctype html><html><head><meta http-equiv=\"Content-Security-Policy\" content=\"script-src 'self'\"><title>X</title></head><body></body></html>";
        let out = inject_runtime_head(raw, "potto://dev.test.app", &BTreeMap::new());
        let own = out.find("content=\"script-src 'self'\"").expect("kept");
        assert!(out.find("importmap").unwrap() < own, "got: {out}");
        assert!(out.find("bridge.js").unwrap() < own, "got: {out}");

        let migrated = strip_csp_metas(raw);
        assert!(!migrated.contains("Content-Security-Policy"));
        assert!(migrated.contains("<title>X</title>"));
    }

    #[test]
    fn allows_data_blob_styles_and_loopback_for_http_sidecars_only() {
        let raw = "<!doctype html><html><head><title>X</title></head><body></body></html>";
        let out = inject_runtime_head(raw, "potto://dev.test.app", &BTreeMap::new());
        assert!(
            out.contains("style-src 'self' 'unsafe-inline' data: blob:"),
            "got: {out}"
        );
        assert!(
            !out.contains("ws://127.0.0.1:*"),
            "loopback WS should stay closed unless HTTP sidecar is declared: {out}"
        );

        let with_sc = inject_runtime_head_with_options(
            raw,
            "potto://dev.test.app",
            &BTreeMap::new(),
            None,
            true,
        );
        assert!(with_sc.contains("http://127.0.0.1:* ws://127.0.0.1:*"));
        assert!(with_sc.contains("frame-src 'self' data: blob: http://127.0.0.1:*"));
    }
}
