//! Log viewer: follow, container picker (or all containers), previous instance,
//! all replicas (merged, colour-coded per pod), search, wrap, error highlighting.
//! On a workload's or a Service's page it streams all their pods, picks up new
//! ones and stops those that are gone; chips per pod filter the lines.
//!
//! Lines live in a `LogBuffer` filled by tokio tasks; a 50 ms poll on the GPUI
//! executor picks up new lines and splices them into a virtualized `list`, so the
//! cost per frame is bounded by the visible rows, not the line rate.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::live_region::LiveRegion;
use gpui_kit::component::popover::Popover;
use gpui_kit::component::{Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use orrery_core::logs::{LogBuffer, LogLevel, LogLine, LogQuery};
use orrery_core::object::{ContainerRole, OwnerRef};
use orrery_core::{Kind, Object, ObjectKey};
use orrery_kube::{LogRequest, LogSession, LogSource};

use crate::state::AppState;
use crate::theme::*;
use crate::widgets::*;

/// Distinct, muted colours for merged replica streams.
const SOURCE_COLORS: [u32; 6] = [0xDB9A94, 0x8DAFD8, 0xB3A5D2, 0x93C29C, 0xD6BD80, 0x7FC4C4];
/// Pods streamed at once on a workload's page.
const MAX_PODS: usize = 20;
/// How often the pods of a workload are checked for new and gone ones.
const SYNC_EVERY: Duration = Duration::from_secs(1);
/// Gone pods kept as chips (their lines stay either way).
const MAX_GONE: usize = 10;

/// A pod whose logs are (or were) streamed.
struct Streamed {
    name: String,
    /// Index into [`SOURCE_COLORS`], kept while other pods come and go.
    color: usize,
}

/// A container offered in the log viewer's container picker.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ContainerOption {
    name: String,
    role: ContainerRole,
}

impl ContainerOption {
    fn tag(&self) -> Option<&'static str> {
        self.role.tag()
    }

    fn serves(&self) -> bool {
        self.role.serves()
    }
}

/// Unique containers across `pods`: app containers first, then native sidecars,
/// then regular init containers, keeping each group's spec order.
fn collect_containers(pods: &[Arc<Object>]) -> Vec<ContainerOption> {
    let mut app = Vec::new();
    let mut sidecars = Vec::new();
    let mut init = Vec::new();
    let mut seen = HashSet::new();
    for p in pods.iter().filter_map(|p| p.pod()) {
        for c in &p.containers {
            if !seen.insert(c.name.as_str()) {
                continue;
            }
            let opt = ContainerOption {
                name: c.name.clone(),
                role: c.role,
            };
            match c.role {
                ContainerRole::App => app.push(opt),
                ContainerRole::Sidecar => sidecars.push(opt),
                ContainerRole::Init => init.push(opt),
            }
        }
    }
    app.extend(sidecars);
    app.extend(init);
    app
}

pub struct LogsPanel {
    state: Entity<AppState>,
    /// A pod, or a workload / Service whose pods are shown.
    target: ObjectKey,
    containers: Vec<ContainerOption>,
    container: String,
    /// Every container of every pod (one stream each).
    all_containers: bool,
    /// For a pod: its controller's other pods too.
    all_replicas: bool,
    /// Pods streamed, in the order they were added.
    pods: Vec<Streamed>,
    next_color: usize,
    /// Streamed pods no longer in the store (their streams stopped).
    gone: HashSet<String>,
    /// Pods the target has (more than `pods` when capped).
    total_pods: usize,
    /// Pods whose lines are filtered out.
    hidden: HashSet<String>,
    synced: Instant,
    previous: bool,
    follow: bool,
    wrap: bool,
    container_open: bool,
    search: Entity<InputState>,
    /// The parsed search: words, `-exclusions` and `"phrases"`.
    query: LogQuery,
    session: Option<LogSession>,
    buffer: Option<Arc<LogBuffer>>,
    /// Sequence number of item 0 in the list (unfiltered mode).
    base_seq: u64,
    /// Matching sequence numbers when searching or filtering pods.
    matches: Vec<u64>,
    scanned_to: u64,
    shown: usize,
    /// When the current session started; merged tails are re-sorted once.
    started: std::time::Instant,
    sorted: bool,
    /// (window start, lines pushed at start, poll time spent) for rate logging.
    rate: (std::time::Instant, u64, Duration),
    /// Cached replica count for pod targets, keyed by the Pod bucket fingerprint.
    replica_cache: Option<(u64, usize)>,
    /// Whether the Logs tab is currently visible.
    active: bool,
    /// Live follow streams were stopped while the tab was hidden.
    streams_paused: bool,
    list: ListState,
    _poll: Option<Task<()>>,
    _subs: Vec<Subscription>,
}

/// Number of pods sharing `pod`'s controller without cloning the cluster's pod list.
fn replica_count(store: &orrery_core::Store, pod: &Object) -> usize {
    let Some(owner) = pod.controller() else {
        return 1;
    };
    let mut count = 0usize;
    let mut saw_self = false;
    store.for_each(std::slice::from_ref(&pod.key.cluster), Kind::Pod, |p| {
        if p.key.namespace == pod.key.namespace
            && p.controller().is_some_and(|c| c.uid == owner.uid)
        {
            count += 1;
            if p.key == pod.key {
                saw_self = true;
            }
        }
    });
    if saw_self { count } else { count + 1 }
}

/// Pods sharing the given pod's controller (the owner's replicas), sorted.
pub fn replica_pods(pods: &[Arc<Object>], pod: &Object) -> Vec<Arc<Object>> {
    let owner: Option<&OwnerRef> = pod.controller();
    let mut out: Vec<Arc<Object>> = match owner {
        Some(o) => pods
            .iter()
            .filter(|p| {
                p.key.cluster == pod.key.cluster
                    && p.key.namespace == pod.key.namespace
                    && p.controller().is_some_and(|c| c.uid == o.uid)
            })
            .cloned()
            .collect(),
        None => Vec::new(),
    };
    if !out.iter().any(|p| p.key == pod.key) {
        out.push(Arc::new(pod.clone()));
    }
    out.sort_by(|a, b| a.key.name.cmp(&b.key.name));
    out
}

/// Whether a stream from `pod` is wanted for `container`. When `all` is set,
/// streams every serving container (app containers and native sidecars). When a
/// specific container is chosen (including an init container), a pod's own page
/// asks for it directly and a workload's pods are skipped if they lack it.
fn sources_for(pod: &Object, container: &str, all: bool, strict: bool) -> Vec<LogSource> {
    let source = |c: &str| LogSource {
        pod: pod.name().to_string(),
        container: c.to_string(),
    };
    if all {
        pod.pod()
            .map(|p| {
                p.containers
                    .iter()
                    .filter(|c| c.serves())
                    .map(|c| source(&c.name))
                    .collect()
            })
            .unwrap_or_default()
    } else {
        let has = pod
            .pod()
            .is_some_and(|p| p.containers.iter().any(|c| c.name == container));
        if !strict || has {
            vec![source(container)]
        } else {
            Vec::new()
        }
    }
}

/// What to do when the pods are now `wanted`: streamed pods that are gone,
/// and the indices of wanted pods to start (new ones, and pods back under a
/// gone one's name, as a StatefulSet's are), keeping at most `max` live.
#[derive(Debug, Default, PartialEq)]
struct Changes {
    gone: Vec<String>,
    start: Vec<usize>,
}

fn changes(pods: &[Streamed], gone: &HashSet<String>, wanted: &[&str], max: usize) -> Changes {
    let mut out = Changes::default();
    for p in pods {
        if !gone.contains(&p.name) && !wanted.contains(&p.name.as_str()) {
            out.gone.push(p.name.clone());
        }
    }
    let mut live = pods.len() - gone.len() - out.gone.len();
    for (i, name) in wanted.iter().enumerate() {
        if live >= max {
            break;
        }
        let known = pods.iter().any(|p| p.name == *name);
        if known && !gone.contains(*name) {
            continue;
        }
        out.start.push(i);
        live += 1;
    }
    out
}

/// Short pod label for merged logs: the last name segment (`x2k4q`).
pub fn short_pod(name: &str) -> &str {
    name.rsplit('-')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(name)
}

impl LogsPanel {
    pub fn new(
        state: Entity<AppState>,
        target: ObjectKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Search logs: words, -exclude, \"phrase\"")
        });
        let list = ListState::new(0, ListAlignment::Top, px(400.));
        list.set_follow_mode(FollowMode::Tail);
        let subs = vec![
            cx.subscribe(&search, |this: &mut Self, s, ev: &InputEvent, cx| {
                if matches!(ev, InputEvent::Change) {
                    // A space or an unfinished `-` or `"` changes nothing:
                    // no rescan of the buffer.
                    let query = LogQuery::parse(&s.read(cx).value());
                    if query != this.query {
                        this.query = query;
                        this.rebuild(cx);
                    }
                }
            }),
        ];
        let mut this = Self {
            state,
            target,
            containers: Vec::new(),
            container: String::new(),
            all_containers: false,
            all_replicas: false,
            pods: Vec::new(),
            next_color: 0,
            gone: HashSet::new(),
            total_pods: 0,
            hidden: HashSet::new(),
            synced: Instant::now(),
            previous: false,
            follow: true,
            wrap: false,
            container_open: false,
            search,
            query: LogQuery::default(),
            session: None,
            buffer: None,
            base_seq: 0,
            matches: Vec::new(),
            scanned_to: 0,
            shown: 0,
            started: std::time::Instant::now(),
            sorted: false,
            rate: (std::time::Instant::now(), 0, Duration::ZERO),
            replica_cache: None,
            active: true,
            streams_paused: false,
            list,
            _poll: None,
            _subs: subs,
        };
        this.start_poll(cx);
        this.restart(cx);
        this
    }

    fn start_poll(&mut self, cx: &mut Context<Self>) {
        if self._poll.is_some() {
            return;
        }
        self._poll = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(50))
                    .await;
                if this.update(cx, |p, cx| p.poll(cx)).is_err() {
                    break;
                }
            }
        }));
    }

    /// Stops live follow streams and the 50 ms poll loop while the Logs tab is
    /// hidden, keeping the buffer and scroll position intact. Returning while
    /// tailing restarts the follow stream; returning while scrolled up or
    /// viewing `previous` logs keeps the buffered snapshot in place.
    pub fn set_active(&mut self, active: bool, cx: &mut Context<Self>) {
        if self.active == active {
            return;
        }
        self.active = active;
        if active {
            self.start_poll(cx);
            if self.streams_paused {
                if self.follow && !self.previous && self.list.is_following_tail() {
                    if self.target_object(cx).is_some() {
                        self.streams_paused = false;
                        self.restart(cx);
                    }
                } else {
                    self.poll(cx);
                }
            } else if self.session.is_none() {
                self.restart(cx);
            } else {
                self.poll(cx);
            }
        } else {
            self._poll = None;
            if self.follow
                && !self.previous
                && let Some(session) = self.session.as_mut()
            {
                session.stop_all();
                self.streams_paused = true;
            }
        }
    }

    fn target_object(&self, cx: &App) -> Option<Arc<Object>> {
        self.state.read(cx).store.get(&self.target)
    }

    fn is_pod(&self) -> bool {
        self.target.kind == Kind::Pod
    }

    /// The pods to stream for the current options, or `None` while the target is
    /// not in the store.
    fn wanted_pods(&self, cx: &App) -> Option<Vec<Arc<Object>>> {
        let o = self.target_object(cx)?;
        let store = &self.state.read(cx).store;
        Some(if !self.is_pod() {
            orrery_core::logs::pods_of(store, &o)
        } else if self.all_replicas {
            replica_pods(
                &store.list(std::slice::from_ref(&o.key.cluster), Kind::Pod),
                &o,
            )
        } else {
            vec![o]
        })
    }

    /// (Re)opens the log streams for the current options.
    fn restart(&mut self, cx: &mut Context<Self>) {
        let Some(wanted) = self.wanted_pods(cx) else {
            // Not in the store yet (watch syncing) or deleted while hidden:
            // leave any existing buffer/session metadata intact.
            return;
        };
        self.session = None;
        self.streams_paused = false;
        // Container names across the pods (app, then native sidecars, then init).
        self.containers = collect_containers(&wanted);
        if !self.containers.iter().any(|c| c.name == self.container) {
            self.container = self
                .containers
                .first()
                .map(|c| c.name.clone())
                .unwrap_or_default();
        }
        let serving_count = self.containers.iter().filter(|c| c.serves()).count();
        self.all_containers &= serving_count > 1;
        self.total_pods = wanted.len();
        let streamed = &wanted[..wanted.len().min(MAX_PODS)];
        let strict = !self.is_pod();
        let sources: Vec<LogSource> = streamed
            .iter()
            .flat_map(|p| sources_for(p, &self.container, self.all_containers, strict))
            .collect();
        self.pods = streamed
            .iter()
            .enumerate()
            .map(|(color, p)| Streamed {
                name: p.name().to_string(),
                color,
            })
            .collect();
        self.next_color = self.pods.len();
        self.gone.clear();
        self.hidden
            .retain(|h| self.pods.iter().any(|p| p.name == *h));
        self.synced = Instant::now();
        let req = LogRequest {
            namespace: self.target.namespace().to_string(),
            tail_lines: if sources.len() > 1 || !self.is_pod() {
                300
            } else {
                1000
            },
            sources,
            follow: self.follow,
            previous: self.previous,
        };
        let session = self
            .state
            .read(cx)
            .manager
            .open_logs(&self.target.cluster, req);
        self.buffer = Some(session.buffer.clone());
        self.session = Some(session);
        self.base_seq = 0;
        self.matches.clear();
        self.scanned_to = 0;
        self.shown = 0;
        self.started = std::time::Instant::now();
        self.sorted = false;
        self.list.reset(0);
        if self.follow {
            self.list.set_follow_mode(FollowMode::Tail);
        }
        cx.notify();
    }

    /// Keeps the streams in step with the pods: starts once pods exist,
    /// retries a session that could not start, and while following streams pods
    /// that appeared and stops those that are gone (a rollout, scaling).
    fn sync_pods(&mut self, cx: &mut Context<Self>) {
        if self.synced.elapsed() < SYNC_EVERY {
            return;
        }
        self.synced = Instant::now();
        let Some(session) = self.session.as_ref() else {
            return;
        };
        if session.is_failed() {
            let cluster = std::slice::from_ref(&self.target.cluster);
            if self.state.read(cx).manager.unavailable(cluster).is_empty() {
                self.restart(cx);
            }
            return;
        }
        if self.is_pod() && !self.all_replicas {
            return;
        }
        let Some(wanted) = self.wanted_pods(cx) else {
            return;
        };
        let strict = !self.is_pod();
        let live = self.pods.len() - self.gone.len();
        // Pods arrived after the page opened (or after all of them went): start
        // over, which also picks a container.
        if strict && live == 0 && !wanted.is_empty() {
            self.restart(cx);
            return;
        }
        // A finished read is a snapshot.
        if !self.follow || self.previous {
            return;
        }
        // The chosen container left with the old pods (renamed in a rollout).
        let has_container = |p: &Arc<Object>| {
            p.pod()
                .is_some_and(|i| i.containers.iter().any(|c| c.name == self.container))
        };
        if strict && !self.all_containers && !wanted.is_empty() && !wanted.iter().any(has_container)
        {
            self.restart(cx);
            return;
        }
        if self.total_pods != wanted.len() {
            self.total_pods = wanted.len();
            cx.notify();
        }
        let Some(session) = self.session.as_mut() else {
            return;
        };
        let names: Vec<&str> = wanted.iter().map(|p| p.name()).collect();
        let changes = changes(&self.pods, &self.gone, &names, MAX_PODS);
        for name in changes.gone {
            for ix in 0..session.sources.len() {
                if session.sources[ix].pod == name {
                    session.stop(ix);
                }
            }
            self.gone.insert(name);
            cx.notify();
        }
        for i in changes.start {
            let p = &wanted[i];
            if !self.gone.remove(p.name()) {
                self.pods.push(Streamed {
                    name: p.name().to_string(),
                    color: self.next_color,
                });
                self.next_color += 1;
            }
            for src in sources_for(p, &self.container, self.all_containers, strict) {
                if !self.containers.iter().any(|c| c.name == src.container) {
                    let role = p
                        .pod()
                        .and_then(|pi| pi.containers.iter().find(|c| c.name == src.container))
                        .map_or(ContainerRole::App, |c| c.role);
                    self.containers.push(ContainerOption {
                        name: src.container.clone(),
                        role,
                    });
                }
                session.add(src);
            }
            cx.notify();
        }
        // Keep the chip row short: forget the oldest gone pods.
        while self.gone.len() > MAX_GONE {
            let Some(ix) = self.pods.iter().position(|p| self.gone.contains(&p.name)) else {
                break;
            };
            let old = self.pods.remove(ix);
            self.gone.remove(&old.name);
            if self.hidden.remove(&old.name) {
                self.rebuild(cx);
            }
        }
    }

    /// Lines are narrowed down (search or hidden pods): the list shows `matches`.
    fn filtering(&self) -> bool {
        !self.query.is_empty() || !self.hidden.is_empty()
    }

    fn rebuild(&mut self, cx: &mut Context<Self>) {
        self.matches.clear();
        self.scanned_to = self.buffer.as_ref().map(|b| b.first_seq()).unwrap_or(0);
        self.shown = 0;
        self.list.reset(0);
        self.poll(cx);
        cx.notify();
    }

    fn poll(&mut self, cx: &mut Context<Self>) {
        let t0 = std::time::Instant::now();
        self.poll_inner(cx);
        self.rate.2 += t0.elapsed();
        if self.rate.0.elapsed() >= Duration::from_secs(5) {
            let pushed = self.buffer.as_ref().map(|b| b.pushed()).unwrap_or(0);
            let secs = self.rate.0.elapsed().as_secs_f64();
            tracing::debug!(
                target: "orrery::perf",
                "logs: {:.0} lines/s received, poll cost {:.2} ms/s, {} rows in list",
                pushed.saturating_sub(self.rate.1) as f64 / secs,
                self.rate.2.as_secs_f64() * 1000.0 / secs,
                self.shown
            );
            self.rate = (std::time::Instant::now(), pushed, Duration::ZERO);
        }
    }

    fn poll_inner(&mut self, cx: &mut Context<Self>) {
        if self.session.is_none() {
            if self.target_object(cx).is_some() {
                self.restart(cx);
            }
            return;
        }
        self.sync_pods(cx);
        let Some(buf) = self.buffer.clone() else {
            return;
        };
        let multi = self.session.as_ref().is_some_and(|s| s.sources.len() > 1);
        if multi && !self.sorted && self.started.elapsed() > Duration::from_millis(1500) {
            // Initial tails of several pods arrive in batches; order them by time once.
            self.sorted = true;
            buf.sort_by_time();
            self.base_seq = buf.first_seq();
            self.rebuild(cx);
            return;
        }
        let (first, pushed) = buf.bounds();
        if !self.filtering() {
            // Drop evicted lines from the front, append new ones at the end.
            if first > self.base_seq {
                let evicted = ((first - self.base_seq) as usize).min(self.shown);
                if evicted > 0 {
                    self.list.splice(0..evicted, 0);
                    self.shown -= evicted;
                }
                self.base_seq = first;
            }
            let total = pushed.saturating_sub(self.base_seq) as usize;
            if total > self.shown {
                self.list.splice(self.shown..self.shown, total - self.shown);
                self.shown = total;
                cx.notify();
            }
        } else {
            let mut changed = false;
            let evicted = self.matches.partition_point(|&seq| seq < first);
            if evicted > 0 {
                self.matches.drain(..evicted);
                let remove = evicted.min(self.shown);
                if remove > 0 {
                    self.list.splice(0..remove, 0);
                    self.shown -= remove;
                }
                changed = true;
            }
            if pushed > self.scanned_to {
                let query = self.query.clone();
                let hidden: Vec<bool> = self
                    .session
                    .as_ref()
                    .map(|s| {
                        s.sources
                            .iter()
                            .map(|src| self.hidden.contains(&src.pod))
                            .collect()
                    })
                    .unwrap_or_default();
                let new = buf.scan_since(self.scanned_to, |l| {
                    !hidden.get(l.source as usize).copied().unwrap_or(false)
                        && query.matches(&l.text)
                });
                self.scanned_to = pushed;
                if !new.is_empty() {
                    let n = new.len();
                    self.matches.extend(new);
                    self.list.splice(self.shown..self.shown, n);
                    self.shown += n;
                    changed = true;
                }
            }
            if changed {
                cx.notify();
            }
        }
    }

    fn line_at(&self, ix: usize) -> Option<LogLine> {
        let buf = self.buffer.as_ref()?;
        if !self.filtering() {
            let seq = self.base_seq + ix as u64;
            buf.range(seq..seq + 1).into_iter().next()
        } else {
            let seq = *self.matches.get(ix)?;
            buf.get_many(&[seq]).into_iter().next()
        }
    }

    fn render_line(&self, ix: usize) -> AnyElement {
        let Some(line) = self.line_at(ix) else {
            return div().h(px(21.)).into_any_element();
        };
        let multi = self.pods.len() > 1 || self.all_containers;
        let source = self
            .session
            .as_ref()
            .and_then(|s| s.sources.get(line.source as usize));
        // Pods forgotten from the chip row show in a neutral colour.
        let pod_color = source
            .and_then(|s| self.pods.iter().find(|p| p.name == s.pod))
            .map_or(FAINT, |p| SOURCE_COLORS[p.color % SOURCE_COLORS.len()]);
        let label = source.map(|s| {
            if self.all_containers {
                format!("{}/{}", short_pod(&s.pod), s.container)
            } else {
                short_pod(&s.pod).to_string()
            }
        });
        let label_w = if self.all_containers { 132. } else { 54. };
        let lvl_color = match line.level {
            LogLevel::Error => DANGER_TEXT,
            LogLevel::Warn => WARNING,
            LogLevel::Info => NEUTRAL,
            LogLevel::Debug | LogLevel::Other => FAINT,
        };
        let error = line.level == LogLevel::Error;
        let (level_marked, marks) = self.query.line_highlights(&line);
        let mark = HighlightStyle {
            color: Some(c(TEXT)),
            background_color: Some(c(WARNING).opacity(0.32)),
            ..Default::default()
        };
        h_flex()
            .id(("log", ix))
            .w_full()
            .items_start()
            .gap(px(12.))
            .px(px(14.))
            .min_h(px(21.))
            .font_family(MONO_FONT)
            .text_size(px(12.))
            .line_height(px(21.))
            .when(error, |d| d.bg(c(ERROR_ROW_BG)))
            .child(
                div()
                    .flex_none()
                    .text_color(c(FAINT))
                    .child(line.short_time().to_string()),
            )
            .when_some(label.filter(|_| multi), |d, label| {
                d.child(
                    div()
                        .flex_none()
                        .w(px(label_w))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_color(c(pod_color))
                        .child(label),
                )
            })
            .child(
                div()
                    .flex_none()
                    .w(px(42.))
                    .text_color(c(lvl_color))
                    // The search matched the level word the message drops.
                    .when(level_marked, |d| {
                        d.child(
                            StyledText::new(line.level.label())
                                .with_highlights([(0..line.level.label().len(), mark)]),
                        )
                    })
                    .when(!level_marked, |d| d.child(line.level.label())),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_color(c(TEXT_SOFT))
                    .when(!self.wrap, |d| {
                        d.whitespace_nowrap().overflow_hidden().text_ellipsis()
                    })
                    .child(
                        StyledText::new(line.message().to_string())
                            .with_highlights(marks.into_iter().map(|r| (r, mark))),
                    ),
            )
            .into_any_element()
    }

    fn export_text(&self) -> (String, usize) {
        let Some(buf) = self.buffer.as_ref() else {
            return (String::new(), 0);
        };
        let lines = if !self.filtering() {
            buf.range(self.base_seq..buf.pushed())
        } else {
            buf.get_many(&self.matches)
        };
        let multi = self.pods.len() > 1 || self.all_containers;
        let sources = self.session.as_ref().map(|s| s.sources.as_slice());
        let mut out = String::new();
        for line in &lines {
            let src = if multi {
                sources.and_then(|s| s.get(line.source as usize)).map(|s| {
                    if self.all_containers {
                        format!("{}/{}", s.pod, s.container)
                    } else {
                        s.pod.clone()
                    }
                })
            } else {
                None
            };
            out.push_str(&orrery_core::export::format_log_line(
                line.timestamp.as_deref(),
                src.as_deref(),
                &line.text,
            ));
            out.push('\n');
        }
        (out, lines.len())
    }

    fn toggle_btn(id: &'static str, label: impl Into<SharedString>, on: bool) -> Stateful<Div> {
        btn(id, label)
            .aria_toggled(if on {
                accesskit::Toggled::True
            } else {
                accesskit::Toggled::False
            })
            .h(px(30.))
            .when(on, |b| b.bg(c(SELECTED_BG)).border_color(c(ACCENT)))
    }

    fn render_toolbar(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let replicas = if self.is_pod() {
            let store = &self.state.read(cx).store;
            let fp =
                store.fingerprint(std::slice::from_ref(&self.target.cluster), Kind::Pod, false);
            match self.replica_cache {
                Some((cached_fp, count)) if cached_fp == fp => count,
                _ => {
                    let count = store
                        .get(&self.target)
                        .map(|p| replica_count(store, &p))
                        .unwrap_or(1);
                    self.replica_cache = Some((fp, count));
                    count
                }
            }
        } else {
            0
        };
        let containers = self.containers.clone();
        let selected_label = if self.all_containers {
            "All containers".to_string()
        } else if self.container.is_empty() {
            "container".to_string()
        } else {
            match containers
                .iter()
                .find(|c| c.name == self.container)
                .and_then(|c| c.tag())
            {
                Some(tag) => format!("{} ({tag})", self.container),
                None => self.container.clone(),
            }
        };
        let serving_count = containers.iter().filter(|c| c.serves()).count();
        let this = cx.entity();
        let picker = Popover::new("container-picker")
            .trigger(
                Button::new("container-picker-btn")
                    .ghost()
                    .accessibility_label(format!("Container: {selected_label}"))
                    .aria_expanded(self.container_open)
                    .h(px(30.))
                    .px(px(12.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(c(CONTROL_BORDER))
                    .bg(c(CONTROL_BG))
                    .text_size(px(13.))
                    .label(format!("{selected_label} ▾")),
            )
            .open(self.container_open)
            .on_open_change(cx.listener(|this, open: &bool, _, cx| {
                this.container_open = *open;
                cx.notify();
            }))
            .p(px(6.))
            .w(px(240.))
            .content(move |_, _, _| {
                let mut list = v_flex().gap(px(1.));
                let entries = containers
                    .iter()
                    .cloned()
                    .map(Some)
                    .chain((serving_count > 1).then_some(None));
                for entry in entries {
                    let page = this.clone();
                    let name = entry
                        .as_ref()
                        .map(|c| c.name.clone())
                        .unwrap_or_else(|| "All containers".into());
                    let tag = entry.as_ref().and_then(|c| c.tag());
                    let item_aria = match tag {
                        Some(t) => format!("{name} ({t})"),
                        None => name.clone(),
                    };
                    list = list.child(
                        h_flex()
                            .id(SharedString::from(format!("ctr-{name}")))
                            .role(Role::Button)
                            .aria_label(item_aria)
                            .h(px(26.))
                            .px(px(8.))
                            .gap(px(6.))
                            .justify_between()
                            .rounded(px(6.))
                            .font_family(MONO_FONT)
                            .text_size(px(12.5))
                            .cursor_pointer()
                            .hover(|s| s.bg(c(SELECTED_BG)))
                            .when(entry.is_none(), |d| d.font_family(UI_FONT))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .whitespace_nowrap()
                                    .child(name),
                            )
                            .when_some(tag, |d, tag| {
                                d.child(
                                    div()
                                        .flex_none()
                                        .font_family(UI_FONT)
                                        .text_size(px(11.))
                                        .text_color(c(LABEL))
                                        .child(tag),
                                )
                            })
                            .on_click(move |_, _, cx| {
                                page.update(cx, |p, cx| {
                                    match &entry {
                                        Some(c) => {
                                            p.container = c.name.clone();
                                            p.all_containers = false;
                                        }
                                        None => p.all_containers = true,
                                    }
                                    p.container_open = false;
                                    p.restart(cx);
                                })
                            }),
                    );
                }
                list
            });
        h_flex()
            .flex_wrap()
            .gap(px(8.))
            .px(px(12.))
            .py(px(10.))
            .border_b_1()
            .border_color(c(ROW_BORDER))
            .child(picker)
            .when(self.is_pod(), |d| {
                d.child(
                    Self::toggle_btn(
                        "all-replicas",
                        format!("All {replicas} replicas"),
                        self.all_replicas,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.all_replicas = !this.all_replicas;
                        this.restart(cx);
                    })),
                )
            })
            .child(
                Self::toggle_btn("previous", "Previous instance", self.previous).on_click(
                    cx.listener(|this, _, _, cx| {
                        this.previous = !this.previous;
                        this.restart(cx);
                    }),
                ),
            )
            .child(div().flex_1())
            .child(
                h_flex()
                    .h(px(30.))
                    .w(px(200.))
                    .px(px(10.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(c(CONTROL_BORDER))
                    .gap(px(6.))
                    .child(
                        Icon::new(IconName::Search)
                            .with_size(px(12.))
                            .text_color(c(LABEL)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .font_family(MONO_FONT)
                            .child(Input::new(&self.search).appearance(false).xsmall()),
                    ),
            )
            .child(
                Self::toggle_btn("wrap", "Wrap", self.wrap).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.wrap = !this.wrap;
                        this.list.remeasure();
                        cx.notify();
                    },
                )),
            )
            .child(btn("logs-copy", "Copy").h(px(30.)).on_click(cx.listener(
                |this, _, window, cx| {
                    let (text, count) = this.export_text();
                    let label = format!(
                        "{} log {}",
                        crate::pages::hub::fmt_count(count),
                        if count == 1 { "line" } else { "lines" }
                    );
                    crate::export::copy_text(text, label, window, cx);
                },
            )))
            .child(
                btn("logs-export", "Export")
                    .h(px(30.))
                    .on_click(cx.listener(|this, _, window, cx| {
                        let (text, count) = this.export_text();
                        let name = format!(
                            "{}-logs.txt",
                            orrery_core::export::sanitize_filename(&this.target.name)
                        );
                        let label = format!(
                            "{} log {}",
                            crate::pages::hub::fmt_count(count),
                            if count == 1 { "line" } else { "lines" }
                        );
                        crate::export::save_text(name, label, text, window, cx);
                    })),
            )
            .child({
                let following = self.follow && self.list.is_following_tail();
                btn(
                    "follow",
                    if following {
                        "● Following"
                    } else {
                        "○ Follow"
                    },
                )
                .aria_label(if following {
                    "Following logs"
                } else {
                    "Follow logs"
                })
                .aria_toggled(if following {
                    accesskit::Toggled::True
                } else {
                    accesskit::Toggled::False
                })
                .h(px(30.))
                .when(following, |b| {
                    b.bg(c(OK_BG)).border_color(c(OK_BORDER)).text_color(c(OK))
                })
                .on_click(cx.listener(|this, _, _, cx| {
                    let following = this.follow && this.list.is_following_tail();
                    if following {
                        this.follow = false;
                        this.list.set_follow_mode(FollowMode::Normal);
                    } else {
                        let was_streaming = this.follow;
                        this.follow = true;
                        this.list.set_follow_mode(FollowMode::Tail);
                        this.list.scroll_to_end();
                        if (!was_streaming || this.streams_paused) && !this.previous {
                            // Reopen streams in follow mode.
                            this.restart(cx);
                        }
                    }
                    cx.notify();
                }))
            })
    }
}

impl LogsPanel {
    /// One chip per streamed pod in its colour: click to hide or show its lines.
    fn render_pods(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut row = h_flex()
            .flex_wrap()
            .gap(px(6.))
            .px(px(12.))
            .py(px(8.))
            .border_b_1()
            .border_color(c(ROW_BORDER))
            .text_size(px(12.));
        for p in &self.pods {
            let pod = &p.name;
            let hidden = self.hidden.contains(pod);
            let gone = self.gone.contains(pod);
            let color = SOURCE_COLORS[p.color % SOURCE_COLORS.len()];
            let name = pod.clone();
            row = row.child(
                h_flex()
                    .id(SharedString::from(format!("logpod-{pod}")))
                    .role(Role::Button)
                    .aria_label(format!("Pod {pod}{}", if gone { " (deleted)" } else { "" }))
                    .aria_toggled(if hidden {
                        accesskit::Toggled::False
                    } else {
                        accesskit::Toggled::True
                    })
                    .gap(px(6.))
                    .h(px(24.))
                    .px(px(8.))
                    .rounded(px(12.))
                    .border_1()
                    .border_color(c(if hidden { ROW_BORDER } else { CONTROL_BORDER }))
                    .cursor_pointer()
                    .hover(|s| s.bg(c(SELECTED_BG)))
                    .when(hidden, |d| d.opacity(0.45))
                    .child(div().size(px(8.)).rounded_full().bg(c(color)))
                    .child(
                        div()
                            .font_family(MONO_FONT)
                            .text_color(c(if gone { FAINT } else { TEXT_SOFT }))
                            .child(short_pod(pod).to_string()),
                    )
                    .when(gone, |d| d.child(div().text_color(c(FAINT)).child("gone")))
                    .tooltip({
                        let tip = format!(
                            "{pod}{} · click to {}",
                            if gone { " (deleted)" } else { "" },
                            if hidden { "show" } else { "hide" }
                        );
                        move |window, cx| {
                            gpui_kit::component::tooltip::Tooltip::new(tip.clone())
                                .build(window, cx)
                        }
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.hidden.remove(&name) {
                            this.hidden.insert(name.clone());
                        }
                        this.rebuild(cx);
                    })),
            );
        }
        if !self.hidden.is_empty() {
            row = row.child(
                div()
                    .id("logpods-all")
                    .role(Role::Button)
                    .aria_label("Show all pods")
                    .px(px(4.))
                    .text_color(c(LINK))
                    .cursor_pointer()
                    .child("Show all")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.hidden.clear();
                        this.rebuild(cx);
                    })),
            );
        }
        if self.total_pods > self.pods.len() - self.gone.len() {
            row = row.child(div().text_color(c(LABEL)).child(format!(
                "Streaming {} of {} pods",
                self.pods.len() - self.gone.len(),
                self.total_pods
            )));
        }
        row
    }
}

/// Accessible stream status announcement (changes only on stream/mode changes,
/// not on every incoming log line).
fn stream_status_announcement(
    has_session: bool,
    is_pod: bool,
    pod_count: usize,
    sources: usize,
    previous: bool,
    following: bool,
) -> String {
    if has_session && pod_count == 0 && !is_pod {
        return "No pods yet. Their logs show here as they start.".into();
    }
    let mode = if previous {
        "previous instance"
    } else if following {
        "following"
    } else {
        "paused"
    };
    format!(
        "{sources} {} · {mode}",
        if sources == 1 { "stream" } else { "streams" }
    )
}

/// Accessible search/filter match announcement (empty when not filtering so
/// live log growth stays silent).
fn search_status_announcement(filtering: bool, matches: usize) -> String {
    if !filtering {
        return String::new();
    }
    format!(
        "{} matching {}",
        crate::pages::hub::fmt_count(matches),
        if matches == 1 { "line" } else { "lines" }
    )
}

impl Render for LogsPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let entity = cx.entity();
        let sources = self.session.as_ref().map(|s| s.sources.len()).unwrap_or(0);
        let retained = self.buffer.as_ref().map(|b| b.len()).unwrap_or(0);
        let following = self.follow && self.list.is_following_tail();
        let stream_status = stream_status_announcement(
            self.session.is_some(),
            self.is_pod(),
            self.pods.len(),
            sources,
            self.previous,
            following,
        );
        let search_status = search_status_announcement(self.filtering(), self.matches.len());
        let errors_note = if !self.filtering() {
            format!(
                "{sources} {} · {} lines",
                if sources == 1 { "stream" } else { "streams" },
                crate::pages::hub::fmt_count(retained)
            )
        } else {
            format!(
                "{} of {} lines",
                crate::pages::hub::fmt_count(self.matches.len()),
                crate::pages::hub::fmt_count(retained)
            )
        };
        v_flex()
            .relative()
            .size_full()
            .min_w_0()
            .border_1()
            .border_color(c(BORDER))
            .rounded(px(10.))
            .bg(c(CODE))
            .overflow_hidden()
            .child(self.render_toolbar(cx))
            .child(
                LiveRegion::new(("logs-stream-status", cx.entity_id()), stream_status)
                    .absolute()
                    .size_0()
                    .overflow_hidden(),
            )
            .child(
                LiveRegion::new(("logs-search-status", cx.entity_id()), search_status)
                    .absolute()
                    .size_0()
                    .overflow_hidden(),
            )
            .when(self.pods.len() > 1, |d| d.child(self.render_pods(cx)))
            .when(
                self.session.is_some() && self.pods.is_empty() && !self.is_pod(),
                |d| {
                    d.child(
                        div()
                            .p(px(16.))
                            .text_size(px(12.5))
                            .text_color(c(MUTED))
                            .child("No pods yet. Their logs show here as they start."),
                    )
                },
            )
            .child(
                div().flex_1().min_h_0().py(px(8.)).child(
                    list(self.list.clone(), move |ix, _, cx| {
                        entity.read(cx).render_line(ix)
                    })
                    .size_full()
                    .with_sizing_behavior(ListSizingBehavior::Auto),
                ),
            )
            .child(
                h_flex()
                    .gap(px(16.))
                    .px(px(14.))
                    .py(px(8.))
                    .border_t_1()
                    .border_color(c(ROW_BORDER))
                    .text_size(px(11.5))
                    .text_color(c(LABEL))
                    .child(errors_note)
                    .child("Errors highlighted")
                    .child(div().flex_1())
                    .child(if self.previous {
                        "Previous instance"
                    } else {
                        "Newest at bottom"
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Changes, Streamed, changes, collect_containers, replica_count, replica_pods,
        search_status_announcement, short_pod, sources_for, stream_status_announcement,
    };
    use orrery_core::object::OwnerRef;
    use orrery_core::{Kind, Object, ObjectKey};
    use std::collections::HashSet;
    use std::sync::Arc;

    #[test]
    fn short_names() {
        assert_eq!(short_pod("payment-api-7d9f8c6b5-x2k4q"), "x2k4q");
        assert_eq!(short_pod("indexer-0"), "0");
        assert_eq!(short_pod("solo"), "solo");
    }

    fn pod(name: &str, owner: Option<&str>) -> Object {
        use orrery_core::object::{ObjectData, PodInfo, PodPhase, Resources};
        Object {
            key: ObjectKey::new(
                orrery_core::ClusterId::new("c"),
                Kind::Pod,
                Some("ns"),
                name,
            ),
            uid: name.into(),
            resource_version: "1".into(),
            created: None,
            labels: vec![],
            owners: owner
                .map(|o| {
                    vec![OwnerRef {
                        group: "apps".into(),
                        kind: "ReplicaSet".into(),
                        name: o.into(),
                        uid: o.into(),
                        controller: true,
                    }]
                })
                .unwrap_or_default(),
            data: ObjectData::Pod(PodInfo {
                phase: PodPhase::Running,
                status: "Running".into(),
                ready: 1,
                total: 1,
                restarts: 0,
                node: None,
                pod_ip: None,
                qos: None,
                containers: vec![],
                requests: Resources::default(),
                limits: Resources::default(),
                deleting: false,
                oom_killed: false,
                attachable: Vec::new(),
                refs: Default::default(),
            }),
        }
    }

    #[test]
    fn replicas_share_controller() {
        let all: Vec<Arc<Object>> = vec![
            Arc::new(pod("web-1", Some("rs-a"))),
            Arc::new(pod("web-2", Some("rs-a"))),
            Arc::new(pod("other", Some("rs-b"))),
            Arc::new(pod("bare", None)),
        ];
        let r = replica_pods(&all, &all[1]);
        assert_eq!(
            r.iter().map(|p| p.name().to_string()).collect::<Vec<_>>(),
            vec!["web-1", "web-2"]
        );
        assert_eq!(replica_pods(&all, &all[3]).len(), 1);
        let store = orrery_core::Store::new();
        for p in &all {
            store.upsert((**p).clone());
        }
        assert_eq!(replica_count(&store, &all[1]), 2);
        assert_eq!(replica_count(&store, &all[3]), 1);
    }

    #[test]
    fn sources_follow_the_container_choice() {
        use orrery_core::object::{
            ContainerInfo, ContainerRole, ContainerState, ObjectData, Resources,
        };
        let mut p = pod("web-1", Some("rs-a"));
        if let ObjectData::Pod(info) = &mut p.data {
            for (name, role) in [
                ("setup", ContainerRole::Init),
                ("envoy", ContainerRole::Sidecar),
                ("web", ContainerRole::App),
                ("proxy", ContainerRole::App),
            ] {
                info.containers.push(ContainerInfo {
                    name: name.into(),
                    image: String::new(),
                    role,
                    ready: true,
                    restarts: 0,
                    state: ContainerState::Unknown,
                    last_terminated: None,
                    requests: Resources::default(),
                    limits: Resources::default(),
                    ports: Vec::new(),
                });
            }
        }
        let names = |v: Vec<orrery_kube::LogSource>| {
            v.into_iter()
                .map(|s| format!("{}/{}", s.pod, s.container))
                .collect::<Vec<_>>()
        };
        // Picker orders app containers first, then native sidecars, then regular init containers.
        let picked = collect_containers(&[Arc::new(p.clone())]);
        assert_eq!(
            picked
                .iter()
                .map(|c| (c.name.as_str(), c.tag()))
                .collect::<Vec<_>>(),
            vec![
                ("web", None),
                ("proxy", None),
                ("envoy", Some("sidecar")),
                ("setup", Some("init")),
            ]
        );
        // "All containers" streams app containers and native sidecars, excluding one-shot init.
        assert_eq!(
            names(sources_for(&p, "web", true, true)),
            ["web-1/envoy", "web-1/web", "web-1/proxy"]
        );
        assert_eq!(
            names(sources_for(&p, "proxy", false, true)),
            ["web-1/proxy"]
        );
        // An explicitly selected init container is reachable in both pod and workload views.
        assert_eq!(
            names(sources_for(&p, "setup", false, true)),
            ["web-1/setup"]
        );
        assert_eq!(
            names(sources_for(&p, "setup", false, false)),
            ["web-1/setup"]
        );
        // A workload's pod without the container is skipped; a pod's own page asks anyway.
        assert!(sources_for(&p, "old", false, true).is_empty());
        assert_eq!(names(sources_for(&p, "old", false, false)), ["web-1/old"]);
    }

    #[test]
    fn pods_coming_and_going() {
        let streamed = |names: &[&str]| {
            names
                .iter()
                .enumerate()
                .map(|(color, n)| Streamed {
                    name: n.to_string(),
                    color,
                })
                .collect::<Vec<_>>()
        };
        let set = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<HashSet<_>>();
        let pods = streamed(&["a", "b", "c"]);
        // Scaled: `b` went, `d` came.
        assert_eq!(
            changes(&pods, &HashSet::new(), &["a", "c", "d"], 20),
            Changes {
                gone: vec!["b".into()],
                start: vec![2],
            }
        );
        // `b` comes back under the same name (a StatefulSet's pod): stream it again.
        assert_eq!(
            changes(&pods, &set(&["b"]), &["a", "b", "c"], 20),
            Changes {
                gone: vec![],
                start: vec![1],
            }
        );
        // Capped: the gone one frees a slot for one new pod only.
        assert_eq!(
            changes(&pods, &HashSet::new(), &["a", "c", "d", "e"], 3),
            Changes {
                gone: vec!["b".into()],
                start: vec![2],
            }
        );
        assert_eq!(
            changes(&pods, &HashSet::new(), &["a", "b", "c"], 20),
            Changes::default()
        );
    }

    #[test]
    fn live_region_announcements_avoid_line_count_churn() {
        assert_eq!(
            stream_status_announcement(true, false, 0, 0, false, true),
            "No pods yet. Their logs show here as they start."
        );
        assert_eq!(
            stream_status_announcement(true, true, 1, 1, false, true),
            "1 stream · following"
        );
        assert_eq!(
            stream_status_announcement(true, false, 2, 3, false, false),
            "3 streams · paused"
        );
        assert_eq!(
            stream_status_announcement(true, true, 1, 1, true, false),
            "1 stream · previous instance"
        );
        assert_eq!(search_status_announcement(false, 42), "");
        assert_eq!(search_status_announcement(true, 1), "1 matching line");
        assert_eq!(search_status_announcement(true, 0), "0 matching lines");
        assert_eq!(search_status_announcement(true, 12), "12 matching lines");
    }
}
