use crate::pack::{run_pack, PackOptions};
use anyhow::{Context, Result};
use percent_encoding::percent_decode_str;
use serde_json::json;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const MAX_HTTP_HEAD_BYTES: usize = 16 * 1024;
const HTTP_READ_TIMEOUT: Duration = Duration::from_secs(5);

/// Zero-Node static HTTP/1.1 preview server (`potto serve [dir] [--port 4173]`).
/// If `dir` contains `app.toml`, exports a fresh static Web build into `.potto/web-preview`
/// first; otherwise serves `dir` directly as a static Web directory.
pub fn run_serve(dir: PathBuf, host: String, port: u16, json_mode: bool) -> Result<()> {
    let canon = dir
        .canonicalize()
        .with_context(|| format!("directory not found: {}", dir.display()))?;

    let serve_root = if canon.join("app.toml").is_file() {
        let preview_parent = canon.join(".potto/web-preview");
        let res = run_pack(PackOptions {
            app_dir: canon.clone(),
            target: "web".into(),
            out_dir: preview_parent,
            runtime_bin: None,
            sign_identity: None,
            dmg: false,
            notarize_profile: None,
            installer: false,
            download_runtime: false,
        })?;
        PathBuf::from(
            res["output"]
                .as_str()
                .context("web export missing output directory")?,
        )
    } else {
        canon
    };

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;

    rt.block_on(async move {
        let addr = format!("{host}:{port}");
        let listener = TcpListener::bind(&addr)
            .await
            .with_context(|| format!("failed to bind {addr}"))?;
        let bound = listener.local_addr()?;
        let url = format!("http://{}:{}", host, bound.port());

        if json_mode {
            println!(
                "{}",
                json!({ "ok": true, "url": url, "root": serve_root.to_string_lossy() })
            );
        } else {
            println!("potto serve listening on {url} (root: {})", serve_root.display());
        }

        loop {
            let (mut stream, _) = listener.accept().await?;
            let root = serve_root.clone();
            tokio::spawn(async move {
                let Ok(Some(req_bytes)) = read_http_head(&mut stream).await else { return };
                let req_str = String::from_utf8_lossy(&req_bytes);
                let first_line = req_str.lines().next().unwrap_or("");
                let mut parts = first_line.split_whitespace();
                let method = parts.next().unwrap_or("GET");
                let raw_target = parts.next().unwrap_or("/");
                if method != "GET" && method != "HEAD" {
                    let _ = stream
                        .write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                    return;
                }

                let raw_path = raw_target.split('?').next().unwrap_or("/");
                let decoded = percent_decode_str(raw_path).decode_utf8_lossy().into_owned();
                let (status, mime, body) = resolve_static(&root, &decoded);
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                if method == "GET" {
                    let _ = stream.write_all(&body).await;
                }
            });
        }
    })
}

async fn read_http_head<R: AsyncRead + Unpin>(stream: &mut R) -> Result<Option<Vec<u8>>> {
    let mut out = Vec::with_capacity(1024);
    let mut chunk = [0u8; 2048];
    loop {
        let n = tokio::time::timeout(HTTP_READ_TIMEOUT, stream.read(&mut chunk))
            .await
            .map_err(|_| anyhow::anyhow!("HTTP header read timeout"))??;
        if n == 0 {
            return Ok(if out.is_empty() { None } else { Some(out) });
        }
        out.extend_from_slice(&chunk[..n]);
        if out.windows(4).any(|w| w == b"\r\n\r\n") {
            return Ok(Some(out));
        }
        if out.len() >= MAX_HTTP_HEAD_BYTES {
            return Ok(Some(out));
        }
    }
}

fn resolve_static(root: &Path, req_path: &str) -> (&'static str, &'static str, Vec<u8>) {
    let trimmed = req_path.trim_start_matches('/');
    let rel = if trimmed.is_empty() {
        PathBuf::from("index.html")
    } else {
        PathBuf::from(trimmed)
    };
    if rel.is_absolute() || rel.components().any(|c| matches!(c, Component::ParentDir)) {
        return (
            "403 Forbidden",
            "text/plain; charset=utf-8",
            b"forbidden".to_vec(),
        );
    }
    let candidate = root.join(&rel);
    let target = if candidate.is_file() {
        candidate
    } else if candidate.is_dir() && candidate.join("index.html").is_file() {
        candidate.join("index.html")
    } else if !trimmed.contains('.') && root.join("index.html").is_file() {
        // SPA history fallback for extensionless client routes
        root.join("index.html")
    } else {
        return (
            "404 Not Found",
            "text/plain; charset=utf-8",
            b"not found".to_vec(),
        );
    };

    // Canonicalize both root and target to defeat symlink escapes outside the static root.
    let Ok(canon_root) = root.canonicalize() else {
        return (
            "500 Internal Server Error",
            "text/plain; charset=utf-8",
            b"root error".to_vec(),
        );
    };
    let Ok(canon_target) = target.canonicalize() else {
        return (
            "404 Not Found",
            "text/plain; charset=utf-8",
            b"not found".to_vec(),
        );
    };
    let Ok(inside) = canon_target.strip_prefix(&canon_root) else {
        return (
            "403 Forbidden",
            "text/plain; charset=utf-8",
            b"forbidden".to_vec(),
        );
    };
    // Files like `.env` and `.git/config` are not part of a website.
    let is_hidden = |part: Component| {
        let name = part.as_os_str().to_string_lossy();
        name.starts_with('.') && name != ".well-known"
    };
    if inside.components().any(is_hidden) {
        return (
            "404 Not Found",
            "text/plain; charset=utf-8",
            b"not found".to_vec(),
        );
    }

    match fs::read(&canon_target) {
        Ok(bytes) => ("200 OK", mime_for(&canon_target), bytes),
        Err(_) => (
            "500 Internal Server Error",
            "text/plain; charset=utf-8",
            b"read error".to_vec(),
        ),
    }
}

fn mime_for(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" => "application/javascript; charset=utf-8",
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn resolve_static_blocks_symlink_escape_and_supports_spa_fallback() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("potto-serve-test-{nanos}"));
        let root = base.join("public");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("index.html"), "<h1>SPA</h1>").unwrap();
        let secret = base.join("secret.txt");
        fs::write(&secret, "TOP_SECRET").unwrap();

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&secret, root.join("leak.txt")).unwrap();
            let (status, _, _) = resolve_static(&root, "/leak.txt");
            assert_eq!(status, "403 Forbidden");
        }

        let (st_ok, mime_ok, body_ok) = resolve_static(&root, "/index.html");
        assert_eq!(st_ok, "200 OK");
        assert!(mime_ok.starts_with("text/html"));
        assert_eq!(body_ok, b"<h1>SPA</h1>");

        let (st_spa, _, body_spa) = resolve_static(&root, "/dashboard/settings");
        assert_eq!(st_spa, "200 OK");
        assert_eq!(body_spa, b"<h1>SPA</h1>");

        let (st_trav, _, _) = resolve_static(&root, "/../secret.txt");
        assert_eq!(st_trav, "403 Forbidden");

        for dir in [".git", ".well-known"] {
            fs::create_dir_all(root.join(dir)).unwrap();
            fs::write(root.join(dir).join("config"), "x").unwrap();
        }
        fs::write(root.join(".env"), "KEY=1").unwrap();
        for (path, status) in [
            ("/.env", "404 Not Found"),
            ("/.git/config", "404 Not Found"),
            ("/.well-known/config", "200 OK"),
        ] {
            assert_eq!(resolve_static(&root, path).0, status, "{path}");
        }

        let _ = fs::remove_dir_all(&base);
    }
}
