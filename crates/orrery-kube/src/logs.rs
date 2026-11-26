//! Pod log streaming into a shared `LogBuffer`.
//!
//! One task per (pod, container) reads `follow` streams line by line and pushes
//! them into the buffer in batches; the UI polls the buffer's counter and renders
//! only the visible range, so thousands of lines per second do not stall it.

use std::sync::Arc;
use std::time::Duration;

use futures::{AsyncBufReadExt, StreamExt};
use k8s_openapi::api::core::v1::Pod;
use kube::Client;
use kube::api::{Api, LogParams};
use orrery_core::logs::LogBuffer;
use tokio::runtime::Handle;
use tokio::task::JoinHandle;

/// One log source (shown with its own colour in "all replicas" mode).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogSource {
    pub pod: String,
    pub container: String,
}

#[derive(Clone, Debug)]
pub struct LogRequest {
    pub namespace: String,
    pub sources: Vec<LogSource>,
    pub follow: bool,
    pub previous: bool,
    pub tail_lines: i64,
}

/// A running log session. Dropping it stops the streams.
pub struct LogSession {
    pub buffer: Arc<LogBuffer>,
    pub sources: Vec<LogSource>,
    tasks: Vec<JoinHandle<()>>,
}

impl LogSession {
    pub(crate) fn start(client: Client, handle: &Handle, req: LogRequest, capacity: usize) -> Self {
        let buffer = Arc::new(LogBuffer::new(capacity));
        let api: Api<Pod> = Api::namespaced(client, &req.namespace);
        let tasks = req
            .sources
            .iter()
            .enumerate()
            .map(|(ix, src)| {
                let api = api.clone();
                let buffer = buffer.clone();
                let src = src.clone();
                let req = req.clone();
                handle.spawn(async move { stream_one(api, buffer, ix as u16, src, req).await })
            })
            .collect();
        Self {
            buffer,
            sources: req.sources,
            tasks,
        }
    }

    /// A session that only carries an error message.
    pub(crate) fn failed(message: String) -> Self {
        let buffer = Arc::new(LogBuffer::new(16));
        buffer.push_lines(0, [format!("ERROR {message}")]);
        Self {
            buffer,
            sources: Vec::new(),
            tasks: Vec::new(),
        }
    }
}

impl Drop for LogSession {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

async fn stream_one(
    api: Api<Pod>,
    buffer: Arc<LogBuffer>,
    ix: u16,
    src: LogSource,
    req: LogRequest,
) {
    let mut since_seconds: Option<i64> = None;
    let mut first = true;
    loop {
        let params = LogParams {
            container: Some(src.container.clone()),
            follow: req.follow && !req.previous,
            previous: req.previous,
            timestamps: true,
            tail_lines: if first { Some(req.tail_lines) } else { None },
            since_seconds,
            ..LogParams::default()
        };
        first = false;
        match api.log_stream(&src.pod, &params).await {
            Ok(reader) => {
                let mut chunks = std::pin::pin!(reader.lines().ready_chunks(1024));
                while let Some(chunk) = chunks.next().await {
                    let lines: Vec<String> = chunk.into_iter().filter_map(Result::ok).collect();
                    if !lines.is_empty() {
                        buffer.push_lines(ix, lines);
                    }
                }
            }
            Err(e) => {
                let msg = match &e {
                    kube::Error::Api(s) => s.message.clone(),
                    other => other.to_string(),
                };
                buffer.push_lines(
                    ix,
                    [format!(
                        "ERROR [orrery] {}/{}: {msg}",
                        src.pod, src.container
                    )],
                );
            }
        }
        if !(req.follow && !req.previous) {
            return;
        }
        // The container restarted or the stream was cut: resume shortly after.
        tokio::time::sleep(Duration::from_secs(2)).await;
        since_seconds = Some(3);
    }
}
