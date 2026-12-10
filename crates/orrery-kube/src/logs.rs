//! Pod log streaming into a shared `LogBuffer`.
//!
//! One task per (pod, container) reads `follow` streams line by line and pushes
//! them into the buffer in batches; the UI polls the buffer's counter and renders
//! only the visible range, so thousands of lines per second do not stall it.

use std::sync::Arc;
use std::time::Duration;

use futures::{AsyncBufReadExt, StreamExt};
use k8s_openapi::api::core::v1::Pod;
use k8s_openapi::jiff::Timestamp;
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

/// A running log session. Dropping it stops the streams. Sources can be added
/// and stopped while it runs (pods coming and going); a source's index (the
/// lines' `source`) never changes.
pub struct LogSession {
    pub buffer: Arc<LogBuffer>,
    pub sources: Vec<LogSource>,
    /// One per source; `None` once stopped (or never started).
    tasks: Vec<Option<JoinHandle<()>>>,
    /// How to start more streams; `None` for a failed session.
    spawner: Option<(Api<Pod>, Handle)>,
    /// Options for every stream (its `sources` unused).
    req: LogRequest,
}

impl LogSession {
    pub(crate) fn start(client: Client, handle: &Handle, req: LogRequest, capacity: usize) -> Self {
        let api: Api<Pod> = Api::namespaced(client, &req.namespace);
        let sources = req.sources.clone();
        let mut session = Self {
            buffer: Arc::new(LogBuffer::new(capacity)),
            sources: Vec::new(),
            tasks: Vec::new(),
            spawner: Some((api, handle.clone())),
            req: LogRequest {
                sources: Vec::new(),
                ..req
            },
        };
        for src in sources {
            session.add(src);
        }
        session
    }

    /// A session that only carries an error message.
    pub(crate) fn failed(message: String) -> Self {
        let buffer = Arc::new(LogBuffer::new(16));
        buffer.push_lines(0, [format!("ERROR {message}")]);
        Self {
            buffer,
            sources: Vec::new(),
            tasks: Vec::new(),
            spawner: None,
            req: LogRequest {
                namespace: String::new(),
                sources: Vec::new(),
                follow: false,
                previous: false,
                tail_lines: 0,
            },
        }
    }

    /// The session could not start (the cluster was not connected): it holds
    /// only the error and streams nothing.
    pub fn is_failed(&self) -> bool {
        self.spawner.is_none()
    }

    /// Starts streaming `src`; returns its index.
    pub fn add(&mut self, src: LogSource) -> usize {
        let ix = self.sources.len();
        let task = self.spawner.as_ref().map(|(api, handle)| {
            let (api, buffer) = (api.clone(), self.buffer.clone());
            let (src, req) = (src.clone(), self.req.clone());
            handle.spawn(async move { stream_one(api, buffer, ix as u16, src, req).await })
        });
        self.sources.push(src);
        self.tasks.push(task);
        ix
    }

    /// Stops streaming source `ix` (its lines stay).
    pub fn stop(&mut self, ix: usize) {
        if let Some(t) = self.tasks.get_mut(ix).and_then(Option::take) {
            t.abort();
        }
    }

    /// Stops all active stream tasks while keeping buffered lines and source
    /// metadata intact (e.g. while the Logs tab is hidden).
    pub fn stop_all(&mut self) {
        for slot in &mut self.tasks {
            if let Some(t) = slot.take() {
                t.abort();
            }
        }
    }

    /// Whether source `ix` is still streaming (a stream that ended on its own,
    /// e.g. without follow, counts as stopped).
    pub fn is_running(&self, ix: usize) -> bool {
        self.tasks
            .get(ix)
            .and_then(Option::as_ref)
            .is_some_and(|t| !t.is_finished())
    }
}

impl Drop for LogSession {
    fn drop(&mut self) {
        for t in self.tasks.iter().flatten() {
            t.abort();
        }
    }
}

/// Where a followed stream left off, so a reconnect resumes without gaps or repeats.
#[derive(Default)]
struct Resume {
    /// Timestamp of the last line received.
    last: Option<Timestamp>,
    /// How many received lines carried exactly `last`.
    at_last: usize,
}

impl Resume {
    /// Whether `line` was already received before a reconnect (resumed streams
    /// start at the second of `last`, rounded down).
    fn seen(&mut self, line: &str, skip_at_last: &mut usize) -> bool {
        let ts = orrery_core::logs::split_timestamp(line)
            .0
            .and_then(|t| t.parse::<Timestamp>().ok());
        let (Some(ts), Some(last)) = (ts, self.last) else {
            return false;
        };
        if ts < last {
            return true;
        }
        if ts == last && *skip_at_last > 0 {
            *skip_at_last -= 1;
            return true;
        }
        false
    }

    fn record(&mut self, line: &str) {
        let Some(ts) = orrery_core::logs::split_timestamp(line)
            .0
            .and_then(|t| t.parse::<Timestamp>().ok())
        else {
            return;
        };
        if self.last == Some(ts) {
            self.at_last += 1;
        } else if self.last.is_none_or(|l| ts > l) {
            self.last = Some(ts);
            self.at_last = 1;
        }
    }
}

const MIN_RETRY: Duration = Duration::from_secs(2);
const MAX_RETRY: Duration = Duration::from_secs(30);

async fn stream_one(
    api: Api<Pod>,
    buffer: Arc<LogBuffer>,
    ix: u16,
    src: LogSource,
    req: LogRequest,
) {
    let follow = req.follow && !req.previous;
    let mut resume = Resume::default();
    let mut first = true;
    let mut retry = MIN_RETRY;
    let mut last_error: Option<String> = None;
    loop {
        let params = LogParams {
            container: Some(src.container.clone()),
            follow,
            previous: req.previous,
            timestamps: true,
            tail_lines: if first { Some(req.tail_lines) } else { None },
            // Resume from the last line seen (the API rounds down to the second;
            // lines already shown are skipped below). Without one, a restarted
            // container is read from its start.
            since_time: if first { None } else { resume.last },
            ..LogParams::default()
        };
        let mut got_lines = false;
        match api.log_stream(&src.pod, &params).await {
            Ok(reader) => {
                first = false;
                last_error = None;
                let mut skip_at_last = resume.at_last;
                let mut chunks = std::pin::pin!(reader.lines().ready_chunks(1024));
                while let Some(chunk) = chunks.next().await {
                    let lines: Vec<String> = chunk
                        .into_iter()
                        .filter_map(Result::ok)
                        .filter(|l| !resume.seen(l, &mut skip_at_last))
                        .collect();
                    if lines.is_empty() {
                        continue;
                    }
                    got_lines = true;
                    // Lines are new from here on: nothing more to skip.
                    skip_at_last = 0;
                    for l in &lines {
                        resume.record(l);
                    }
                    buffer.push_lines(ix, lines);
                }
            }
            Err(e) => {
                let gone = matches!(&e, kube::Error::Api(s) if s.code == 404);
                let msg = match &e {
                    kube::Error::Api(s) => s.message.clone(),
                    other => other.to_string(),
                };
                // Report each distinct failure once, not on every retry.
                if last_error.as_deref() != Some(msg.as_str()) {
                    buffer.push_lines(
                        ix,
                        [format!(
                            "ERROR [orrery] {}/{}: {msg}",
                            src.pod, src.container
                        )],
                    );
                    last_error = Some(msg);
                }
                if gone {
                    // The pod was deleted: nothing more will come.
                    return;
                }
            }
        }
        if !follow {
            return;
        }
        // The container restarted or the stream was cut: resume after a pause
        // that grows while nothing new arrives.
        retry = if got_lines {
            MIN_RETRY
        } else {
            (retry * 2).min(MAX_RETRY)
        };
        tokio::time::sleep(retry).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_skips_lines_already_seen() {
        let mut r = Resume::default();
        for l in [
            "2026-11-26T10:00:00.5Z a",
            "2026-11-26T10:00:01.1Z b",
            "2026-11-26T10:00:01.1Z c",
        ] {
            r.record(l);
        }
        // The resumed stream starts at 10:00:01.
        let mut skip = r.at_last;
        let fresh: Vec<&str> = [
            "2026-11-26T10:00:01.1Z b",
            "2026-11-26T10:00:01.1Z c",
            "2026-11-26T10:00:01.1Z d",
            "2026-11-26T10:00:02Z e",
        ]
        .into_iter()
        .filter(|l| !r.seen(l, &mut skip))
        .collect();
        assert_eq!(
            fresh,
            ["2026-11-26T10:00:01.1Z d", "2026-11-26T10:00:02Z e"]
        );
        let mut skip = r.at_last;
        assert!(r.seen("2026-11-26T10:00:01.05Z x", &mut skip));
        assert!(!r.seen("no timestamp", &mut skip));
    }
}
