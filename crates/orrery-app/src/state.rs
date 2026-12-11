//! Application state shared by all views: cluster list, cluster selection and
//! navigation. Views hold an `Entity<AppState>` and observe it.
//!
//! The bridge (`AppState::start_bridge`) moves updates from the tokio side to the
//! UI: it awaits the manager's runtime-agnostic watch channels on the GPUI
//! executor, so the UI thread never waits on network I/O.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::*;
use orrery_core::object::ObjectData;
use orrery_core::{ClusterId, ClusterInfo, Kind, ObjectKey, Store};
use orrery_kube::ClusterManager;

use crate::layout::{Layout, SavedPane, SavedWindow};
use crate::nav::{History, Page, Panes};
use crate::pages::detail::Tab;
use crate::pages::graph::GraphView;

/// Objects whose detail view state is remembered (the oldest half is dropped
/// beyond this).
const MEMORY_LIMIT: usize = 200;

/// How a resource table was left, restored when navigating back to it:
/// namespace filter, search text, status tab, sort order, and pinned rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableMemory {
    pub namespace: Option<String>,
    pub filter: String,
    pub tab: orrery_core::view::StatusTab,
    pub sort: Vec<(orrery_core::view::ColumnId, bool)>,
    pub pin_problems: bool,
    pub pinned: Vec<ObjectKey>,
}

impl Default for TableMemory {
    fn default() -> Self {
        Self {
            namespace: None,
            filter: String::new(),
            tab: orrery_core::view::StatusTab::All,
            sort: Vec::new(),
            pin_problems: false,
            pinned: Vec::new(),
        }
    }
}

/// How a detail page was left, restored when it opens again (Back, Forward or
/// another visit): the tab and the graph's pan, zoom and expanded groups.
#[derive(Clone, Default)]
pub struct DetailMemory {
    pub tab: Option<Tab>,
    pub graph: Option<GraphView>,
    /// Last-touched order, for trimming.
    used: u64,
}

/// `DetailMemory` per pane and object, keeping at most `limit`: adding one more drops
/// the least recently changed half.
struct Memories {
    limit: usize,
    clock: u64,
    map: HashMap<(u64, ObjectKey), DetailMemory>,
}

impl Memories {
    fn new(limit: usize) -> Self {
        assert!(limit > 0, "a memory that keeps nothing");
        Self {
            limit,
            clock: 0,
            map: HashMap::new(),
        }
    }

    /// How pane `pane` left `key`; in a pane that has not shown it, how it
    /// was last left in any (a split shows the page as it was).
    fn get(&self, pane: u64, key: &ObjectKey) -> DetailMemory {
        self.map
            .get(&(pane, key.clone()))
            .or_else(|| {
                self.map
                    .iter()
                    .filter(|((_, k), _)| k == key)
                    .max_by_key(|(_, m)| m.used)
                    .map(|(_, m)| m)
            })
            .cloned()
            .unwrap_or_default()
    }

    fn update(&mut self, pane: u64, key: &ObjectKey, f: impl FnOnce(&mut DetailMemory)) {
        self.clock += 1;
        let key = (pane, key.clone());
        if !self.map.contains_key(&key) && self.map.len() >= self.limit {
            let mut used: Vec<u64> = self.map.values().map(|m| m.used).collect();
            used.sort_unstable();
            // `limit > 0`, so the map is not empty here.
            // Keep the newer half: values above the median.
            let cutoff = used[(used.len() - 1) / 2];
            self.map.retain(|_, m| m.used > cutoff);
        }
        let m = self.map.entry(key).or_default();
        m.used = self.clock;
        f(m);
    }
}

/// Notified when only the active pane changed: what shows it (the sidebar,
/// the root view) draws again, while the pages, which do not care, are left.
pub struct PaneTick;

/// Ticks whenever the store changes (coalesced to one per frame) or every few
/// seconds. Pages observe it and rebuild only when their fingerprint changed.
pub struct StoreTick {
    pub rev: u64,
    pub ticks: u64,
}

pub struct AppState {
    pub manager: Arc<ClusterManager>,
    pub store: Arc<Store>,
    pub tick: Entity<StoreTick>,
    pub pane_tick: Entity<PaneTick>,
    pub clusters: Vec<ClusterInfo>,
    /// Clusters each pane's views are scoped to (the cluster switcher
    /// selection), by pane id.
    scopes: HashMap<u64, BTreeSet<ClusterId>>,
    /// The views side by side, each with its own history.
    pub panes: Panes,
    /// Persisted first-pane split share (0.2..=0.8).
    pub split_ratio: f32,
    /// Last observed window bounds, persisted in `layout.json`.
    pub window_bounds: Option<SavedWindow>,
    /// Kubeconfig files the contexts came from.
    pub sources: Vec<String>,
    /// Failing Flux objects per kind in the selected clusters.
    pub flux_failing: HashMap<Kind, usize>,
    /// Namespace filter for a pane's list of a kind (Health drill-down),
    /// taken by that list whether it opens now or is already showing.
    pub pending_namespace: Option<(u64, Kind, String)>,
    /// Startup timestamp for measuring time-to-first-list.
    pub started: std::time::Instant,
    /// Detail view state per object; a `RefCell` so views can record it while
    /// rendering (it never triggers a re-render).
    memory: RefCell<Memories>,
    /// Resource table state per `(pane, kind)`, restored on Back / revisit.
    table_memory: RefCell<HashMap<(u64, Kind), TableMemory>>,
    /// The Apply YAML page's text and settings, kept while it is not shown.
    pub apply_draft: RefCell<crate::pages::apply::ApplyDraft>,
    first_frame: bool,
    all_settled: bool,
    _tasks: Vec<Task<()>>,
}

impl AppState {
    pub fn new(manager: Arc<ClusterManager>, cx: &mut Context<Self>) -> Self {
        let clusters = manager.clusters();
        let selected: BTreeSet<ClusterId> = clusters.iter().map(|c| c.id.clone()).collect();
        let panes = Panes::new(Page::Clusters);
        let scopes = HashMap::from([(panes.id(0).unwrap_or_default(), selected)]);
        let store = manager.store();
        let tick = cx.new(|_| StoreTick { rev: 0, ticks: 0 });
        let pane_tick = cx.new(|_| PaneTick);
        let mut this = Self {
            sources: manager.sources(),
            manager,
            store,
            tick,
            pane_tick,
            clusters,
            scopes,
            panes,
            split_ratio: 0.5,
            window_bounds: None,
            flux_failing: HashMap::new(),
            pending_namespace: None,
            started: crate::START
                .get()
                .copied()
                .unwrap_or_else(std::time::Instant::now),
            memory: RefCell::new(Memories::new(MEMORY_LIMIT)),
            table_memory: RefCell::new(HashMap::new()),
            apply_draft: Default::default(),
            first_frame: false,
            all_settled: false,
            _tasks: Vec::new(),
        };
        this.start_bridge(cx);
        this
    }

    fn start_bridge(&mut self, cx: &mut Context<Self>) {
        // Cluster info changes.
        let mut info_rx = self.manager.subscribe_clusters();
        let info_task = cx.spawn(async move |this, cx| {
            // Refresh once right away: anything that changed between the initial
            // read in `new` and this subscription would otherwise be missed.
            loop {
                let ok = this.update(cx, |s, cx| {
                    let prev_ids: BTreeSet<ClusterId> =
                        s.clusters.iter().map(|c| c.id.clone()).collect();
                    s.clusters = s.manager.clusters();
                    s.sources = s.manager.sources();
                    let new_ids: BTreeSet<ClusterId> =
                        s.clusters.iter().map(|c| c.id.clone()).collect();
                    let added: Vec<ClusterId> = new_ids.difference(&prev_ids).cloned().collect();
                    if !added.is_empty() {
                        for scope in s.scopes.values_mut() {
                            if prev_ids.is_subset(scope) {
                                scope.extend(added.iter().cloned());
                            }
                        }
                    }
                    if !s.all_settled && s.clusters.iter().all(|c| c.state != orrery_core::SessionState::Connecting) {
                        s.all_settled = true;
                        tracing::info!(target: "orrery::perf", ms = s.started.elapsed().as_millis() as u64, "all clusters connected or failed");
                    }
                    // Newly flux-enabled clusters: keep the GitOps alert fresh.
                    s.refresh_flux(cx);
                    cx.notify();
                });
                if ok.is_err() || info_rx.changed().await.is_err() {
                    break;
                }
            }
        });

        // Store changes, coalesced to at most one UI update per ~16 ms.
        let mut store_rx = self.store.subscribe();
        let tick = self.tick.downgrade();
        let store_task = cx.spawn(async move |this, cx| {
            while store_rx.changed().await.is_ok() {
                cx.background_executor()
                    .timer(Duration::from_millis(16))
                    .await;
                let rev = *store_rx.borrow_and_update();
                if tick
                    .update(cx, |t, cx| {
                        t.rev = rev;
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
                let _ = this.update(cx, |s, cx| s.refresh_flux(cx));
            }
        });

        // Periodic tick: refreshes ages and keeps visible watches alive.
        let tick = self.tick.downgrade();
        let clock = cx.spawn(async move |_, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(5)).await;
                if tick
                    .update(cx, |t, cx| {
                        t.ticks += 1;
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        self._tasks = vec![info_task, store_task, clock];
    }

    fn refresh_flux(&mut self, cx: &mut Context<Self>) {
        let scope = self.scope();
        let mut failing = HashMap::new();
        for kind in Kind::FLUX {
            let n = self
                .store
                .list(&scope, kind)
                .iter()
                .filter(|o| matches!(&o.data, ObjectData::Flux(f) if f.ready == Some(false) && !f.suspended))
                .count();
            if n > 0 {
                failing.insert(kind, n);
            }
        }
        if failing != self.flux_failing {
            self.flux_failing = failing;
            cx.notify();
        }
        // Flux is cheap to watch and drives the sidebar alert.
        let flux_clusters: Vec<ClusterId> = self
            .clusters
            .iter()
            .filter(|c| c.flux && self.selected().contains(&c.id))
            .map(|c| c.id.clone())
            .collect();
        if !flux_clusters.is_empty() {
            self.manager
                .watch(&flux_clusters, &[Kind::HelmRelease, Kind::Kustomization]);
        }
    }

    /// Allows changes to a production cluster (kept by the manager, which
    /// enforces it); views redraw their badges and buttons.
    pub fn allow_changes(&mut self, cluster: &ClusterId, cx: &mut Context<Self>) {
        self.manager.allow_changes(cluster);
        cx.notify();
    }

    pub fn lock(&mut self, cluster: &ClusterId, cx: &mut Context<Self>) {
        self.manager.lock(cluster);
        cx.notify();
    }

    pub fn note_first_frame(&mut self) {
        if !self.first_frame {
            self.first_frame = true;
            tracing::info!(
                target: "orrery::perf",
                ms = self.started.elapsed().as_millis() as u64,
                clusters = self.clusters.len(),
                "first frame with cluster list"
            );
        }
    }

    /// The active pane's page.
    pub fn page(&self) -> &Page {
        self.panes.history().current()
    }

    /// The active pane's history.
    pub fn history(&self) -> &History {
        self.panes.history()
    }

    /// How the detail page of `key` was left in pane `pane` (by id; default
    /// when never opened).
    pub fn detail_memory(&self, pane: u64, key: &ObjectKey) -> DetailMemory {
        self.memory.borrow().get(pane, key)
    }

    pub fn remember_tab(&self, pane: u64, key: &ObjectKey, tab: Tab) {
        self.remember(pane, key, |m| m.tab = Some(tab));
    }

    pub fn remember_graph(&self, pane: u64, key: &ObjectKey, view: GraphView) {
        self.remember(pane, key, |m| {
            if m.graph.as_ref() != Some(&view) {
                m.graph = Some(view);
            }
        });
    }

    fn remember(&self, pane: u64, key: &ObjectKey, f: impl FnOnce(&mut DetailMemory)) {
        self.memory.borrow_mut().update(pane, key, f);
    }

    /// How pane `pane`'s resource table for `kind` was last left.
    pub fn table_memory(&self, pane: u64, kind: Kind) -> TableMemory {
        let map = self.table_memory.borrow();
        map.get(&(pane, kind))
            .or_else(|| map.iter().find(|((_, k), _)| *k == kind).map(|(_, m)| m))
            .cloned()
            .unwrap_or_default()
    }

    pub fn remember_table(&self, pane: u64, kind: Kind, mem: TableMemory) {
        self.table_memory.borrow_mut().insert((pane, kind), mem);
    }

    /// The active pane's id.
    pub fn active_pane_id(&self) -> u64 {
        self.panes.id(self.panes.active()).unwrap_or_default()
    }

    /// Shows `page` in the active pane.
    pub fn navigate(&mut self, page: Page, cx: &mut Context<Self>) {
        self.panes.history_mut().push(page);
        cx.notify();
    }

    pub fn back(&mut self, cx: &mut Context<Self>) {
        if self.panes.history_mut().back() {
            cx.notify();
        }
    }

    pub fn forward(&mut self, cx: &mut Context<Self>) {
        if self.panes.history_mut().forward() {
            cx.notify();
        }
    }

    /// Shows `page` in the other pane, opening one when the view is not
    /// split.
    pub fn navigate_beside(&mut self, page: Page, cx: &mut Context<Self>) {
        let scope = self.selected().clone();
        let split = !self.panes.is_split();
        self.panes.open_beside(page);
        if split {
            self.scopes.insert(self.active_pane_id(), scope);
        }
        self.refresh_flux(cx);
        cx.notify();
    }

    /// The panes as they are saved for the next start.
    pub fn layout(&self) -> Layout {
        let all: BTreeSet<ClusterId> = self.clusters.iter().map(|c| c.id.clone()).collect();
        let panes = (0..self.panes.len())
            .filter_map(|i| {
                let id = self.panes.id(i)?;
                let scope = self.selected_in(id);
                Some(SavedPane {
                    page: self.panes.page(i)?.clone(),
                    scope: (*scope != all).then(|| scope.iter().cloned().collect()),
                })
            })
            .collect();
        Layout {
            panes,
            active: self.panes.active(),
            split_ratio: self.panes.is_split().then_some(self.split_ratio),
            window: self.window_bounds,
        }
    }

    /// Updates the saved split ratio and triggers layout persistence without
    /// refreshing pages.
    pub fn set_split_ratio(&mut self, ratio: f32, cx: &mut Context<Self>) {
        let clamped = crate::nav::pane_share(ratio, self.split_ratio);
        if (self.split_ratio - clamped).abs() > 1e-4 {
            self.split_ratio = clamped;
            self.pane_tick.update(cx, |_, cx| cx.notify());
        }
    }

    /// Updates the saved window geometry and triggers layout persistence
    /// without refreshing pages.
    pub fn set_window_bounds(&mut self, bounds: SavedWindow, cx: &mut Context<Self>) {
        if self.window_bounds != Some(bounds) {
            self.window_bounds = Some(bounds);
            self.pane_tick.update(cx, |_, cx| cx.notify());
        }
    }

    /// Shows the panes saved at the last run. Contexts that are gone are
    /// left out of each scope, and an object on one is the cluster hub.
    pub fn restore_layout(&mut self, layout: Layout, cx: &mut Context<Self>) {
        let all: BTreeSet<ClusterId> = self.clusters.iter().map(|c| c.id.clone()).collect();
        let pages = layout
            .panes
            .iter()
            .map(|p| match &p.page {
                Page::Detail(k) if !all.contains(&k.cluster) => Page::Clusters,
                page => page.clone(),
            })
            .collect();
        let Some(panes) = Panes::restore(pages, layout.active) else {
            return;
        };
        self.scopes = layout
            .panes
            .into_iter()
            .enumerate()
            .filter_map(|(i, p)| {
                // Contexts not loaded now stay in: harmless while missing,
                // and back in the scope once their kubeconfig is.
                let scope = match p.scope {
                    Some(ids) => ids.into_iter().collect(),
                    None => all.clone(),
                };
                Some((panes.id(i)?, scope))
            })
            .collect();
        self.panes = panes;
        if let Some(ratio) = layout.split_ratio {
            self.split_ratio = crate::nav::pane_share(ratio, 0.5);
        }
        if layout.window.is_some() {
            self.window_bounds = layout.window;
        }
        self.refresh_flux(cx);
        cx.notify();
    }

    /// Shows `page` in the active pane, or beside it when `beside` (a
    /// Ctrl/⌘+click).
    pub fn open(&mut self, page: Page, beside: bool, cx: &mut Context<Self>) {
        if beside {
            self.navigate_beside(page, cx);
        } else {
            self.navigate(page, cx);
        }
    }

    /// Splits the view: the active page again beside it; whether it did.
    /// Only an explicit close closes a pane (a shell in it would end).
    pub fn split(&mut self, cx: &mut Context<Self>) -> bool {
        let scope = self.selected().clone();
        let split = self.panes.split(self.page().clone());
        if split {
            // The new pane starts with the same clusters.
            self.scopes.insert(self.active_pane_id(), scope);
            cx.notify();
        }
        split
    }

    pub fn close_pane(&mut self, i: usize, cx: &mut Context<Self>) {
        let id = self.panes.id(i);
        if self.panes.close(i) {
            if let Some(id) = id {
                self.scopes.remove(&id);
                self.table_memory.borrow_mut().retain(|(p, _), _| *p != id);
            }
            self.refresh_flux(cx);
            cx.notify();
        }
    }

    /// Makes pane `i` the one the sidebar, palette and back/forward act on.
    pub fn activate_pane(&mut self, i: usize, cx: &mut Context<Self>) {
        if self.panes.activate(i) {
            // The sidebar's Flux alert is for the active pane's clusters
            // (it notifies the pages only when that changed).
            self.refresh_flux(cx);
            self.pane_tick.update(cx, |_, cx| cx.notify());
        }
    }

    /// The active pane's cluster selection.
    pub fn selected(&self) -> &BTreeSet<ClusterId> {
        self.selected_in(self.active_pane_id())
    }

    /// Pane `pane`'s cluster selection (every cluster for a pane it does not
    /// know, which does not happen once the pane is open).
    pub fn selected_in(&self, pane: u64) -> &BTreeSet<ClusterId> {
        static NONE: BTreeSet<ClusterId> = BTreeSet::new();
        self.scopes
            .get(&pane)
            .or_else(|| self.scopes.values().next())
            .unwrap_or(&NONE)
    }

    fn selected_mut(&mut self) -> &mut BTreeSet<ClusterId> {
        let pane = self.active_pane_id();
        let all = self.clusters.iter().map(|c| c.id.clone()).collect();
        self.scopes.entry(pane).or_insert(all)
    }

    /// Pane `pane`'s selection while it is open; `None` once it is closed
    /// (a menu of its may still be up).
    fn selected_mut_in(&mut self, pane: u64) -> Option<&mut BTreeSet<ClusterId>> {
        if pane == self.active_pane_id() {
            return Some(self.selected_mut());
        }
        let open = (0..self.panes.len()).any(|i| self.panes.id(i) == Some(pane));
        if !open {
            return None;
        }
        let all = self.clusters.iter().map(|c| c.id.clone()).collect();
        Some(self.scopes.entry(pane).or_insert(all))
    }

    /// The active pane's selected clusters, in display order (as listed in
    /// the kubeconfig).
    pub fn scope(&self) -> Vec<ClusterId> {
        self.scope_in(self.active_pane_id())
    }

    /// Pane `pane`'s selected clusters, in display order.
    pub fn scope_in(&self, pane: u64) -> Vec<ClusterId> {
        let selected = self.selected_in(pane);
        self.clusters
            .iter()
            .filter(|c| selected.contains(&c.id))
            .map(|c| c.id.clone())
            .collect()
    }

    /// Pane `pane`'s selected clusters that can be read right now.
    pub fn usable_scope_in(&self, pane: u64) -> Vec<ClusterId> {
        let selected = self.selected_in(pane);
        self.clusters
            .iter()
            .filter(|c| selected.contains(&c.id) && c.state.is_usable())
            .map(|c| c.id.clone())
            .collect()
    }

    pub fn info(&self, id: &ClusterId) -> Option<&ClusterInfo> {
        self.clusters.iter().find(|c| &c.id == id)
    }

    /// Adds or removes a cluster from the active pane's selection.
    pub fn toggle_cluster(&mut self, id: &ClusterId, cx: &mut Context<Self>) {
        self.toggle_cluster_in(self.active_pane_id(), id, cx);
    }

    /// Adds or removes a cluster from pane `pane`'s selection (from a menu
    /// drawn outside the pane, which does not make it the active one).
    pub fn toggle_cluster_in(&mut self, pane: u64, id: &ClusterId, cx: &mut Context<Self>) {
        let Some(selected) = self.selected_mut_in(pane) else {
            return;
        };
        if !selected.remove(id) {
            selected.insert(id.clone());
        }
        self.refresh_flux(cx);
        cx.notify();
    }

    /// Adds a cluster to the active pane's selection (opening one of its
    /// objects from elsewhere).
    pub fn include_cluster(&mut self, id: &ClusterId, cx: &mut Context<Self>) {
        if self.selected_mut().insert(id.clone()) {
            self.refresh_flux(cx);
            cx.notify();
        }
    }

    /// Scopes the active pane to exactly one cluster.
    pub fn select_only(&mut self, id: &ClusterId, cx: &mut Context<Self>) {
        let selected = self.selected_mut();
        selected.clear();
        selected.insert(id.clone());
        self.refresh_flux(cx);
        cx.notify();
    }

    /// Scopes the active pane to every cluster.
    pub fn select_all(&mut self, cx: &mut Context<Self>) {
        *self.selected_mut() = self.clusters.iter().map(|c| c.id.clone()).collect();
        self.refresh_flux(cx);
        cx.notify();
    }

    /// Whether any cluster selected in the active pane serves (or may serve,
    /// before discovery) `kind`.
    pub fn kind_served(&self, kind: Kind) -> bool {
        self.kind_served_in(self.active_pane_id(), kind)
    }

    /// Whether any cluster selected in pane `pane` serves (or may serve)
    /// `kind`.
    pub fn kind_served_in(&self, pane: u64, kind: Kind) -> bool {
        let selected = self.selected_in(pane);
        self.clusters
            .iter()
            .filter(|c| selected.contains(&c.id))
            .any(|c| c.serves(kind) != Some(false))
    }

    /// Clusters selected in pane `pane` known not to serve `kind`.
    pub fn not_serving_in(&self, pane: u64, kind: Kind) -> Vec<ClusterId> {
        let selected = self.selected_in(pane);
        self.clusters
            .iter()
            .filter(|c| selected.contains(&c.id) && c.serves(kind) == Some(false))
            .map(|c| c.id.clone())
            .collect()
    }

    /// Custom resource kinds served by selected clusters, grouped by API group
    /// (groups sorted by name, kinds by title).
    pub fn custom_groups(&self) -> Vec<(u32, Vec<Kind>)> {
        let mut groups: std::collections::BTreeMap<&'static str, (u32, Vec<Kind>)> =
            Default::default();
        let selected = self.selected();
        for c in self.clusters.iter().filter(|c| selected.contains(&c.id)) {
            for k in c.optional_kinds.iter().filter(|k| k.is_custom()) {
                let Some(g) = orrery_core::custom::group_of(*k) else {
                    continue;
                };
                let entry = groups
                    .entry(orrery_core::custom::group_name(g))
                    .or_insert((g, Vec::new()));
                if !entry.1.contains(k) {
                    entry.1.push(*k);
                }
            }
        }
        groups
            .into_values()
            .map(|(g, mut kinds)| {
                kinds.sort_by_key(|k| k.title());
                (g, kinds)
            })
            .collect()
    }

    /// Whether Flux CRDs exist in a selected cluster.
    pub fn flux_available(&self) -> bool {
        self.clusters
            .iter()
            .any(|c| c.flux && self.selected().contains(&c.id))
    }

    /// Declares the kinds a view in pane `pane` needs (lazy watches).
    pub fn watch_in(&self, pane: u64, kinds: &[Kind]) {
        self.manager.watch(&self.usable_scope_in(pane), kinds);
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: gpui's `test` attribute would shadow the built-in one.
    use super::{Memories, Tab};
    use orrery_core::{ClusterId, Kind, ObjectKey};

    fn key(n: usize) -> ObjectKey {
        ObjectKey::new(ClusterId::new("a"), Kind::Pod, Some("ns"), &format!("p{n}"))
    }

    #[test]
    fn memories_drop_the_least_recently_changed_half_when_full() {
        let mut m = Memories::new(4);
        for n in 0..4 {
            m.update(0, &key(n), |d| d.tab = Some(Tab::Yaml));
        }
        // Touching p0 makes it the most recent; updating a known key never trims.
        m.update(0, &key(0), |d| d.tab = Some(Tab::Graph));
        assert_eq!(m.map.len(), 4);
        // A fifth object drops the least recently changed half: p1 and p2.
        m.update(0, &key(4), |d| d.tab = Some(Tab::Logs));
        assert_eq!(m.map.len(), 3);
        assert_eq!(m.get(0, &key(0)).tab, Some(Tab::Graph));
        assert_eq!(m.get(0, &key(3)).tab, Some(Tab::Yaml));
        assert_eq!(m.get(0, &key(4)).tab, Some(Tab::Logs));
        assert_eq!(m.get(0, &key(1)).tab, None);
        assert_eq!(m.get(0, &key(2)).tab, None);
    }

    #[test]
    fn each_pane_remembers_its_own_tab() {
        let mut m = Memories::new(8);
        m.update(0, &key(0), |d| d.tab = Some(Tab::Logs));
        // A pane that has not shown it yet takes how it was last left.
        assert_eq!(m.get(1, &key(0)).tab, Some(Tab::Logs));
        m.update(1, &key(0), |d| d.tab = Some(Tab::Shell));
        // Each pane its own, though both show the object.
        assert_eq!(m.get(0, &key(0)).tab, Some(Tab::Logs));
        assert_eq!(m.get(1, &key(0)).tab, Some(Tab::Shell));
        // A third pane: the latest.
        assert_eq!(m.get(2, &key(0)).tab, Some(Tab::Shell));
        assert_eq!(m.get(2, &key(1)).tab, None);
    }

    #[test]
    #[should_panic(expected = "keeps nothing")]
    fn memories_refuse_a_zero_limit() {
        Memories::new(0);
    }
}
