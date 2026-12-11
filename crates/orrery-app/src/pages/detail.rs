//! Object detail (matches `PodDetail.dc.html`): breadcrumb, header, and tabs
//! Summary, Logs (pods), Graph, Revisions (workloads), YAML (read-only),
//! Compare (with another cluster) and Events.

use std::cell::RefCell;
use std::sync::Arc;

use gpui_kit::component::diff::DiffMode;
use gpui_kit::component::input::{Editor, EditorState, InputEvent, LineDecorationCollection};
use gpui_kit::component::live_region::LiveRegion;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use orrery_core::object::ObjectData;
use orrery_core::time::{ago, now_unix};
use orrery_core::view::{Tone, class_tone};
use orrery_core::{Kind, Object, ObjectKey};

mod flux;
mod summary;
mod yaml_edit;

use crate::nav::Page;
use crate::pages::compare::ComparePanel;
use crate::pages::graph::GraphPanel;
use crate::pages::logs::LogsPanel;
use crate::pages::revisions::RevisionsPanel;
use crate::pages::shell::ShellPanel;
use crate::pages::yaml_editor::{
    configure_yaml_editor, create_error_decorations, set_value_preserving_selections,
};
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
    error_decorations: LineDecorationCollection,
    diff_mode: DiffMode,
    /// The YAML being edited, while it is.
    edit: Option<yaml_edit::Editing>,
    /// Last save outcome, announced once on return to the read-only YAML tab.
    yaml_saved_notice: Option<String>,
    _edit_task: Option<Task<()>>,
    _syntax_task: Option<Task<()>>,
    /// Keyed by the cluster's served signature (discovery does not bump the
    /// store revision).
    causes: RefCell<Throttled<u64, Option<Arc<CausesData>>>>,
    /// Cached sorted events for this object, keyed by the Event bucket fingerprint.
    events_cache: Option<(u64, Vec<Arc<Object>>)>,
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
        let editor = cx.new(|cx| configure_yaml_editor(EditorState::new(window, cx)));
        let error_decorations = create_error_decorations(&editor, cx);
        let tick = state.read(cx).tick.clone();
        let subs = vec![
            cx.observe(&tick, |this: &mut Self, tick: Entity<StoreTick>, cx| {
                this.maybe_touch(tick.read(cx).ticks, cx);
                cx.notify();
            }),
            cx.observe(&state, |_, _, cx| cx.notify()),
            cx.subscribe(&editor, |this: &mut Self, _, ev: &InputEvent, cx| {
                if matches!(ev, InputEvent::Change)
                    && this.edit.as_ref().is_some_and(yaml_edit::Editing::typing)
                {
                    this.schedule_yaml_syntax_check(cx);
                }
            }),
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
            error_decorations,
            diff_mode: DiffMode::Unified,
            edit: None,
            yaml_saved_notice: None,
            _edit_task: None,
            _syntax_task: None,
            causes: RefCell::new(Throttled::new(REBUILD_EVERY)),
            events_cache: None,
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
        // The Compare tab needs to know whether other clusters have it, only
        // while it is the active tab.
        if self.tab == Tab::Compare
            && let Some(compare) = &self.compare
        {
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
        let prev = self.tab;
        self.tab = tab;
        self.state.read(cx).remember_tab(self.pane, &self.key, tab);
        if prev != tab {
            match prev {
                Tab::Logs => {
                    if let Some(logs) = &self.logs {
                        logs.update(cx, |p, cx| p.set_active(false, cx));
                    }
                }
                Tab::Graph => {
                    if let Some(graph) = &self.graph {
                        graph.update(cx, |p, cx| p.set_active(false, cx));
                    }
                }
                Tab::Revisions => {
                    if let Some(revisions) = &self.revisions {
                        revisions.update(cx, |p, cx| p.set_active(false, cx));
                    }
                }
                Tab::Compare => {
                    if let Some(compare) = &self.compare {
                        compare.update(cx, |p, cx| p.set_active(false, cx));
                    }
                }
                Tab::Yaml => {
                    self.yaml_saved_notice = None;
                }
                _ => {}
            }
        }
        match tab {
            Tab::Logs => {
                self.ensure_logs(window, cx);
                if let Some(logs) = &self.logs {
                    logs.update(cx, |p, cx| p.set_active(true, cx));
                }
            }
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
                } else if let Some(graph) = &self.graph {
                    graph.update(cx, |p, cx| p.set_active(true, cx));
                }
                self.touch(cx);
            }
            Tab::Revisions => {
                if self.revisions.is_none() {
                    let (key, state) = (self.key.clone(), self.state.clone());
                    self.revisions = Some(cx.new(|cx| RevisionsPanel::new(key, state, cx)));
                } else if let Some(revisions) = &self.revisions {
                    revisions.update(cx, |p, cx| p.set_active(true, cx));
                }
            }
            Tab::Compare => {
                if self.compare.is_none() {
                    let (key, state) = (self.key.clone(), self.state.clone());
                    self.compare = Some(cx.new(|cx| ComparePanel::new(key, state, cx)));
                } else if let Some(compare) = &self.compare {
                    compare.update(cx, |p, cx| p.set_active(true, cx));
                    compare.read(cx).touch(cx);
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

    fn rendered_yaml(&self) -> Option<String> {
        let YamlState::Loaded(v) = &self.yaml else {
            return None;
        };
        let mut v = v.clone();
        if !self.show_managed {
            orrery_core::yaml::strip_managed_fields(&mut v);
        }
        Some(orrery_core::yaml::to_yaml(&v))
    }

    fn sync_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The editor holds the user's edit meanwhile.
        if self.edit.is_some() {
            return;
        }
        if let Some(text) = self.rendered_yaml() {
            set_value_preserving_selections(&self.editor, text, window, cx);
        }
    }

    fn object(&self, cx: &App) -> Option<Arc<Object>> {
        self.state.read(cx).store.get(&self.key)
    }

    fn cached_events(&mut self, cx: &App) -> Vec<Arc<Object>> {
        let store = &self.state.read(cx).store;
        let cluster = std::slice::from_ref(&self.key.cluster);
        let fp = store.fingerprint(cluster, Kind::Event, false);
        if let Some((cached_fp, evs)) = &self.events_cache
            && *cached_fp == fp
        {
            return evs.clone();
        }
        let kind_name = self.key.kind.kind_name();
        let mut evs = Vec::new();
        store.for_each(cluster, Kind::Event, |o| {
            if o.event().is_some_and(|e| {
                e.involved_name == *self.key.name
                    && e.involved_kind == kind_name
                    && e.involved_namespace.as_deref() == self.key.namespace.as_deref()
            }) {
                evs.push(o.clone());
            }
        });
        evs.sort_by_key(|o| std::cmp::Reverse(o.event().and_then(|e| e.last_seen).unwrap_or(0)));
        self.events_cache = Some((fp, evs.clone()));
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

impl DetailPage {
    fn events_csv(&mut self, cx: &App) -> (String, usize) {
        let events = self.cached_events(cx);
        let rows: Vec<Vec<String>> = events
            .iter()
            .filter_map(|e| e.event())
            .map(|ev| {
                vec![
                    if ev.warning { "Warning" } else { "Normal" }.into(),
                    ev.reason.clone(),
                    ev.last_seen
                        .map(orrery_core::time::format_rfc3339)
                        .unwrap_or_default(),
                    ev.count.to_string(),
                    ev.message.clone(),
                ]
            })
            .collect();
        let count = rows.len();
        let csv = orrery_core::export::to_csv(
            &["Type", "Reason", "Last seen", "Count", "Message"],
            &rows,
        );
        (csv, count)
    }

    fn render_events_tab(&self, events: &[Arc<Object>], cx: &mut Context<Self>) -> Div {
        let now = now_unix();
        let toolbar = h_flex()
            .gap(px(8.))
            .child(div().flex_1())
            .child(
                btn("events-copy-csv", "Copy CSV")
                    .h(px(30.))
                    .on_click(cx.listener(|this, _, window, cx| {
                        let (csv, count) = this.events_csv(cx);
                        let label = format!(
                            "{} {} as CSV",
                            crate::pages::hub::fmt_count(count),
                            if count == 1 { "event" } else { "events" }
                        );
                        crate::export::copy_text(csv, label, window, cx);
                    })),
            )
            .child(
                btn("events-export-csv", "Export CSV")
                    .h(px(30.))
                    .on_click(cx.listener(|this, _, window, cx| {
                        let (csv, count) = this.events_csv(cx);
                        let name = format!(
                            "{}-events.csv",
                            orrery_core::export::sanitize_filename(&this.key.name)
                        );
                        let label = format!(
                            "{} {}",
                            crate::pages::hub::fmt_count(count),
                            if count == 1 { "event" } else { "events" }
                        );
                        crate::export::save_text(name, label, csv, window, cx);
                    })),
            );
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
        for e in events {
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
        v_flex().size_full().gap(px(10.)).child(toolbar).child(
            v_flex()
                .id("events-scroll")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .child(rows),
        )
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
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.yaml_saved_notice = None;
                        this.fetch_yaml(window, cx);
                    })),
            )
            .when(matches!(self.yaml, YamlState::Loaded(_)), |d| {
                d.child(btn("yaml-copy", "Copy").h(px(30.)).on_click(cx.listener(
                    |this, _, window, cx| {
                        if let Some(text) = this.rendered_yaml() {
                            crate::export::copy_text(text, "YAML", window, cx);
                        }
                    },
                )))
                .child(
                    btn("yaml-export", "Export")
                        .h(px(30.))
                        .on_click(cx.listener(|this, _, window, cx| {
                            if let Some(text) = this.rendered_yaml() {
                                let name = format!(
                                    "{}.yaml",
                                    orrery_core::export::sanitize_filename(&this.key.name)
                                );
                                crate::export::save_text(name, "YAML".into(), text, window, cx);
                            }
                        })),
                )
            })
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
        let yaml_error = match &self.yaml {
            YamlState::Failed(e) => Some(format!("Could not load YAML: {e}")),
            _ => None,
        };
        v_flex()
            .relative()
            .size_full()
            .gap(px(10.))
            .child(toolbar)
            .when_some(self.yaml_saved_notice.clone(), |d, notice| {
                d.child(
                    LiveRegion::new(("yaml-saved-status", self.pane), notice)
                        .absolute()
                        .size_0()
                        .overflow_hidden(),
                )
            })
            .when_some(yaml_error, |d, err| {
                d.child(
                    LiveRegion::new(("yaml-load-error", self.pane), err)
                        .assertive()
                        .absolute()
                        .size_0()
                        .overflow_hidden(),
                )
            })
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
        let events = self.cached_events(cx);
        let event_count = events
            .iter()
            .filter(|e| e.event().is_some_and(|ev| ev.warning))
            .count();
        let status = self.header_status(object.as_ref());
        let kind = self.key.kind.page_kind();

        let mut tabs = h_flex()
            .id(("detail-tabs", self.pane))
            .role(Role::TabList)
            .aria_label("Object detail tabs")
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
            let tab_label: SharedString = if tab == Tab::Events && event_count > 0 {
                format!(
                    "{label}, {event_count} warning{}",
                    if event_count == 1 { "" } else { "s" }
                )
                .into()
            } else {
                label.into()
            };
            tabs = tabs.child(
                h_flex()
                    .id(SharedString::from(format!("dtab-{label}")))
                    .role(Role::Tab)
                    .aria_label(tab_label)
                    .aria_selected(on)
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
                    &events,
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
                            .child(self.render_summary_cards(object.as_ref(), &events, true, cx)),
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
            Tab::Events => self.render_events_tab(&events, cx).into_any_element(),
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
                        let ns_key = ObjectKey::new(cluster.clone(), Kind::Namespace, None, &ns);
                        d.child("/").child(
                            div()
                                .id("crumb-namespace")
                                .role(Role::Link)
                                .aria_label(format!("Namespace {ns}"))
                                .text_color(c(LINK))
                                .cursor_pointer()
                                .hover(|s| s.text_color(c(LINK_HOVER)))
                                .child(ns.to_string())
                                .on_click(cx.listener(move |this, e: &ClickEvent, _, cx| {
                                    let beside = e.modifiers().secondary(cx);
                                    let key = ns_key.clone();
                                    this.state
                                        .update(cx, |s, cx| s.open(Page::Detail(key), beside, cx));
                                })),
                        )
                    })
                    .child("/")
                    .child(
                        div()
                            .id("crumb-kind")
                            .role(Role::Link)
                            .aria_label(kind.title())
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
