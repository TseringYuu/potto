//! What a page gets to see from `net`, checked against a real local server. These run once per
//! transport (`cargo test`, and again with `--no-default-features`), so the two cannot drift apart.

use super::*;
use crate::core::manifest::PermissionsConfig;
use crate::sys::page;
use std::path::Path;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

/// `gzip` of `hello gzip`, as a server would send it.
#[cfg(not(target_os = "windows"))]
const GZIPPED: &[u8] = &[
    0x1f, 0x8b, 0x08, 0, 0, 0, 0, 0, 0x02, 0xff, 0x01, 0x0a, 0x00, 0xf5, 0xff, b'h', b'e', b'l',
    b'l', b'o', b' ', b'g', b'z', b'i', b'p', 0x19, 0x6a, 0xd2, 0xdf, 0x0a, 0, 0, 0,
];

struct TestServer {
    port: u16,
    requests: mpsc::UnboundedReceiver<String>,
}

impl TestServer {
    /// Answers one connection per canned reply, in order, then closes it.
    async fn start(replies: Vec<Vec<u8>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (seen, requests) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            for reply in replies {
                let (mut sock, _) = listener.accept().await.unwrap();
                let _ = seen.send(read_request(&mut sock).await);
                let _ = sock.write_all(&reply).await;
                let _ = sock.shutdown().await;
            }
        });
        Self { port, requests }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    async fn next_request(&mut self) -> String {
        self.requests.recv().await.unwrap()
    }
}

async fn read_request(sock: &mut TcpStream) -> String {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let text = String::from_utf8_lossy(&raw).into_owned();
        if let Some((head, body)) = text.split_once("\r\n\r\n") {
            let expected = header_line(head, "content-length").and_then(|v| v.parse().ok());
            if body.len() >= expected.unwrap_or(0) {
                return text;
            }
        }
        match sock.read(&mut buf).await {
            Ok(n) if n > 0 => raw.extend_from_slice(&buf[..n]),
            _ => return text,
        }
    }
}

fn header_line(request: &str, name: &str) -> Option<String> {
    request.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case(name)
            .then(|| value.trim().to_string())
    })
}

fn reply(status: &str, headers: &str, body: &[u8]) -> Vec<u8> {
    let mut out = format!(
        "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    out.extend_from_slice(body);
    out
}

fn allow(hosts: &[&str]) -> PermissionPolicy {
    let config = PermissionsConfig {
        net: hosts.iter().map(|h| (*h).to_string()).collect(),
        ..Default::default()
    };
    PermissionPolicy::from_config(Path::new("."), &config).unwrap()
}

async fn fetch_with(params: Value) -> SysResult {
    let req = FetchRequest::parse(&params, DEFAULT_TIMEOUT_MS, 60_000)?;
    fetch(&allow(&["127.0.0.1", "localhost"]), req).await
}

#[tokio::test]
async fn sends_what_the_page_asked_for_and_nothing_else() {
    let mut server = TestServer::start(vec![reply("200 OK", "X-A: 1\r\n", b"ok")]).await;
    let resp = fetch_with(json!({
        "url": server.url("/items?ids={1,2}&range=[1-3]"),
        "method": "patch",
        "headers": { "X-Name": "caf\u{e9}", "Content-Length": "999", "Accept-Encoding": "br" },
        "body": "{\"n\":1}",
    }))
    .await
    .unwrap();
    assert_eq!(resp["status"], 200);
    assert_eq!(resp["ok"], true);
    assert_eq!(resp["body"], "ok");
    assert_eq!(resp["headers"]["x-a"], "1");

    let request = server.next_request().await;
    assert!(
        request.starts_with("PATCH /items?ids={1,2}&range=[1-3] HTTP/1.1"),
        "{request}"
    );
    assert!(request.ends_with("{\"n\":1}"), "{request}");
    let sent = |name: &str| header_line(&request, name);
    assert_eq!(sent("x-name").as_deref(), Some("caf\u{e9}"));
    assert_eq!(sent("content-length").as_deref(), Some("7"));
    assert_eq!(sent("user-agent").as_deref(), Some(USER_AGENT));
    assert_eq!(sent("content-type"), None, "the page did not name one");
    assert_ne!(sent("accept-encoding").as_deref(), Some("br"));
}

#[tokio::test]
async fn a_post_without_body_announces_an_empty_one() {
    let mut server = TestServer::start(vec![reply("204 No Content", "", b"")]).await;
    fetch_with(json!({ "url": server.url("/"), "method": "POST" }))
        .await
        .unwrap();
    let request = server.next_request().await;
    assert_eq!(
        header_line(&request, "content-length").as_deref(),
        Some("0")
    );
}

#[tokio::test]
async fn head_returns_at_once_and_reports_the_length_of_large_files() {
    let head = b"HTTP/1.1 200 OK\r\nContent-Length: 99000000\r\nConnection: close\r\n\r\n";
    let mut server = TestServer::start(vec![head.to_vec()]).await;
    let resp = fetch_with(json!({ "url": server.url("/big.iso"), "method": "head" }))
        .await
        .unwrap();
    assert_eq!(resp["headers"]["content-length"], "99000000");
    assert_eq!(resp["body"], "");
    assert!(server.next_request().await.starts_with("HEAD /big.iso "));
}

#[cfg(not(target_os = "windows"))]
#[tokio::test]
async fn compressed_answers_arrive_as_text() {
    let answer = reply("200 OK", "Content-Encoding: gzip\r\n", GZIPPED);
    let mut server = TestServer::start(vec![answer]).await;
    let resp = fetch_with(json!({ "url": server.url("/") })).await.unwrap();
    assert_eq!(resp["body"], "hello gzip");
    assert_eq!(resp["headers"].get("content-encoding"), None);
    assert_eq!(resp["headers"].get("content-length"), None);
    let request = server.next_request().await;
    assert!(header_line(&request, "accept-encoding")
        .unwrap()
        .contains("gzip"));
}

#[tokio::test]
async fn redirects_leave_secrets_behind_when_the_host_changes() {
    let mut target = TestServer::start(vec![reply("200 OK", "", b"there")]).await;
    let away = format!("Location: http://localhost:{}/end\r\n", target.port);
    let mut start = TestServer::start(vec![
        reply("307 Temporary Redirect", "Location: /again\r\n", b""),
        reply("302 Found", &away, b""),
    ])
    .await;

    let resp = fetch_with(json!({
        "url": start.url("/").replace("127.0.0.1", "me:p%40ss@127.0.0.1"),
        "method": "POST",
        "headers": { "Cookie": "sid=1", "Content-Type": "text/plain", "X-Trace": "t" },
        "body": "data",
    }))
    .await
    .unwrap();
    assert_eq!(resp["body"], "there");
    assert_eq!(
        resp["url"],
        format!("http://localhost:{}/end", target.port).as_str()
    );

    let first = start.next_request().await;
    let second = start.next_request().await;
    for request in [&first, &second] {
        assert!(request.starts_with("POST /"), "{request}");
        assert!(request.ends_with("data"), "{request}");
        assert_eq!(
            header_line(request, "authorization").as_deref(),
            Some("Basic bWU6cEBzcw==")
        );
        assert_eq!(header_line(request, "cookie").as_deref(), Some("sid=1"));
    }
    let last = target.next_request().await;
    assert!(last.starts_with("GET /end "), "{last}");
    assert!(last.ends_with("\r\n\r\n"), "{last}");
    for name in ["authorization", "cookie", "content-type", "content-length"] {
        assert_eq!(header_line(&last, name), None, "{name} in {last}");
    }
    assert_eq!(header_line(&last, "x-trace").as_deref(), Some("t"));
}

#[tokio::test]
async fn redirects_to_other_hosts_are_refused_before_connecting() {
    let mut secret = TestServer::start(vec![reply("200 OK", "", b"internal")]).await;
    let away = format!("Location: http://localhost:{}/\r\n", secret.port);
    let server = TestServer::start(vec![reply("302 Found", &away, b"")]).await;
    let req = FetchRequest::parse(&json!({ "url": server.url("/") }), 5_000, 5_000).unwrap();
    let (code, message) = fetch(&allow(&["127.0.0.1"]), req).await.unwrap_err();
    assert_eq!(code, "PERMISSION_DENIED");
    assert!(message.contains("localhost"), "{message}");
    assert!(secret.requests.try_recv().is_err());
}

#[tokio::test]
async fn endless_redirects_stop() {
    let hop = reply("302 Found", "Location: /loop\r\n", b"");
    let server = TestServer::start(vec![hop; MAX_REDIRECTS + 1]).await;
    let (code, message) = fetch_with(json!({ "url": server.url("/loop") }))
        .await
        .unwrap_err();
    assert_eq!(
        (code, message.as_str()),
        ("NET_ERROR", "too many redirects")
    );
}

#[tokio::test]
async fn a_body_that_breaks_off_is_an_error() {
    let cut = b"HTTP/1.1 200 OK\r\nContent-Length: 500\r\nConnection: close\r\n\r\nonly this";
    let server = TestServer::start(vec![cut.to_vec()]).await;
    let (code, _) = fetch_with(json!({ "url": server.url("/") }))
        .await
        .unwrap_err();
    assert_eq!(code, "NET_ERROR");
}

#[tokio::test]
async fn oversized_bodies_are_refused() {
    let server = TestServer::start(vec![
        reply("200 OK", "", &vec![b'x'; MAX_BODY_BYTES + 1]),
        [
            b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_vec(),
            vec![b'x'; MAX_BODY_BYTES + 1],
        ]
        .concat(),
    ])
    .await;
    for _ in 0..2 {
        let (code, _) = fetch_with(json!({ "url": server.url("/") }))
            .await
            .unwrap_err();
        assert_eq!(code, "TOO_LARGE");
    }
}

#[tokio::test]
async fn a_silent_server_runs_into_the_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let started = Instant::now();
    let (code, _) = fetch_with(json!({ "url": url, "timeoutMs": 500 }))
        .await
        .unwrap_err();
    assert_eq!(code, "NET_ERROR");
    assert!(started.elapsed() < Duration::from_secs(4));
}

fn stream_events() -> (
    impl Fn(Value) + Send + Sync + 'static,
    mpsc::UnboundedReceiver<Value>,
) {
    let (tx, rx) = mpsc::unbounded_channel();
    let emit = move |event| {
        let _ = tx.send(event);
    };
    (emit, rx)
}

async fn collect(events: &mut mpsc::UnboundedReceiver<Value>) -> (String, Value) {
    let mut text = String::new();
    loop {
        let event = events.recv().await.unwrap();
        if event["type"] != "chunk" {
            return (text, event);
        }
        text.push_str(event["data"].as_str().unwrap());
    }
}

/// Serves one endless stream and reports when the client hangs up.
async fn endless_stream() -> (String, oneshot::Receiver<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let (closed, hung_up) = oneshot::channel();
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        read_request(&mut sock).await;
        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\ndata: 1\n\n";
        sock.write_all(head.as_bytes()).await.unwrap();
        let _ = sock.read(&mut [0u8; 16]).await;
        let _ = closed.send(());
    });
    (url, hung_up)
}

#[tokio::test]
async fn streams_text_and_tells_a_clean_end_from_a_broken_one() {
    let owner = PageOwner::current("net-test-stream");
    let policy = allow(&["127.0.0.1"]);
    let text = "\u{4f60}\u{597d}\u{4e16}\u{754c}\u{1f680}".repeat(4_000);
    let cut = b"HTTP/1.1 200 OK\r\nContent-Length: 500\r\nConnection: close\r\n\r\nhalf";
    let server = TestServer::start(vec![reply("200 OK", "", text.as_bytes()), cut.to_vec()]).await;

    let (emit, mut events) = stream_events();
    let head = start_stream(&policy, &json!({ "url": server.url("/") }), &owner, emit)
        .await
        .unwrap();
    assert_eq!(head["status"], 200);
    let (received, last) = collect(&mut events).await;
    assert_eq!(received, text);
    assert_eq!(last["type"], "end");
    assert_eq!(last["totalBytes"], text.len());
    assert_eq!(last["id"], head["id"]);

    let (emit, mut events) = stream_events();
    start_stream(&policy, &json!({ "url": server.url("/") }), &owner, emit)
        .await
        .unwrap();
    let (_, last) = collect(&mut events).await;
    assert_eq!(last["type"], "error", "{last}");
    assert_eq!(last["code"], "NET_ERROR");
}

#[tokio::test]
async fn a_stream_id_belongs_to_one_stream_and_abort_ends_it() {
    let owner = PageOwner::current("net-test-abort");
    let policy = allow(&["127.0.0.1"]);
    let (url, hung_up) = endless_stream().await;
    let params = json!({ "id": "test_same", "url": url });

    let (emit, mut events) = stream_events();
    start_stream(&policy, &params, &owner, emit).await.unwrap();
    let (code, _) = start_stream(&policy, &params, &owner, |_| {})
        .await
        .unwrap_err();
    assert_eq!(code, "INVALID_PARAMS");

    let reply = handle_abort_stream(&json!({ "id": "test_same" })).unwrap();
    assert_eq!(reply["aborted"], true);
    assert_eq!(collect(&mut events).await.1["code"], "ABORTED");
    tokio::time::timeout(Duration::from_secs(3), hung_up)
        .await
        .expect("the connection must be closed")
        .unwrap();
}

#[tokio::test]
async fn reloading_the_page_ends_its_streams_even_while_connecting() {
    let policy = allow(&["127.0.0.1"]);
    let owner = PageOwner::current("net-test-reload");
    let (url, hung_up) = endless_stream().await;
    let (emit, mut events) = stream_events();
    start_stream(&policy, &json!({ "url": url }), &owner, emit)
        .await
        .unwrap();

    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let silent_url = format!("http://{}/", silent.local_addr().unwrap());
    let connecting = tokio::spawn({
        let (policy, owner) = (policy.clone(), owner.clone());
        async move { start_stream(&policy, &json!({ "url": silent_url }), &owner, |_| {}).await }
    });
    silent.accept().await.unwrap();

    page::retire("net-test-reload");
    release_retired();
    assert_eq!(collect(&mut events).await.1["code"], "ABORTED");
    assert_eq!(connecting.await.unwrap().unwrap_err().0, "ABORTED");
    tokio::time::timeout(Duration::from_secs(3), hung_up)
        .await
        .expect("the connection must be closed")
        .unwrap();

    let params = json!({ "url": "http://127.0.0.1:9/" });
    let late = start_stream(&policy, &params, &owner, |_| {}).await;
    assert_eq!(late.unwrap_err().0, "CANCELLED");
}

#[test]
fn semver_comparison_handles_major_minor_patch_and_prerelease() {
    assert!(is_newer_semver("1.0.0", "0.9.9"));
    assert!(is_newer_semver("v0.8.1", "0.8.0"));
    assert!(is_newer_semver("1.0.0", "1.0.0-beta.1"));
    assert!(!is_newer_semver("1.0.0-beta.1", "1.0.0"));
    assert!(!is_newer_semver("0.8.0", "0.8.0"));
    assert!(!is_newer_semver("0.7.9", "0.8.0"));
}
