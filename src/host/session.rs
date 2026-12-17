use crate::host::{HostEvent, SessionCommand, SessionReply};
use std::path::PathBuf;
use std::time::Duration;
use tao::event_loop::EventLoopProxy;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::oneshot;

const CALL_TIMEOUT: Duration = Duration::from_secs(15);

pub fn spawn_socket_server(
    rt: &tokio::runtime::Runtime,
    socket_path: PathBuf,
    proxy: EventLoopProxy<HostEvent>,
) -> anyhow::Result<()> {
    if socket_path.exists() {
        let _ = std::fs::remove_file(&socket_path);
    }
    let _enter = rt.enter();
    let listener = UnixListener::bind(&socket_path)?;
    rt.spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let proxy = proxy.clone();
                    tokio::spawn(async move {
                        handle_client(stream, proxy).await;
                    });
                }
                Err(_) => break,
            }
        }
    });
    Ok(())
}

async fn handle_client(stream: UnixStream, proxy: EventLoopProxy<HostEvent>) {
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();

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
