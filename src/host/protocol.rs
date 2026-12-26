#[cfg(feature = "dev-cli")]
use crate::core::deps::PKG_SUBDIR;
use crate::core::html_inject::{
    inject_runtime_head_with_options, synthesize_js_entry_html_with_options,
};
use crate::core::pak::PakArchive;
#[cfg(feature = "dev-cli")]
use crate::core::transpiler::{self, TranspileConfig};
use crate::host::{app_origin_for_id, SharedAppState};
use http::{Response, StatusCode};
use percent_encoding::percent_decode_str;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs;
#[cfg(feature = "dev-cli")]
use std::path::Component;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use wry::http::Request;
use wry::RequestAsyncResponder;

pub const BRIDGE_JS: &str = include_str!("../../runtime-js/bridge.js");
pub const SYS_JS: &str = include_str!("../../runtime-js/sys.js");
#[cfg(feature = "dev-cli")]
pub const INSPECT_JS: &str = include_str!("../../runtime-js/inspect.js");

pub fn handle_protocol_request(
    state: Arc<RwLock<SharedAppState>>,
    request: Request<Vec<u8>>,
    responder: RequestAsyncResponder,
) {
    let path_raw = request.uri().path().to_string();
    let query_raw = request.uri().query().unwrap_or("").to_string();
    let decoded = percent_decode_str(&path_raw)
        .decode_utf8_lossy()
        .into_owned();
    let resp = build_response(&state, &decoded, &query_raw);
    #[cfg(feature = "dev-cli")]
    if resp.status().as_u16() >= 400
        && !decoded.starts_with("/__fs__/")
        && decoded != "/favicon.ico"
        && !decoded.ends_with(".map")
    {
        if let Ok(guard) = state.read() {
            if let Ok(mut reqs) = guard.failed_requests.lock() {
                if reqs.len() < 40 {
                    let entry = (resp.status().as_u16(), decoded.clone());
                    if !reqs.contains(&entry) {
                        reqs.push(entry);
                    }
                }
            }
        }
    }
    responder.respond(resp);
}

fn build_response(
    state: &Arc<RwLock<SharedAppState>>,
    path: &str,
    query: &str,
) -> Response<Cow<'static, [u8]>> {
    match path {
        "/__potto__/bridge.js" => {
            let is_headless = state.read().map(|g| g.headless).unwrap_or(false);
            let mut bytes = Vec::with_capacity(BRIDGE_JS.len() + 32);
            if is_headless {
                bytes.extend_from_slice(b"window.__pottoHeadless=true;\n");
            }
            bytes.extend_from_slice(BRIDGE_JS.as_bytes());
            ok_bytes(bytes, "application/javascript; charset=utf-8", false)
        }
        "/__potto__/sys.js" => ok_bytes(
            SYS_JS.as_bytes().to_vec(),
            "application/javascript; charset=utf-8",
            false,
        ),
        #[cfg(feature = "dev-cli")]
        "/__potto__/inspect.js" => ok_bytes(
            INSPECT_JS.as_bytes().to_vec(),
            "application/javascript; charset=utf-8",
            false,
        ),
        "/__potto__/css" => serve_css_module(state, query),
        p if p.starts_with("/__pkg__/") => serve_mirrored_pkg(state, &p["/__pkg__/".len()..]),
        p if p.starts_with("/__fs__/") => serve_scoped_fs(state, p),
        _ => serve_app_asset(state, path),
    }
}

fn serve_css_module(
    state: &Arc<RwLock<SharedAppState>>,
    query: &str,
) -> Response<Cow<'static, [u8]>> {
    let raw_href = query
        .split('&')
        .find_map(|kv| kv.strip_prefix("href="))
        .unwrap_or("");
    let decoded = percent_decode_str(raw_href)
        .decode_utf8_lossy()
        .into_owned();
    let href = if !decoded.starts_with('/') {
        // Resolve bare CSS package specifier via lockfile importmap if present.
        state
            .read()
            .ok()
            .and_then(|g| g.import_map.get(&decoded).cloned())
            .unwrap_or(decoded)
    } else {
        decoded
    };
    let href_json = serde_json::to_string(&href).unwrap_or_else(|_| "\"\"".into());
    let js = format!(
        "const href = {href_json};\n\
         if (!document.querySelector(`link[data-potto-css=\"${{href}}\"]`)) {{\n\
           const link = document.createElement('link');\n\
           link.rel = 'stylesheet';\n\
           link.href = href;\n\
           link.dataset.pottoCss = href;\n\
           document.head.appendChild(link);\n\
         }}\n\
         export default href;\n"
    );
    ok_bytes(
        js.into_bytes(),
        "application/javascript; charset=utf-8",
        false,
    )
}

fn serve_mirrored_pkg(
    state: &Arc<RwLock<SharedAppState>>,
    name: &str,
) -> Response<Cow<'static, [u8]>> {
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
        return err_resp(StatusCode::FORBIDDEN, "invalid pkg filename");
    }
    let guard = match state.read() {
        Ok(g) => g,
        Err(_) => return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "state lock poisoned"),
    };
    if let Some(ref pak) = guard.pak {
        return match pak.get(&format!("__pkg__/{name}")) {
            Some(bytes) => ok_bytes(bytes.to_vec(), mime_for_path(Path::new(name)), true),
            None => err_resp(StatusCode::NOT_FOUND, "pkg missing in app.pak"),
        };
    }
    #[cfg(feature = "dev-cli")]
    {
        let full = guard.app_dir.join(PKG_SUBDIR).join(name);
        match fs::read(&full) {
            Ok(bytes) => ok_bytes(bytes, mime_for_path(&full), true),
            Err(e) => err_resp(StatusCode::NOT_FOUND, &format!("pkg read error: {e}")),
        }
    }
    #[cfg(not(feature = "dev-cli"))]
    {
        err_resp(StatusCode::NOT_FOUND, "pkg missing in app.pak")
    }
}

fn serve_scoped_fs(
    state: &Arc<RwLock<SharedAppState>>,
    path: &str,
) -> Response<Cow<'static, [u8]>> {
    let rest = &path["/__fs__/".len()..];
    let Some((token, rel_or_abs)) = rest.split_once('/') else {
        return err_resp(StatusCode::BAD_REQUEST, "malformed /__fs__ path");
    };
    let guard = match state.read() {
        Ok(g) => g,
        Err(_) => return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "state lock poisoned"),
    };
    if token != guard.session_token {
        return err_resp(StatusCode::FORBIDDEN, "invalid session token");
    }
    let target = decode_scoped_fs_target(rel_or_abs, &guard.policy);
    match guard.policy.check_fs_read(&target) {
        Ok(canon) => match fs::read(&canon) {
            Ok(bytes) => ok_bytes(bytes, mime_for_path(&canon), false),
            Err(e) => err_resp(StatusCode::NOT_FOUND, &format!("read error: {e}")),
        },
        Err(e) => err_resp(StatusCode::FORBIDDEN, &e.to_string()),
    }
}

fn decode_scoped_fs_target(
    rel_or_abs: &str,
    policy: &crate::core::policy::PermissionPolicy,
) -> PathBuf {
    let is_win_drive = rel_or_abs.len() >= 2
        && rel_or_abs.as_bytes()[0].is_ascii_alphabetic()
        && rel_or_abs.as_bytes()[1] == b':';
    if is_win_drive {
        return PathBuf::from(rel_or_abs);
    }
    if cfg!(unix) && !rel_or_abs.starts_with('/') && !rel_or_abs.starts_with('.') {
        let as_rel = Path::new(rel_or_abs);
        if policy.check_fs_read(as_rel).is_ok() {
            as_rel.to_path_buf()
        } else {
            PathBuf::from(format!("/{rel_or_abs}"))
        }
    } else {
        PathBuf::from(rel_or_abs)
    }
}

fn serve_app_asset(
    state: &Arc<RwLock<SharedAppState>>,
    req_path: &str,
) -> Response<Cow<'static, [u8]>> {
    let guard = match state.read() {
        Ok(g) => g,
        Err(_) => return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "state lock poisoned"),
    };
    let origin = app_origin_for_id(&guard.manifest.id);
    let entry_norm = guard
        .manifest
        .entry
        .trim_start_matches("./")
        .trim_start_matches('/');
    let req_norm = req_path.trim_start_matches('/');

    let allow_loopback = guard.manifest.has_http_sidecar();

    if let Some(ref pak) = guard.pak {
        return serve_from_pak(
            pak,
            &guard.manifest.name,
            entry_norm,
            guard.manifest.is_js_entry(),
            req_norm,
            &origin,
            &guard.import_map,
            allow_loopback,
        );
    }

    #[cfg(not(feature = "dev-cli"))]
    {
        err_resp(StatusCode::NOT_FOUND, "standalone runtime requires app.pak")
    }

    #[cfg(feature = "dev-cli")]
    {
        let mut cfg = TranspileConfig::from_manifest(&guard.app_dir, &guard.manifest);
        cfg.import_map = guard.import_map.clone();
        if req_norm.is_empty() || req_norm == entry_norm {
            if guard.manifest.is_js_entry() && req_norm.is_empty() {
                let html = synthesize_js_entry_html_with_options(
                    &guard.manifest.name,
                    entry_norm,
                    &origin,
                    &guard.import_map,
                    allow_loopback,
                );
                return ok_bytes(html.into_bytes(), "text/html; charset=utf-8", false);
            }
            let target = guard.app_dir.join(entry_norm);
            return match fs::read_to_string(&target) {
                Ok(raw) if !guard.manifest.is_js_entry() => {
                    let html = inject_runtime_head_with_options(
                        &raw,
                        &origin,
                        &guard.import_map,
                        Some(entry_norm),
                        allow_loopback,
                    );
                    ok_bytes(html.into_bytes(), "text/html; charset=utf-8", false)
                }
                Ok(raw) => serve_script_text(Path::new(entry_norm), &raw, &cfg),
                Err(e) => err_resp(StatusCode::NOT_FOUND, &format!("entry missing: {e}")),
            };
        }

        let rel = Path::new(req_norm);
        if rel.is_absolute() || rel.components().any(|c| matches!(c, Component::ParentDir)) {
            return err_resp(StatusCode::FORBIDDEN, "path traversal denied");
        }
        let Some((resolved_rel, full)) = resolve_disk_asset(&guard.app_dir, req_norm) else {
            return err_resp(StatusCode::NOT_FOUND, "not found");
        };
        let Ok(canon) = full.canonicalize() else {
            return err_resp(StatusCode::NOT_FOUND, "not found");
        };
        if !canon.starts_with(guard.policy.app_root()) {
            return err_resp(StatusCode::FORBIDDEN, "outside app root");
        }
        if transpiler::is_script_path(&canon) && !guard.manifest.is_raw_path(&resolved_rel) {
            return match fs::read_to_string(&canon) {
                Ok(raw) => serve_script_text(&resolved_rel, &raw, &cfg),
                Err(e) => err_resp(StatusCode::NOT_FOUND, &format!("read error: {e}")),
            };
        }
        match fs::read(&canon) {
            Ok(bytes) => {
                if canon
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.eq_ignore_ascii_case("css"))
                    .unwrap_or(false)
                    && !guard.import_map.is_empty()
                {
                    if let Ok(css_str) = std::str::from_utf8(&bytes) {
                        let rewritten = rewrite_bare_css_imports(css_str, &guard.import_map);
                        return ok_bytes(rewritten.into_bytes(), "text/css; charset=utf-8", false);
                    }
                }
                ok_bytes(bytes, mime_for_path(&canon), false)
            }
            Err(e) => err_resp(StatusCode::NOT_FOUND, &format!("read error: {e}")),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn serve_from_pak(
    pak: &PakArchive,
    app_name: &str,
    entry_norm: &str,
    is_js_entry: bool,
    req_norm: &str,
    origin: &str,
    import_map: &BTreeMap<String, String>,
    allow_loopback: bool,
) -> Response<Cow<'static, [u8]>> {
    if req_norm.is_empty() || req_norm == entry_norm {
        if is_js_entry && req_norm.is_empty() {
            let html = synthesize_js_entry_html_with_options(
                app_name,
                entry_norm,
                origin,
                import_map,
                allow_loopback,
            );
            return ok_bytes(html.into_bytes(), "text/html; charset=utf-8", false);
        }
        let Some(raw) = pak.get_text(entry_norm) else {
            return err_resp(StatusCode::NOT_FOUND, "packaged entry missing");
        };
        if !is_js_entry {
            let html = inject_runtime_head_with_options(
                &raw,
                origin,
                import_map,
                Some(entry_norm),
                allow_loopback,
            );
            return ok_bytes(html.into_bytes(), "text/html; charset=utf-8", false);
        }
        return ok_bytes(
            raw.into_bytes(),
            "application/javascript; charset=utf-8",
            false,
        );
    }
    if let Some(bytes) = pak.get(req_norm) {
        if req_norm.to_ascii_lowercase().ends_with(".css") && !import_map.is_empty() {
            if let Ok(css_str) = std::str::from_utf8(bytes) {
                let rewritten = rewrite_bare_css_imports(css_str, import_map);
                return ok_bytes(rewritten.into_bytes(), "text/css; charset=utf-8", false);
            }
        }
        return ok_bytes(bytes.to_vec(), mime_for_path(Path::new(req_norm)), false);
    }
    const EXTS: &[&str] = &[".tsx", ".ts", ".jsx", ".js", ".mts", ".mjs"];
    for ext in EXTS {
        let cand = format!("{req_norm}{ext}");
        if let Some(bytes) = pak.get(&cand) {
            return ok_bytes(bytes.to_vec(), mime_for_path(Path::new(&cand)), false);
        }
    }
    let trimmed = req_norm.trim_end_matches('/');
    for ext in EXTS {
        let cand = format!("{trimmed}/index{ext}");
        if let Some(bytes) = pak.get(&cand) {
            return ok_bytes(bytes.to_vec(), mime_for_path(Path::new(&cand)), false);
        }
    }
    err_resp(StatusCode::NOT_FOUND, "not found in app.pak")
}

#[cfg(feature = "dev-cli")]
fn resolve_disk_asset(app_dir: &Path, req_norm: &str) -> Option<(PathBuf, PathBuf)> {
    let direct = app_dir.join(req_norm);
    if direct.is_file() {
        return Some((PathBuf::from(req_norm), direct));
    }
    const EXTS: &[&str] = &[".tsx", ".ts", ".jsx", ".js", ".mts", ".mjs"];
    for ext in EXTS {
        let cand_rel = format!("{req_norm}{ext}");
        let cand = app_dir.join(&cand_rel);
        if cand.is_file() {
            return Some((PathBuf::from(cand_rel), cand));
        }
    }
    let trimmed = req_norm.trim_end_matches('/');
    for ext in EXTS {
        let cand_rel = format!("{trimmed}/index{ext}");
        let cand = app_dir.join(&cand_rel);
        if cand.is_file() {
            return Some((PathBuf::from(cand_rel), cand));
        }
    }
    None
}

/// Rewrites bare package `@import "pkg/file.css"` in user CSS stylesheets to `/__pkg__/<local>`.
fn rewrite_bare_css_imports(css: &str, import_map: &BTreeMap<String, String>) -> String {
    if !css.contains("@import") {
        return css.to_string();
    }
    let bytes = css.as_bytes();
    let len = bytes.len();
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    let mut i = 0usize;
    while i < len {
        // Skip CSS /* ... */ block comments so commented @import examples are never rewritten.
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(len);
            continue;
        }
        if bytes[i] == b'@' && bytes[i..].starts_with(b"@import") {
            let mut j = i + 7;
            while j < len && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < len && (bytes[j] == b'"' || bytes[j] == b'\'') {
                let q = bytes[j];
                let start = j + 1;
                if let Some(rel_end) = bytes[start..].iter().position(|&b| b == q) {
                    let end = start + rel_end;
                    if let Some(raw) = css.get(start..end) {
                        let spec = raw.trim();
                        if let Some(mapped) = import_map.get(spec) {
                            edits.push((start, end, mapped.clone()));
                        }
                    }
                    i = end + 1;
                    continue;
                }
            }
        }
        i += 1;
    }
    if edits.is_empty() {
        return css.to_string();
    }
    edits.sort_by_key(|a| std::cmp::Reverse(a.0));
    let mut out = css.to_string();
    for (s, e, rep) in edits {
        out.replace_range(s..e, &rep);
    }
    out
}

#[cfg(feature = "dev-cli")]
fn serve_script_text(
    rel_path: &Path,
    raw: &str,
    cfg: &TranspileConfig,
) -> Response<Cow<'static, [u8]>> {
    match transpiler::transpile_source(rel_path, raw, cfg) {
        Ok(js) => ok_bytes(
            js.into_bytes(),
            "application/javascript; charset=utf-8",
            false,
        ),
        Err(diags) => {
            let summary = diags
                .iter()
                .map(|d| format!("{}:{}:{}: {}", d.file, d.line, d.col, d.message))
                .collect::<Vec<_>>()
                .join("\n");
            err_resp(StatusCode::INTERNAL_SERVER_ERROR, &summary)
        }
    }
}

fn ok_bytes(
    body: Vec<u8>,
    content_type: &'static str,
    immutable: bool,
) -> Response<Cow<'static, [u8]>> {
    let cache = if immutable {
        "public, max-age=31536000, immutable"
    } else {
        "no-store"
    };
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", content_type)
        .header("Cache-Control", cache)
        .header("Access-Control-Allow-Origin", "*")
        .body(Cow::Owned(body))
        .unwrap()
}

fn err_resp(status: StatusCode, msg: &str) -> Response<Cow<'static, [u8]>> {
    Response::builder()
        .status(status)
        .header("Content-Type", "text/plain; charset=utf-8")
        .header("Cache-Control", "no-store")
        .body(Cow::Owned(msg.as_bytes().to_vec()))
        .unwrap()
}

fn mime_for_path(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" | "jsx" | "ts" | "mts" | "tsx" => "application/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "gif" => "image/gif",
        "ico" => "image/x-icon",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" | "oga" => "audio/ogg",
        "flac" => "audio/flac",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "wasm" => "application/wasm",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "eot" => "application/vnd.ms-fontobject",
        "xml" => "application/xml; charset=utf-8",
        "txt" | "md" | "csv" => "text/plain; charset=utf-8",
        "glb" => "model/gltf-binary",
        "gltf" => "model/gltf+json",
        _ => "application/octet-stream",
    }
}
