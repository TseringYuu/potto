use crate::host::{HostEvent, SessionCommand, SessionReply};
use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tao::event_loop::EventLoopProxy;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::oneshot;

const CALL_TIMEOUT: Duration = Duration::from_secs(45);

/// Makes sure that an app has one host at most, since two would answer on the same socket. The
/// host holds it until its process ends, however that happens.
pub struct SessionLock {
    _file: File,
}

impl SessionLock {
    /// Waits for a previous host to end. Returns `None` if there is one that stays.
    pub fn acquire(socket_path: &Path, patience: Duration) -> std::io::Result<Option<Self>> {
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(socket_path.with_extension("lock"))?;
        let deadline = Instant::now() + patience;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Some(Self { _file: file })),
                Err(TryLockError::WouldBlock) => {}
                Err(TryLockError::Error(e)) => return Err(e),
            }
            if is_answered(socket_path) || Instant::now() >= deadline {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[cfg(unix)]
fn is_answered(socket_path: &Path) -> bool {
    std::os::unix::net::UnixStream::connect(socket_path).is_ok()
}

#[cfg(not(unix))]
fn is_answered(endpoint_file: &Path) -> bool {
    std::fs::read_to_string(endpoint_file)
        .ok()
        .and_then(|raw| raw.split_once(':')?.0.parse::<u16>().ok())
        .is_some_and(|port| std::net::TcpStream::connect(("127.0.0.1", port)).is_ok())
}

/// The caller holds the [`SessionLock`] for the socket, unless nobody else knows its path.
#[cfg(unix)]
pub fn spawn_socket_server(
    rt: &tokio::runtime::Runtime,
    socket_path: PathBuf,
    proxy: EventLoopProxy<HostEvent>,
) -> anyhow::Result<()> {
    use tokio::net::UnixListener;
    // A host that crashed leaves its socket behind.
    let _ = std::fs::remove_file(&socket_path);
    let _enter = rt.enter();
    let listener = UnixListener::bind(&socket_path)?;
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600));
    }
    rt.spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let proxy = proxy.clone();
            tokio::spawn(async move {
                let (r, w) = stream.into_split();
                handle_stream(r, w, proxy, None).await;
            });
        }
    });
    Ok(())
}

#[cfg(not(unix))]
pub fn spawn_socket_server(
    rt: &tokio::runtime::Runtime,
    endpoint_file: PathBuf,
    proxy: EventLoopProxy<HostEvent>,
) -> anyhow::Result<()> {
    let std_listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    std_listener.set_nonblocking(true)?;
    let port = std_listener.local_addr()?.port();
    let token = uuid::Uuid::new_v4().simple().to_string();
    std::fs::write(&endpoint_file, format!("{port}:{token}"))?;

    let _enter = rt.enter();
    let listener = tokio::net::TcpListener::from_std(std_listener)?;
    rt.spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let proxy = proxy.clone();
            let expected = token.clone();
            tokio::spawn(async move {
                let (r, w) = stream.into_split();
                handle_stream(r, w, proxy, Some(expected)).await;
            });
        }
    });
    Ok(())
}

async fn handle_stream<R, W>(
    reader: R,
    mut writer: W,
    proxy: EventLoopProxy<HostEvent>,
    expected_token: Option<String>,
) where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut lines = BufReader::new(reader).lines();

    if let Some(secret) = expected_token {
        match lines.next_line().await {
            Ok(Some(tok)) if tok.trim() == secret => {}
            _ => return,
        }
    }

    while let Ok(Some(line)) = lines.next_line().await {
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<SessionCommand>(&line) {
            Ok(command) => {
                let (tx, rx) = oneshot::channel();
                if proxy
                    .send_event(HostEvent::SessionCall { command, reply: tx })
                    .is_err()
                {
                    SessionReply::err("host event loop closed")
                } else {
                    match tokio::time::timeout(CALL_TIMEOUT, rx).await {
                        Ok(Ok(rep)) => rep,
                        Ok(Err(_)) => SessionReply::err("host dropped reply channel"),
                        Err(_) => SessionReply::err("host command timed out after 45s"),
                    }
                }
            }
            Err(e) => SessionReply::err(format!("invalid session command JSON: {e}")),
        };

        let mut payload = serde_json::to_string(&reply)
            .unwrap_or_else(|_| r#"{"ok":false,"error":"serialize error"}"#.into());
        payload.push('\n');
        if writer.write_all(payload.as_bytes()).await.is_err() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_app_has_one_host_at_a_time() {
        let dir = std::env::temp_dir().join(format!("potto-lock-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("s.sock");
        let acquire = |patience| SessionLock::acquire(&socket, Duration::from_millis(patience));

        let first = acquire(0).unwrap().expect("nobody else is there");
        assert!(acquire(50).unwrap().is_none());

        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| acquire(10_000).unwrap().is_some());
            std::thread::sleep(Duration::from_millis(60));
            drop(first);
            assert!(waiting.join().unwrap(), "takes over once the host is gone");
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A second host started at the same time must not wait until the first one ends.
    #[cfg(unix)]
    #[test]
    fn makes_way_for_a_host_that_answers() {
        let dir = PathBuf::from(format!(
            "/tmp/potto-lock-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("s.sock");
        let _host = SessionLock::acquire(&socket, Duration::ZERO)
            .unwrap()
            .unwrap();
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();

        let started = Instant::now();
        assert!(SessionLock::acquire(&socket, Duration::from_secs(30))
            .unwrap()
            .is_none());
        assert!(started.elapsed() < Duration::from_secs(5));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
