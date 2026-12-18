use crate::host::{HostEvent, SessionCommand, SessionReply};
use std::path::PathBuf;
use std::time::Duration;
use tao::event_loop::EventLoopProxy;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::oneshot;

const CALL_TIMEOUT: Duration = Duration::from_secs(15);

#[cfg(unix)]
pub fn spawn_socket_server(
    rt: &tokio::runtime::Runtime,
    socket_path: PathBuf,
    proxy: EventLoopProxy<HostEvent>,
) -> anyhow::Result<()> {
    use tokio::net::UnixListener;
    if socket_path.exists() {
        let _ = std::fs::remove_file(&socket_path);
    }
    let _enter = rt.enter();
    let listener = UnixListener::bind(&socket_path)?;
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600));
    }
    rt.spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let proxy = proxy.clone();
                    tokio::spawn(async move {
                        let (r, w) = stream.into_split();
                        handle_stream(r, w, proxy, None).await;
                    });
                }
                Err(_) => break,
            }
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
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let proxy = proxy.clone();
                    let expected = token.clone();
                    tokio::spawn(async move {
                        let (r, w) = stream.into_split();
                        handle_stream(r, w, proxy, Some(expected)).await;
                    });
                }
                Err(_) => break,
            }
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
                        Err(_) => SessionReply::err("host command timed out after 15s"),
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
