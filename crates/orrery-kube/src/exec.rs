//! Interactive shells in containers (`kubectl exec -it`).
//!
//! A [`ShellSession`] runs one exec stream with a terminal: bytes typed go to
//! the container's stdin, its output comes back as [`ShellEvent`]s, and the
//! terminal's size follows the view. Dropping the session ends the stream.

use futures::SinkExt;
use k8s_openapi::api::core::v1::Pod;
use kube::Client;
use kube::api::{Api, AttachParams, TerminalSize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// Prefers bash, as `kubectl exec` users usually type it by hand.
const SHELL: [&str; 3] = [
    "sh",
    "-c",
    "if command -v bash >/dev/null 2>&1; then exec bash; else exec sh; fi",
];

#[derive(Clone, Debug)]
pub struct ShellRequest {
    pub namespace: String,
    pub pod: String,
    pub container: String,
    /// The terminal's size in cells when it opens.
    pub cols: u16,
    pub rows: u16,
    /// Attach to the container's own terminal (a debug container's shell)
    /// instead of starting a shell in it.
    pub attach: bool,
}

#[derive(Debug, PartialEq)]
pub enum ShellEvent {
    /// What the container wrote to the terminal.
    Output(Vec<u8>),
    /// The shell ended: why, when it was not a plain exit.
    Ended(Option<String>),
}

/// Bounded buffer of output chunks (~4 MiB at 16 KiB/chunk) so fast stdout
/// applies backpressure instead of growing memory without bound.
const SHELL_EVENT_CAPACITY: usize = 256;

/// Where a shell's output and end arrive.
pub type ShellEvents = mpsc::Receiver<ShellEvent>;

/// Aborts a spawned child task when dropped (e.g. if the parent exec task is
/// aborted on [`ShellSession`] drop).
struct AbortTask<T>(JoinHandle<T>);

impl<T> Drop for AbortTask<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// A running shell. Dropping it closes the stream.
pub struct ShellSession {
    input: mpsc::UnboundedSender<Vec<u8>>,
    resize: mpsc::UnboundedSender<(u16, u16)>,
    task: Option<JoinHandle<()>>,
}

impl ShellSession {
    /// Starts the shell; its output and end arrive on the returned receiver.
    pub(crate) fn start(client: Client, handle: &Handle, req: ShellRequest) -> (Self, ShellEvents) {
        let (input, input_rx) = mpsc::unbounded_channel();
        let (resize, resize_rx) = mpsc::unbounded_channel();
        let (events, events_rx) = mpsc::channel(SHELL_EVENT_CAPACITY);
        let api: Api<Pod> = Api::namespaced(client, &req.namespace);
        let task = handle.spawn(async move {
            let end = run(api, &req, input_rx, resize_rx, &events).await;
            tracing::info!(
                target: "orrery::exec",
                pod = %req.pod, container = %req.container, end = ?end, "shell ended"
            );
            let _ = events.send(ShellEvent::Ended(end)).await;
        });
        let session = Self {
            input,
            resize,
            task: Some(task),
        };
        (session, events_rx)
    }

    /// A session that only reports why it could not start.
    pub(crate) fn failed(why: String) -> (Self, ShellEvents) {
        let (input, _) = mpsc::unbounded_channel();
        let (resize, _) = mpsc::unbounded_channel();
        let (events, events_rx) = mpsc::channel(1);
        let _ = events.try_send(ShellEvent::Ended(Some(why)));
        let session = Self {
            input,
            resize,
            task: None,
        };
        (session, events_rx)
    }

    /// Sends typed (or pasted) bytes to the shell.
    pub fn write(&self, bytes: Vec<u8>) {
        let _ = self.input.send(bytes);
    }

    /// Tells the shell the terminal is now `cols` by `rows` cells.
    pub fn resize(&self, cols: u16, rows: u16) {
        let _ = self.resize.send((cols, rows));
    }
}

impl Drop for ShellSession {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

/// Runs the exec stream until the shell or the connection ends; `None` for a
/// clean exit, else the reason.
async fn run(
    api: Api<Pod>,
    req: &ShellRequest,
    mut input: mpsc::UnboundedReceiver<Vec<u8>>,
    mut resize: mpsc::UnboundedReceiver<(u16, u16)>,
    events: &mpsc::Sender<ShellEvent>,
) -> Option<String> {
    tracing::info!(
        target: "orrery::exec",
        namespace = %req.namespace, pod = %req.pod, container = %req.container,
        "opening shell"
    );
    let params = AttachParams::interactive_tty().container(req.container.clone());
    let opened = if req.attach {
        api.attach(&req.pod, &params).await
    } else {
        api.exec(&req.pod, SHELL, &params).await
    };
    let mut process = match opened {
        Ok(p) => p,
        Err(e) => return Some(exec_error(&e)),
    };
    let (Some(mut stdin), Some(mut stdout)) = (process.stdin(), process.stdout()) else {
        return Some("The shell opened without a terminal".into());
    };
    // An attached terminal drew its screen (a prompt, a program) before
    // anyone listened: Ctrl+L has shells and full-screen programs draw it
    // again, without running anything.
    if req.attach {
        let _ = stdin.write_all(b"\x0c").await;
    }
    let mut size = process.terminal_size();
    let status = process.take_status();
    if let Some(size) = size.as_mut() {
        let _ = size
            .send(TerminalSize {
                width: req.cols,
                height: req.rows,
            })
            .await;
    }
    // Typed bytes are written apart from the reading: a large paste into a
    // shell that echoes it would otherwise wait on a full output pipe that
    // nobody reads. Wrapped in AbortTask so aborting `run` on ShellSession
    // drop cannot leak the writer task.
    let mut writer = AbortTask(tokio::spawn(async move {
        while let Some(bytes) = input.recv().await {
            stdin.write_all(&bytes).await?;
        }
        Ok::<(), std::io::Error>(())
    }));
    let mut writing = true;
    // Why the stream broke, when it did (not a plain end of output).
    let mut broke = None;
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        tokio::select! {
            read = stdout.read(&mut buf) => match read {
                Ok(0) => break,
                Ok(n) => {
                    if events.send(ShellEvent::Output(buf[..n].to_vec())).await.is_err() {
                        return None;
                    }
                }
                Err(e) => {
                    broke = Some(format!("The connection broke: {e}"));
                    break;
                }
            },
            written = &mut writer.0, if writing => {
                writing = false;
                if let Ok(Err(e)) = written {
                    broke = Some(format!("The connection broke: {e}"));
                    break;
                }
            }
            Some((cols, rows)) = resize.recv() => {
                if let Some(size) = size.as_mut() {
                    let _ = size.send(TerminalSize { width: cols, height: rows }).await;
                }
            }
        }
    }
    drop(writer);
    // The status says how the shell ended: a non-zero exit, or why the
    // container would not run it. Without one, the stream was cut.
    let status = match status {
        Some(s) => s.await,
        None => None,
    };
    match status {
        Some(s) => (s.status.as_deref() != Some("Success")).then(|| ended(&s)),
        None => broke,
    }
}

pub const NO_SHELL: &str = "This container has no shell (sh)";

/// Whether an exec failed for want of `sh` (distroless images), not for
/// another missing file (a working directory, say).
fn no_shell(message: &str) -> bool {
    message.contains("\"sh\"")
        && (message.contains("executable file not found")
            || message.contains("no such file or directory"))
}

/// Why a shell ended, from the exec status (a non-zero exit code, or the
/// server's message).
fn ended(status: &k8s_openapi::apimachinery::pkg::apis::meta::v1::Status) -> String {
    let code = status
        .details
        .as_ref()
        .and_then(|d| d.causes.as_ref())
        .and_then(|c| c.iter().find(|c| c.reason.as_deref() == Some("ExitCode")))
        .and_then(|c| c.message.clone());
    match (code, status.message.as_deref()) {
        (Some(code), _) => format!("The shell exited with code {code}"),
        // The runtime reports a missing `sh` here, once the stream is open.
        (None, Some(m)) if no_shell(m) => NO_SHELL.into(),
        (None, Some(m)) if !m.is_empty() => crate::manager::capitalized(m),
        _ => "The shell ended with an error".into(),
    }
}

/// A failed exec request as a sentence: most often a container without `sh`
/// (distroless images) or one that is not running.
fn exec_error(e: &kube::Error) -> String {
    let text = crate::session::error_chain(e);
    if no_shell(&text) {
        return NO_SHELL.into();
    }
    if let kube::Error::Api(status) = e
        && !status.message.is_empty()
    {
        return crate::manager::capitalized(&status.message);
    }
    crate::manager::capitalized(&text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::{Status, StatusCause, StatusDetails};

    fn failure(message: &str, exit: Option<&str>) -> Status {
        Status {
            status: Some("Failure".into()),
            message: Some(message.into()),
            details: exit.map(|code| StatusDetails {
                causes: Some(vec![StatusCause {
                    reason: Some("ExitCode".into()),
                    message: Some(code.into()),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn ends_are_explained() {
        assert_eq!(
            ended(&failure(
                "command terminated with non-zero exit code",
                Some("3")
            )),
            "The shell exited with code 3"
        );
        // containerd's words for an image without sh, after the stream opened.
        let missing = "Internal error occurred: error executing command in container: failed to \
                       exec in container: failed to start exec \"1190\": OCI runtime exec failed: \
                       exec failed: unable to start container process: exec: \"sh\": executable \
                       file not found in $PATH: unknown";
        assert_eq!(ended(&failure(missing, None)), NO_SHELL);
        assert_eq!(
            ended(&failure("container not running", None)),
            "Container not running"
        );
        assert_eq!(ended(&failure("", None)), "The shell ended with an error");
    }

    #[tokio::test]
    async fn abort_task_cancels_child_when_dropped() {
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let child = AbortTask(tokio::spawn(async move {
            let _hold = tx;
            std::future::pending::<()>().await;
        }));
        drop(child);
        // Dropping `AbortTask` aborts the task, dropping `_hold` so `rx` closes.
        assert!(rx.await.is_err());
    }

    #[tokio::test]
    async fn failed_session_delivers_ended_over_bounded_channel() {
        let (_session, mut events) = ShellSession::failed("denied".into());
        assert_eq!(
            events.recv().await,
            Some(ShellEvent::Ended(Some("denied".into())))
        );
        assert_eq!(events.recv().await, None);
    }
}
