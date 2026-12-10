//! Bounded log buffer shared between log stream tasks and the UI.
//!
//! Stream tasks push lines in batches under a short mutex; the UI reads only the
//! visible range. A monotonically increasing sequence number lets the UI detect new
//! lines and keep stable positions while old lines are evicted.
//!
//! [`pods_of`] picks the pods whose logs a workload's or a Service's page shows.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::kind::Kind;
use crate::object::{Object, ObjectData};
use crate::owners::pod_owner_uids;
use crate::store::Store;

/// Kinds whose pods' logs show together on their page (besides a Pod's own).
pub fn has_pod_logs(kind: Kind) -> bool {
    matches!(
        kind,
        Kind::Deployment
            | Kind::StatefulSet
            | Kind::DaemonSet
            | Kind::ReplicaSet
            | Kind::Job
            | Kind::CronJob
            | Kind::Service
    )
}

/// The pods of `o`, sorted by name: what a workload created (through its
/// ReplicaSets or Jobs) or what a Service selects.
pub fn pods_of(store: &Store, o: &Object) -> Vec<Arc<Object>> {
    let clusters = std::slice::from_ref(&o.key.cluster);
    let same_ns = |p: &Object| p.key.namespace == o.key.namespace;
    let mut pods: Vec<Arc<Object>> = match &o.data {
        ObjectData::Service(s) => {
            if s.selector.is_empty() {
                return Vec::new();
            }
            store
                .list(clusters, Kind::Pod)
                .into_iter()
                .filter(|p| {
                    same_ns(p)
                        && s.selector
                            .iter()
                            .all(|(k, v)| p.label(k) == Some(v.as_str()))
                })
                .collect()
        }
        _ => {
            let owners = pod_owner_uids(store, o);
            store
                .list(clusters, Kind::Pod)
                .into_iter()
                .filter(|p| same_ns(p) && p.owners.iter().any(|r| owners.contains(r.uid.as_str())))
                .collect()
        }
    };
    pods.sort_by(|a, b| a.key.name.cmp(&b.key.name));
    pods
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogLevel {
    Error,
    Warn,
    Info,
    Debug,
    Other,
}

impl LogLevel {
    pub fn label(self) -> &'static str {
        match self {
            LogLevel::Error => "ERROR",
            LogLevel::Warn => "WARN",
            LogLevel::Info => "INFO",
            LogLevel::Debug => "DEBUG",
            LogLevel::Other => "",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogLine {
    pub seq: u64,
    /// Index of the source stream (pod/container) for colour-coding.
    pub source: u16,
    /// RFC 3339 timestamp from the API server, if requested.
    pub timestamp: Option<String>,
    pub text: String,
    pub level: LogLevel,
}

impl LogLine {
    /// The message without a leading level word that is shown in its own column
    /// (`ERROR dial tcp ...` -> `dial tcp ...`).
    pub fn message(&self) -> &str {
        strip_level_prefix(&self.text)
    }

    /// `HH:MM:SS.mmm` from the RFC 3339 timestamp.
    pub fn short_time(&self) -> &str {
        let Some(ts) = self.timestamp.as_deref() else {
            return "";
        };
        let (t, end) = match ts.split_once(['T', 't', ' ']) {
            Some((_, t)) => (t, t.find(['Z', 'z', '+', '-']).unwrap_or(t.len()).min(12)),
            None => (ts, ts.len().min(12)),
        };
        &t[..t.floor_char_boundary(end)]
    }
}

/// Detects the level of a log line from common formats (`ERROR`, `level=error`,
/// `"level":"error"`, `E1126 ...` klog prefixes, panics, exceptions).
pub fn detect_level(text: &str) -> LogLevel {
    let mut cut = text.len().min(160);
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    let head: &str = &text[..cut];
    let b = head.as_bytes();
    // klog: E1126 10:41:06.514
    if b.len() > 5 && b[1..5].iter().all(u8::is_ascii_digit) {
        match b[0] {
            b'E' | b'F' => return LogLevel::Error,
            b'W' => return LogLevel::Warn,
            b'I' => return LogLevel::Info,
            _ => {}
        }
    }
    let upper = head.to_ascii_uppercase();
    let has = |needle: &str| upper.contains(needle);
    if has("ERROR")
        || has("FATAL")
        || has("PANIC")
        || has("EXCEPTION")
        || has("LEVEL=ERR")
        || has("\"LEVEL\":\"ERR")
        || has("TRACEBACK")
        || has(" ERR ")
        || has("[ERR]")
        || has("CRITICAL")
    {
        LogLevel::Error
    } else if has("WARN") {
        LogLevel::Warn
    } else if has("DEBUG") || has("TRACE") {
        LogLevel::Debug
    } else if has("INFO") {
        LogLevel::Info
    } else {
        LogLevel::Other
    }
}

/// Removes a leading `INFO`/`WARN`/`ERROR`/... token (optionally bracketed or
/// followed by `:`).
pub fn strip_level_prefix(text: &str) -> &str {
    const WORDS: [&str; 8] = [
        "ERROR", "WARNING", "WARN", "INFO", "DEBUG", "TRACE", "FATAL", "CRITICAL",
    ];
    let t = text.trim_start();
    let (inner, rest_from) = if let Some(r) = t.strip_prefix('[') {
        match r.find(']') {
            Some(end) => (&r[..end], end + 2),
            None => return text,
        }
    } else {
        let end = t.find([' ', ':']).unwrap_or(t.len());
        (&t[..end], end)
    };
    if WORDS.iter().any(|w| inner.eq_ignore_ascii_case(w)) {
        let rest = &t[rest_from.min(t.len())..];
        rest.trim_start_matches(':').trim_start()
    } else {
        text
    }
}

/// Splits `2026-11-26T10:41:02.114123Z message` (kubectl `--timestamps`) into parts.
pub fn split_timestamp(line: &str) -> (Option<&str>, &str) {
    if let Some((ts, rest)) = line.split_once(' ')
        && ts.len() >= 20
        && ts.as_bytes()[4] == b'-'
        && ts.contains('T')
    {
        return (Some(ts), rest);
    }
    (None, line)
}

/// Sortable key for RFC 3339 timestamps: normalises valid timestamps to UTC
/// with nine fractional digits so trimmed fractions (`05.1Z` vs `05.15Z`) and
/// mixed UTC offsets (`-05:00`, `Z`, `+02:00`) sort in chronological order.
pub fn time_key(ts: &str) -> String {
    if let Some((secs, nanos)) = crate::time::parse_rfc3339_nanos(ts) {
        return crate::time::format_rfc3339_nanos(secs, nanos);
    }
    // Fallback for non-standard timestamps: search for timezone markers only
    // after the date/time separator so date hyphens are not mistaken for `-HH:MM`.
    let (main, zone) = match ts.split_once(['T', 't', ' ']) {
        Some((date, rest)) => match rest.find(['Z', 'z', '+', '-']) {
            Some(i) => (&ts[..date.len() + 1 + i], &rest[i..]),
            None => (ts, ""),
        },
        None => (ts, ""),
    };
    let (secs, frac) = main.split_once('.').unwrap_or((main, ""));
    format!("{secs}.{frac:0<9}{zone}")
}

/// Default byte cap on retained log text + timestamps per [`LogBuffer`] (32 MiB),
/// so pods emitting huge JSON/stack-trace lines cannot exhaust memory even below
/// the line-count cap.
pub const DEFAULT_MAX_BYTES: usize = 32 * 1024 * 1024;

fn line_bytes(line: &LogLine) -> usize {
    line.text.len() + line.timestamp.as_ref().map_or(0, String::len)
}

struct Ring {
    lines: VecDeque<LogLine>,
    bytes: usize,
}

pub struct LogBuffer {
    ring: Mutex<Ring>,
    capacity: usize,
    max_bytes: usize,
    next_seq: AtomicU64,
    /// Number of lines evicted from the front (so index -> seq mapping works).
    evicted: AtomicU64,
}

impl LogBuffer {
    pub fn new(capacity: usize) -> Self {
        Self::with_max_bytes(capacity, DEFAULT_MAX_BYTES)
    }

    pub fn with_max_bytes(capacity: usize, max_bytes: usize) -> Self {
        Self {
            ring: Mutex::new(Ring {
                lines: VecDeque::with_capacity(capacity.min(4096)),
                bytes: 0,
            }),
            capacity,
            max_bytes,
            next_seq: AtomicU64::new(0),
            evicted: AtomicU64::new(0),
        }
    }

    /// Appends raw lines from one source.
    pub fn push_lines(&self, source: u16, raw: impl IntoIterator<Item = String>) {
        let mut ring = self.ring.lock().unwrap();
        let base_seq = self.next_seq.load(Ordering::Relaxed);
        let mut added = 0u64;
        let mut popped = 0u64;
        for line in raw {
            let (ts, text) = split_timestamp(&line);
            let level = detect_level(text);
            let seq = base_seq + added;
            added += 1;
            let entry = LogLine {
                seq,
                source,
                timestamp: ts.map(str::to_string),
                text: text.to_string(),
                level,
            };
            ring.bytes += line_bytes(&entry);
            ring.lines.push_back(entry);
            // Keep at least the newest line when `capacity >= 1`, even if that
            // single line exceeds `max_bytes`.
            while ring.lines.len() > self.capacity
                || (ring.lines.len() > 1 && ring.bytes > self.max_bytes)
            {
                if let Some(old) = ring.lines.pop_front() {
                    ring.bytes = ring.bytes.saturating_sub(line_bytes(&old));
                    popped += 1;
                }
            }
        }
        // Publish evicted count before/with next_seq under the ring lock so
        // lock-free readers never see `next_seq` advance far ahead of `evicted`.
        if popped > 0 {
            self.evicted.fetch_add(popped, Ordering::AcqRel);
        }
        if added > 0 {
            self.next_seq.store(base_seq + added, Ordering::Release);
        }
    }

    /// Coherent `(first_seq, pushed)` snapshot under the ring lock.
    pub fn bounds(&self) -> (u64, u64) {
        let ring = self.ring.lock().unwrap();
        let pushed = self.next_seq.load(Ordering::Acquire);
        let first = ring.lines.front().map_or(pushed, |l| l.seq);
        (first, pushed)
    }

    /// Total retained text + timestamp bytes.
    pub fn bytes(&self) -> usize {
        self.ring.lock().unwrap().bytes
    }

    /// Total number of lines ever pushed (a cheap change detector).
    pub fn pushed(&self) -> u64 {
        self.next_seq.load(Ordering::Acquire)
    }

    pub fn len(&self) -> usize {
        self.ring.lock().unwrap().lines.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Sequence number of the oldest retained line.
    pub fn first_seq(&self) -> u64 {
        self.evicted.load(Ordering::Acquire)
    }

    pub fn clear(&self) {
        let mut ring = self.ring.lock().unwrap();
        let n = ring.lines.len() as u64;
        ring.lines.clear();
        ring.bytes = 0;
        self.evicted.fetch_add(n, Ordering::AcqRel);
    }

    /// Re-orders retained lines by timestamp (stable) and renumbers them. Used
    /// once after the initial tails of several merged streams have arrived.
    pub fn sort_by_time(&self) {
        let mut ring = self.ring.lock().unwrap();
        let first = ring.lines.front().map(|l| l.seq).unwrap_or(0);
        let mut v: Vec<LogLine> = ring.lines.drain(..).collect();
        v.sort_by_cached_key(|l| {
            (
                l.timestamp.as_deref().map(time_key).unwrap_or_default(),
                l.seq,
            )
        });
        for (i, l) in v.iter_mut().enumerate() {
            l.seq = first + i as u64;
        }
        ring.lines = v.into();
    }

    /// Copies lines with sequence numbers in `range` (clamped to what is retained).
    pub fn range(&self, range: std::ops::Range<u64>) -> Vec<LogLine> {
        let ring = self.ring.lock().unwrap();
        let first = ring
            .lines
            .front()
            .map_or_else(|| self.first_seq(), |l| l.seq);
        let start = range.start.max(first);
        let end = range.end;
        if start >= end {
            return Vec::new();
        }
        let len = ring.lines.len();
        let from = ((start - first) as usize).min(len);
        let to = ((end - first) as usize).min(len);
        ring.lines.range(from..to.max(from)).cloned().collect()
    }

    /// Visits lines with `seq >= since`, returning matching sequence numbers.
    pub fn scan_since(&self, since: u64, mut f: impl FnMut(&LogLine) -> bool) -> Vec<u64> {
        let ring = self.ring.lock().unwrap();
        let first = ring
            .lines
            .front()
            .map_or_else(|| self.first_seq(), |l| l.seq);
        let from = since.saturating_sub(first) as usize;
        let mut out = Vec::new();
        for l in ring.lines.range(from.min(ring.lines.len())..) {
            if f(l) {
                out.push(l.seq);
            }
        }
        out
    }

    /// Fetches specific lines by sequence number (missing ones are skipped).
    pub fn get_many(&self, seqs: &[u64]) -> Vec<LogLine> {
        let ring = self.ring.lock().unwrap();
        let first = ring.lines.front().map(|l| l.seq).unwrap_or(0);
        seqs.iter()
            .filter_map(|s| {
                s.checked_sub(first)
                    .and_then(|i| ring.lines.get(i as usize))
                    .cloned()
            })
            .collect()
    }
}

/// A log search: words that must all appear (in any order, ignoring case),
/// `-word` for words that must not, and `"quoted phrases"` (also `-"..."`)
/// for text with spaces. A backslash makes the next character literal (`\"`,
/// `\-x`, `\\`); a quote inside a word is literal already (`level":"error`).
/// Spaces alone search for nothing; `"  "` searches for them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LogQuery {
    include: Vec<String>,
    exclude: Vec<String>,
}

/// Lowercases one character at a time, the same way everywhere, so the
/// highlights find exactly what the filter matched (`str::to_lowercase`
/// treats a word-final Σ differently).
fn fold(text: &str) -> String {
    text.chars().flat_map(char::to_lowercase).collect()
}

impl LogQuery {
    pub fn parse(query: &str) -> Self {
        let mut q = Self::default();
        let mut chars = query.chars().peekable();
        loop {
            while chars.next_if(|c| c.is_whitespace()).is_some() {}
            let Some(&first) = chars.peek() else { break };
            let mut negated = false;
            if first == '-' {
                chars.next();
                // A lone `-` is searched for as is.
                match chars.peek() {
                    Some(c) if !c.is_whitespace() => negated = true,
                    _ => {
                        q.include.push("-".into());
                        continue;
                    }
                }
            }
            let phrase = chars.next_if_eq(&'"').is_some();
            let mut term = String::new();
            while let Some(c) = chars.next() {
                match c {
                    '\\' => term.extend(chars.next()),
                    // An unclosed quote runs to the end.
                    '"' if phrase => break,
                    c if c.is_whitespace() && !phrase => break,
                    c => term.push(c),
                }
            }
            if !term.is_empty() {
                let term = fold(&term);
                if negated {
                    q.exclude.push(term);
                } else {
                    q.include.push(term);
                }
            }
        }
        q
    }

    pub fn is_empty(&self) -> bool {
        self.include.is_empty() && self.exclude.is_empty()
    }

    /// Whether `text` has every included term and none of the excluded ones.
    pub fn matches(&self, text: &str) -> bool {
        if self.is_empty() {
            return true;
        }
        let lower = fold(text);
        self.include.iter().all(|t| lower.contains(t.as_str()))
            && !self.exclude.iter().any(|t| lower.contains(t.as_str()))
    }

    /// Where the included terms occur in `text`: sorted, merged byte ranges
    /// on character boundaries of `text` itself.
    pub fn highlights(&self, text: &str) -> Vec<std::ops::Range<usize>> {
        if self.include.is_empty() {
            return Vec::new();
        }
        // Lowercasing can change a character's length: map each byte of the
        // lowercased text back to the character it came from.
        let mut lower = String::with_capacity(text.len());
        let mut origin: Vec<(usize, usize)> = Vec::with_capacity(text.len());
        for (at, ch) in text.char_indices() {
            let before = lower.len();
            lower.extend(ch.to_lowercase());
            origin.extend(std::iter::repeat_n(
                (at, at + ch.len_utf8()),
                lower.len() - before,
            ));
        }
        let mut ranges: Vec<std::ops::Range<usize>> = self
            .include
            .iter()
            .flat_map(|t| {
                lower
                    .match_indices(t.as_str())
                    .map(|(i, m)| origin[i].0..origin[i + m.len() - 1].1)
                    .collect::<Vec<_>>()
            })
            .collect();
        ranges.sort_by_key(|r| (r.start, r.end));
        let mut merged: Vec<std::ops::Range<usize>> = Vec::with_capacity(ranges.len());
        for r in ranges {
            match merged.last_mut() {
                Some(last) if r.start <= last.end => last.end = last.end.max(r.end),
                _ => merged.push(r),
            }
        }
        merged
    }

    /// The highlights of a log line as shown: whether any falls in the level
    /// prefix the message drops (the level column is marked instead), and
    /// the ranges within [`LogLine::message`].
    pub fn line_highlights(&self, line: &LogLine) -> (bool, Vec<std::ops::Range<usize>>) {
        let skip = line.text.len() - line.message().len();
        let mut in_prefix = false;
        let ranges = self
            .highlights(&line.text)
            .into_iter()
            .filter_map(|r| {
                in_prefix |= r.start < skip;
                (r.end > skip).then(|| r.start.max(skip) - skip..r.end - skip)
            })
            .collect();
        (in_prefix, ranges)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cluster::ClusterId;
    use crate::graph::tests::{obj, owned_by, pod_of, web, workload};
    use crate::object::{ObjectKey, ServiceInfo};

    #[test]
    fn pods_of_workloads_and_services() {
        let store = Store::new();
        let c = ClusterId::new("a");
        web(&store, &c);
        let get = |kind, name| {
            store
                .get(&ObjectKey::new(c.clone(), kind, Some("ns"), name))
                .unwrap()
        };
        let names = |pods: Vec<Arc<Object>>| {
            pods.iter()
                .map(|p| p.name().to_string())
                .collect::<Vec<_>>()
        };
        // Through the ReplicaSet, and from the ReplicaSet itself.
        let both = ["web-new-a", "web-new-b"];
        assert_eq!(names(pods_of(&store, &get(Kind::Deployment, "web"))), both);
        assert_eq!(
            names(pods_of(&store, &get(Kind::ReplicaSet, "web-new"))),
            both
        );
        // A CronJob's pods belong to its Jobs.
        store.replace_all(
            &c,
            Kind::CronJob,
            vec![obj(&c, Kind::CronJob, "ns", "nightly", workload(0, 0))],
        );
        store.replace_all(
            &c,
            Kind::Job,
            vec![owned_by(
                obj(&c, Kind::Job, "ns", "nightly-1", workload(1, 0)),
                "CronJob",
                "nightly",
            )],
        );
        let mut pods = store.list(std::slice::from_ref(&c), Kind::Pod);
        let run = owned_by(
            crate::object::testutil::pod(c.as_str(), "ns", "nightly-1-x", "Running"),
            "Job",
            "nightly-1",
        );
        pods.push(Arc::new(run));
        // Same owner name in another namespace does not count.
        let mut stray = pod_of(&c, "elsewhere", "Running", "web-new");
        stray.key.namespace = Some("other".into());
        pods.push(Arc::new(stray));
        store.replace_all(&c, Kind::Pod, pods.iter().map(|p| (**p).clone()).collect());
        assert_eq!(
            names(pods_of(&store, &get(Kind::CronJob, "nightly"))),
            ["nightly-1-x"]
        );
        assert_eq!(names(pods_of(&store, &get(Kind::Deployment, "web"))), both);
        // A Service: the pods it selects; none without a selector.
        let svc = |name: &str, sel: &[(&str, &str)]| {
            obj(
                &c,
                Kind::Service,
                "ns",
                name,
                ObjectData::Service(ServiceInfo {
                    selector: sel
                        .iter()
                        .map(|(k, v)| (k.to_string(), v.to_string()))
                        .collect(),
                    ..Default::default()
                }),
            )
        };
        assert_eq!(names(pods_of(&store, &svc("web", &[("app", "web")]))), both);
        assert!(pods_of(&store, &svc("ext", &[])).is_empty());
        assert!(has_pod_logs(Kind::CronJob) && !has_pod_logs(Kind::Pod));
    }

    #[test]
    fn ring_evicts_and_keeps_seq() {
        let buf = LogBuffer::new(3);
        buf.push_lines(0, (0..5).map(|i| format!("line {i}")));
        assert_eq!(buf.len(), 3);
        assert_eq!(buf.pushed(), 5);
        assert_eq!(buf.first_seq(), 2);
        let lines = buf.range(0..10);
        assert_eq!(
            lines.iter().map(|l| l.seq).collect::<Vec<_>>(),
            vec![2, 3, 4]
        );
        assert_eq!(buf.range(3..4)[0].text, "line 3");
        assert_eq!(buf.get_many(&[1, 4]).len(), 1);
    }

    #[test]
    fn byte_budget_evicts_oldest_lines_and_keeps_newest() {
        let buf = LogBuffer::with_max_bytes(100, 25);
        buf.push_lines(
            0,
            ["1234567890", "abcdefghij", "klmnopqrst"]
                .into_iter()
                .map(String::from),
        );
        // 30 bytes exceeds 25 -> first line evicted, leaving 2 lines (20 bytes).
        assert_eq!(buf.len(), 2);
        assert_eq!(buf.bytes(), 20);
        assert_eq!(buf.first_seq(), 1);
        assert_eq!(buf.bounds(), (1, 3));
        assert_eq!(
            buf.range(0..10)
                .iter()
                .map(|l| (l.seq, l.text.as_str()))
                .collect::<Vec<_>>(),
            vec![(1, "abcdefghij"), (2, "klmnopqrst")]
        );
        // A single oversized line evicts everything before it, but is kept itself.
        let huge = "x".repeat(40);
        buf.push_lines(0, [huge.clone()]);
        assert_eq!(buf.len(), 1);
        assert_eq!(buf.bytes(), 40);
        assert_eq!(buf.first_seq(), 3);
        assert_eq!(buf.bounds(), (3, 4));
        assert_eq!(buf.range(0..10)[0].text, huge);
        buf.clear();
        assert_eq!(buf.bytes(), 0);
        assert_eq!(buf.first_seq(), 4);
        assert_eq!(buf.bounds(), (4, 4));
    }

    #[test]
    fn levels() {
        assert_eq!(
            detect_level("ERROR fatal: could not initialise"),
            LogLevel::Error
        );
        assert_eq!(detect_level("level=error msg=boom"), LogLevel::Error);
        assert_eq!(
            detect_level(r#"{"level":"error","msg":"x"}"#),
            LogLevel::Error
        );
        assert_eq!(
            detect_level("E1126 10:41:06.514 main.go:12] failed"),
            LogLevel::Error
        );
        assert_eq!(detect_level("WARN postgres not ready"), LogLevel::Warn);
        assert_eq!(detect_level("INFO GET /healthz 200"), LogLevel::Info);
        assert_eq!(detect_level("hello"), LogLevel::Other);
    }

    #[test]
    fn sorts_merged_streams_by_time() {
        let buf = LogBuffer::new(100);
        buf.push_lines(
            0,
            [
                "2026-01-01T00:00:05.15Z a2".into(),
                "2026-01-01T00:00:06Z a3".into(),
            ],
        );
        buf.push_lines(
            1,
            [
                "2026-01-01T00:00:05.1Z b1".into(),
                "2026-01-01T00:00:05.2Z b2".into(),
            ],
        );
        buf.sort_by_time();
        let texts: Vec<_> = buf.range(0..10).into_iter().map(|l| l.text).collect();
        assert_eq!(texts, vec!["b1", "a2", "b2", "a3"]);
        assert_eq!(
            buf.range(0..10).iter().map(|l| l.seq).collect::<Vec<_>>(),
            vec![0, 1, 2, 3]
        );
        assert!(time_key("2026-01-01T00:00:05.1Z") < time_key("2026-01-01T00:00:05.15Z"));
    }

    #[test]
    fn level_prefix() {
        assert_eq!(
            strip_level_prefix("ERROR dial tcp: refused"),
            "dial tcp: refused"
        );
        assert_eq!(strip_level_prefix("[WARN] slow"), "slow");
        assert_eq!(strip_level_prefix("info: ok"), "ok");
        assert_eq!(strip_level_prefix("GET /healthz"), "GET /healthz");
        assert_eq!(strip_level_prefix("INFO"), "");
    }

    #[test]
    fn timestamps() {
        let (ts, rest) = split_timestamp("2026-11-26T10:41:02.114123456Z POST /v1/charges 201");
        assert_eq!(ts, Some("2026-11-26T10:41:02.114123456Z"));
        assert_eq!(rest, "POST /v1/charges 201");
        let buf = LogBuffer::new(10);
        buf.push_lines(1, ["2026-11-26T10:41:02.114123456Z hi".to_string()]);
        assert_eq!(buf.range(0..1)[0].short_time(), "10:41:02.114");
        assert_eq!(split_timestamp("no timestamp here").0, None);
    }

    #[test]
    fn timestamps_handle_negative_offsets_and_multibyte_utf8() {
        let line = |ts: &str| LogLine {
            seq: 0,
            source: 0,
            timestamp: Some(ts.to_string()),
            text: String::new(),
            level: LogLevel::Other,
        };
        assert_eq!(line("2026-11-26T10:41:02-05:00").short_time(), "10:41:02");
        assert_eq!(
            line("2026-11-26T10:41:02.1-05:00").short_time(),
            "10:41:02.1"
        );
        assert_eq!(
            line("2026-11-26t10:41:02.12345z").short_time(),
            "10:41:02.123"
        );
        assert_eq!(line("2026-11-26T10:41:02+02:00").short_time(), "10:41:02");
        assert_eq!(line("2026-11-26 10:41:02-05:00").short_time(), "10:41:02");
        // Multi-byte UTF-8 straddling byte 12 must not panic.
        assert_eq!(line("2026-11-26T10:41:02.éé").short_time(), "10:41:02.é");
        assert_eq!(line("xéééééé").short_time(), "xééééé");

        // Negative offsets sort accurately with trimmed fractions and mixed zones.
        assert!(time_key("2026-01-01T00:00:05-05:00") < time_key("2026-01-01T00:00:05.1-05:00"));
        assert!(time_key("2026-01-01T00:00:05.1-05:00") < time_key("2026-01-01T00:00:05.15-05:00"));
        // 07:00:05.12+02:00 == 05:00:05.12Z, right between 00:00:05.1-05:00 and 00:00:05.15-05:00.
        assert!(time_key("2026-01-01T00:00:05.1-05:00") < time_key("2026-01-01T07:00:05.12+02:00"));
        assert!(
            time_key("2026-01-01T07:00:05.12+02:00") < time_key("2026-01-01T00:00:05.15-05:00")
        );
        // Year/day rollover across offsets.
        assert_eq!(
            time_key("2026-01-01T01:00:00+02:00"),
            time_key("2025-12-31T23:00:00Z")
        );
        assert_eq!(
            time_key("2025-12-31T23:30:00-02:00"),
            time_key("2026-01-01T01:30:00Z")
        );
        // Non-standard fallback does not panic on multi-byte UTF-8 or date hyphens.
        assert_eq!(
            time_key("2026-01-01T10:41:02é-05:00"),
            "2026-01-01T10:41:02é.000000000-05:00"
        );
    }

    #[test]
    fn scan_since_filters() {
        let buf = LogBuffer::new(100);
        buf.push_lines(0, ["a ERROR".into(), "b".into(), "c ERROR".into()]);
        let hits = buf.scan_since(0, |l| l.level == LogLevel::Error);
        assert_eq!(hits, vec![0, 2]);
        let hits = buf.scan_since(1, |l| l.level == LogLevel::Error);
        assert_eq!(hits, vec![2]);
    }

    #[test]
    fn level_detection_cuts_at_char_boundary() {
        // 'é' is two bytes; put it across byte 160.
        let line = format!("{}é ERROR", "x".repeat(159));
        assert_eq!(detect_level(&line), LogLevel::Other);
        let line = format!("{}ERROR 日本語{}", "x".repeat(150), "日".repeat(10));
        assert_eq!(detect_level(&line), LogLevel::Error);
    }

    #[test]
    fn range_after_clear_is_empty() {
        let buf = LogBuffer::new(1000);
        buf.push_lines(0, (0..100).map(|i| format!("line {i}")));
        buf.clear();
        assert!(buf.range(100..101).is_empty());
        assert!(buf.range(0..200).is_empty());
        assert!(buf.scan_since(50, |_| true).is_empty());
        buf.push_lines(0, ["next".to_string()]);
        assert_eq!(buf.range(100..101)[0].text, "next");
    }

    #[test]
    fn log_queries_take_several_words_exclusions_and_phrases() {
        let q = LogQuery::parse("  ledger  -healthz \"upstream timeout\" -\"GET /ready\" ");
        assert_eq!(q.include, ["ledger", "upstream timeout"]);
        assert_eq!(q.exclude, ["healthz", "get /ready"]);
        assert!(q.matches("Upstream TIMEOUT calling LEDGER"));
        assert!(q.matches("ledger: upstream timeout"), "any order");
        assert!(!q.matches("ledger only"));
        assert!(!q.matches("ledger upstream timeout /healthz"));
        assert!(!q.matches("ledger upstream timeout get /ready"));
        // Escapes and quotes inside words are literal: JSON and flags.
        let q = LogQuery::parse(r#"level":"error \-\-verbose \"x\" a\ b"#);
        assert_eq!(
            q.include,
            [r#"level":"error"#, "--verbose", r#""x""#, "a b"]
        );
        assert!(q.matches(r#"{"level":"error","msg":"x"} --verbose "x" a b"#));
        let q = LogQuery::parse(r#""say \"hi\"" -"a\\b""#);
        assert_eq!(q.include, [r#"say "hi""#]);
        assert_eq!(q.exclude, [r"a\b"]);
        // Spaces alone search for nothing; quoted, they are searched for.
        assert_eq!(LogQuery::parse(r#""  ""#).include, ["  "]);
        // A lone dash is a word; an unclosed quote runs to the end.
        let q = LogQuery::parse("a - \"b c");
        assert_eq!(q.include, ["a", "-", "b c"]);
        assert!(q.exclude.is_empty());
        assert!(LogQuery::parse("   ").is_empty());
        assert!(LogQuery::parse("").matches("anything"));
        // Only exclusions: everything else matches.
        assert!(LogQuery::parse("-debug").matches("info line"));
        assert!(!LogQuery::parse("-debug").matches("DEBUG line"));
    }

    #[test]
    fn highlights_cover_every_included_word_in_the_original_text() {
        let q = LogQuery::parse("err -x rro");
        // Overlapping and repeated matches merge; exclusions are not marked.
        assert_eq!(q.highlights("Error, then err again"), [0..4, 12..15]);
        // Lowercasing that changes length maps back to whole characters:
        // "İ" (2 bytes) lowercases to 3 bytes.
        let q = LogQuery::parse("i̇d");
        let text = "İD=7";
        assert_eq!(
            q.highlights(text),
            vec![std::ops::Range { start: 0, end: 3 }]
        );
        assert_eq!(&text[0..3], "İD");
        assert!(LogQuery::parse("-only").highlights("only").is_empty());
        // The filter and the highlights lowercase alike (a final sigma).
        let q = LogQuery::parse("ΟΔΟΣ");
        assert!(q.matches("ΟΔΟΣ 1"));
        assert_eq!(q.highlights("ΟΔΟΣ 1").len(), 1);
        // A match in the level prefix marks the level; one running into the
        // message is cut to the message.
        let line = |text: &str| LogLine {
            seq: 0,
            source: 0,
            timestamp: None,
            text: text.into(),
            level: LogLevel::Error,
        };
        let l = line("ERROR: disk full");
        assert_eq!(l.message(), "disk full");
        assert_eq!(LogQuery::parse("error").line_highlights(&l), (true, vec![]));
        assert_eq!(
            LogQuery::parse(r#""error: disk""#).line_highlights(&l),
            (true, vec![std::ops::Range { start: 0, end: 4 }])
        );
        assert_eq!(
            LogQuery::parse("full").line_highlights(&l),
            (false, vec![std::ops::Range { start: 5, end: 9 }])
        );
    }
}
