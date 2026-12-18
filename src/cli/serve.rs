use crate::pack::{run_pack, PackOptions};
use anyhow::{Context, Result};
use percent_encoding::percent_decode_str;
use serde_json::json;
use std::fs;
use std::path::{Component, Path, PathBuf};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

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
                let mut buf = [0u8; 8192];
                let Ok(n) = stream.read(&mut buf).await else { return };
                if n == 0 {
                    return;
                }
                let req_str = String::from_utf8_lossy(&buf[..n]);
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
                    "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nAccess-Control-Allow-Origin: *\r\nConnection: close\r\n\r\n",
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

fn resolve_static(root: &Path, req_path: &str) -> (&'static str, &'static str, Vec<u8>) {
    let trimmed = req_path.trim_start_matches('/');
    let rel = if trimmed.is_empty() {
        PathBuf::from("index.html")
    } else {
        PathBuf::from(trimmed)
    };
    if rel.is_absolute() || rel.components().any(|c| matches!(c, Component::ParentDir)) {
        return ("403 Forbidden", "text/plain; charset=utf-8", b"forbidden".to_vec());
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
        return ("404 Not Found", "text/plain; charset=utf-8", b"not found".to_vec());
    };

    match fs::read(&target) {
        Ok(bytes) => ("200 OK", mime_for(&target), bytes),
        Err(_) => ("500 Internal Server Error", "text/plain; charset=utf-8", b"read error".to_vec()),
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
        "gif" => "image/gif",
        "ico" => "image/x-icon",
        "wasm" => "application/wasm",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "txt" | "md" | "csv" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}
