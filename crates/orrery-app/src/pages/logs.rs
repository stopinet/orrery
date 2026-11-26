//! Log viewer: follow, container picker, previous instance, all replicas (merged,
//! colour-coded per pod), search, wrap, error highlighting.
//!
//! Lines live in a `LogBuffer` filled by tokio tasks; a 50 ms poll on the GPUI
//! executor picks up new lines and splices them into a virtualized `list`, so the
//! cost per frame is bounded by the visible rows, not the line rate.

use std::sync::Arc;
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::popover::Popover;
use gpui_kit::component::{Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use orrery_core::logs::{LogBuffer, LogLevel, LogLine};
use orrery_core::object::OwnerRef;
use orrery_core::{Kind, Object, ObjectKey};
use orrery_kube::{LogRequest, LogSession, LogSource};

use crate::state::AppState;
use crate::theme::*;
use crate::widgets::*;

/// Distinct, muted colours for merged replica streams.
const SOURCE_COLORS: [u32; 6] = [0xDB9A94, 0x8DAFD8, 0xB3A5D2, 0x93C29C, 0xD6BD80, 0x7FC4C4];

pub struct LogsPanel {
    state: Entity<AppState>,
    pod: ObjectKey,
    containers: Vec<String>,
    container: String,
    all_replicas: bool,
    previous: bool,
    follow: bool,
    wrap: bool,
    container_open: bool,
    search: Entity<InputState>,
    query: String,
    session: Option<LogSession>,
    buffer: Option<Arc<LogBuffer>>,
    /// Sequence number of item 0 in the list (unfiltered mode).
    base_seq: u64,
    /// Matching sequence numbers when searching.
    matches: Vec<u64>,
    scanned_to: u64,
    shown: usize,
    /// When the current session started; merged tails are re-sorted once.
    started: std::time::Instant,
    sorted: bool,
    /// (window start, lines pushed at start, poll time spent) for rate logging.
    rate: (std::time::Instant, u64, Duration),
    list: ListState,
    _poll: Task<()>,
    _subs: Vec<Subscription>,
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
        pod: ObjectKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search logs"));
        let list = ListState::new(0, ListAlignment::Top, px(400.));
        list.set_follow_mode(FollowMode::Tail);
        let poll = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(50))
                    .await;
                if this.update(cx, |p, cx| p.poll(cx)).is_err() {
                    break;
                }
            }
        });
        let subs = vec![
            cx.subscribe(&search, |this: &mut Self, s, ev: &InputEvent, cx| {
                if matches!(ev, InputEvent::Change) {
                    this.query = s.read(cx).value().to_string();
                    this.rebuild(cx);
                }
            }),
        ];
        let mut this = Self {
            state,
            pod,
            containers: Vec::new(),
            container: String::new(),
            all_replicas: false,
            previous: false,
            follow: true,
            wrap: false,
            container_open: false,
            search,
            query: String::new(),
            session: None,
            buffer: None,
            base_seq: 0,
            matches: Vec::new(),
            scanned_to: 0,
            shown: 0,
            started: std::time::Instant::now(),
            sorted: false,
            rate: (std::time::Instant::now(), 0, Duration::ZERO),
            list,
            _poll: poll,
            _subs: subs,
        };
        this.restart(cx);
        this
    }

    fn pod_object(&self, cx: &App) -> Option<Arc<Object>> {
        self.state.read(cx).store.get(&self.pod)
    }

    /// (Re)opens the log streams for the current options.
    fn restart(&mut self, cx: &mut Context<Self>) {
        self.session = None;
        let Some(pod) = self.pod_object(cx) else {
            // Pod not in the store yet (watch syncing): try again on the next poll.
            return;
        };
        if let Some(p) = pod.pod() {
            self.containers = p
                .containers
                .iter()
                .filter(|c| !c.init)
                .map(|c| c.name.clone())
                .collect();
            if self.container.is_empty() || !p.containers.iter().any(|c| c.name == self.container) {
                self.container = self.containers.first().cloned().unwrap_or_default();
            }
        }
        let pods = if self.all_replicas {
            let all = self
                .state
                .read(cx)
                .store
                .list(std::slice::from_ref(&pod.key.cluster), Kind::Pod);
            replica_pods(&all, &pod)
        } else {
            vec![pod.clone()]
        };
        let sources: Vec<LogSource> = pods
            .iter()
            .map(|p| LogSource {
                pod: p.name().to_string(),
                container: self.container.clone(),
            })
            .collect();
        let req = LogRequest {
            namespace: pod.namespace().to_string(),
            sources,
            follow: self.follow,
            previous: self.previous,
            tail_lines: if self.all_replicas { 300 } else { 1000 },
        };
        let session = self.state.read(cx).manager.open_logs(&pod.key.cluster, req);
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
            if self.pod_object(cx).is_some() {
                self.restart(cx);
            }
            return;
        }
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
        let pushed = buf.pushed();
        if self.query.is_empty() {
            // Drop evicted lines from the front, append new ones at the end.
            let first = buf.first_seq();
            if first > self.base_seq {
                let evicted = ((first - self.base_seq) as usize).min(self.shown);
                if evicted > 0 {
                    self.list.splice(0..evicted, 0);
                    self.shown -= evicted;
                }
                self.base_seq = first;
            }
            let total = (pushed - self.base_seq) as usize;
            if total > self.shown {
                self.list.splice(self.shown..self.shown, total - self.shown);
                self.shown = total;
                cx.notify();
            }
        } else {
            if pushed <= self.scanned_to {
                return;
            }
            let needle = self.query.to_lowercase();
            let new = buf.scan_since(self.scanned_to, |l| l.text.to_lowercase().contains(&needle));
            self.scanned_to = pushed;
            if !new.is_empty() {
                let n = new.len();
                self.matches.extend(new);
                self.list.splice(self.shown..self.shown, n);
                self.shown += n;
                cx.notify();
            }
        }
    }

    fn line_at(&self, ix: usize) -> Option<LogLine> {
        let buf = self.buffer.as_ref()?;
        if self.query.is_empty() {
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
        let multi = self.session.as_ref().is_some_and(|s| s.sources.len() > 1);
        let source = self
            .session
            .as_ref()
            .and_then(|s| s.sources.get(line.source as usize));
        let lvl_color = match line.level {
            LogLevel::Error => DANGER_TEXT,
            LogLevel::Warn => WARNING,
            LogLevel::Info => NEUTRAL,
            LogLevel::Debug | LogLevel::Other => FAINT,
        };
        let error = line.level == LogLevel::Error;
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
            .when_some(source.filter(|_| multi), |d, s| {
                d.child(
                    div()
                        .flex_none()
                        .w(px(54.))
                        .overflow_hidden()
                        .text_color(c(SOURCE_COLORS[line.source as usize % SOURCE_COLORS.len()]))
                        .child(short_pod(&s.pod).to_string()),
                )
            })
            .child(
                div()
                    .flex_none()
                    .w(px(42.))
                    .text_color(c(lvl_color))
                    .child(line.level.label()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_color(c(TEXT_SOFT))
                    .when(!self.wrap, |d| {
                        d.whitespace_nowrap().overflow_hidden().text_ellipsis()
                    })
                    .child(line.message().to_string()),
            )
            .into_any_element()
    }

    fn toggle_btn(id: &'static str, label: impl Into<SharedString>, on: bool) -> Stateful<Div> {
        btn(id, label)
            .h(px(30.))
            .when(on, |b| b.bg(c(SELECTED_BG)).border_color(c(ACCENT)))
    }

    fn render_toolbar(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let replicas = self
            .pod_object(cx)
            .map(|p| {
                let all = self
                    .state
                    .read(cx)
                    .store
                    .list(std::slice::from_ref(&p.key.cluster), Kind::Pod);
                replica_pods(&all, &p).len()
            })
            .unwrap_or(1);
        let containers = self.containers.clone();
        let this = cx.entity();
        let picker = Popover::new("container-picker")
            .trigger(
                Button::new("container-picker-btn")
                    .ghost()
                    .h(px(30.))
                    .px(px(12.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(c(CONTROL_BORDER))
                    .bg(c(CONTROL_BG))
                    .text_size(px(13.))
                    .label(format!(
                        "{} ▾",
                        if self.container.is_empty() {
                            "container"
                        } else {
                            &self.container
                        }
                    )),
            )
            .open(self.container_open)
            .on_open_change(cx.listener(|this, open: &bool, _, cx| {
                this.container_open = *open;
                cx.notify();
            }))
            .p(px(6.))
            .w(px(220.))
            .content(move |_, _, _| {
                let mut list = v_flex().gap(px(1.));
                for name in &containers {
                    let page = this.clone();
                    let n = name.clone();
                    list = list.child(
                        div()
                            .id(SharedString::from(format!("ctr-{name}")))
                            .h(px(26.))
                            .px(px(8.))
                            .flex()
                            .items_center()
                            .rounded(px(6.))
                            .font_family(MONO_FONT)
                            .text_size(px(12.5))
                            .cursor_pointer()
                            .hover(|s| s.bg(c(SELECTED_BG)))
                            .child(name.clone())
                            .on_click(move |_, _, cx| {
                                page.update(cx, |p, cx| {
                                    p.container = n.clone();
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
            .child(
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
                .h(px(30.))
                .when(following, |b| {
                    b.bg(c(OK_BG)).border_color(c(0x33503B)).text_color(c(OK))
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
                        if !was_streaming && !this.previous {
                            // Reopen streams in follow mode.
                            this.restart(cx);
                        }
                    }
                    cx.notify();
                }))
            })
    }
}

impl Render for LogsPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let entity = cx.entity();
        let sources = self.session.as_ref().map(|s| s.sources.len()).unwrap_or(0);
        let retained = self.buffer.as_ref().map(|b| b.len()).unwrap_or(0);
        let errors_note = if self.query.is_empty() {
            format!(
                "{sources} {} · {} lines",
                if sources == 1 { "stream" } else { "streams" },
                crate::pages::hub::fmt_count(retained)
            )
        } else {
            format!(
                "{} matches of {} lines",
                crate::pages::hub::fmt_count(self.matches.len()),
                crate::pages::hub::fmt_count(retained)
            )
        };
        v_flex()
            .size_full()
            .min_w_0()
            .border_1()
            .border_color(c(BORDER))
            .rounded(px(10.))
            .bg(c(CODE))
            .overflow_hidden()
            .child(self.render_toolbar(cx))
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
    use super::{replica_pods, short_pod};
    use orrery_core::object::OwnerRef;
    use orrery_core::{Kind, Object, ObjectKey};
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
    }
}
