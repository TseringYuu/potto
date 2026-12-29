//! Transport of packaged apps: the system's curl, which keeps a TLS stack out of `potto-runtime`.

use super::{system_proxy, FetchRequest, Response};
use crate::sys::child::ManagedChild;
use crate::sys::exec::configure_no_window;
use crate::sys::{lock, page, SysError};
use http::header::{self, HeaderMap, HeaderName, HeaderValue};
use http::Method;
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::{ChildStdout, Command};
use tokio::task::JoinHandle;

const MAX_HEAD_BYTES: usize = 64 * 1024;
/// Microsoft builds the curl that ships with Windows without zlib, and it rejects the option.
const CAN_DECOMPRESS: bool = cfg!(not(target_os = "windows"));

/// Every curl still running, so that quitting ends it: a stream may otherwise go on for minutes.
static RUNNING: OnceLock<Mutex<HashMap<u64, Arc<ManagedChild>>>> = OnceLock::new();
static NEXT_CURL: AtomicU64 = AtomicU64::new(1);

fn running() -> &'static Mutex<HashMap<u64, Arc<ManagedChild>>> {
    RUNNING.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Dropping it ends the transfer.
struct RunningCurl {
    id: u64,
    child: Arc<ManagedChild>,
}

impl RunningCurl {
    fn register(child: ManagedChild) -> Result<Self, SysError> {
        let mut reg = lock(running());
        if page::is_shutting_down() {
            return Err(("CANCELLED", "the app is quitting".into()));
        }
        let id = NEXT_CURL.fetch_add(1, Ordering::Relaxed);
        let child = Arc::new(child);
        reg.insert(id, child.clone());
        Ok(Self { id, child })
    }
}

impl Drop for RunningCurl {
    fn drop(&mut self) {
        self.child.kill_now();
        lock(running()).remove(&self.id);
    }
}

pub(super) fn shut_down() {
    if let Some(reg) = RUNNING.get() {
        for (_, child) in lock(reg).drain() {
            child.kill_now();
        }
    }
}

pub(super) struct Body {
    curl: RunningCurl,
    stdout: ChildStdout,
    /// Taken once curl has exited.
    stderr: Option<JoinHandle<String>>,
    /// Body bytes that arrived together with the headers.
    buffered: Vec<u8>,
}

impl Body {
    pub(super) async fn chunk(&mut self) -> Result<Option<Vec<u8>>, SysError> {
        if !self.buffered.is_empty() {
            return Ok(Some(std::mem::take(&mut self.buffered)));
        }
        self.read().await
    }

    /// `None` only if curl also reports success; a transfer that broke off closes stdout as well.
    async fn read(&mut self) -> Result<Option<Vec<u8>>, SysError> {
        let mut chunk = vec![0u8; 16 * 1024];
        let n = self
            .stdout
            .read(&mut chunk)
            .await
            .map_err(|e| ("NET_ERROR", format!("reading from curl failed: {e}")))?;
        if n > 0 {
            chunk.truncate(n);
            return Ok(Some(chunk));
        }
        let status = self.curl.child.wait_exit(Duration::from_secs(5)).await;
        if status.is_some_and(|s| s.success()) {
            return Ok(None);
        }
        let mut reason = String::new();
        if let Some(stderr) = self.stderr.take() {
            reason = stderr.await.unwrap_or_default();
        }
        let reason = match reason.trim() {
            "" => "HTTP request failed",
            text => text,
        };
        Err(("NET_ERROR", reason.to_string()))
    }
}

pub(super) async fn send(req: &FetchRequest, within: Duration) -> Result<Response, SysError> {
    let mut cmd = Command::new(curl_path());
    cmd.args(curl_args(req, within, proxy_for(req).as_deref()))
        .stdin(if req.body.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    configure_no_window(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| ("NET_ERROR", format!("failed to run system curl: {e}")))?;
    let stdout = child
        .stdout
        .take()
        .ok_or(("INTERNAL", "curl missing stdout pipe".into()))?;
    let stderr = child.stderr.take();

    let curl = RunningCurl::register(ManagedChild::new(child))?;
    if let (Some(stdin), Some(body)) = (curl.child.stdin(), &req.body) {
        // If curl cannot even connect it stops reading; its own error says more than a broken pipe.
        let _ = stdin.push(body.clone());
    }
    curl.child.close_stdin();

    let stderr = tokio::spawn(async move {
        let mut text = Vec::new();
        if let Some(mut pipe) = stderr {
            let _ = pipe.read_to_end(&mut text).await;
        }
        String::from_utf8_lossy(&text).into_owned()
    });
    let mut body = Body {
        curl,
        stdout,
        stderr: Some(stderr),
        buffered: Vec::new(),
    };

    let mut received = Vec::new();
    loop {
        if let Some((status, mut headers, body_start)) = parse_head(&received) {
            if asks_for_compression(req) && headers.contains_key(header::CONTENT_ENCODING) {
                headers.remove(header::CONTENT_ENCODING);
                headers.remove(header::CONTENT_LENGTH);
            }
            body.buffered = received.split_off(body_start);
            return Ok(Response {
                status,
                headers,
                body,
            });
        }
        if received.len() > MAX_HEAD_BYTES {
            return Err(("NET_ERROR", "HTTP response headers exceeded 64KB".into()));
        }
        match body.read().await? {
            Some(chunk) => received.extend_from_slice(&chunk),
            None => return Err(("NET_ERROR", "the server sent no HTTP response".into())),
        }
    }
}

/// By full path, so a `curl` that merely comes first in `PATH` is never used.
fn curl_path() -> PathBuf {
    if cfg!(target_os = "windows") {
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
        let system = PathBuf::from(root).join("System32").join("curl.exe");
        if system.is_file() {
            return system;
        }
        return PathBuf::from("curl.exe");
    }
    let system = PathBuf::from("/usr/bin/curl");
    if system.is_file() {
        return system;
    }
    PathBuf::from("curl")
}

/// Compressing a byte range would leave a fragment nobody can decode.
fn asks_for_compression(req: &FetchRequest) -> bool {
    CAN_DECOMPRESS && !req.headers.contains_key(header::RANGE)
}

/// curl only knows the proxy variables, which an app started from the Finder or Explorer never
/// sees. Where none is set, use the proxy configured in the system settings.
fn proxy_for(req: &FetchRequest) -> Option<String> {
    let set = |name: &str| std::env::var_os(name).is_some_and(|v| !v.is_empty());
    let from_env = match req.url.scheme() {
        "https" => set("https_proxy") || set("HTTPS_PROXY"),
        _ => set("http_proxy"),
    };
    if req.is_loopback() || from_env || set("all_proxy") || set("ALL_PROXY") {
        return None;
    }
    system_proxy::for_url(&req.url)
}

fn curl_args(req: &FetchRequest, within: Duration, proxy: Option<&str>) -> Vec<String> {
    let mut args: Vec<String> = [
        // Must come first: keeps the user's ~/.curlrc out of the app's requests.
        "-q",
        "--silent",
        "--show-error",
        "--include",
        "--suppress-connect-headers",
        "--no-buffer",
        // Otherwise `?ids={1,2}` or `[1-3]` turns into several requests.
        "--globoff",
        "--max-time",
    ]
    .map(String::from)
    .to_vec();
    args.push(format!("{:.3}", within.as_secs_f64()));

    let mut add = |option: &str, value: String| args.extend([option.to_string(), value]);
    if req.is_loopback() {
        add("--noproxy", "*".into());
    } else if let Some(proxy) = proxy {
        add("--proxy", proxy.into());
    }
    for (name, value) in &req.headers {
        let value = String::from_utf8_lossy(value.as_bytes());
        add(
            "--header",
            if value.is_empty() {
                // `Name:` would remove the header instead of sending it empty.
                format!("{name};")
            } else {
                format!("{name}: {value}")
            },
        );
    }
    if req.body.is_some() {
        add("--data-binary", "@-".into());
        if !req.headers.contains_key(header::CONTENT_TYPE) {
            // curl would claim the body is a submitted form.
            add("--header", "Content-Type:".into());
        }
        if !req.headers.contains_key(header::EXPECT) {
            add("--header", "Expect:".into());
        }
    }
    if req.method != Method::HEAD {
        add("--request", req.method.to_string());
    }
    add("--url", req.url.to_string());

    if req.method == Method::HEAD {
        // `--request HEAD` would wait for a body that never comes.
        args.push("--head".into());
    }
    if asks_for_compression(req) {
        args.push("--compressed".into());
    }
    args
}

/// The final response's status, headers and the offset of its body, or `None` while the headers are
/// still incomplete. Skips interim responses such as `100 Continue` and `103 Early Hints`.
fn parse_head(raw: &[u8]) -> Option<(u16, HeaderMap, usize)> {
    let mut status: Option<u16> = None;
    let mut headers = HeaderMap::new();
    let mut pos = 0;
    while let Some(len) = raw[pos..].iter().position(|b| *b == b'\n') {
        let line = raw[pos..pos + len].trim_ascii_end();
        pos += len + 1;
        let Some(code) = status else {
            let code = String::from_utf8_lossy(line)
                .split_whitespace()
                .nth(1)
                .and_then(|code| code.parse().ok());
            status = Some(code.unwrap_or(0));
            continue;
        };
        if !line.is_empty() {
            if let Some((name, value)) = split_header(line) {
                headers.append(name, value);
            }
        } else if (100..200).contains(&code) {
            status = None;
            headers.clear();
        } else {
            return Some((code, headers, pos));
        }
    }
    None
}

fn split_header(line: &[u8]) -> Option<(HeaderName, HeaderValue)> {
    let colon = line.iter().position(|b| *b == b':')?;
    let name = HeaderName::from_bytes(&line[..colon]).ok()?;
    let value = HeaderValue::from_bytes(line[colon + 1..].trim_ascii()).ok()?;
    Some((name, value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn args_for(params: serde_json::Value, proxy: Option<&str>) -> Vec<String> {
        let req = FetchRequest::parse(&params, 1_000, 60_000).unwrap();
        curl_args(&req, Duration::from_millis(1_500), proxy)
    }

    fn has(args: &[String], option: &str, value: &str) -> bool {
        args.windows(2).any(|w| w[0] == option && w[1] == value)
    }

    #[test]
    fn skips_interim_responses_and_waits_for_the_whole_head() {
        let raw = b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 103 Early Hints\r\nLink: </a.css>\r\n\r\nHTTP/2 200 \r\nContent-Type: application/json\r\nX-Test: ok\r\n\r\n{\"hi\":1}";
        let (status, headers, body_start) = parse_head(raw).unwrap();
        assert_eq!(status, 200);
        assert_eq!(headers["content-type"], "application/json");
        assert_eq!(headers["x-test"], "ok");
        assert!(!headers.contains_key("link"));
        assert_eq!(&raw[body_start..], b"{\"hi\":1}");
        assert!(parse_head(&raw[..body_start - 1]).is_none());
        assert!(parse_head(b"HTTP/1.1 200 OK\nA: b\n\nx").is_some());
    }

    #[test]
    fn passes_requests_to_curl_without_letting_it_reinterpret_them() {
        let args = args_for(
            json!({
                "url": "https://api.example.com/x?ids={1,2}",
                "method": "post",
                "headers": { "X-Empty": "", "Authorization": "Bearer t" },
                "body": "{}",
            }),
            Some("http://127.0.0.1:7890"),
        );
        assert_eq!(args[0], "-q");
        assert!(args.iter().any(|a| a == "--globoff"));
        assert!(has(&args, "--max-time", "1.500"));
        assert!(has(&args, "--request", "POST"));
        assert!(has(&args, "--header", "x-empty;"));
        assert!(has(&args, "--header", "authorization: Bearer t"));
        assert!(has(&args, "--header", "Content-Type:"));
        assert!(has(&args, "--proxy", "http://127.0.0.1:7890"));
        assert!(has(&args, "--url", "https://api.example.com/x?ids={1,2}"));
        assert!(
            !args.iter().any(|a| a.contains("{}")),
            "body stays off argv"
        );

        let local = args_for(
            json!({ "url": "http://localhost:1/", "method": "HEAD" }),
            None,
        );
        assert!(has(&local, "--noproxy", "*"));
        assert!(local.iter().any(|a| a == "--head"));
        assert!(!local.iter().any(|a| a == "--request"));
    }

    #[tokio::test]
    async fn quitting_ends_running_transfers() {
        let child = Command::new(if cfg!(windows) { "ping" } else { "sleep" })
            .args(if cfg!(windows) {
                &["-n", "30", "127.0.0.1"][..]
            } else {
                &["30"][..]
            })
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let curl = RunningCurl::register(ManagedChild::new(child)).unwrap();
        assert!(lock(running()).contains_key(&curl.id));
        curl.child.kill_now();
        assert!(curl.child.wait_exit(Duration::from_secs(2)).await.is_some());
        let id = curl.id;
        drop(curl);
        assert!(!lock(running()).contains_key(&id));
    }
}
