use crate::host::{socket_path_for_dir, SessionCommand, SessionReply};
use anyhow::{anyhow, Context, Result};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

pub fn ensure_session_and_send(
    app_dir: &Path,
    headless: bool,
    command: SessionCommand,
) -> Result<(SessionReply, bool)> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        let sock = socket_path_for_dir(app_dir);
        let mut cold_start = false;

        if send_raw(&sock, &SessionCommand::Ping).await.is_err() {
            cold_start = true;
            spawn_host_daemon(app_dir, &sock, headless)?;
            wait_for_socket(&sock, Duration::from_secs(10)).await?;
        }

        let reply = send_raw(&sock, &command).await?;
        Ok((reply, cold_start))
    })
}

pub fn send_if_running(app_dir: &Path, command: SessionCommand) -> Result<Option<SessionReply>> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        let sock = socket_path_for_dir(app_dir);
        if !sock.exists() {
            return Ok(None);
        }
        match send_raw(&sock, &command).await {
            Ok(rep) => Ok(Some(rep)),
            Err(_) => {
                let _ = std::fs::remove_file(&sock);
                Ok(None)
            }
        }
    })
}

fn spawn_host_daemon(app_dir: &Path, sock: &Path, headless: bool) -> Result<()> {
    let exe = std::env::current_exe().context("failed to resolve current potto executable")?;
    let mut cmd = Command::new(exe);
    cmd.arg("__host")
        .arg("--dir")
        .arg(app_dir)
        .arg("--socket")
        .arg(sock);
    if headless {
        cmd.arg("--headless");
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd.spawn().context("failed to spawn potto host session")?;
    Ok(())
}

async fn wait_for_socket(sock: &Path, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if send_raw(sock, &SessionCommand::Ping).await.is_ok() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    Err(anyhow!(
        "timed out waiting for potto session socket {}",
        sock.display()
    ))
}

async fn send_raw(sock: &Path, command: &SessionCommand) -> Result<SessionReply> {
    let stream = UnixStream::connect(sock)
        .await
        .with_context(|| format!("failed to connect to {}", sock.display()))?;
    let (reader, mut writer) = stream.into_split();
    let mut line = serde_json::to_string(command)?;
    line.push('\n');
    writer.write_all(line.as_bytes()).await?;
    writer.flush().await?;

    let mut buf = String::new();
    let mut br = BufReader::new(reader);
    br.read_line(&mut buf).await?;
    if buf.trim().is_empty() {
        return Err(anyhow!("empty response from potto host"));
    }
    let reply: SessionReply = serde_json::from_str(&buf)?;
    Ok(reply)
}
