//! A child process that can be written to, polled and killed without holding anyone else up.

use crate::sys::input_queue::InputQueue;
use crate::sys::lock;
use std::process::ExitStatus;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Child;

pub(crate) struct ManagedChild {
    /// Only ever locked for a non-blocking poll or kill, so shutdown always gets through.
    child: Mutex<Child>,
    stdin: Option<InputQueue>,
}

impl ManagedChild {
    /// Takes over the child's stdin if it is piped. Needs a running tokio runtime.
    pub(crate) fn new(mut child: Child) -> Self {
        let stdin = child.stdin.take().map(InputQueue::feed_async);
        Self {
            child: Mutex::new(child),
            stdin,
        }
    }

    pub(crate) fn stdin(&self) -> Option<&InputQueue> {
        self.stdin.as_ref()
    }

    /// Ends the input once everything already queued has been written.
    pub(crate) fn close_stdin(&self) {
        if let Some(stdin) = &self.stdin {
            stdin.close();
        }
    }

    /// The exit status, or `None` if the child is still running after `within`.
    pub(crate) async fn wait_exit(&self, within: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + within;
        loop {
            if let Ok(Some(status)) = lock(&self.child).try_wait() {
                return Some(status);
            }
            if Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    pub(crate) fn kill_now(&self) {
        // The writer would otherwise linger if a grandchild inherited the pipe.
        if let Some(stdin) = &self.stdin {
            stdin.abort();
        }
        let _ = lock(&self.child).start_kill();
    }

    /// Closes stdin, gives the child `grace` to leave on its own, then kills it. Returns the status
    /// only if it left by itself.
    pub(crate) async fn stop(&self, grace: Duration) -> Option<ExitStatus> {
        self.close_stdin();
        let status = self.wait_exit(grace).await;
        self.kill_now();
        if status.is_none() {
            self.wait_exit(Duration::from_secs(1)).await;
        }
        status
    }
}

/// Calls `on_line` for every line until the stream ends. Splits on LF only: a JSONL string may
/// contain U+2028 or U+2029.
pub(crate) async fn for_each_line<R>(source: R, mut on_line: impl FnMut(String))
where
    R: AsyncRead + Unpin,
{
    let mut reader = BufReader::new(source);
    let mut buf: Vec<u8> = Vec::with_capacity(4096);
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {
                while matches!(buf.last(), Some(b'\n' | b'\r')) {
                    buf.pop();
                }
                on_line(String::from_utf8_lossy(&buf).into_owned());
            }
        }
    }
}
