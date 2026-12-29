#[cfg(feature = "dev-cli")]
use crate::core::deps::PKG_SUBDIR;
use crate::core::html_inject::{
    inject_runtime_head_with_options, synthesize_js_entry_html_with_options,
};
use crate::core::pak::PakArchive;
#[cfg(feature = "dev-cli")]
use crate::core::transpiler::{self, TranspileConfig};
use crate::host::{app_origin_for_id, HostEvent, SharedAppState};
use http::{header, HeaderMap, Method, Response, StatusCode};
use percent_encoding::percent_decode_str;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::ops::Range;
#[cfg(feature = "dev-cli")]
use std::path::Component;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use tao::event_loop::EventLoopProxy;
use wry::http::Request;
use wry::RequestAsyncResponder;

pub const BRIDGE_JS: &str = include_str!("../../runtime-js/bridge.js");
pub const SYS_JS: &str = include_str!("../../runtime-js/sys.js");
#[cfg(feature = "dev-cli")]
pub const INSPECT_JS: &str = include_str!("../../runtime-js/inspect.js");

/// How the page asked for something, apart from its path.
struct Wanted {
    /// For a window or frame to show, as opposed to `fetch()`, scripts, images and the like.
    as_document: bool,
    head_only: bool,
    range: Option<String>,
}

impl Wanted {
    /// How the `Accept` header of a navigation starts in both WebKit and Chromium, which is the
    /// only thing that tells one here. Scripts may ask for `text/html` too, for fragments that they
    /// have to get as they are.
    const NAVIGATION: &str = "text/html,application/xhtml+xml,application/xml;";

    fn new(method: &Method, headers: &HeaderMap) -> Self {
        let text = |name| headers.get(name).and_then(|value| value.to_str().ok());
        Self {
            as_document: text(header::ACCEPT)
                .is_some_and(|accept| accept.starts_with(Self::NAVIGATION)),
            head_only: method == Method::HEAD,
            range: text(header::RANGE).map(str::to_string),
        }
    }
}

pub fn handle_protocol_request(
    state: Arc<RwLock<SharedAppState>>,
    proxy: &EventLoopProxy<HostEvent>,
    request: Request<Vec<u8>>,
    responder: RequestAsyncResponder,
) {
    let path_raw = request.uri().path().to_string();
    let query_raw = request.uri().query().unwrap_or("").to_string();
    let decoded = percent_decode_str(&path_raw)
        .decode_utf8_lossy()
        .into_owned();
    let wanted = Wanted::new(request.method(), request.headers());
    if let Some(scoped) = decoded.strip_prefix("/__fs__/") {
        serve_scoped_fs(&state, proxy, scoped, wanted, responder);
        return;
    }
    let resp = build_response(&state, &decoded, &query_raw, &wanted);
    #[cfg(feature = "dev-cli")]
    if resp.status().as_u16() >= 400 && decoded != "/favicon.ico" && !decoded.ends_with(".map") {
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
    wanted: &Wanted,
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
        _ => serve_app_asset(state, path, wanted),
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

/// Serves `<session token>/<path>`, off the main thread: these are the user's files, of any size
/// and on any volume.
fn serve_scoped_fs(
    state: &Arc<RwLock<SharedAppState>>,
    proxy: &EventLoopProxy<HostEvent>,
    scoped: &str,
    wanted: Wanted,
    responder: RequestAsyncResponder,
) {
    let Some((token, path)) = scoped.split_once('/') else {
        responder.respond(err_resp(StatusCode::BAD_REQUEST, "malformed /__fs__ path"));
        return;
    };
    let (policy, io) = match state.read() {
        Ok(guard) if token == guard.session_token => (guard.policy.clone(), guard.io.clone()),
        Ok(_) => {
            responder.respond(err_resp(StatusCode::FORBIDDEN, "invalid session token"));
            return;
        }
        Err(_) => {
            responder.respond(err_resp(
                StatusCode::INTERNAL_SERVER_ERROR,
                "state lock poisoned",
            ));
            return;
        }
    };
    let path = path.to_string();
    let proxy = proxy.clone();
    io.spawn_blocking(move || {
        let target = decode_scoped_fs_target(&path, &policy);
        let response = match policy.check_fs_read(&target) {
            Ok(canon) => serve_file(&canon, &wanted),
            Err(e) => err_resp(StatusCode::FORBIDDEN, &e.to_string()),
        };
        // The responder keeps the web view alive, which may only be let go on the main thread.
        let _ = proxy.send_event(HostEvent::AssetReady {
            responder,
            response,
        });
    });
}

fn serve_file(path: &Path, wanted: &Wanted) -> Response<Cow<'static, [u8]>> {
    let read = || -> std::io::Result<Response<Cow<'static, [u8]>>> {
        if !fs::metadata(path)?.is_file() {
            return Err(std::io::Error::other("not a file"));
        }
        let mut file = fs::File::open(path)?;
        let len = file.metadata()?.len();
        let part = Part::choose(wanted, len);
        let mut body = Vec::new();
        if let Some(range) = part.bytes_to_send(wanted, len) {
            let count = range.end - range.start;
            body.try_reserve_exact(count as usize)?;
            file.seek(SeekFrom::Start(range.start))?;
            file.take(count).read_to_end(&mut body)?;
        }
        Ok(part.respond(body, len, mime_for_path(path)))
    };
    read().unwrap_or_else(|e| err_resp(StatusCode::NOT_FOUND, &format!("read error: {e}")))
}

/// Serves bytes that are already in memory.
fn serve_bytes(bytes: &[u8], mime: &'static str, wanted: &Wanted) -> Response<Cow<'static, [u8]>> {
    let len = bytes.len() as u64;
    let part = Part::choose(wanted, len);
    let body = part
        .bytes_to_send(wanted, len)
        .map(|range| bytes[range.start as usize..range.end as usize].to_vec())
        .unwrap_or_default();
    part.respond(body, len, mime)
}

/// The piece of a file that answers a `Range` header. Players fetch a video in hundreds of small
/// ranges, so handing out the whole file each time would not do.
#[derive(Debug, PartialEq, Eq)]
enum Part {
    Whole,
    Range(Range<u64>),
    Unsatisfiable,
}

impl Part {
    /// An open-ended range (`bytes=N-`) comes from players that read a little of it and then ask
    /// again, so they get this much at a time.
    const OPEN_ENDED_BYTES: u64 = 8 * 1024 * 1024;

    fn choose(wanted: &Wanted, len: u64) -> Self {
        // Ranges in a form not handled here are ignored, which HTTP allows.
        let Some((first, last)) = wanted
            .range
            .as_deref()
            .and_then(|header| header.trim().strip_prefix("bytes="))
            .and_then(|spec| spec.split_once('-'))
        else {
            return Self::Whole;
        };
        let range = match (first.trim().parse::<u64>(), last.trim().parse::<u64>()) {
            (Ok(first), Ok(last)) if first <= last => first..len.min(last.saturating_add(1)),
            (Ok(first), Err(_)) if last.trim().is_empty() => {
                first..len.min(first.saturating_add(Self::OPEN_ENDED_BYTES))
            }
            (Err(_), Ok(count)) if first.trim().is_empty() => len.saturating_sub(count)..len,
            _ => return Self::Whole,
        };
        if range.is_empty() {
            Self::Unsatisfiable
        } else {
            Self::Range(range)
        }
    }

    fn bytes_to_send(&self, wanted: &Wanted, len: u64) -> Option<Range<u64>> {
        match self {
            _ if wanted.head_only => None,
            Self::Whole => Some(0..len),
            Self::Range(range) => Some(range.clone()),
            Self::Unsatisfiable => None,
        }
    }

    fn respond(self, body: Vec<u8>, len: u64, mime: &'static str) -> Response<Cow<'static, [u8]>> {
        let response = Response::builder()
            .header(header::CONTENT_TYPE, mime)
            .header(header::CACHE_CONTROL, "no-store")
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*");
        let response = match self {
            Self::Whole => response.header(header::CONTENT_LENGTH, len),
            Self::Range(range) => response
                .status(StatusCode::PARTIAL_CONTENT)
                .header(header::CONTENT_LENGTH, range.end - range.start)
                .header(
                    header::CONTENT_RANGE,
                    format!("bytes {}-{}/{len}", range.start, range.end - 1),
                ),
            Self::Unsatisfiable => response
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{len}")),
        };
        response.body(Cow::Owned(body)).unwrap()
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
    wanted: &Wanted,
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
            wanted,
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
        let mime = mime_for_path(&canon);
        if mime == HTML && wanted.as_document {
            return match fs::read(&canon) {
                Ok(bytes) => serve_document(&bytes, &origin, &guard.import_map, allow_loopback),
                Err(e) => err_resp(StatusCode::NOT_FOUND, &format!("read error: {e}")),
            };
        }
        if mime == CSS && !guard.import_map.is_empty() {
            if let Ok(css) = fs::read_to_string(&canon) {
                let rewritten = rewrite_bare_css_imports(&css, &guard.import_map);
                return ok_bytes(rewritten.into_bytes(), CSS, false);
            }
        }
        serve_file(&canon, wanted)
    }
}

/// Serves an HTML page other than the entry, for a child window or a frame, with the same bridge,
/// import map and content security policy as the entry.
fn serve_document(
    html: &[u8],
    origin: &str,
    import_map: &BTreeMap<String, String>,
    allow_loopback: bool,
) -> Response<Cow<'static, [u8]>> {
    let html = inject_runtime_head_with_options(
        &String::from_utf8_lossy(html),
        origin,
        import_map,
        None,
        allow_loopback,
    );
    ok_bytes(html.into_bytes(), HTML, false)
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
    wanted: &Wanted,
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
        let mime = mime_for_path(Path::new(req_norm));
        if mime == HTML && wanted.as_document {
            return serve_document(bytes, origin, import_map, allow_loopback);
        }
        if mime == CSS && !import_map.is_empty() {
            if let Ok(css_str) = std::str::from_utf8(bytes) {
                let rewritten = rewrite_bare_css_imports(css_str, import_map);
                return ok_bytes(rewritten.into_bytes(), CSS, false);
            }
        }
        return serve_bytes(bytes, mime, wanted);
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

const HTML: &str = "text/html; charset=utf-8";
const CSS: &str = "text/css; charset=utf-8";

fn mime_for_path(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "html" | "htm" => HTML,
        "js" | "mjs" | "jsx" | "ts" | "mts" | "tsx" => "application/javascript; charset=utf-8",
        "css" => CSS,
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn wanted(method: Method, headers: &[(header::HeaderName, &'static str)]) -> Wanted {
        let headers = headers
            .iter()
            .map(|(name, value)| (name.clone(), value.parse().unwrap()))
            .collect();
        Wanted::new(&method, &headers)
    }

    fn range(spec: &'static str) -> Wanted {
        wanted(Method::GET, &[(header::RANGE, spec)])
    }

    #[test]
    fn picks_the_range_a_player_asks_for() {
        let choose = |spec, len| Part::choose(&range(spec), len);
        assert_eq!(choose("bytes=0-1", 100), Part::Range(0..2));
        assert_eq!(choose("bytes=90-500", 100), Part::Range(90..100));
        assert_eq!(choose("bytes=-5", 100), Part::Range(95..100));
        assert_eq!(choose("bytes=-500", 100), Part::Range(0..100));
        assert_eq!(choose("bytes=40-", 100), Part::Range(40..100));
        let huge = 100 * Part::OPEN_ENDED_BYTES;
        assert_eq!(
            choose("bytes=40-", huge),
            Part::Range(40..40 + Part::OPEN_ENDED_BYTES)
        );

        for past_the_end in ["bytes=100-", "bytes=100-200", "bytes=-0"] {
            assert_eq!(choose(past_the_end, 100), Part::Unsatisfiable);
        }
        assert_eq!(choose("bytes=0-", 0), Part::Unsatisfiable);

        for ignored in [
            "bytes=0-1,4-5",
            "bytes=9-3",
            "bytes=-",
            "bytes=a-b",
            "lines=0-1",
        ] {
            assert_eq!(choose(ignored, 100), Part::Whole, "{ignored}");
        }
        assert_eq!(Part::choose(&wanted(Method::GET, &[]), 100), Part::Whole);
    }

    #[test]
    fn serves_files_whole_and_in_parts() {
        let dir = std::env::temp_dir().join(format!("potto-serve-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("clip.mp4");
        fs::write(&file, b"0123456789").unwrap();

        let whole = serve_file(&file, &wanted(Method::GET, &[]));
        assert_eq!(whole.status(), StatusCode::OK);
        assert_eq!(whole.body().as_ref(), b"0123456789");
        assert_eq!(whole.headers()[header::ACCEPT_RANGES], "bytes");
        assert_eq!(whole.headers()[header::CONTENT_TYPE], "video/mp4");

        let part = serve_file(&file, &range("bytes=2-4"));
        assert_eq!(part.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(part.body().as_ref(), b"234");
        assert_eq!(part.headers()[header::CONTENT_RANGE], "bytes 2-4/10");
        assert_eq!(part.headers()[header::CONTENT_LENGTH], "3");

        let past = serve_file(&file, &range("bytes=10-"));
        assert_eq!(past.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(past.headers()[header::CONTENT_RANGE], "bytes */10");

        let head = serve_file(&file, &wanted(Method::HEAD, &[]));
        assert_eq!(head.status(), StatusCode::OK);
        assert!(head.body().is_empty());
        assert_eq!(head.headers()[header::CONTENT_LENGTH], "10");

        assert_eq!(
            serve_file(&dir, &wanted(Method::GET, &[])).status(),
            StatusCode::NOT_FOUND
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn packaged_pages_get_the_bridge_when_shown_but_not_when_fetched() {
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let page = "<html><head><title>Settings</title></head><body></body></html>";
        for (name, content) in [("index.html", "<html></html>"), ("settings.html", page)] {
            zip.start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(content.as_bytes()).unwrap();
        }
        let pak = PakArchive::from_bytes(&zip.finish().unwrap().into_inner()).unwrap();
        let serve = |accept| {
            let response = serve_from_pak(
                &pak,
                "App",
                "index.html",
                false,
                "settings.html",
                "potto://dev.test",
                &BTreeMap::new(),
                false,
                &wanted(Method::GET, &[(header::ACCEPT, accept)]),
            );
            assert_eq!(response.status(), StatusCode::OK);
            String::from_utf8(response.body().to_vec()).unwrap()
        };

        for navigation in [
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,*/*;q=0.8",
        ] {
            let shown = serve(navigation);
            assert!(shown.contains("/__potto__/bridge.js"), "got: {shown}");
            assert!(shown.contains("Content-Security-Policy"), "got: {shown}");
        }
        for script in ["*/*", "text/html, */*", "text/html, application/xhtml+xml"] {
            assert_eq!(serve(script), page, "{script}");
        }
    }
}
