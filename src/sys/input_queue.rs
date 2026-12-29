//! Queued writes to a child process's stdin or terminal.
//!
//! A child that stops reading fills its pipe (about 64 KB, or 1 KB for a terminal) and every later
//! write blocks. Writes therefore run in a worker that belongs to that one child, so no other
//! process, and no registry lock, ever waits on it.

use crate::sys::lock;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
use tokio::task::AbortHandle;

/// A single write may be any size; this caps what may pile up behind a child that is not reading.
const MAX_QUEUED_BYTES: usize = 16 * 1024 * 1024;

struct WriteJob {
    data: Vec<u8>,
    done: oneshot::Sender<io::Result<()>>,
}

/// Resolves once the queued bytes were handed to the child, or with the reason they never were.
#[derive(Debug)]
pub(crate) struct PendingWrite(oneshot::Receiver<io::Result<()>>);

impl PendingWrite {
    pub(crate) async fn finish(self) -> Result<(), String> {
        match self.0.await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(e.to_string()),
            Err(_) => Err("the process stopped before reading the input".into()),
        }
    }
}

pub(crate) struct InputQueue {
    jobs: Mutex<Option<mpsc::UnboundedSender<WriteJob>>>,
    queued: Arc<AtomicUsize>,
    aborted: Arc<AtomicBool>,
    task: Option<AbortHandle>,
}

impl InputQueue {
    /// Feeds an async pipe (`ChildStdin`) from a task on the current runtime.
    pub(crate) fn feed_async<W>(mut pipe: W) -> Self
    where
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (tx, mut rx) = mpsc::unbounded_channel::<WriteJob>();
        let queued = Arc::new(AtomicUsize::new(0));
        let counter = queued.clone();
        let task = tokio::spawn(async move {
            while let Some(job) = rx.recv().await {
                let outcome = async {
                    pipe.write_all(&job.data).await?;
                    pipe.flush().await
                }
                .await;
                counter.fetch_sub(job.data.len(), Ordering::AcqRel);
                let failed = outcome.is_err();
                let _ = job.done.send(outcome);
                if failed {
                    break;
                }
            }
        });
        Self {
            jobs: Mutex::new(Some(tx)),
            queued,
            aborted: Arc::new(AtomicBool::new(false)),
            task: Some(task.abort_handle()),
        }
    }

    /// Feeds a blocking handle (a terminal) from its own thread.
    pub(crate) fn feed_blocking<W>(mut pipe: W) -> Self
    where
        W: io::Write + Send + 'static,
    {
        let (tx, mut rx) = mpsc::unbounded_channel::<WriteJob>();
        let queued = Arc::new(AtomicUsize::new(0));
        let aborted = Arc::new(AtomicBool::new(false));
        let counter = queued.clone();
        let stop = aborted.clone();
        std::thread::spawn(move || {
            while let Some(job) = rx.blocking_recv() {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                let outcome = pipe.write_all(&job.data).and_then(|()| pipe.flush());
                counter.fetch_sub(job.data.len(), Ordering::AcqRel);
                let failed = outcome.is_err();
                let _ = job.done.send(outcome);
                if failed {
                    break;
                }
            }
        });
        Self {
            jobs: Mutex::new(Some(tx)),
            queued,
            aborted,
            task: None,
        }
    }

    /// Queues `data` behind earlier writes without waiting for any of them.
    pub(crate) fn push(&self, data: Vec<u8>) -> Result<PendingWrite, String> {
        let jobs = lock(&self.jobs);
        let Some(tx) = jobs.as_ref() else {
            return Err("its input is already closed".into());
        };
        let waiting = self.queued.load(Ordering::Acquire);
        if waiting > 0 && waiting.saturating_add(data.len()) > MAX_QUEUED_BYTES {
            return Err(format!(
                "it is not reading its input ({waiting} bytes are still queued)"
            ));
        }
        let (done, written) = oneshot::channel();
        let len = data.len();
        self.queued.fetch_add(len, Ordering::AcqRel);
        if tx.send(WriteJob { data, done }).is_err() {
            self.queued.fetch_sub(len, Ordering::AcqRel);
            return Err("its input is already closed".into());
        }
        Ok(PendingWrite(written))
    }

    /// Ends the input once everything already queued has been written.
    pub(crate) fn close(&self) {
        lock(&self.jobs).take();
    }

    /// Ends the input now and drops whatever is still queued. A blocking writer only lets go once
    /// its child is gone, so terminals call this together with killing the child.
    pub(crate) fn abort(&self) {
        self.aborted.store(true, Ordering::Release);
        self.close();
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::process::Stdio;
    use std::time::Duration;
    use tokio::io::AsyncReadExt;
    use tokio::process::{Child, Command};

    fn spawn(program: &str, args: &[&str]) -> (Child, InputQueue) {
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let queue = InputQueue::feed_async(child.stdin.take().unwrap());
        (child, queue)
    }

    #[tokio::test]
    async fn a_child_that_never_reads_only_stalls_its_own_writes() {
        let (mut stuck, stuck_input) = spawn("sleep", &["30"]);
        let blocked = stuck_input.push(vec![b'x'; 300 * 1024]).unwrap();
        let mut blocked = std::pin::pin!(blocked.finish());
        assert!(
            tokio::time::timeout(Duration::from_millis(150), &mut blocked)
                .await
                .is_err(),
            "sleep never reads, so a 300 KB write has to stay pending"
        );

        let (mut echo, echo_input) = spawn("cat", &[]);
        let sent = echo_input.push(b"still alive".to_vec()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), sent.finish())
            .await
            .expect("another child must not wait for the stuck one")
            .unwrap();
        echo_input.close();
        let mut out = String::new();
        echo.stdout
            .take()
            .unwrap()
            .read_to_string(&mut out)
            .await
            .unwrap();
        assert_eq!(out, "still alive");

        stuck_input.abort();
        let err = tokio::time::timeout(Duration::from_secs(2), blocked)
            .await
            .expect("abort releases the pending write")
            .unwrap_err();
        assert!(err.contains("stopped before reading"), "got: {err}");
        assert!(stuck_input.push(b"late".to_vec()).is_err());
        let _ = stuck.kill().await;
    }

    #[tokio::test]
    async fn close_delivers_queued_input_before_eof() {
        let (mut child, input) = spawn("cat", &[]);
        let payload = vec![b'y'; 200 * 1024];
        let first = input.push(payload.clone()).unwrap();
        let second = input.push(b"end".to_vec()).unwrap();
        input.close();

        let mut out = Vec::new();
        child
            .stdout
            .take()
            .unwrap()
            .read_to_end(&mut out)
            .await
            .unwrap();
        first.finish().await.unwrap();
        second.finish().await.unwrap();
        assert_eq!(out.len(), payload.len() + 3);
        assert!(out.ends_with(b"end"));
    }

    #[tokio::test]
    async fn refuses_to_pile_up_more_than_the_cap_behind_a_stuck_child() {
        let (mut child, input) = spawn("sleep", &["30"]);
        let _first = input.push(vec![0u8; MAX_QUEUED_BYTES]).unwrap();
        let err = input.push(vec![0u8; 1024]).unwrap_err();
        assert!(err.contains("not reading"), "got: {err}");
        let _ = child.kill().await;
    }
}
