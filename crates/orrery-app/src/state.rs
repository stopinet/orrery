//! Application state shared by all views: cluster list, cluster selection and
//! navigation. Views hold an `Entity<AppState>` and observe it.

use std::collections::{BTreeSet, HashMap};

use gpui_kit::*;
use orrery_core::{ClusterId, ClusterInfo, Kind};

use crate::nav::{History, Page};

pub struct AppState {
    pub clusters: Vec<ClusterInfo>,
    /// Clusters the views are scoped to (the cluster switcher selection).
    pub selected: BTreeSet<ClusterId>,
    pub history: History,
    /// Kubeconfig files the contexts came from.
    pub sources: Vec<String>,
    /// Failing Flux objects per kind in the selected clusters.
    pub flux_failing: HashMap<Kind, usize>,
    /// Startup timestamp for measuring time-to-first-list.
    pub started: std::time::Instant,
}

impl AppState {
    pub fn new() -> Self {
        Self {
            clusters: Vec::new(),
            selected: BTreeSet::new(),
            history: History::new(Page::Clusters),
            sources: Vec::new(),
            flux_failing: HashMap::new(),
            started: std::time::Instant::now(),
        }
    }

    pub fn page(&self) -> &Page {
        self.history.current()
    }

    pub fn navigate(&mut self, page: Page, cx: &mut Context<Self>) {
        self.history.push(page);
        cx.notify();
    }

    pub fn back(&mut self, cx: &mut Context<Self>) {
        if self.history.back() {
            cx.notify();
        }
    }

    pub fn forward(&mut self, cx: &mut Context<Self>) {
        if self.history.forward() {
            cx.notify();
        }
    }

    /// Selected clusters in display order (as listed in the kubeconfig).
    pub fn scope(&self) -> Vec<ClusterId> {
        self.clusters.iter().filter(|c| self.selected.contains(&c.id)).map(|c| c.id.clone()).collect()
    }

    pub fn info(&self, id: &ClusterId) -> Option<&ClusterInfo> {
        self.clusters.iter().find(|c| &c.id == id)
    }

    pub fn toggle_cluster(&mut self, id: &ClusterId, cx: &mut Context<Self>) {
        if !self.selected.remove(id) {
            self.selected.insert(id.clone());
        }
        cx.notify();
    }

    /// Scope to exactly one cluster.
    pub fn select_only(&mut self, id: &ClusterId, cx: &mut Context<Self>) {
        self.selected.clear();
        self.selected.insert(id.clone());
        cx.notify();
    }

    pub fn select_all(&mut self, cx: &mut Context<Self>) {
        self.selected = self.clusters.iter().map(|c| c.id.clone()).collect();
        cx.notify();
    }

    /// Whether Flux CRDs exist in a selected cluster.
    pub fn flux_available(&self) -> bool {
        self.clusters.iter().any(|c| c.flux && self.selected.contains(&c.id))
    }
}

impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}
