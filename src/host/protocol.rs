use crate::core::html_inject::{inject_runtime_head, synthesize_js_entry_html};
use crate::core::pak::PakArchive;
use crate::core::transpiler;
use crate::host::{app_origin, SharedAppState};
use http::{Response, StatusCode};
use percent_encoding::percent_decode_str;
use std::borrow::Cow;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, RwLock};
use wry::http::Request;
use wry::RequestAsyncResponder;

pub const BRIDGE_JS: &str = include_str!("../../runtime-js/bridge.js");
pub const SYS_JS: &str = include_str!("../../runtime-js/sys.js");
pub const INSPECT_JS: &str = include_str!("../../runtime-js/inspect.js");

pub fn handle_protocol_request(
    state: Arc<RwLock<SharedAppState>>,
    request: Request<Vec<u8>>,
    responder: RequestAsyncResponder,
) {
    let path_raw = request.uri().path().to_string();
    let decoded = percent_decode_str(&path_raw)
        .decode_utf8_lossy()
        .into_owned();
    let resp = build_response(&state, &decoded);
    responder.respond(resp);
}

fn build_response(state: &Arc<RwLock<SharedAppState>>, path: &str) -> Response<Cow<'static, [u8]>> {
    match path {
        "/__potto__/bridge.js" => ok_bytes(BRIDGE_JS.as_bytes().to_vec(), "application/javascript; charset=utf-8"),
        "/__potto__/sys.js" => ok_bytes(SYS_JS.as_bytes().to_vec(), "application/javascript; charset=utf-8"),
        "/__potto__/inspect.js" => ok_bytes(INSPECT_JS.as_bytes().to_vec(), "application/javascript; charset=utf-8"),
        p if p.starts_with("/__fs__/") => serve_scoped_fs(state, p),
        _ => serve_app_asset(state, path),
    }
}

fn serve_scoped_fs(state: &Arc<RwLock<SharedAppState>>, path: &str) -> Response<Cow<'static, [u8]>> {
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
    let target = if cfg!(unix) && !rel_or_abs.starts_with('/') && !rel_or_abs.starts_with('.') {
        let as_rel = Path::new(rel_or_abs);
        if guard.policy.check_fs_read(as_rel).is_ok() {
            as_rel.to_path_buf()
        } else {
            PathBuf::from(format!("/{rel_or_abs}"))
        }
    } else {
        PathBuf::from(rel_or_abs)
    };
    match guard.policy.check_fs_read(&target) {
        Ok(canon) => match fs::read(&canon) {
            Ok(bytes) => ok_bytes(bytes, mime_for_path(&canon)),
            Err(e) => err_resp(StatusCode::NOT_FOUND, &format!("read error: {e}")),
        },
        Err(e) => err_resp(StatusCode::FORBIDDEN, &e.to_string()),
    }
}

fn serve_app_asset(state: &Arc<RwLock<SharedAppState>>, req_path: &str) -> Response<Cow<'static, [u8]>> {
    let guard = match state.read() {
        Ok(g) => g,
        Err(_) => return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "state lock poisoned"),
    };
    let origin = app_origin();
    let entry_norm = guard.manifest.entry.trim_start_matches("./").trim_start_matches('/');
    let req_norm = req_path.trim_start_matches('/');

    // Embedded standalone app.pak mode (serves directly from RAM)
    if let Some(ref pak) = guard.pak {
        return serve_from_pak(pak, &guard.manifest.name, entry_norm, guard.manifest.is_js_entry(), req_norm, origin);
    }

    if req_norm.is_empty() || req_norm == entry_norm {
        if guard.manifest.is_js_entry() && req_norm.is_empty() {
            let html = synthesize_js_entry_html(&guard.manifest.name, entry_norm, origin);
            return ok_bytes(html.into_bytes(), "text/html; charset=utf-8");
        }
        let target = guard.app_dir.join(entry_norm);
        return match fs::read_to_string(&target) {
            Ok(raw) if !guard.manifest.is_js_entry() => {
                let html = inject_runtime_head(&raw, origin);
                ok_bytes(html.into_bytes(), "text/html; charset=utf-8")
            }
            Ok(raw) => serve_script_text(Path::new(entry_norm), &raw),
            Err(e) => err_resp(StatusCode::NOT_FOUND, &format!("entry missing: {e}")),
        };
    }

    let rel = Path::new(req_norm);
    if rel.is_absolute() || rel.components().any(|c| matches!(c, Component::ParentDir)) {
        return err_resp(StatusCode::FORBIDDEN, "path traversal denied");
    }
    let full = guard.app_dir.join(rel);
    let Ok(canon) = full.canonicalize() else {
        return err_resp(StatusCode::NOT_FOUND, "not found");
    };
    if !canon.starts_with(guard.policy.app_root()) {
        return err_resp(StatusCode::FORBIDDEN, "outside app root");
    }
    if transpiler::is_ts_path(&canon) {
        return match fs::read_to_string(&canon) {
            Ok(raw) => serve_script_text(rel, &raw),
            Err(e) => err_resp(StatusCode::NOT_FOUND, &format!("read error: {e}")),
        };
    }
    match fs::read(&canon) {
        Ok(bytes) => ok_bytes(bytes, mime_for_path(&canon)),
        Err(e) => err_resp(StatusCode::NOT_FOUND, &format!("read error: {e}")),
    }
}

fn serve_from_pak(
    pak: &PakArchive,
    app_name: &str,
    entry_norm: &str,
    is_js_entry: bool,
    req_norm: &str,
    origin: &str,
) -> Response<Cow<'static, [u8]>> {
    if req_norm.is_empty() || req_norm == entry_norm {
        if is_js_entry && req_norm.is_empty() {
            let html = synthesize_js_entry_html(app_name, entry_norm, origin);
            return ok_bytes(html.into_bytes(), "text/html; charset=utf-8");
        }
        let Some(raw) = pak.get_text(entry_norm) else {
            return err_resp(StatusCode::NOT_FOUND, "packaged entry missing");
        };
        if !is_js_entry {
            let html = inject_runtime_head(&raw, origin);
            return ok_bytes(html.into_bytes(), "text/html; charset=utf-8");
        }
        return ok_bytes(raw.into_bytes(), "application/javascript; charset=utf-8");
    }
    match pak.get(req_norm) {
        Some(bytes) => ok_bytes(bytes.to_vec(), mime_for_path(Path::new(req_norm))),
        None => err_resp(StatusCode::NOT_FOUND, "not found in app.pak"),
    }
}

fn serve_script_text(rel_path: &Path, raw: &str) -> Response<Cow<'static, [u8]>> {
    match transpiler::transpile_source(rel_path, raw) {
        Ok(js) => ok_bytes(js.into_bytes(), "application/javascript; charset=utf-8"),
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

fn ok_bytes(body: Vec<u8>, content_type: &'static str) -> Response<Cow<'static, [u8]>> {
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", content_type)
        .header("Cache-Control", "no-store")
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
    match path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase().as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" | "ts" | "mts" | "tsx" => "application/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "ico" => "image/x-icon",
        "wasm" => "application/wasm",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "txt" | "md" | "csv" => "text/plain; charset=utf-8",
        "glb" => "model/gltf-binary",
        _ => "application/octet-stream",
    }
}
