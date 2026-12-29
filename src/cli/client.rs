use crate::host::{socket_path_for_dir, SessionCommand, SessionReply};
use anyhow::{anyhow, Context, Result};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

thread_local! {
    static ACTIVE_SOCKET_OVERRIDE: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

/// RAII guard for a hermetic, ephemeral `potto verify` host session with isolated
/// incognito WebView storage (`WKWebsiteDataStore.nonPersistentDataStore()` / WebView2 InPrivate)
/// and an isolated temporary `$DATA` / SQLite directory. Automatically stops the host and
/// deletes all temporary state on drop.
pub struct EphemeralVerifySession {
    socket_path: PathBuf,
    temp_root: PathBuf,
    prev_override: Option<PathBuf>,
}

impl EphemeralVerifySession {
    pub fn spawn(app_dir: &Path) -> Result<Self> {
        // Keep Unix domain socket path well under macOS's 104-byte `sockaddr_un.sun_path` limit.
        let short_id = &uuid::Uuid::new_v4().simple().to_string()[..10];
        let temp_root = std::env::temp_dir().join(format!("pv-{short_id}"));
        let data_dir = temp_root.join("d");
        #[allow(unused_mut)]
        let mut socket_path = temp_root.join("s.sock");
        #[cfg(unix)]
        if socket_path.to_string_lossy().len() >= 96 {
            socket_path = PathBuf::from(format!("/tmp/pv-{short_id}.sock"));
        }
        std::fs::create_dir_all(&data_dir)?;

        spawn_host_daemon(app_dir, &socket_path, true, true, Some(&data_dir))?;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        if let Err(err) = rt.block_on(wait_for_socket(&socket_path, Duration::from_secs(30))) {
            let _ = std::fs::remove_dir_all(&temp_root);
            return Err(err);
        }

        let prev_override =
            ACTIVE_SOCKET_OVERRIDE.with(|cell| cell.borrow_mut().replace(socket_path.clone()));
        Ok(Self {
            socket_path,
            temp_root,
            prev_override,
        })
    }
}

impl Drop for EphemeralVerifySession {
    fn drop(&mut self) {
        ACTIVE_SOCKET_OVERRIDE.with(|cell| {
            *cell.borrow_mut() = self.prev_override.take();
        });
        if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            let _ = rt.block_on(send_raw(&self.socket_path, &SessionCommand::Stop));
        }
        let _ = std::fs::remove_file(&self.socket_path);
        let _ = std::fs::remove_dir_all(&self.temp_root);
    }
}

pub fn ensure_session_and_send(
    app_dir: &Path,
    headless: bool,
    command: SessionCommand,
) -> Result<(SessionReply, bool)> {
    let override_sock = ACTIVE_SOCKET_OVERRIDE.with(|cell| cell.borrow().clone());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        if let Some(ref custom_sock) = override_sock {
            let reply = send_raw(custom_sock, &command).await?;
            return Ok((reply, false));
        }
        let sock = socket_path_for_dir(app_dir);
        let mut cold_start = false;

        if send_raw(&sock, &SessionCommand::Ping).await.is_err() {
            cold_start = true;
            spawn_host_daemon(app_dir, &sock, headless, false, None)?;
            wait_for_socket(&sock, Duration::from_secs(30)).await?;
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
        match send_raw(&socket_path_for_dir(app_dir), &command).await {
            Ok(rep) => Ok(Some(rep)),
            Err(e) if is_nobody_there(&e) => Ok(None),
            Err(e) => Err(e),
        }
    })
}

/// Whether sending failed because no host is running. A host that crashed leaves its socket behind.
fn is_nobody_there(error: &anyhow::Error) -> bool {
    use std::io::ErrorKind::{ConnectionRefused, NotFound};
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|e| matches!(e.kind(), ConnectionRefused | NotFound))
}

fn spawn_host_daemon(
    app_dir: &Path,
    sock: &Path,
    headless: bool,
    incognito: bool,
    data_dir: Option<&Path>,
) -> Result<()> {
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
    if incognito {
        cmd.arg("--incognito");
    }
    if let Some(dd) = data_dir {
        cmd.arg("--data-dir").arg(dd);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    keep_handles_from_children();
    cmd.spawn().context("failed to spawn potto host session")?;
    Ok(())
}

/// On Windows, a child gets every handle that can be inherited, not only those it is given. Some came
/// to this command from its caller: its own output, and often that of the shell around it. The host
/// stays when the command ends, so whoever reads such an output, as agents do, would have to wait for
/// the end of the session.
#[cfg(windows)]
fn keep_handles_from_children() {
    use windows::Win32::Foundation::{
        SetHandleInformation, HANDLE, HANDLE_FLAGS, HANDLE_FLAG_INHERIT,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};

    // SAFETY: this process can use its handles as before, and `Command` makes copies of those that a
    // child is meant to have. A number that is no handle is refused.
    unsafe {
        let mut left = 0;
        let _ = GetProcessHandleCount(GetCurrentProcess(), &mut left);
        // Handles are multiples of 4, and low ones are given out first.
        for number in (4..1usize << 16).step_by(4) {
            if left == 0 {
                break;
            }
            let handle = HANDLE(number as *mut _);
            if SetHandleInformation(handle, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0)).is_ok() {
                left -= 1;
            }
        }
    }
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
        "timed out waiting for potto session endpoint {}",
        sock.display()
    ))
}

#[cfg(unix)]
async fn send_raw(sock: &Path, command: &SessionCommand) -> Result<SessionReply> {
    let stream = tokio::net::UnixStream::connect(sock)
        .await
        .with_context(|| format!("failed to connect to {}", sock.display()))?;
    let (r, w) = stream.into_split();
    exchange_line(r, w, None, command).await
}

#[cfg(not(unix))]
async fn send_raw(endpoint_file: &Path, command: &SessionCommand) -> Result<SessionReply> {
    let raw = std::fs::read_to_string(endpoint_file).with_context(|| {
        format!(
            "failed to read session endpoint {}",
            endpoint_file.display()
        )
    })?;
    let (port, token) = raw
        .trim()
        .split_once(':')
        .ok_or_else(|| anyhow!("corrupt session endpoint file"))?;
    let stream = tokio::net::TcpStream::connect(format!("127.0.0.1:{port}")).await?;
    let (r, w) = stream.into_split();
    exchange_line(r, w, Some(token), command).await
}

async fn exchange_line<R, W>(
    reader: R,
    mut writer: W,
    token: Option<&str>,
    command: &SessionCommand,
) -> Result<SessionReply>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    if let Some(tok) = token {
        writer.write_all(tok.as_bytes()).await?;
        writer.write_all(b"\n").await?;
    }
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
