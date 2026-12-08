//! Object detail (matches `PodDetail.dc.html`): breadcrumb, header, and tabs
//! Summary, Logs (pods), Graph, Revisions (workloads), YAML (read-only),
//! Compare (with another cluster) and Events.

use std::cell::RefCell;
use std::sync::Arc;

use gpui_kit::component::input::{Editor, EditorState};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use orrery_core::object::{ContainerInfo, ContainerState, ObjectData};
use orrery_core::time::{ago, format_age_long, now_unix};
use orrery_core::view::{Tone, class_tone};
use orrery_core::{Kind, Object, ObjectKey};

mod yaml_edit;

use crate::nav::Page;
use crate::pages::compare::ComparePanel;
use crate::pages::graph::GraphPanel;
use crate::pages::logs::LogsPanel;
use crate::pages::revisions::RevisionsPanel;
use crate::pages::shell::ShellPanel;
use crate::rewatch::Rewatch;
use crate::state::{AppState, StoreTick};
use crate::theme::*;
use crate::throttle::{REBUILD_EVERY, Throttled};
use crate::widgets::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    Summary,
    Logs,
    Shell,
    Graph,
    Revisions,
    Yaml,
    Compare,
    Events,
}

enum YamlState {
    Idle,
    Loading,
    Loaded(serde_json::Value),
    Failed(String),
}

struct CausesData {
    graph: orrery_core::graph::Graph,
    causes: Vec<orrery_core::graph::Cause>,
    /// Latest warning event of each shown cause.
    warnings: Vec<Option<Arc<Object>>>,
}

/// Below this width the Logs tab leaves out the summary beside the logs.
const LOGS_SIDE_FROM: f32 = 900.;

pub struct DetailPage {
    key: ObjectKey,
    /// The pane it is in (by id): each pane remembers its own tab.
    pane: u64,
    /// The page's width, as last drawn.
    width: std::rc::Rc<std::cell::Cell<f32>>,
    state: Entity<AppState>,
    tab: Tab,
    logs: Option<Entity<LogsPanel>>,
    shell: Option<Entity<ShellPanel>>,
    graph: Option<Entity<GraphPanel>>,
    revisions: Option<Entity<RevisionsPanel>>,
    compare: Option<Entity<ComparePanel>>,
    yaml: YamlState,
    show_managed: bool,
    editor: Entity<EditorState>,
    /// The YAML being edited, while it is.
    edit: Option<yaml_edit::Editing>,
    _edit_task: Option<Task<()>>,
    /// Keyed by the cluster's served signature (discovery does not bump the
    /// store revision).
    causes: RefCell<Throttled<u64, Option<Arc<CausesData>>>>,
    rewatch: Rewatch,
    _subs: Vec<Subscription>,
    _fetch: Option<Task<()>>,
}

impl DetailPage {
    pub fn new(
        key: ObjectKey,
        pane: u64,
        state: Entity<AppState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("yaml")
                .line_number(true)
                .searchable(true)
        });
        let tick = state.read(cx).tick.clone();
        let subs = vec![
            cx.observe(&tick, |this: &mut Self, tick: Entity<StoreTick>, cx| {
                this.maybe_touch(tick.read(cx).ticks, cx);
                cx.notify();
            }),
            cx.observe(&state, |_, _, cx| cx.notify()),
        ];
        let is_pod = key.kind == Kind::Pod;
        let mut this = Self {
            key,
            pane,
            // Wide until measured: a full window shows the summary beside
            // the logs from the first frame.
            width: std::rc::Rc::new(std::cell::Cell::new(LOGS_SIDE_FROM)),
            state,
            tab: if is_pod { Tab::Logs } else { Tab::Summary },
            logs: None,
            shell: None,
            graph: None,
            revisions: None,
            compare: None,
            yaml: YamlState::Idle,
            show_managed: false,
            editor,
            edit: None,
            _edit_task: None,
            causes: RefCell::new(Throttled::new(REBUILD_EVERY)),
            rewatch: Rewatch::default(),
            _subs: subs,
            _fetch: None,
        };
        let ticks = this.state.read(cx).tick.read(cx).ticks;
        this.maybe_touch(ticks, cx);
        // Reopen on the tab the page was left on (Back / Forward).
        let remembered = this.state.read(cx).detail_memory(this.pane, &this.key).tab;
        match remembered {
            Some(tab) if tab != this.tab => this.set_tab(tab, window, cx),
            _ if is_pod => this.ensure_logs(window, cx),
            _ => {}
        }
        this
    }

    /// Declares the watches when due: kept alive every 30 s, and again as soon
    /// as the object, or what decides its kinds (the Flux objects below a Flux
    /// object, a pod's owners), load or change: the kinds its graph, causes
    /// card and inventory need depend on them.
    fn maybe_touch(&mut self, ticks: u64, cx: &App) {
        use std::hash::{Hash, Hasher};
        let store = &self.state.read(cx).store;
        let cluster = std::slice::from_ref(&self.key.cluster);
        let mut h = std::collections::hash_map::DefaultHasher::new();
        store
            .get(&self.key)
            .map(|o| o.resource_version.clone())
            .hash(&mut h);
        // A Flux object's kinds depend on the Flux objects nested below it, a
        // pod's on its owners (the Deployment's kind is known once its
        // ReplicaSet is loaded).
        let deciding: &[Kind] = match self.key.kind {
            Kind::Kustomization | Kind::HelmRelease => &[Kind::Kustomization, Kind::HelmRelease],
            Kind::Pod => &[Kind::ReplicaSet, Kind::Job],
            _ => &[],
        };
        for &k in deciding {
            store.fingerprint(cluster, k, false).hash(&mut h);
        }
        let fingerprint = h.finish();
        if self.rewatch.due(ticks, fingerprint) {
            self.touch(cx);
        }
    }

    fn touch(&self, cx: &App) {
        let s = self.state.read(cx);
        s.manager.watch(
            std::slice::from_ref(&self.key.cluster),
            &[self.key.kind, Kind::Event],
        );
        if self.key.kind == Kind::Pod {
            s.manager
                .watch(std::slice::from_ref(&self.key.cluster), &[Kind::Pod]);
        }
        // The Logs tab finds the pods through ReplicaSets and Jobs.
        if orrery_core::logs::has_pod_logs(self.key.kind) {
            s.manager.watch(
                std::slice::from_ref(&self.key.cluster),
                &[Kind::Pod, Kind::ReplicaSet, Kind::Job],
            );
        }
        // The Compare tab needs to know whether other clusters have it.
        if let Some(compare) = &self.compare {
            compare.read(cx).touch(cx);
        }
        // A Kustomization shows the status of everything it applied.
        if let Some(o) = s.store.get(&self.key)
            && let ObjectData::Flux(f) = &o.data
            && let Some(inv) = &f.inventory
        {
            let kinds = orrery_core::inventory::kinds(inv);
            if !kinds.is_empty() {
                s.manager
                    .watch(std::slice::from_ref(&self.key.cluster), &kinds);
            }
        }
        // The graph and the "why it is not ready" card follow everything below.
        if orrery_core::graph::has_graph(self.key.kind)
            && let Some(o) = s.store.get(&self.key)
        {
            let kinds = orrery_core::graph::watch_kinds(&s.store, &o);
            s.manager
                .watch(std::slice::from_ref(&self.key.cluster), &kinds);
        }
    }

    fn ensure_logs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.logs.is_none() {
            let state = self.state.clone();
            let key = self.key.clone();
            self.logs = Some(cx.new(|cx| LogsPanel::new(state, key, window, cx)));
        }
    }

    fn set_tab(&mut self, tab: Tab, window: &mut Window, cx: &mut Context<Self>) {
        self.tab = tab;
        self.state.read(cx).remember_tab(self.pane, &self.key, tab);
        match tab {
            Tab::Logs => self.ensure_logs(window, cx),
            Tab::Shell => {
                if self.shell.is_none() {
                    let (key, state) = (self.key.clone(), self.state.clone());
                    self.shell = Some(cx.new(|cx| ShellPanel::new(state, key, cx)));
                }
            }
            Tab::Graph => {
                if self.graph.is_none() {
                    let (key, state) = (self.key.clone(), self.state.clone());
                    let pane = self.pane;
                    self.graph = Some(cx.new(|cx| GraphPanel::new(key, pane, state, cx)));
                }
                self.touch(cx);
            }
            Tab::Revisions => {
                if self.revisions.is_none() {
                    let (key, state) = (self.key.clone(), self.state.clone());
                    self.revisions = Some(cx.new(|cx| RevisionsPanel::new(key, state, cx)));
                }
            }
            Tab::Compare => {
                if self.compare.is_none() {
                    let (key, state) = (self.key.clone(), self.state.clone());
                    self.compare = Some(cx.new(|cx| ComparePanel::new(key, state, cx)));
                }
            }
            Tab::Yaml if matches!(self.yaml, YamlState::Idle | YamlState::Failed(_)) => {
                self.fetch_yaml(window, cx)
            }
            _ => {}
        }
        cx.notify();
    }

    fn fetch_yaml(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.yaml = YamlState::Loading;
        let rx = self.state.read(cx).manager.fetch_object(&self.key);
        self._fetch = Some(cx.spawn_in(window, async move |this, cx| {
            let result = rx.await.unwrap_or_else(|_| Err("request cancelled".into()));
            let _ = this.update_in(cx, |p, window, cx| {
                p.yaml = match result {
                    Ok(v) => YamlState::Loaded(v),
                    Err(e) => YamlState::Failed(e),
                };
                p.sync_editor(window, cx);
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn sync_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The editor holds the user's edit meanwhile.
        if self.edit.is_some() {
            return;
        }
        if let YamlState::Loaded(v) = &self.yaml {
            let mut v = v.clone();
            if !self.show_managed {
                orrery_core::yaml::strip_managed_fields(&mut v);
            }
            let text = orrery_core::yaml::to_yaml(&v);
            self.editor
                .update(cx, |e, cx| e.set_value(text, window, cx));
        }
    }

    fn object(&self, cx: &App) -> Option<Arc<Object>> {
        self.state.read(cx).store.get(&self.key)
    }

    fn events(&self, cx: &App) -> Vec<Arc<Object>> {
        let store = self.state.read(cx).store.clone();
        let kind_name = self.key.kind.kind_name();
        let mut evs: Vec<Arc<Object>> = store
            .list(std::slice::from_ref(&self.key.cluster), Kind::Event)
            .into_iter()
            .filter(|o| {
                o.event().is_some_and(|e| {
                    e.involved_name == *self.key.name
                        && e.involved_kind == kind_name
                        && e.involved_namespace.as_deref() == self.key.namespace.as_deref()
                })
            })
            .collect();
        evs.sort_by_key(|o| std::cmp::Reverse(o.event().and_then(|e| e.last_seen).unwrap_or(0)));
        evs
    }

    fn header_status(&self, o: Option<&Arc<Object>>) -> Option<(String, Tone)> {
        let o = o?;
        let tone = class_tone(o.status_class());
        let text = match &o.data {
            ObjectData::Pod(p) if p.restarts > 0 => {
                format!("{} · {} restarts", o.status_text(), p.restarts)
            }
            ObjectData::Meta => return None,
            ObjectData::Generic(g) if g.status.is_none() => return None,
            _ => o.status_text(),
        };
        Some((text, tone))
    }
}

fn container_pill(cinfo: &ContainerInfo) -> Div {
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

fn kv(label: impl Into<SharedString>, value: impl IntoElement) -> Div {
    v_flex()
        .min_w_0()
        .child(caption(label))
        .child(div().mt(px(2.)).text_size(px(13.)).child(value))
}

fn mono_v(s: impl Into<SharedString>) -> Div {
    mono()
        .text_size(px(12.))
        .overflow_hidden()
        .text_ellipsis()
        .whitespace_nowrap()
        .child(s.into())
}

impl DetailPage {
    fn render_events_card(&self, events: &[Arc<Object>], limit: usize, now: i64) -> Div {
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
        let Some(owner) = o.controller().cloned() else {
            return div().text_color(c(MUTED)).child("–").into_any_element();
        };
        // A ReplicaSet owned by a Deployment: show the Deployment.
        let (kind, name) = {
            let store = self.state.read(cx).store.clone();
            let rs_key = ObjectKey::new(
                o.key.cluster.clone(),
                Kind::ReplicaSet,
                o.key.namespace.as_deref(),
                &owner.name,
            );
            match (
                owner.kind.as_str(),
                store.get(&rs_key).and_then(|rs| rs.controller().cloned()),
            ) {
                ("ReplicaSet", Some(dep)) if dep.kind == "Deployment" => {
                    (Kind::Deployment, dep.name)
                }
                ("ReplicaSet", None) => {
                    // Derive the Deployment name from the ReplicaSet's hash suffix.
                    let base = owner
                        .name
                        .rsplit_once('-')
                        .map(|(b, _)| b.to_string())
                        .unwrap_or(owner.name.clone());
                    (Kind::Deployment, base)
                }
                ("StatefulSet", _) => (Kind::StatefulSet, owner.name.clone()),
                ("DaemonSet", _) => (Kind::DaemonSet, owner.name.clone()),
                ("Job", _) => (Kind::Job, owner.name.clone()),
                ("ReplicaSet", Some(other)) => (Kind::ReplicaSet, other.name),
                _ => (Kind::ReplicaSet, owner.name.clone()),
            }
        };
        let key = ObjectKey::new(
            o.key.cluster.clone(),
            kind,
            o.key.namespace.as_deref(),
            &name,
        );
        div()
            .id("owner-link")
            .text_color(c(LINK))
            .cursor_pointer()
            .hover(|s| s.text_color(c(0xB2C8E3)))
            .child(format!("{} {}", kind.kind_name(), name))
            .on_click(cx.listener(move |this, e: &ClickEvent, _, cx| {
                let key = key.clone();
                let beside = e.modifiers().secondary(cx);
                this.state
                    .update(cx, |s, cx| s.open(Page::Detail(key), beside, cx));
            }))
            .into_any_element()
    }

    /// A link to another object's detail page.
    fn link(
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
    fn flux_manager_link(&self, o: &Object, cx: &mut Context<Self>) -> Option<AnyElement> {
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
    fn render_flux(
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
    fn render_causes(&self, cx: &mut Context<Self>) -> Option<Div> {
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
    fn render_inventory(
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
    fn render_summary_cards(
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

    fn render_events_tab(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let now = now_unix();
        let events = self.events(cx);
        let mut rows = v_flex()
            .border_1()
            .border_color(c(BORDER))
            .rounded(px(10.))
            .bg(c(TABLE))
            .child(
                h_flex()
                    .px(px(12.))
                    .py(px(9.))
                    .border_b_1()
                    .border_color(c(BORDER))
                    .text_size(px(11.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(c(LABEL))
                    .child(div().w(px(90.)).child("Type"))
                    .child(div().w(px(160.)).child("Reason"))
                    .child(div().w(px(90.)).child("Last seen"))
                    .child(div().w(px(60.)).child("Count"))
                    .child(div().flex_1().child("Message")),
            );
        if events.is_empty() {
            rows = rows.child(empty_state(
                "No events",
                "Kubernetes keeps events for about an hour.",
            ));
        }
        for e in &events {
            let Some(ev) = e.event() else { continue };
            rows = rows.child(
                h_flex()
                    .items_start()
                    .px(px(12.))
                    .py(px(9.))
                    .border_b_1()
                    .border_color(c(ROW_BORDER))
                    .text_size(px(13.))
                    .child(div().w(px(90.)).child(tone_pill(
                        if ev.warning { "Warning" } else { "Normal" },
                        if ev.warning {
                            Tone::Warning
                        } else {
                            Tone::Neutral
                        },
                    )))
                    .child(div().w(px(160.)).child(ev.reason.clone()))
                    .child(
                        div()
                            .w(px(90.))
                            .text_color(c(MUTED))
                            .child(ago(ev.last_seen, now)),
                    )
                    .child(
                        div()
                            .w(px(60.))
                            .text_color(c(MUTED))
                            .child(ev.count.to_string()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_color(c(TEXT_SOFT))
                            .child(ev.message.clone()),
                    ),
            );
        }
        v_flex()
            .id("events-scroll")
            .size_full()
            .overflow_y_scroll()
            .child(rows)
    }

    fn render_yaml_tab(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if self.edit.is_some() {
            return self.render_yaml_editing(cx);
        }
        let toolbar = h_flex()
            .gap(px(8.))
            .child(
                btn(
                    "yaml-managed",
                    if self.show_managed {
                        "Hide managedFields"
                    } else {
                        "Show managedFields"
                    },
                )
                .h(px(30.))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.show_managed = !this.show_managed;
                    this.sync_editor(window, cx);
                    cx.notify();
                })),
            )
            .child(
                btn("yaml-reload", "Reload")
                    .h(px(30.))
                    .on_click(cx.listener(|this, _, window, cx| this.fetch_yaml(window, cx))),
            )
            .child(div().flex_1())
            .when(matches!(self.yaml, YamlState::Loaded(_)), |d| {
                d.child(self.edit_button(cx))
            });
        let body: AnyElement = match &self.yaml {
            YamlState::Idle | YamlState::Loading => {
                empty_state("Loading YAML…", "Fetching the object from the API server.")
                    .into_any_element()
            }
            YamlState::Failed(e) => {
                empty_state("Could not load YAML", e.clone()).into_any_element()
            }
            YamlState::Loaded(_) => self.yaml_editor(true),
        };
        v_flex()
            .size_full()
            .gap(px(10.))
            .child(toolbar)
            .child(div().flex_1().min_h_0().child(body))
            .into_any_element()
    }

    fn yaml_editor(&self, readonly: bool) -> AnyElement {
        div()
            .size_full()
            .border_1()
            .border_color(c(if readonly { BORDER } else { ACCENT }))
            .rounded(px(10.))
            .overflow_hidden()
            .bg(c(CODE))
            .font_family(MONO_FONT)
            .child(
                Editor::new(&self.editor)
                    .readonly(readonly)
                    .bordered(false)
                    .h_full(),
            )
            .into_any_element()
    }

    /// The YAML tab while editing (see [`yaml_edit`]).
    fn render_yaml_editing(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let body = if self.edit_loading() {
            empty_state("Loading…", "Fetching the object as it is now.").into_any_element()
        } else if let Some(diff) = self.edit_diff(cx) {
            diff
        } else {
            let typing = self.edit.as_ref().is_some_and(|e| e.typing());
            self.yaml_editor(!typing)
        };
        v_flex()
            .size_full()
            .gap(px(10.))
            .child(self.edit_toolbar(cx))
            .when_some(self.edit_error(cx), |d, e| d.child(e))
            .child(div().flex_1().min_h_0().child(body))
            .into_any_element()
    }
}

impl Render for DetailPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let scale = window.scale_factor();
        let object = self.object(cx);
        let is_pod = self.key.kind == Kind::Pod;
        let event_count = self
            .events(cx)
            .iter()
            .filter(|e| e.event().is_some_and(|ev| ev.warning))
            .count();
        let status = self.header_status(object.as_ref());
        let kind = self.key.kind.page_kind();

        let mut tabs = h_flex()
            // A narrow page (a pane) puts the tabs on two rows.
            .flex_wrap()
            .gap_x(px(22.))
            .gap_y(px(4.))
            .border_b_1()
            .border_color(c(BORDER_SOFT));
        let mut tab_list = vec![(Tab::Summary, "Summary")];
        if is_pod || orrery_core::logs::has_pod_logs(self.key.kind) {
            tab_list.push((Tab::Logs, "Logs"));
        }
        if is_pod {
            tab_list.push((Tab::Shell, "Shell"));
        }
        if orrery_core::graph::has_graph(self.key.kind) {
            tab_list.push((Tab::Graph, "Graph"));
        }
        if orrery_core::rollout::has_revisions(self.key.kind) {
            tab_list.push((Tab::Revisions, "Revisions"));
        }
        tab_list.push((Tab::Yaml, "YAML"));
        // Compare is offered while another cluster is connected (and stays
        // while it is open, should that cluster drop).
        let can_compare = crate::pages::compare::comparable(self.key.kind)
            && !crate::pages::compare::other_clusters(self.state.read(cx), &self.key.cluster)
                .is_empty();
        if can_compare || self.tab == Tab::Compare {
            tab_list.push((Tab::Compare, "Compare"));
        }
        tab_list.push((Tab::Events, "Events"));
        for (tab, label) in tab_list {
            let on = self.tab == tab;
            tabs = tabs.child(
                h_flex()
                    .id(SharedString::from(format!("dtab-{label}")))
                    .gap(px(6.))
                    .py(px(10.))
                    .px(px(2.))
                    .mb(px(-1.))
                    .border_b_2()
                    .border_color(if on { c(ACCENT) } else { transparent_black() })
                    .text_size(px(13.))
                    .text_color(c(if on { TEXT } else { MUTED }))
                    .cursor_pointer()
                    .hover(|s| s.text_color(c(TEXT)))
                    .on_click(cx.listener(move |this, _, window, cx| this.set_tab(tab, window, cx)))
                    .child(label)
                    .when(tab == Tab::Events && event_count > 0, |d| {
                        d.child(div().text_color(c(WARNING)).child(event_count.to_string()))
                    }),
            );
        }

        let side_by_side =
            !self.state.read(cx).panes.is_split() || self.width.get() >= LOGS_SIDE_FROM;
        let body: AnyElement = match self.tab {
            Tab::Summary => v_flex()
                .id("summary-scroll")
                .size_full()
                .overflow_y_scroll()
                .child(div().max_w(px(760.)).child(self.render_summary_cards(
                    object.as_ref(),
                    false,
                    cx,
                )))
                .into_any_element(),
            Tab::Logs => h_flex()
                .size_full()
                .items_stretch()
                .gap(px(14.))
                // A narrow pane gives the logs all of it (a window is never
                // too narrow for the summary beside them).
                .when(side_by_side, |row| {
                    row.child(
                        div()
                            .id("logs-side")
                            .w(px(340.))
                            .flex_none()
                            .overflow_y_scroll()
                            .child(self.render_summary_cards(object.as_ref(), true, cx)),
                    )
                })
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .children(self.logs.clone()),
                )
                .into_any_element(),
            Tab::Shell => div()
                .size_full()
                .children(self.shell.clone())
                .into_any_element(),
            Tab::Graph => div()
                .size_full()
                .children(self.graph.clone())
                .into_any_element(),
            Tab::Revisions => div()
                .size_full()
                .children(self.revisions.clone())
                .into_any_element(),
            Tab::Compare => div()
                .size_full()
                .children(self.compare.clone())
                .into_any_element(),
            Tab::Yaml => self.render_yaml_tab(cx),
            Tab::Events => self.render_events_tab(cx).into_any_element(),
        };

        let cluster = self.key.cluster.clone();
        v_flex()
            .relative()
            .child(width_probe(self.width.clone(), cx.entity_id()))
            .size_full()
            .px(px(28.))
            .pt(px(22.))
            .pb(px(20.))
            .gap(px(14.))
            .child(
                h_flex()
                    .flex_wrap()
                    .gap(px(8.))
                    .text_size(px(12.5))
                    .text_color(c(LABEL))
                    .child(cluster_dot(&cluster, 8.))
                    .child(mono().child(cluster.to_string()))
                    .when_some(self.key.namespace.clone(), |d, ns| {
                        d.child("/").child(ns.to_string())
                    })
                    .child("/")
                    .child(
                        div()
                            .id("crumb-kind")
                            .text_color(c(LINK))
                            .cursor_pointer()
                            .child(kind.title())
                            .on_click(cx.listener(move |this, e: &ClickEvent, _, cx| {
                                let beside = e.modifiers().secondary(cx);
                                this.state
                                    .update(cx, |s, cx| s.open(Page::Resources(kind), beside, cx));
                            })),
                    ),
            )
            .child(
                h_flex()
                    .flex_wrap()
                    .justify_between()
                    .gap(px(12.))
                    .child(
                        h_flex()
                            .flex_wrap()
                            .gap(px(12.))
                            .min_w_0()
                            .when_some(
                                crate::assets::object_icon(self.key.kind).and_then(|icon| {
                                    crate::assets::icon_image(icon, 30., scale, cx)
                                }),
                                |d, (image, draw)| d.child(img(image).size(draw).flex_none()),
                            )
                            .child(
                                mono()
                                    .text_size(px(20.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(
                                        object
                                            .as_ref()
                                            .map(|o| o.display_name().to_string())
                                            .unwrap_or_else(|| self.key.name.to_string()),
                                    ),
                            )
                            .when_some(status, |d, (text, tone)| d.child(tone_pill(text, tone))),
                    )
                    .child(crate::actions::header_controls(
                        &self.state,
                        object.as_ref(),
                        &self.key.cluster,
                        cx,
                    )),
            )
            .child(tabs)
            .child(div().flex_1().min_h_0().child(body))
    }
}
