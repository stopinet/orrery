//! Every Flux Kustomization and HelmRelease across the selected clusters, most
//! urgent first, each with what is broken below it and the way down to it.

use std::sync::Arc;

use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use orrery_core::fluxview::{self, Row, Standing};
use orrery_core::view::Tone;
use orrery_core::{ClusterId, Kind, ObjectKey};

use crate::nav::Page;
use crate::pages::detail::Tab;
use crate::rewatch::Rewatch;
use crate::state::{AppState, StoreTick};
use crate::theme::*;
use crate::throttle::{REBUILD_EVERY, Throttled};
use crate::widgets::*;

/// The selected clusters and each one's served signature.
type RowsKey = (Vec<ClusterId>, Vec<u64>);

pub struct FluxPage {
    state: Entity<AppState>,
    /// The pane it is in (by id): its clusters are that pane's.
    pane: u64,
    /// Only rows that need attention.
    only_problems: bool,
    /// Rows of the selected clusters, rebuilt at most once a second while the
    /// store changes (each row walks its object's graph). Keyed by the clusters
    /// and what they serve (discovery does not bump the store revision).
    rows: Throttled<RowsKey, Arc<Vec<Row>>>,
    /// The clusters the watches were last declared for.
    touched: Vec<ClusterId>,
    rewatch: Rewatch,
    _subs: Vec<Subscription>,
}

impl FluxPage {
    pub fn new(pane: u64, state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let tick = state.read(cx).tick.clone();
        let subs = vec![
            cx.observe(&state, |this: &mut Self, state, cx| {
                // Only when the clusters change (and on the tick below), not
                // on every notification.
                if state.read(cx).scope_in(this.pane) != this.touched {
                    let ticks = state.read(cx).tick.read(cx).ticks;
                    this.maybe_touch(ticks, true, cx);
                }
                cx.notify();
            }),
            cx.observe(&tick, |this: &mut Self, tick: Entity<StoreTick>, cx| {
                this.maybe_touch(tick.read(cx).ticks, false, cx);
                cx.notify();
            }),
        ];
        let mut this = Self {
            state,
            pane,
            only_problems: false,
            rows: Throttled::new(REBUILD_EVERY),
            touched: Vec::new(),
            rewatch: Rewatch::default(),
            _subs: subs,
        };
        let ticks = this.state.read(cx).tick.read(cx).ticks;
        this.maybe_touch(ticks, false, cx);
        this
    }

    /// Declares the watches when due (or `now`, when the clusters changed):
    /// kept alive every 30 s, and again as soon as Flux objects load or change
    /// (their inventories and sources decide the kinds).
    fn maybe_touch(&mut self, ticks: u64, now: bool, cx: &App) {
        let s = self.state.read(cx);
        let scope = s.scope_in(self.pane);
        let fingerprint = fluxview::KINDS.into_iter().fold(0u64, |acc, k| {
            acc.rotate_left(7) ^ s.store.fingerprint(&scope, k, false)
        });
        // `due` first: it records the fingerprint either way.
        if self.rewatch.due(ticks, fingerprint) || now {
            self.touch(cx);
        }
    }

    /// Watches the Flux kinds and everything their graphs need.
    fn touch(&mut self, cx: &App) {
        let s = self.state.read(cx);
        let scope = s.scope_in(self.pane);
        self.touched = scope.clone();
        let mut kinds: Vec<Kind> = fluxview::KINDS.to_vec();
        kinds.extend(orrery_core::graph::flux_watch_kinds(&s.store, &scope));
        let kinds: Vec<Kind> = kinds
            .into_iter()
            .filter(|k| s.kind_served_in(self.pane, *k))
            .collect();
        s.watch_in(self.pane, &kinds);
    }

    /// Opens `key` (on `tab`), beside this pane on a Ctrl/⌘+click.
    fn open(&self, key: ObjectKey, tab: Option<Tab>, e: &ClickEvent, cx: &mut Context<Self>) {
        let beside = e.modifiers().secondary(cx);
        self.state.update(cx, |s, cx| {
            s.open(Page::Detail(key.clone()), beside, cx);
            // After opening: the tab is remembered for the pane it opened in.
            if let Some(tab) = tab {
                s.remember_tab(s.active_pane_id(), &key, tab);
            }
        });
    }

    fn render_row(
        &self,
        i: usize,
        r: &Row,
        watching: &dyn Fn(Kind) -> bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let o = &r.object;
        let key = o.key.clone();
        let label = format!("{}/{}", o.namespace(), o.key.name);
        // The object's own Ready condition; what is below it is the next
        // column (the sort standing mixes both).
        let (ready, reason) = match &o.data {
            orrery_core::ObjectData::Flux(f) => (f.ready, f.reason.clone()),
            _ => (None, None),
        };
        let status = match ready {
            Some(false) => tone_pill(reason.unwrap_or_else(|| "Not ready".into()), Tone::Danger),
            None => tone_pill("Reconciling", Tone::Warning),
            Some(true) => tone_pill("Ready", Tone::Ok),
        };
        let paused = r.suspended();

        let mut issue = v_flex().flex_1().min_w_0().gap(px(2.));
        if let Some(cause) = &r.cause {
            let mut trail = h_flex().flex_wrap().gap(px(5.)).items_center();
            if cause.path.is_empty() {
                trail = trail.child(
                    div()
                        .text_color(c(TEXT_SOFT))
                        .child(format!("This {}", o.key.kind.meta().kind)),
                );
            }
            for (j, step) in cause.path.iter().enumerate() {
                if j > 0 {
                    trail = trail.child(div().text_color(c(FAINT)).child("›"));
                }
                let text = format!("{} {}", step.kind, step.name);
                let last = j + 1 == cause.path.len();
                let el = match &step.key {
                    Some(k) => {
                        let k = k.clone();
                        div()
                            .id(ElementId::Name(format!("flux-{i}-step-{j}").into()))
                            .text_color(c(LINK))
                            .cursor_pointer()
                            .hover(|s| s.text_color(c(0xB2C8E3)))
                            .child(text)
                            .on_click(cx.listener(move |this, e: &ClickEvent, _, cx| {
                                this.open(k.clone(), None, e, cx)
                            }))
                            .into_any_element()
                    }
                    None => div().child(text).into_any_element(),
                };
                trail = trail.child(
                    div()
                        .font_family(MONO_FONT)
                        .text_size(px(11.5))
                        .when(last, |d| d.font_weight(FontWeight::SEMIBOLD))
                        .child(el),
                );
            }
            let full = cause.detail.clone();
            issue = issue.child(trail).child(
                div()
                    .id(("flux-detail", i))
                    .tooltip(move |window, cx| {
                        gpui_kit::component::tooltip::Tooltip::new(full.clone()).build(window, cx)
                    })
                    .text_size(px(12.))
                    .text_color(c(DANGER_TEXT))
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .child(cause.detail.clone()),
            );
            if cause.more > 0 {
                issue = issue.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(c(MUTED))
                        .child(format!("and {} more", cause.more)),
                );
            }
        } else if r.listing.iter().any(|&k| watching(k)) {
            issue = issue.child(div().text_color(c(MUTED)).child("Loading…"));
        } else {
            issue = issue.child(div().text_color(c(FAINT)).child("—"));
        }

        let graph_key = key.clone();
        let mut buttons = h_flex().w(px(172.)).flex_none().gap(px(6.));
        for action in orrery_core::actions::available(o) {
            buttons = buttons.child(
                crate::actions::action_btn(
                    &self.state,
                    o,
                    action,
                    ElementId::Name(format!("flux-{i}-{}", action.label()).into()),
                    cx,
                )
                .h(px(24.))
                .px(px(9.))
                .text_size(px(12.)),
            );
        }
        h_flex()
            .id(("flux-row", i))
            .py(px(8.))
            .gap(px(12.))
            .items_start()
            .border_b_1()
            .border_color(c(ROW_BORDER))
            .text_size(px(12.5))
            .when(r.needs_attention(), |d| d.bg(c(PROBLEM_ROW_BG)))
            .child(
                div()
                    .w(px(110.))
                    .flex_none()
                    .text_color(c(TEXT_SOFT))
                    .child(o.key.kind.meta().kind),
            )
            .child(
                div()
                    .id(("flux-name", i))
                    .w(px(230.))
                    .flex_none()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .font_family(MONO_FONT)
                    .text_color(c(LINK))
                    .cursor_pointer()
                    .hover(|s| s.text_color(c(0xB2C8E3)))
                    .child(label)
                    .on_click(cx.listener(move |this, e: &ClickEvent, _, cx| {
                        this.open(key.clone(), None, e, cx)
                    })),
            )
            .child(
                h_flex()
                    .w(px(170.))
                    .flex_none()
                    .gap(px(6.))
                    .child(status)
                    .when(paused, |d| d.child(tone_pill("Suspended", Tone::Neutral))),
            )
            .child(
                div()
                    .w(px(170.))
                    .flex_none()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .font_family(MONO_FONT)
                    .text_size(px(11.5))
                    .text_color(c(MUTED))
                    .child(r.revision().unwrap_or("—").to_string()),
            )
            .child(issue)
            .child(buttons)
            .child(
                div()
                    .id(("flux-graph", i))
                    .w(px(44.))
                    .flex_none()
                    .text_color(c(LINK))
                    .cursor_pointer()
                    .hover(|s| s.text_color(c(0xB2C8E3)))
                    .child("Graph")
                    .on_click(cx.listener(move |this, e: &ClickEvent, _, cx| {
                        this.open(graph_key.clone(), Some(Tab::Graph), e, cx)
                    })),
            )
    }
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

impl Render for FluxPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (scope, store, clusters, manager) = {
            let s = self.state.read(cx);
            (
                s.scope_in(self.pane),
                s.store.clone(),
                s.clusters.clone(),
                s.manager.clone(),
            )
        };
        let served = |id: &ClusterId, k: Kind| {
            clusters
                .iter()
                .find(|c| &c.id == id)
                .and_then(|c| c.serves(k))
                != Some(false)
        };
        let signatures: Vec<u64> = scope
            .iter()
            .map(|id| {
                clusters
                    .iter()
                    .find(|c| &c.id == id)
                    .map_or(0, |c| c.served_signature())
            })
            .collect();
        let key = (scope.clone(), signatures);
        let built = {
            let (store, scope, clusters) = (store.clone(), scope.clone(), clusters.clone());
            self.rows.get(
                &key,
                store.revision(),
                cx,
                |p| &mut p.rows,
                move || {
                    let served = |id: &ClusterId, k: Kind| {
                        clusters
                            .iter()
                            .find(|c| &c.id == id)
                            .and_then(|c| c.serves(k))
                            != Some(false)
                    };
                    let started = std::time::Instant::now();
                    let rows = fluxview::rows(&store, &scope, &served);
                    tracing::debug!(
                        target: "orrery::perf",
                        us = started.elapsed().as_micros() as u64,
                        rows = rows.len(),
                        "flux overview built"
                    );
                    Arc::new(rows)
                },
            )
        };
        // While the first rows, or those of newly selected clusters, build,
        // none show (rows of the previous clusters would mislead).
        let (rows, building) = match built {
            Some(((built_for, _), rows)) if built_for == scope => (rows, false),
            _ => (Arc::new(Vec::new()), true),
        };

        let count = |f: &dyn Fn(&Row) -> bool| rows.iter().filter(|r| f(r)).count();
        let kustomizations = count(&|r| r.object.key.kind == Kind::Kustomization);
        let releases = count(&|r| r.object.key.kind == Kind::HelmRelease);
        let failing = count(&|r| r.standing() == Standing::Failing);
        let attention = count(&|r| r.standing() == Standing::Attention);
        let suspended = count(&|r| r.suspended());
        // Still listing the Flux objects themselves (the rows cannot say:
        // there may be none yet), or kinds the rows' graphs need.
        let listing_flux = scope.iter().any(|id| {
            fluxview::KINDS.into_iter().any(|k| {
                manager.is_watching(id, k)
                    && orrery_core::inventory::listing(&store, id, k, &|k| served(id, k))
                        == orrery_core::inventory::Listing::Listing
            })
        });
        let loading = building
            || listing_flux
            || rows.iter().any(|r| {
                r.listing
                    .iter()
                    .any(|&k| manager.is_watching(&r.object.key.cluster, k))
            });
        let mut parts = vec![
            plural(scope.len(), "cluster", "clusters"),
            plural(kustomizations, "Kustomization", "Kustomizations"),
            plural(releases, "HelmRelease", "HelmReleases"),
        ];
        if failing > 0 {
            parts.push(format!("{failing} failing"));
        }
        if attention > 0 {
            parts.push(format!("{attention} with problems below"));
        }
        if suspended > 0 {
            parts.push(format!("{suspended} suspended"));
        }

        let seg = |id: &'static str, label: String, on: bool| {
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
        let filter = h_flex()
            .p(px(3.))
            .border_1()
            .border_color(c(CONTROL_BORDER))
            .rounded(px(9.))
            .child(
                seg(
                    "flux-all",
                    format!("All {}", rows.len()),
                    !self.only_problems,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.only_problems = false;
                    cx.notify();
                })),
            )
            .child(
                seg(
                    "flux-problems",
                    format!("Needs attention {}", failing + attention),
                    self.only_problems,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.only_problems = true;
                    cx.notify();
                })),
            );

        let no_flux: Vec<String> = clusters
            .iter()
            .filter(|c| scope.contains(&c.id) && c.discovered && !c.flux)
            .map(|c| c.id.to_string())
            .collect();

        let mut sections = v_flex().gap(px(22.));
        let watching_in = |cluster: &ClusterId| {
            let manager = manager.clone();
            let cluster = cluster.clone();
            move |k: Kind| manager.is_watching(&cluster, k)
        };
        let mut index = 0;
        for cluster in &scope {
            let all: Vec<&Row> = rows
                .iter()
                .filter(|r| &r.object.key.cluster == cluster)
                .collect();
            if all.is_empty() {
                continue;
            }
            let visible: Vec<&Row> = all
                .iter()
                .copied()
                .filter(|r| !self.only_problems || r.needs_attention())
                .collect();
            let bad = all.iter().filter(|r| r.needs_attention()).count();
            let header = h_flex()
                .gap(px(8.))
                .items_center()
                .child(cluster_dot(cluster, 9.))
                .child(
                    mono()
                        .text_size(px(14.))
                        .font_weight(FontWeight::MEDIUM)
                        .child(cluster.to_string()),
                )
                .child(div().text_size(px(12.5)).text_color(c(MUTED)).child(plural(
                    all.len(),
                    "object",
                    "objects",
                )))
                .when(bad > 0, |d| {
                    d.child(tone_pill(format!("{bad} need attention"), Tone::Danger))
                });
            let mut table = v_flex().child(
                h_flex()
                    .py(px(6.))
                    .gap(px(12.))
                    .border_b_1()
                    .border_color(c(BORDER))
                    .text_size(px(11.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(c(LABEL))
                    .child(div().w(px(110.)).flex_none().child("Kind"))
                    .child(div().w(px(230.)).flex_none().child("Name"))
                    .child(div().w(px(170.)).flex_none().child("Status"))
                    .child(div().w(px(170.)).flex_none().child("Revision"))
                    .child(div().flex_1().child("What's wrong"))
                    .child(div().w(px(172.)).flex_none().child("Actions"))
                    .child(div().w(px(44.)).flex_none()),
            );
            if visible.is_empty() {
                table = table.child(
                    div()
                        .py(px(8.))
                        .text_size(px(12.5))
                        .text_color(c(MUTED))
                        .child("Nothing needs attention here."),
                );
            }
            let watching = watching_in(cluster);
            for r in visible {
                table = table.child(self.render_row(index, r, &watching, cx));
                index += 1;
            }
            sections = sections.child(
                v_flex()
                    .gap(px(10.))
                    .child(header)
                    .child(card().child(table)),
            );
        }

        let body = if rows.is_empty() {
            empty_state(
                if loading {
                    "Loading…"
                } else {
                    "No Flux objects"
                },
                "No Kustomizations or HelmReleases in the selected clusters.",
            )
            .into_any_element()
        } else {
            sections.into_any_element()
        };

        v_flex()
            .id("flux")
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
                                    .child("Flux overview"),
                            )
                            .child(
                                h_flex()
                                    .mt(px(6.))
                                    .gap(px(8.))
                                    .text_size(px(14.))
                                    .text_color(c(MUTED))
                                    .child(parts.join(" · "))
                                    .when(loading, |d| d.child("· Loading…")),
                            )
                            .when(!no_flux.is_empty(), |d| {
                                d.child(
                                    div()
                                        .mt(px(4.))
                                        .text_size(px(12.5))
                                        .text_color(c(LABEL))
                                        .child(format!(
                                            "Flux is not installed on {}",
                                            no_flux.join(", ")
                                        )),
                                )
                            }),
                    )
                    .child(filter),
            )
            .child(body)
    }
}
