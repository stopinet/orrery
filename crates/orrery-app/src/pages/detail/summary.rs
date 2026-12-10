//! Summary tab cards for pods, workloads, nodes, services, ingresses, Helm releases,
//! and generic/custom resources.

use std::sync::Arc;

use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use orrery_core::object::{ContainerInfo, ContainerState, ObjectData};
use orrery_core::time::{ago, format_age_long, now_unix};
use orrery_core::view::{Tone, class_tone};
use orrery_core::{Kind, Object, ObjectKey};

use super::DetailPage;
use crate::nav::Page;
use crate::theme::*;
use crate::widgets::*;

pub(super) fn container_pill(cinfo: &ContainerInfo) -> Div {
    match &cinfo.state {
        ContainerState::Running { .. } if cinfo.ready => tone_pill("Running", Tone::Ok),
        ContainerState::Running { .. } => tone_pill("Running · not ready", Tone::Warning),
        ContainerState::Waiting { reason, .. } => {
            let tone = if orrery_core::object::is_problem_reason(reason) {
                Tone::Danger
            } else {
                Tone::Warning
            };
            let text = match &cinfo.last_terminated {
                Some((code, _)) => format!("{reason} · exit {code}"),
                None => reason.clone(),
            };
            tone_pill(text, tone)
        }
        ContainerState::Terminated {
            exit_code, reason, ..
        } => {
            let tone = if *exit_code == 0 {
                Tone::Neutral
            } else {
                Tone::Danger
            };
            tone_pill(format!("{reason} · exit {exit_code}"), tone)
        }
        ContainerState::Unknown => tone_pill("Unknown", Tone::Neutral),
    }
}

pub(super) fn kv(label: impl Into<SharedString>, value: impl IntoElement) -> Div {
    v_flex()
        .min_w_0()
        .child(caption(label))
        .child(div().mt(px(2.)).text_size(px(13.)).child(value))
}

pub(super) fn mono_v(s: impl Into<SharedString>) -> Div {
    mono()
        .text_size(px(12.))
        .overflow_hidden()
        .text_ellipsis()
        .whitespace_nowrap()
        .child(s.into())
}

impl DetailPage {
    pub(super) fn render_events_card(&self, events: &[Arc<Object>], limit: usize, now: i64) -> Div {
        let mut list = v_flex().gap(px(10.)).text_size(px(12.5));
        if events.is_empty() {
            list = list.child(
                div()
                    .text_color(c(MUTED))
                    .child("No recent events (events expire after about an hour)."),
            );
        }
        for e in events.iter().take(limit) {
            let Some(ev) = e.event() else { continue };
            list = list.child(
                v_flex()
                    .child(
                        h_flex()
                            .gap(px(6.))
                            .child(
                                div()
                                    .text_color(c(if ev.warning { WARNING } else { MUTED }))
                                    .child(if ev.warning { "Warning" } else { "Normal" }),
                            )
                            .child(div().text_color(c(MUTED)).child(format!(
                                "{} · {}{}",
                                ev.reason,
                                ago(ev.last_seen, now),
                                if ev.count > 1 {
                                    format!(" · ×{}", ev.count)
                                } else {
                                    String::new()
                                }
                            ))),
                    )
                    .child(
                        div()
                            .mt(px(2.))
                            .text_color(c(TEXT_SOFT))
                            .child(ev.message.clone()),
                    ),
            );
        }
        card()
            .child(
                div()
                    .text_size(px(13.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Recent events"),
            )
            .child(list)
    }

    fn owner_link(&self, o: &Object, cx: &mut Context<Self>) -> AnyElement {
        let store = self.state.read(cx).store.clone();
        let Some(top) = orrery_core::owners::top_owner(&store, o) else {
            return div().text_color(c(MUTED)).child("–").into_any_element();
        };
        let (key, label) = match top {
            orrery_core::owners::OwnerStep::Found(obj) => (
                obj.key.clone(),
                format!("{} {}", obj.key.kind.kind_name(), obj.name()),
            ),
            orrery_core::owners::OwnerStep::Unresolved {
                owner,
                kind: Some(Kind::ReplicaSet),
                namespace,
            } => {
                // ReplicaSet not loaded yet: derive the Deployment name from its hash suffix.
                let name = owner
                    .name
                    .rsplit_once('-')
                    .map(|(b, _)| b.to_string())
                    .unwrap_or(owner.name);
                (
                    ObjectKey::new(
                        o.key.cluster.clone(),
                        Kind::Deployment,
                        namespace.as_deref(),
                        &name,
                    ),
                    format!("Deployment {name}"),
                )
            }
            orrery_core::owners::OwnerStep::Unresolved {
                owner,
                kind: Some(kind),
                namespace,
            } => (
                ObjectKey::new(
                    o.key.cluster.clone(),
                    kind,
                    namespace.as_deref(),
                    &owner.name,
                ),
                format!("{} {}", kind.kind_name(), owner.name),
            ),
            orrery_core::owners::OwnerStep::Unresolved {
                owner, kind: None, ..
            } => {
                return div()
                    .text_color(c(TEXT))
                    .child(format!("{} {}", owner.kind, owner.name))
                    .into_any_element();
            }
        };
        div()
            .id("owner-link")
            .text_color(c(LINK))
            .cursor_pointer()
            .hover(|s| s.text_color(c(0xB2C8E3)))
            .child(label)
            .on_click(cx.listener(move |this, e: &ClickEvent, _, cx| {
                let key = key.clone();
                let beside = e.modifiers().secondary(cx);
                this.state
                    .update(cx, |s, cx| s.open(Page::Detail(key), beside, cx));
            }))
            .into_any_element()
    }

    /// A link to another object's detail page.
    pub(super) fn link(
        &self,
        id: impl Into<SharedString>,
        label: String,
        key: ObjectKey,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .id(ElementId::Name(id.into()))
            .text_color(c(LINK))
            .cursor_pointer()
            .hover(|s| s.text_color(c(0xB2C8E3)))
            .child(label)
            .on_click(cx.listener(move |this, e: &ClickEvent, _, cx| {
                let key = key.clone();
                let beside = e.modifiers().secondary(cx);
                this.state
                    .update(cx, |s, cx| s.open(Page::Detail(key), beside, cx));
            }))
            .into_any_element()
    }

    /// Fields, detail lines and (for Helm releases) the revision history.
    fn render_generic(
        &self,
        mut info: Div,
        o: &Object,
        g: &orrery_core::generic::GenericInfo,
        now: i64,
        cx: &App,
    ) -> Div {
        if let Some(spec) = orrery_core::generic::spec(o.key.kind) {
            let mut grid = h_flex().flex_wrap().gap(px(12.));
            for (f, v) in spec.fields.iter().zip(&g.fields) {
                let text = v.text(now);
                let value = match v {
                    orrery_core::generic::FieldValue::Mono(_) => mono_v(text),
                    orrery_core::generic::FieldValue::Warn(_) => {
                        div().text_color(c(WARNING)).child(text)
                    }
                    _ => div().child(text),
                };
                grid = grid.child(kv(f.title, value).w(px(220.)));
            }
            info = info.child(grid);
        }
        if !g.details.is_empty() {
            let mut lines = v_flex().gap(px(4.));
            for (label, value) in g.details.iter().take(60) {
                lines = lines.child(
                    h_flex()
                        .gap(px(12.))
                        .items_start()
                        .child(
                            div()
                                .w(px(180.))
                                .flex_none()
                                .text_size(px(12.))
                                .text_color(c(LABEL))
                                .overflow_hidden()
                                .text_ellipsis()
                                .whitespace_nowrap()
                                .child(label.clone()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .font_family(MONO_FONT)
                                .text_size(px(12.))
                                .child(value.clone()),
                        ),
                );
            }
            if g.details.len() > 60 {
                lines = lines.child(
                    div()
                        .text_size(px(12.))
                        .text_color(c(MUTED))
                        .child(format!("… {} more (see YAML)", g.details.len() - 60)),
                );
            }
            info = info.child(kv("Details", lines));
        }
        if o.key.kind == Kind::HelmChartRelease {
            info = info.child(kv("History", self.render_helm_history(o, now, cx)));
        }
        info
    }

    /// Every revision Secret of a Helm release, newest first.
    fn render_helm_history(&self, o: &Object, now: i64, cx: &App) -> Div {
        let store = self.state.read(cx).store.clone();
        let release = o.display_name().to_string();
        let mut revs: Vec<Arc<Object>> = store
            .list(std::slice::from_ref(&o.key.cluster), Kind::HelmChartRelease)
            .into_iter()
            .filter(|r| r.namespace() == o.namespace() && r.display_name() == release)
            .collect();
        let rev =
            |r: &Object| -> i64 { r.label("version").and_then(|v| v.parse().ok()).unwrap_or(0) };
        revs.sort_by_key(|r| std::cmp::Reverse(rev(r)));
        let mut list = v_flex().gap(px(4.));
        for r in revs.iter().take(20) {
            let updated = r
                .generic()
                .and_then(|g| g.fields.get(3))
                .map(|f| f.text(now))
                .unwrap_or_default();
            list = list.child(
                h_flex()
                    .gap(px(12.))
                    .child(
                        mono()
                            .w(px(60.))
                            .text_size(px(12.))
                            .child(format!("v{}", rev(r))),
                    )
                    .child(
                        div()
                            .w(px(120.))
                            .child(tone_pill(r.status_text(), class_tone(r.status_class()))),
                    )
                    .child(div().text_size(px(12.)).text_color(c(MUTED)).child(updated)),
            );
        }
        list
    }

    /// CPU and memory over the last minutes, for pods, nodes and workloads.
    fn render_usage(&self, o: &Object, cx: &App) -> Option<Div> {
        use orrery_core::gauge::level;
        use orrery_core::history::{WINDOW_SECS, line};
        use orrery_core::quantity::{format_cpu, format_mem};
        use orrery_core::store::Usage;
        let s = self.state.read(cx);
        let store = &s.store;
        let cluster = &o.key.cluster;
        let ns = o.namespace();
        // The readings, and the request and limit (or allocatable) per quantity.
        type Bounds = (Option<u64>, Option<u64>);
        use orrery_core::object::{PodInfo, PodPhase};
        // The readings, the bounds per quantity, and why no reading will come
        // (`None` while one may).
        let (samples, cpu, mem, idle): (_, Bounds, Bounds, Option<&str>) = match &o.data {
            ObjectData::Pod(p) => (
                store.pod_history(cluster, ns, o.name()),
                (p.requests.cpu_milli, p.limits.cpu_milli),
                (p.requests.mem_bytes, p.limits.mem_bytes),
                (p.phase != PodPhase::Running).then_some("No readings: the pod is not running."),
            ),
            ObjectData::Node(n) => (
                store.node_history(cluster, o.name()),
                (None, n.allocatable.cpu_milli),
                (None, n.allocatable.mem_bytes),
                None,
            ),
            ObjectData::Workload(_) => {
                let owners = orrery_core::logs::pod_owner_uids(store, o);
                let owners = owners.iter().map(String::as_str).collect();
                // The bounds of the pods running now (the ones with readings),
                // only when every one of them sets it.
                let pods = orrery_core::logs::pods_of(store, o);
                let running: Vec<&PodInfo> = pods
                    .iter()
                    .filter_map(|p| p.pod())
                    .filter(|p| p.phase == PodPhase::Running)
                    .collect();
                let sum = |f: fn(&PodInfo) -> Option<u64>| {
                    orrery_core::history::summed(running.iter().map(|p| f(p)))
                };
                (
                    store.owned_history(cluster, ns, &owners),
                    (sum(|p| p.requests.cpu_milli), sum(|p| p.limits.cpu_milli)),
                    (sum(|p| p.requests.mem_bytes), sum(|p| p.limits.mem_bytes)),
                    running
                        .is_empty()
                        .then_some("No readings: none of its pods is running."),
                )
            }
            _ => return None,
        };
        let metrics = s.info(cluster).is_some_and(|i| i.metrics);
        let mut card = card().child(
            h_flex()
                .justify_between()
                .child(
                    div()
                        .text_size(px(13.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("Usage"),
                )
                .child(caption(format!(
                    "last {} min · a line every 5 min",
                    WINDOW_SECS / 60
                ))),
        );
        if !metrics {
            return Some(card.child(
                div().text_size(px(12.)).text_color(c(MUTED)).child(
                    "This cluster does not serve metrics (metrics-server is not installed).",
                ),
            ));
        }
        if samples.is_empty() {
            return Some(
                card.child(div().text_size(px(12.)).text_color(c(MUTED)).child(
                    idle.unwrap_or("Collecting readings: the first arrives within 15 seconds."),
                )),
            );
        }
        let now = store.history_now();
        let is_node = matches!(o.data, ObjectData::Node(_));
        // Label, the quantity, how it is written, and its bounds.
        type Row = (&'static str, fn(&Usage) -> u64, fn(u64) -> String, Bounds);
        let rows: [Row; 2] = [
            ("CPU", |u| u.cpu_milli, format_cpu, cpu),
            ("Memory", |u| u.mem_bytes, format_mem, mem),
        ];
        let mut legend = false;
        for (label, value, format, (request, limit)) in rows {
            let l = line(&samples, now, value, request, limit);
            legend |= l.request.is_some() || l.limit.is_some();
            // A node has no request: its colour follows the share of allocatable.
            let lvl = match l.current {
                Some(v) if is_node => limit
                    .filter(|a| *a > 0)
                    .map(|a| orrery_core::gauge::cluster_level(v as f64 / a as f64))
                    .unwrap_or(orrery_core::gauge::GaugeLevel::Normal),
                Some(v) => level(v, request, limit),
                None => orrery_core::gauge::GaugeLevel::Normal,
            };
            let color = gauge_color(lvl);
            let mut bounds = Vec::new();
            if let Some(r) = request {
                bounds.push(format!("request {}", format(r)));
            }
            if let Some(l) = limit {
                bounds.push(if is_node {
                    format!("{} allocatable", format(l))
                } else {
                    format!("limit {}", format(l))
                });
            }
            let peak = format!("peak {}", format(l.peak));
            let current = l.current.map(format).unwrap_or_else(|| "–".into());
            card = card.child(
                v_flex()
                    .gap(px(4.))
                    .child(
                        h_flex()
                            .justify_between()
                            .gap(px(8.))
                            .child(caption(label))
                            .child(
                                h_flex().gap(px(8.)).child(caption(peak)).child(
                                    mono()
                                        .text_size(px(12.5))
                                        .text_color(gauge_text_color(lvl))
                                        .child(current),
                                ),
                            ),
                    )
                    .child(sparkline(l, 36., color))
                    .when(!bounds.is_empty(), |d| d.child(caption(bounds.join(" · ")))),
            );
        }
        if legend {
            let key = |col: u32, text: &'static str| {
                h_flex()
                    .gap(px(5.))
                    .child(div().w(px(12.)).h(px(2.)).bg(c(col)))
                    .child(caption(text))
            };
            card = card.child(
                h_flex()
                    .gap(px(14.))
                    .child(key(REQUEST_TICK, "request"))
                    .child(key(
                        LIMIT_TICK,
                        if is_node { "allocatable" } else { "limit" },
                    )),
            );
        }
        Some(card)
    }

    /// Left column used by Summary and Logs (compact) tabs.
    pub(super) fn render_summary_cards(
        &self,
        o: Option<&Arc<Object>>,
        compact: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let now = now_unix();
        let events = self.events(cx);
        let mut col = v_flex().gap(px(14.));
        let Some(o) = o else {
            return col.child(card().child(div().text_color(c(MUTED)).child(
                "Waiting for this object to appear in the watch (it may have been deleted).",
            )));
        };
        match &o.data {
            ObjectData::Pod(p) => {
                let mut ctrs = card().child(
                    div()
                        .text_size(px(13.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("Containers"),
                );
                for ci in &p.containers {
                    let mut row = v_flex().gap(px(4.)).child(
                        h_flex()
                            .justify_between()
                            .gap(px(8.))
                            .child(
                                h_flex()
                                    .gap(px(6.))
                                    .min_w_0()
                                    .child(mono().text_size(px(12.5)).child(ci.name.clone()))
                                    .when(ci.init, |d| {
                                        d.child(
                                            div()
                                                .text_size(px(11.))
                                                .text_color(c(LABEL))
                                                .child("init"),
                                        )
                                    }),
                            )
                            .child(container_pill(ci)),
                    );
                    if !compact {
                        let restarts = if ci.restarts > 0 {
                            format!(" · {} restarts", ci.restarts)
                        } else {
                            String::new()
                        };
                        let last = ci
                            .last_terminated
                            .as_ref()
                            .map(|(code, reason)| format!(" · last exit {code} ({reason})"))
                            .unwrap_or_default();
                        row = row.child(
                            div()
                                .text_size(px(11.5))
                                .text_color(c(MUTED))
                                .child(format!("{}{restarts}{last}", ci.image)),
                        );
                        if let ContainerState::Waiting {
                            message: Some(m), ..
                        } = &ci.state
                        {
                            row = row.child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(c(LABEL))
                                    .line_clamp(2)
                                    .child(m.clone()),
                            );
                        }
                    }
                    ctrs = ctrs.child(row);
                }
                let image = p
                    .containers
                    .iter()
                    .find(|c| !c.init)
                    .map(|c| c.image.clone())
                    .unwrap_or_default();
                let image_short = image.rsplit('/').next().unwrap_or(&image).to_string();
                let grid = card()
                    .child(
                        h_flex()
                            .gap(px(12.))
                            .child(
                                kv("Node", mono_v(p.node.clone().unwrap_or_else(|| "–".into())))
                                    .flex_1(),
                            )
                            .child(
                                kv(
                                    "Pod IP",
                                    mono_v(p.pod_ip.clone().unwrap_or_else(|| "–".into())),
                                )
                                .flex_1(),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap(px(12.))
                            .child(kv("Owner", self.owner_link(o, cx)).flex_1())
                            .child(
                                kv(
                                    "QoS",
                                    div().child(p.qos.clone().unwrap_or_else(|| "–".into())),
                                )
                                .flex_1(),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap(px(12.))
                            .child(kv("Image", mono_v(image_short)).flex_1())
                            .child(
                                kv(
                                    "Age",
                                    div().child(
                                        o.created
                                            .map(|c| format_age_long(now - c))
                                            .unwrap_or_default(),
                                    ),
                                )
                                .flex_1(),
                            ),
                    );
                col = col.child(ctrs).child(grid);
                if let Some(ports) = crate::pages::forwards::ports_card(&self.state, o, cx) {
                    col = col.child(ports);
                }
                if !compact && let Some(usage) = self.render_usage(o, cx) {
                    col = col.child(usage);
                }
            }
            other => {
                let mut info = card().child(
                    h_flex()
                        .gap(px(12.))
                        .when(!o.status_text().is_empty(), |d| {
                            d.child(kv("Status", div().child(o.status_text())).flex_1())
                        })
                        .child(
                            kv(
                                "Age",
                                div().child(
                                    o.created
                                        .map(|c| format_age_long(now - c))
                                        .unwrap_or_default(),
                                ),
                            )
                            .flex_1(),
                        ),
                );
                match other {
                    ObjectData::Workload(w) => {
                        if let Some(s) = &w.schedule {
                            info = info.child(kv("Schedule", mono_v(s.clone())));
                        } else if o.key.kind == Kind::Job {
                            info = info.child(kv(
                                "Completions",
                                div().child(format!(
                                    "{}/{}",
                                    w.succeeded,
                                    w.completions.unwrap_or(1)
                                )),
                            ));
                        } else {
                            info = info.child(kv(
                                "Replicas",
                                div().child(format!(
                                    "{} desired · {} ready · {} up-to-date · {} available",
                                    w.desired, w.ready, w.up_to_date, w.available
                                )),
                            ));
                        }
                        if !w.images.is_empty() {
                            info = info.child(kv("Images", mono_v(w.images.join(", "))));
                        }
                    }
                    ObjectData::Node(n) => {
                        info = info
                            .child(kv(
                                "Roles",
                                div().child(if n.roles.is_empty() {
                                    "<none>".into()
                                } else {
                                    n.roles.join(", ")
                                }),
                            ))
                            .child(kv("Kubelet", div().child(n.version.clone())))
                            .child(kv("OS image", div().child(n.os_image.clone())))
                            .child(kv(
                                "Allocatable",
                                div().child(format!(
                                    "{} CPU · {} memory",
                                    n.allocatable
                                        .cpu_milli
                                        .map(orrery_core::quantity::format_cpu)
                                        .unwrap_or_default(),
                                    n.allocatable
                                        .mem_bytes
                                        .map(orrery_core::quantity::format_mem)
                                        .unwrap_or_default()
                                )),
                            ));
                    }
                    ObjectData::Service(s) => {
                        info = info
                            .child(kv("Type", div().child(s.type_.clone())))
                            .child(kv(
                                "Cluster IP",
                                mono_v(s.cluster_ip.clone().unwrap_or_default()),
                            ))
                            .child(kv("Ports", mono_v(s.ports.clone())));
                    }
                    ObjectData::Ingress(i) => {
                        info = info.child(kv("Hosts", mono_v(i.hosts.join(", "))));
                    }
                    ObjectData::Flux(f) => {
                        info = self.render_flux(info, o, f, now, cx);
                    }
                    ObjectData::Generic(g) => {
                        info = self.render_generic(info, o, g, now, cx);
                    }
                    ObjectData::Meta if o.key.kind == Kind::Secret => {
                        info = info.child(
                            div()
                                .text_size(px(12.))
                                .text_color(c(MUTED))
                                .child("Secret values are never shown."),
                        );
                    }
                    _ => {}
                }
                if !o.labels.is_empty() {
                    let mut labels = h_flex().flex_wrap().gap(px(6.));
                    for (k, v) in o.labels.iter().take(12) {
                        labels = labels.child(
                            pill(format!("{k}={v}"), c(MUTED), c(NEUTRAL_BG))
                                .font_family(MONO_FONT),
                        );
                    }
                    info = info.child(kv("Labels", labels));
                }
                if o.controller().is_some() {
                    info = info.child(kv("Owner", self.owner_link(o, cx)));
                }
                if let Some(managed) = self.flux_manager_link(o, cx) {
                    info = info.child(kv("Managed by", managed));
                }
                if !compact && let Some(causes) = self.render_causes(cx) {
                    col = col.child(causes);
                }
                col = col.child(info);
                if o.key.kind == Kind::Service
                    && let Some(ports) = crate::pages::forwards::ports_card(&self.state, o, cx)
                {
                    col = col.child(ports);
                }
                if !compact && let Some(usage) = self.render_usage(o, cx) {
                    col = col.child(usage);
                }
                if let ObjectData::Flux(f) = &o.data
                    && let Some(inv) = &f.inventory
                {
                    col = col.child(self.render_inventory(o, inv, cx));
                }
            }
        }
        col.child(self.render_events_card(&events, if compact { 3 } else { 8 }, now))
    }
}
