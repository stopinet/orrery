//! Health across the selected clusters (matches `Health.dc.html`).

use std::sync::Arc;
use std::time::Duration;

use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use orrery_core::gauge::GaugeLevel;
use orrery_core::health::{
    Capacity, ClusterHealth, HealthReport, Issue, NamespaceRow, Severity, capacity_level,
    report_from_store,
};
use orrery_core::history::{Sample, line};
use orrery_core::store::Usage;
use orrery_core::{ClusterId, Kind, SessionState};

use crate::nav::Page;
use crate::pages::hub::fmt_count;
use crate::sidebar::state_color;
use crate::state::{AppState, StoreTick};
use crate::theme::*;
use crate::throttle::Throttled;
use crate::widgets::*;

pub struct HealthPage {
    state: Entity<AppState>,
    /// The pane it is in (by id): its clusters are that pane's.
    pane: u64,
    report: Throttled<Vec<ClusterId>, Arc<HealthReport>>,
    by_namespace: bool,
    rewatch: crate::rewatch::Rewatch,
    _subs: Vec<Subscription>,
}

const KINDS: [Kind; 3] = [Kind::Pod, Kind::Node, Kind::Event];

impl HealthPage {
    pub fn new(pane: u64, state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let tick = state.read(cx).tick.clone();
        let subs = vec![
            cx.observe(&state, |this: &mut Self, _, cx| {
                this.touch(cx);
                cx.notify();
            }),
            cx.observe(&tick, |this: &mut Self, tick: Entity<StoreTick>, cx| {
                if this.rewatch.due(tick.read(cx).ticks, 0) {
                    this.touch(cx);
                }
                cx.notify();
            }),
        ];
        let mut this = Self {
            state,
            pane,
            report: Throttled::new(Duration::from_millis(500)),
            by_namespace: false,
            rewatch: Default::default(),
            _subs: subs,
        };
        // Through `rewatch`, so the first tick does not declare them again.
        let ticks = this.state.read(cx).tick.read(cx).ticks;
        if this.rewatch.due(ticks, 0) {
            this.touch(cx);
        }
        this
    }

    fn touch(&self, cx: &App) {
        self.state.read(cx).watch_in(self.pane, &KINDS);
    }

    /// Computes the health report on a background thread when the scope or any
    /// relevant bucket fingerprint changes, reusing the last finished report
    /// while the next one builds. Returns `None` while the first build runs.
    fn current_report(
        &mut self,
        scope: &[ClusterId],
        cx: &mut Context<Self>,
    ) -> Option<Arc<HealthReport>> {
        let store = self.state.read(cx).store.clone();
        let mut fp = store.fingerprint(scope, Kind::Pod, true);
        for k in [Kind::Node, Kind::Event].into_iter().chain(Kind::FLUX) {
            fp = fp
                .wrapping_mul(31)
                .wrapping_add(store.fingerprint(scope, k, false));
        }
        let scope_vec = scope.to_vec();
        let build_scope = scope_vec.clone();
        self.report
            .get(
                &scope_vec,
                fp,
                cx,
                |p| &mut p.report,
                move || {
                    Arc::new(report_from_store(
                        &store,
                        &build_scope,
                        orrery_core::time::now_unix(),
                    ))
                },
            )
            .map(|(_, report)| report)
    }

    /// `history`: the cluster's summed node readings, for the sparklines.
    fn cluster_card(
        &self,
        h: &ClusterHealth,
        state: Option<SessionState>,
        history: &[Sample],
        now: u32,
    ) -> impl IntoElement {
        let total = h.pods.total();
        let (fg, bg) = state_color(state.unwrap_or(SessionState::Connecting));
        let nodes_ok = h.nodes_ready == h.nodes_total;
        let legend = h_flex()
            .flex_wrap()
            .gap(px(10.))
            .text_size(px(11.5))
            .text_color(c(MUTED))
            .child(format!("{} ready", fmt_count(h.pods.ready)))
            .child(
                div()
                    .text_color(c(if h.pods.not_ready > 0 {
                        DANGER_TEXT
                    } else {
                        MUTED
                    }))
                    .child(format!("{} not ready", h.pods.not_ready)),
            )
            .child(format!("{} pending", h.pods.pending))
            .child(format!("{} completed", h.pods.completed));
        v_flex()
            .flex_1()
            .min_w_0()
            .border_1()
            .border_color(c(BORDER))
            .bg(c(PANEL))
            .rounded(px(12.))
            .p(px(16.))
            .gap(px(14.))
            .child(
                h_flex()
                    .justify_between()
                    .child(
                        h_flex()
                            .gap(px(8.))
                            .min_w_0()
                            .child(cluster_dot(&h.cluster, 10.))
                            .child(
                                mono()
                                    .text_size(px(14.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(h.cluster.to_string()),
                            ),
                    )
                    .child(pill(
                        state.map(|s| s.label()).unwrap_or("Unknown"),
                        c(fg),
                        c(bg),
                    )),
            )
            .child(
                v_flex()
                    .gap(px(6.))
                    .child(
                        h_flex()
                            .justify_between()
                            .child(caption("Pod status"))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(c(TEXT_SOFT))
                                    .child(format!("{} pods", fmt_count(total))),
                            ),
                    )
                    .child(stacked_bar(
                        8.,
                        &[
                            (h.pods.ready, OK),
                            (h.pods.not_ready, DANGER),
                            (h.pods.pending, WARNING),
                            (h.pods.completed, COMPLETED_BAR),
                        ],
                    ))
                    .child(legend),
            )
            .child(
                h_flex()
                    .gap(px(12.))
                    .child(
                        v_flex().flex_1().child(caption("Nodes ready")).child(
                            div()
                                .mt(px(2.))
                                .text_size(px(18.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(c(if nodes_ok { TEXT } else { WARNING }))
                                .child(format!("{} / {}", h.nodes_ready, h.nodes_total)),
                        ),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .child(caption("Warning events, 1 h"))
                            .child(
                                div()
                                    .mt(px(2.))
                                    .text_size(px(18.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(c(if h.warnings_1h > 2 { WARNING } else { TEXT }))
                                    .child(h.warnings_1h.to_string()),
                            ),
                    ),
            )
            .child(
                v_flex()
                    .gap(px(10.))
                    .child(capacity_bar("CPU", &h.cpu, history, now, |u| u.cpu_milli))
                    .child(capacity_bar("Memory", &h.memory, history, now, |u| {
                        u.mem_bytes
                    }))
                    .when(!history.is_empty() && h.cpu.used.is_some(), |d| {
                        d.child(caption(format!(
                            "Last {} min · a line every 5 min · requested as a line",
                            orrery_core::history::WINDOW_SECS / 60
                        )))
                    }),
            )
    }

    fn namespace_table(&self, rows: &[NamespaceRow], cx: &mut Context<Self>) -> impl IntoElement {
        let th = |label: &'static str| {
            div()
                .text_size(px(11.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(c(LABEL))
                .child(label)
        };
        let mut table = v_flex()
            .border_1()
            .border_color(c(BORDER))
            .rounded(px(10.))
            .bg(c(TABLE))
            .overflow_hidden()
            .child(
                h_flex()
                    .px(px(12.))
                    .py(px(9.))
                    .gap(px(12.))
                    .border_b_1()
                    .border_color(c(BORDER))
                    .child(th("Namespace").w(px(150.)))
                    .child(th("Cluster").w(px(190.)))
                    .child(th("Pods").flex_1())
                    .child(th("Not ready").w(px(76.)))
                    .child(th("Restarts").w(px(70.))),
            );
        if rows.is_empty() {
            table = table.child(empty_state(
                "No pods",
                "Nothing is running in the selected clusters yet.",
            ));
        }
        for (i, r) in rows.iter().take(14).enumerate() {
            let total = r.pods.total();
            let mut clusters = h_flex().gap(px(8.)).min_w_0();
            for c_id in r.clusters.iter().take(3) {
                clusters = clusters.child(cluster_chip(c_id));
            }
            if r.clusters.len() > 3 {
                clusters = clusters.child(
                    div()
                        .text_size(px(12.))
                        .text_color(c(LABEL))
                        .child(format!("+{}", r.clusters.len() - 3)),
                );
            }
            let ns = r.namespace.clone();
            let scope_to: Option<ClusterId> =
                (r.clusters.len() == 1).then(|| r.clusters[0].clone());
            table = table.child(
                h_flex()
                    .id(("ns-row", i))
                    .px(px(12.))
                    .py(px(9.))
                    .gap(px(12.))
                    .border_b_1()
                    .border_color(c(ROW_BORDER))
                    .text_size(px(13.))
                    .cursor_pointer()
                    .hover(|s| s.bg(c(ROW_HOVER_BG)))
                    .on_click(cx.listener(move |this, e: &ClickEvent, _, cx| {
                        let ns = ns.clone();
                        let scope_to = scope_to.clone();
                        let beside = e.modifiers().secondary(cx);
                        this.state.update(cx, |s, cx| {
                            // Open first: the scope and the namespace are for
                            // the pane it opened in.
                            s.open(Page::Resources(Kind::Pod), beside, cx);
                            s.pending_namespace = Some((s.active_pane_id(), Kind::Pod, ns));
                            if let Some(c) = &scope_to {
                                s.select_only(c, cx);
                            }
                        });
                    }))
                    .child(
                        div()
                            .w(px(150.))
                            .font_weight(FontWeight::MEDIUM)
                            .overflow_hidden()
                            .text_ellipsis()
                            .child(r.namespace.clone()),
                    )
                    .child(div().w(px(190.)).overflow_hidden().child(clusters))
                    .child(
                        h_flex()
                            .flex_1()
                            .gap(px(10.))
                            .child(div().flex_1().child(stacked_bar(
                                8.,
                                &[
                                    (r.pods.ready, OK),
                                    (r.pods.not_ready, DANGER),
                                    (r.pods.pending, WARNING),
                                    (r.pods.completed, COMPLETED_BAR),
                                ],
                            )))
                            .child(
                                div()
                                    .min_w(px(28.))
                                    .text_size(px(12.))
                                    .text_color(c(MUTED))
                                    .child(total.to_string()),
                            ),
                    )
                    .child(
                        div()
                            .w(px(76.))
                            .text_color(c(if r.pods.not_ready > 0 {
                                DANGER_TEXT
                            } else {
                                LABEL
                            }))
                            .child(r.pods.not_ready.to_string()),
                    )
                    .child(
                        div()
                            .w(px(70.))
                            .text_color(c(if r.restarts > 5 { WARNING } else { MUTED }))
                            .child(r.restarts.to_string()),
                    ),
            );
        }
        table
    }

    fn issue_row(&self, i: usize, issue: &Issue, cx: &mut Context<Self>) -> impl IntoElement {
        let dot = match issue.severity() {
            Severity::Critical => DANGER,
            Severity::Warning => WARNING,
            Severity::Info => INFO,
        };
        let target = issue.target.clone();
        h_flex()
            .id(("issue", i))
            .items_start()
            .gap(px(10.))
            .rounded(px(6.))
            .when(target.is_some(), |d| {
                d.cursor_pointer().hover(|s| s.bg(c(ROW_HOVER_BG)))
            })
            .on_click(cx.listener(move |this, e: &ClickEvent, _, cx| {
                if let Some(key) = target.clone() {
                    let beside = e.modifiers().secondary(cx);
                    this.state
                        .update(cx, |s, cx| s.open(Page::Detail(key), beside, cx));
                }
            }))
            .child(
                div()
                    .mt(px(5.))
                    .flex_none()
                    .size(px(8.))
                    .rounded_full()
                    .bg(c(dot)),
            )
            .child(
                v_flex()
                    .min_w_0()
                    .gap(px(2.))
                    .child(
                        h_flex()
                            .flex_wrap()
                            .gap(px(6.))
                            .text_size(px(13.))
                            .child(mono().text_size(px(12.5)).child(issue.what.clone()))
                            .child(
                                div()
                                    .text_color(c(if dot == DANGER { DANGER_TEXT } else { dot }))
                                    .child(issue.why.clone()),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(c(LABEL))
                            .child(issue.detail.clone()),
                    ),
            )
    }
}

/// A cluster's usage bar (used vs allocatable, with the requested tick) and,
/// once readings exist, its sparkline over the last minutes.
fn capacity_bar(
    label: &'static str,
    cap: &Capacity,
    history: &[Sample],
    now: u32,
    value: fn(&Usage) -> u64,
) -> impl IntoElement {
    let used = cap.used_fraction();
    let req = cap.requested_fraction();
    let pct = |f: Option<f64>| {
        f.map(|v| format!("{:.0}%", v * 100.0))
            .unwrap_or_else(|| "–".into())
    };
    let color = match capacity_level(cap) {
        GaugeLevel::Normal => INFO,
        GaugeLevel::Warning => WARNING,
        GaugeLevel::Danger => DANGER,
    };
    let text = if used.is_some() {
        format!("{} used · {} requested", pct(used), pct(req))
    } else {
        format!("no metrics · {} requested", pct(req))
    };
    // Not under a bar that has no current reading (old readings would read
    // as current).
    let spark = (!history.is_empty() && cap.used.is_some()).then(|| {
        line(
            history,
            now,
            value,
            Some(cap.requested),
            Some(cap.allocatable),
        )
    });
    v_flex()
        .child(
            h_flex()
                .justify_between()
                .mb(px(6.))
                .child(caption(label))
                .child(div().text_size(px(11.5)).text_color(c(MUTED)).child(text)),
        )
        .child(
            div()
                .relative()
                .h(px(6.))
                .rounded(px(3.))
                .bg(c(TRACK))
                .child(
                    div()
                        .absolute()
                        .left_0()
                        .top_0()
                        .bottom_0()
                        .rounded(px(3.))
                        .w(relative(used.unwrap_or(0.0).clamp(0.0, 1.0) as f32))
                        .bg(c(color)),
                )
                .when_some(req, |d, r| {
                    d.child(
                        div()
                            .absolute()
                            .top(px(-3.))
                            .left(relative(r.clamp(0.0, 1.0) as f32))
                            .w(px(2.))
                            .h(px(12.))
                            .bg(c(REQUEST_TICK)),
                    )
                }),
        )
        .when_some(spark, |d, l| {
            d.child(div().mt(px(8.)).child(sparkline(l, 28., c(color))))
        })
}

impl Render for HealthPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (scope, states) = {
            let s = self.state.read(cx);
            (
                s.scope_in(self.pane),
                s.clusters
                    .iter()
                    .map(|c| (c.id.clone(), c.state))
                    .collect::<Vec<_>>(),
            )
        };
        let Some(report) = self.current_report(&scope, cx) else {
            // The initial background report is still running (blank rather than
            // flashing a false-healthy empty state for a few milliseconds).
            return div().size_full().into_any_element();
        };
        let r = report.as_ref();
        let mut parts = vec![format!(
            "{} {}",
            scope.len(),
            if scope.len() == 1 {
                "cluster"
            } else {
                "clusters"
            }
        )];
        parts.push(format!("{} pods not ready", r.pods_not_ready));
        if r.flux_failing > 0 {
            parts.push(format!(
                "{} Flux {} failing",
                r.flux_failing,
                if r.flux_failing == 1 {
                    "release"
                } else {
                    "releases"
                }
            ));
        }
        if r.nodes_down > 0 {
            parts.push(format!(
                "{} {} down",
                r.nodes_down,
                if r.nodes_down == 1 { "node" } else { "nodes" }
            ));
        }

        let mut chips = h_flex().flex_wrap().gap(px(8.));
        for id in &scope {
            chips = chips.child(
                h_flex()
                    .gap(px(6.))
                    .h(px(28.))
                    .px(px(10.))
                    .rounded_full()
                    .bg(c(CONTROL_BG))
                    .border_1()
                    .border_color(c(CONTROL_BORDER))
                    .child(cluster_dot(id, 8.))
                    .child(mono().text_size(px(12.)).child(id.to_string())),
            );
        }
        let seg = |id: &'static str, label: &'static str, on: bool| {
            div()
                .id(id)
                .h(px(26.))
                .px(px(12.))
                .flex()
                .items_center()
                .rounded(px(7.))
                .text_size(px(13.))
                .font_weight(FontWeight::MEDIUM)
                .cursor_pointer()
                .text_color(c(if on { TEXT } else { MUTED }))
                .when(on, |d| d.bg(c(SELECTED_BG)))
                .child(label)
        };
        let toggle = h_flex()
            .ml(px(6.))
            .p(px(3.))
            .border_1()
            .border_color(c(CONTROL_BORDER))
            .rounded(px(9.))
            .child(
                seg("by-cluster", "By cluster", !self.by_namespace).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.by_namespace = false;
                        cx.notify();
                    },
                )),
            )
            .child(
                seg("by-namespace", "By namespace", self.by_namespace).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.by_namespace = true;
                        cx.notify();
                    },
                )),
            );

        let mut grid = v_flex().gap(px(14.));
        let clusters: Vec<ClusterHealth> = r.clusters.clone();
        let store = self.state.read(cx).store.clone();
        let now = store.history_now();
        for row in clusters.chunks(3) {
            let mut rr = h_flex().items_stretch().gap(px(14.));
            for h in row {
                let st = states
                    .iter()
                    .find(|(id, _)| id == &h.cluster)
                    .map(|(_, s)| *s);
                rr = rr.child(self.cluster_card(h, st, &store.cluster_history(&h.cluster), now));
            }
            for _ in row.len()..3 {
                rr = rr.child(div().flex_1());
            }
            grid = grid.child(rr);
        }

        let rows = if self.by_namespace {
            r.by_namespace.clone()
        } else {
            r.by_cluster.clone()
        };
        let issues = r.issues.clone();
        let legend_item = |w: f32, h: f32, col: u32, label: &'static str| {
            h_flex()
                .gap(px(6.))
                .child(div().w(px(w)).h(px(h)).rounded(px(2.)).bg(c(col)))
                .child(label)
        };
        let mut attention = v_flex()
            .flex_1()
            .max_w(px(400.))
            .min_w(px(300.))
            .border_1()
            .border_color(c(BORDER))
            .bg(c(PANEL))
            .rounded(px(12.))
            .p(px(16.))
            .gap(px(12.))
            .child(
                div()
                    .text_size(px(15.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Needs attention"),
            );
        if issues.is_empty() {
            attention = attention.child(
                div()
                    .text_size(px(13.))
                    .text_color(c(MUTED))
                    .child("Nothing needs attention right now."),
            );
        }
        for (i, issue) in issues.iter().take(12).enumerate() {
            attention = attention.child(self.issue_row(i, issue, cx));
        }

        v_flex()
            .id("health")
            .size_full()
            .overflow_y_scroll()
            .px(px(36.))
            .pt(px(28.))
            .pb(px(32.))
            .gap(px(20.))
            .child(
                h_flex()
                    .flex_wrap()
                    .items_end()
                    .justify_between()
                    .gap(px(14.))
                    .child(
                        v_flex()
                            .child(
                                div()
                                    .text_size(px(24.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child("Health"),
                            )
                            .child(
                                div()
                                    .mt(px(6.))
                                    .text_size(px(14.))
                                    .text_color(c(MUTED))
                                    .child(parts.join(" · ")),
                            ),
                    )
                    .child(h_flex().gap(px(8.)).child(chips).child(toggle)),
            )
            .child(grid)
            .child(
                h_flex()
                    .items_start()
                    .gap(px(14.))
                    .child(
                        v_flex()
                            .flex_grow(1.)
                            .flex_basis(px(520.))
                            .min_w_0()
                            .gap(px(10.))
                            .child(
                                h_flex()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_size(px(15.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .child(if self.by_namespace {
                                                "Pod status by namespace, all clusters"
                                            } else {
                                                "Pod status by namespace"
                                            }),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .text_color(c(LABEL))
                                            .child("Sorted by problems first"),
                                    ),
                            )
                            .child(self.namespace_table(&rows, cx))
                            .child(
                                h_flex()
                                    .gap(px(16.))
                                    .text_size(px(11.5))
                                    .text_color(c(LABEL))
                                    .child(legend_item(10., 8., OK, "ready"))
                                    .child(legend_item(10., 8., DANGER, "not ready"))
                                    .child(legend_item(10., 8., WARNING, "pending"))
                                    .child(legend_item(10., 8., COMPLETED_BAR, "completed"))
                                    .child(legend_item(2., 10., REQUEST_TICK, "requested")),
                            ),
                    )
                    .child(attention),
            )
            .into_any_element()
    }
}
