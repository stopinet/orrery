//! Flux GitOps summary cards, inventory view, and root-cause diagnostics.

use std::sync::Arc;

use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use orrery_core::time::{ago, now_unix};
use orrery_core::view::{Tone, class_tone};
use orrery_core::{Kind, Object, ObjectKey};

use super::summary::{kv, mono_v};
use super::{CausesData, DetailPage, Tab};
use crate::theme::*;
use crate::widgets::*;

impl DetailPage {
    /// A Flux reference as a link when Orrery knows its kind.
    fn flux_ref_link(
        &self,
        id: String,
        o: &Object,
        r: &orrery_core::object::FluxRef,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let ns = r
            .namespace
            .clone()
            .unwrap_or_else(|| o.namespace().to_string());
        let label = format!("{} {ns}/{}", r.kind, r.name);
        match Kind::FLUX.iter().find(|k| k.kind_name() == r.kind) {
            Some(kind) => {
                let key = ObjectKey::new(o.key.cluster.clone(), *kind, Some(&ns), &r.name);
                self.link(id, label, key, cx)
            }
            None => mono_v(label).into_any_element(),
        }
    }

    /// Objects applied by Flux carry the Kustomization / HelmRelease in labels.
    pub(super) fn flux_manager_link(
        &self,
        o: &Object,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let (kind, name, ns) = [
            (Kind::Kustomization, "kustomize.toolkit.fluxcd.io"),
            (Kind::HelmRelease, "helm.toolkit.fluxcd.io"),
        ]
        .into_iter()
        .find_map(|(kind, prefix)| {
            let name = o.label(&format!("{prefix}/name"))?;
            let ns = o
                .label(&format!("{prefix}/namespace"))
                .unwrap_or(o.namespace());
            Some((kind, name.to_string(), ns.to_string()))
        })?;
        let key = ObjectKey::new(o.key.cluster.clone(), kind, Some(&ns), &name);
        Some(self.link(
            "flux-manager",
            format!("{} {ns}/{name}", kind.kind_name()),
            key,
            cx,
        ))
    }

    /// Source, revisions, inventory and conditions of a Flux object.
    pub(super) fn render_flux(
        &self,
        mut info: Div,
        o: &Object,
        f: &orrery_core::object::FluxInfo,
        now: i64,
        cx: &mut Context<Self>,
    ) -> Div {
        let mut fields: Vec<AnyElement> = Vec::new();
        let mut field = |label: &'static str, value: AnyElement| {
            fields.push(kv(label, value).w(px(300.)).into_any_element());
        };
        if let Some(src) = &f.source {
            field(
                "Source",
                self.flux_ref_link("flux-source".into(), o, src, cx),
            );
        }
        if let Some(url) = &f.url {
            field("URL", mono_v(url.clone()).into_any_element());
        }
        if let Some(r) = &f.reference {
            field("Reference", mono_v(r.clone()).into_any_element());
        }
        if let Some(p) = &f.path {
            field("Path", mono_v(p.clone()).into_any_element());
        }
        if let Some(chart) = &f.chart {
            field("Chart", mono_v(chart.clone()).into_any_element());
        }
        if let Some(v) = &f.chart_version {
            field("Installed version", mono_v(v.clone()).into_any_element());
        }
        if let Some(i) = &f.interval {
            field(
                "Interval",
                div()
                    .child(if f.suspended {
                        format!("{i} (suspended)")
                    } else {
                        i.clone()
                    })
                    .into_any_element(),
            );
        }
        if let Some(r) = &f.revision {
            field("Revision", mono_v(r.clone()).into_any_element());
        }
        if let Some(r) = f
            .attempted_revision
            .as_ref()
            .filter(|r| Some(*r) != f.revision.as_ref())
        {
            field(
                "Last attempted",
                mono_v(r.clone()).text_color(c(WARNING)).into_any_element(),
            );
        }
        info = info.child(h_flex().flex_wrap().gap(px(12.)).children(fields));
        if !f.depends_on.is_empty() {
            let mut deps = h_flex().flex_wrap().gap(px(12.));
            for (i, d) in f.depends_on.iter().enumerate() {
                deps = deps.child(self.flux_ref_link(format!("flux-dep-{i}"), o, d, cx));
            }
            info = info.child(kv("Depends on", deps));
        }
        if !f.conditions.is_empty() {
            let mut rows = v_flex().gap(px(6.));
            for cond in &f.conditions {
                let ready_like = matches!(cond.type_.as_str(), "Ready" | "Healthy" | "Released");
                let tone = match (cond.status.as_str(), ready_like) {
                    ("True", true) => Tone::Ok,
                    ("False", true) => Tone::Danger,
                    ("True", false) => Tone::Info,
                    _ => Tone::Neutral,
                };
                rows = rows.child(
                    h_flex()
                        .gap(px(12.))
                        .items_start()
                        .child(
                            div()
                                .w(px(130.))
                                .flex_none()
                                .text_size(px(12.5))
                                .child(cond.type_.clone()),
                        )
                        .child(div().w(px(170.)).flex_none().child(tone_pill(
                            cond.reason.clone().unwrap_or_else(|| cond.status.clone()),
                            tone,
                        )))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(12.5))
                                .text_color(c(TEXT_SOFT))
                                .child(cond.message.clone().unwrap_or_default()),
                        )
                        .child(
                            div()
                                .w(px(60.))
                                .flex_none()
                                .text_size(px(12.))
                                .text_color(c(MUTED))
                                .child(
                                    cond.since
                                        .map(|t| orrery_core::time::format_age(now - t))
                                        .unwrap_or_default(),
                                ),
                        ),
                );
            }
            info = info.child(kv("Conditions", rows));
        }
        info
    }

    /// The fully expanded graph, its causes and their latest warnings. Building
    /// them walks every nested object and pod, so it happens in the background,
    /// at most once a second, and only when the store changed; `None` until the
    /// first build is done.
    fn causes_data(&self, limit: usize, cx: &mut Context<Self>) -> Option<Arc<CausesData>> {
        use orrery_core::graph;
        let state = self.state.read(cx);
        let store = state.store.clone();
        let rev = store.revision();
        let info = state
            .clusters
            .iter()
            .find(|c| c.id == self.key.cluster)
            .cloned();
        let signature = info.as_ref().map_or(0, |c| c.served_signature());
        let key = self.key.clone();
        let build = move || {
            let served = |k: Kind| info.as_ref().and_then(|c| c.serves(k)) != Some(false);
            let expanded = std::collections::HashSet::new();
            graph::build(
                &store,
                &key,
                &graph::Options {
                    expanded: &expanded,
                    expand_all: true,
                    served: &served,
                },
            )
            .map(|g| {
                let mut causes = graph::causes(&g);
                // A pod's own status is right below (its containers); the card
                // is for what it depends on.
                if key.kind == Kind::Pod {
                    causes.retain(|c| c.node != g.root);
                }
                let keys: Vec<ObjectKey> = causes
                    .iter()
                    .take(limit)
                    .filter_map(|c| g.nodes[c.node].key.clone())
                    .collect();
                let mut found = graph::latest_warnings(&store, &keys).into_iter();
                // Causes without an object (missing ones) have no events.
                let warnings = causes
                    .iter()
                    .take(limit)
                    .map(|c| {
                        g.nodes[c.node]
                            .key
                            .as_ref()
                            .and_then(|_| found.next().flatten())
                    })
                    .collect();
                Arc::new(CausesData {
                    graph: g,
                    causes,
                    warnings,
                })
            })
        };
        self.causes
            .borrow_mut()
            .get(&signature, rev, cx, |p| p.causes.get_mut(), build)
            .and_then(|(_, data)| data)
    }

    /// For an object with a graph: what is actually broken below it, each with
    /// the way down to it and its latest warning event.
    pub(super) fn render_causes(&self, cx: &mut Context<Self>) -> Option<Div> {
        use orrery_core::graph::NodeState;
        const LIMIT: usize = 6;
        if !orrery_core::graph::has_graph(self.key.kind) {
            return None;
        }
        let data = self.causes_data(LIMIT, cx)?;
        let (g, causes, warnings) = (&data.graph, &data.causes, &data.warnings);
        if causes.is_empty() {
            return None;
        }
        let now = now_unix();
        let loading =
            crate::pages::graph::loading(&self.state.read(cx).manager, &self.key.cluster, g);
        let title = if g.nodes[g.root].problem {
            "Why it's not ready"
        } else {
            "Needs attention"
        };
        let header = h_flex()
            .gap(px(8.))
            .items_center()
            .child(
                div()
                    .text_size(px(13.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(title),
            )
            .child(tone_pill(
                if causes.len() == 1 {
                    "1 cause".to_string()
                } else {
                    format!("{} causes", causes.len())
                },
                Tone::Danger,
            ))
            .when(loading, |d| {
                d.child(
                    div()
                        .text_size(px(12.))
                        .text_color(c(MUTED))
                        .child("Still loading, more may appear"),
                )
            })
            .child(div().flex_1())
            .child(
                div()
                    .id("causes-graph")
                    .text_size(px(12.5))
                    .text_color(c(LINK))
                    .cursor_pointer()
                    .hover(|s| s.text_color(c(0xB2C8E3)))
                    .child("Show in graph")
                    .on_click(
                        cx.listener(|this, _, window, cx| this.set_tab(Tab::Graph, window, cx)),
                    ),
            );
        let mut list = v_flex().gap(px(12.));
        for (i, (cause, warning)) in causes.iter().zip(warnings).enumerate() {
            let culprit = &g.nodes[cause.node];
            // The way down: Deployment web › ReplicaSet web-7f… › Pod web-7f…-x.
            let mut trail = h_flex().flex_wrap().gap(px(6.)).items_center();
            if cause.path.is_empty() {
                trail = trail.child(
                    div()
                        .text_color(c(TEXT_SOFT))
                        .child(format!("This {}", culprit.kind)),
                );
            }
            for (j, &n) in cause.path.iter().enumerate() {
                let node = &g.nodes[n];
                if j > 0 {
                    trail = trail.child(div().text_color(c(FAINT)).child("›"));
                }
                let label = format!("{} {}", node.kind, node.name);
                let last = j + 1 == cause.path.len();
                let el = match (&node.key, &node.state) {
                    (Some(key), NodeState::Found(_)) => {
                        self.link(format!("cause-{i}-{j}"), label, key.clone(), cx)
                    }
                    _ => div().child(label).into_any_element(),
                };
                trail = trail.child(
                    div()
                        .font_family(MONO_FONT)
                        .text_size(px(12.))
                        .when(last, |d| d.font_weight(FontWeight::SEMIBOLD))
                        .child(el),
                );
            }
            let mut row = v_flex().gap(px(3.)).child(trail).child(
                div()
                    .text_size(px(12.5))
                    .text_color(c(DANGER_TEXT))
                    .child(cause.detail.clone()),
            );
            if let Some(ev) = warning.as_ref().and_then(|w| w.event().cloned()) {
                row = row.child(div().text_size(px(12.)).text_color(c(MUTED)).child(format!(
                    "{} · {}: {}",
                    ev.reason,
                    ago(ev.last_seen, now),
                    ev.message
                )));
            }
            list = list.child(row);
        }
        if causes.len() > LIMIT {
            list = list.child(
                div()
                    .text_size(px(12.))
                    .text_color(c(MUTED))
                    .child(format!("… and {} more (see Graph)", causes.len() - LIMIT)),
            );
        }
        Some(card().border_color(c(DANGER_BG)).child(header).child(list))
    }

    /// The objects a Kustomization applied, unhealthy and missing ones first.
    pub(super) fn render_inventory(
        &self,
        o: &Object,
        inv: &[orrery_core::object::InventoryEntry],
        cx: &mut Context<Self>,
    ) -> Div {
        use orrery_core::inventory::EntryState;
        const LIMIT: usize = 100;
        let state = self.state.read(cx);
        let info = state.clusters.iter().find(|c| c.id == o.key.cluster);
        let served = |k: Kind| info.and_then(|c| c.serves(k)) != Some(false);
        let rows = orrery_core::inventory::rows(&state.store, &o.key.cluster, inv, &served);
        let unhealthy = rows.iter().filter(|r| r.unhealthy()).count();
        let header = h_flex()
            .gap(px(8.))
            .items_center()
            .child(
                div()
                    .text_size(px(13.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Applied objects"),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(c(MUTED))
                    .child(format!("{}", rows.len())),
            )
            .when(unhealthy > 0, |d| {
                d.child(tone_pill(
                    format!("{unhealthy} need attention"),
                    Tone::Danger,
                ))
            });
        let cell = |w: f32| div().w(px(w)).flex_none().min_w_0();
        let mut table = v_flex().child(
            h_flex()
                .py(px(6.))
                .gap(px(12.))
                .border_b_1()
                .border_color(c(BORDER))
                .text_size(px(11.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(c(LABEL))
                .child(cell(190.).child("Kind"))
                .child(div().flex_1().min_w_0().child("Name"))
                .child(cell(190.).child("Status")),
        );
        if rows.is_empty() {
            table = table.child(
                div()
                    .py(px(8.))
                    .text_size(px(12.5))
                    .text_color(c(MUTED))
                    .child("Nothing applied yet."),
            );
        }
        for (i, r) in rows.iter().take(LIMIT).enumerate() {
            let e = &r.entry;
            let label = match &e.namespace {
                Some(ns) => format!("{ns}/{}", e.name),
                None => e.name.clone(),
            };
            let name: AnyElement = match (&r.key, &r.state) {
                (Some(key), EntryState::Found(_)) => {
                    self.link(format!("inv-{i}"), label, key.clone(), cx)
                }
                _ => div().child(label).into_any_element(),
            };
            let status: AnyElement = match &r.state {
                EntryState::Found(obj) => {
                    let text = obj.status_text();
                    // Services report their type, not a health state.
                    let tone = if obj.key.kind == Kind::Service {
                        Tone::Neutral
                    } else {
                        class_tone(obj.status_class())
                    };
                    if text.is_empty() {
                        tone_pill("Present", Tone::Neutral).into_any_element()
                    } else {
                        tone_pill(text, tone).into_any_element()
                    }
                }
                EntryState::Missing => tone_pill("Missing", Tone::Danger).into_any_element(),
                EntryState::Loading => div()
                    .text_color(c(MUTED))
                    .child("Loading…")
                    .into_any_element(),
                EntryState::Failed(err) => {
                    let tip = err.clone();
                    div()
                        .id(("inv-failed", i))
                        .text_color(c(MUTED))
                        .child("Couldn't load")
                        .tooltip(move |window, cx| {
                            gpui_kit::component::tooltip::Tooltip::new(tip.clone())
                                .build(window, cx)
                        })
                        .into_any_element()
                }
                EntryState::NotWatched => div()
                    .text_color(c(MUTED))
                    .child("Not watched")
                    .into_any_element(),
            };
            table = table.child(
                h_flex()
                    .py(px(6.))
                    .gap(px(12.))
                    .items_center()
                    .border_b_1()
                    .border_color(c(ROW_BORDER))
                    .text_size(px(12.5))
                    .child(
                        h_flex()
                            .w(px(190.))
                            .flex_none()
                            .min_w_0()
                            .gap(px(6.))
                            .items_baseline()
                            .overflow_hidden()
                            .child(div().flex_none().child(e.kind.clone()))
                            .when(!e.group.is_empty(), |d| {
                                d.child(
                                    div()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .text_ellipsis()
                                        .whitespace_nowrap()
                                        .text_size(px(11.5))
                                        .text_color(c(MUTED))
                                        .child(e.group.clone()),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .font_family(MONO_FONT)
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(name),
                    )
                    .child(cell(190.).child(h_flex().child(status))),
            );
        }
        if rows.len() > LIMIT {
            table = table.child(
                div()
                    .pt(px(8.))
                    .text_size(px(12.))
                    .text_color(c(MUTED))
                    .child(format!("… {} more (see YAML)", rows.len() - LIMIT)),
            );
        }
        card().child(header).child(table)
    }
}
