//! Pages and back/forward history.

use orrery_core::{Kind, ObjectKey};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Page {
    /// Cluster hub (start screen).
    Clusters,
    Health,
    /// Every Kustomization and HelmRelease across the selected clusters.
    Flux,
    Resources(Kind),
    Detail(ObjectKey),
    Connections,
}

impl Page {
    pub fn title(&self) -> String {
        match self {
            Page::Clusters => "Clusters".into(),
            Page::Health => "Health".into(),
            Page::Flux => "Flux overview".into(),
            Page::Resources(k) => k.title().into(),
            Page::Detail(k) => k.name.to_string(),
            Page::Connections => "Connections".into(),
        }
    }

    /// The sidebar item that is highlighted for this page.
    pub fn sidebar_item(&self) -> SidebarItem {
        match self {
            Page::Clusters => SidebarItem::Clusters,
            Page::Health => SidebarItem::Health,
            Page::Flux => SidebarItem::Flux,
            Page::Resources(k) => SidebarItem::for_kind(*k),
            Page::Detail(k) => SidebarItem::for_kind(k.kind),
            Page::Connections => SidebarItem::Connections,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SidebarItem {
    Health,
    Flux,
    Clusters,
    Kind(Kind),
    /// A custom resource API group (id from `orrery_core::custom`).
    CustomGroup(u32),
    Connections,
}

impl SidebarItem {
    /// The item highlighted for pages of `kind`.
    pub fn for_kind(kind: Kind) -> Self {
        match orrery_core::custom::group_of(kind) {
            Some(g) => SidebarItem::CustomGroup(g),
            None => SidebarItem::Kind(kind.page_kind()),
        }
    }
}

/// Browser-style history.
#[derive(Debug)]
pub struct History {
    entries: Vec<Page>,
    index: usize,
}

impl History {
    pub fn new(start: Page) -> Self {
        Self {
            entries: vec![start],
            index: 0,
        }
    }

    pub fn current(&self) -> &Page {
        &self.entries[self.index]
    }

    pub fn push(&mut self, page: Page) {
        if *self.current() == page {
            return;
        }
        self.entries.truncate(self.index + 1);
        self.entries.push(page);
        self.index = self.entries.len() - 1;
        const MAX: usize = 100;
        if self.entries.len() > MAX {
            let drop = self.entries.len() - MAX;
            self.entries.drain(..drop);
            self.index -= drop;
        }
    }

    pub fn can_back(&self) -> bool {
        self.index > 0
    }

    pub fn can_forward(&self) -> bool {
        self.index + 1 < self.entries.len()
    }

    pub fn back(&mut self) -> bool {
        if self.can_back() {
            self.index -= 1;
            true
        } else {
            false
        }
    }

    pub fn forward(&mut self) -> bool {
        if self.can_forward() {
            self.index += 1;
            true
        } else {
            false
        }
    }
}

/// The views side by side: one, or two after a split, each with its own
/// history. The sidebar, palette and back/forward act on the active one.
#[derive(Debug)]
pub struct Panes {
    panes: Vec<History>,
    /// Each pane's id, kept while it is open (its view goes with it).
    ids: Vec<u64>,
    next_id: u64,
    active: usize,
    /// The first pane's share of the width.
    ratio: f32,
}

/// The most panes side by side.
pub const MAX_PANES: usize = 2;
/// The narrowest share a pane can be dragged to.
const MIN_SHARE: f32 = 0.2;

impl Panes {
    pub fn new(start: Page) -> Self {
        Self {
            panes: vec![History::new(start)],
            ids: vec![0],
            next_id: 1,
            active: 0,
            ratio: 0.5,
        }
    }

    pub fn len(&self) -> usize {
        self.panes.len()
    }

    pub fn is_split(&self) -> bool {
        self.panes.len() > 1
    }

    pub fn active(&self) -> usize {
        self.active
    }

    pub fn history(&self) -> &History {
        &self.panes[self.active]
    }

    pub fn history_mut(&mut self) -> &mut History {
        &mut self.panes[self.active]
    }

    /// Pane `i`'s id, which stays while it is open.
    pub fn id(&self, i: usize) -> Option<u64> {
        self.ids.get(i).copied()
    }

    /// The page pane `i` shows.
    pub fn page(&self, i: usize) -> Option<&Page> {
        self.panes.get(i).map(History::current)
    }

    /// Makes pane `i` the active one; whether that changed anything.
    pub fn activate(&mut self, i: usize) -> bool {
        if i < self.panes.len() && i != self.active {
            self.active = i;
            true
        } else {
            false
        }
    }

    /// The pane that is not active, when split.
    pub fn other(&self) -> Option<usize> {
        self.is_split().then(|| 1 - self.active)
    }

    /// Opens a pane beside the others showing `page` (with a history of its
    /// own) and makes it active; false when there is no room.
    pub fn split(&mut self, page: Page) -> bool {
        if self.panes.len() >= MAX_PANES {
            return false;
        }
        self.panes.insert(self.active + 1, History::new(page));
        self.ids.insert(self.active + 1, self.next_id);
        self.next_id += 1;
        self.active += 1;
        true
    }

    /// Closes pane `i`; the last pane stays.
    pub fn close(&mut self, i: usize) -> bool {
        if self.panes.len() < 2 || i >= self.panes.len() {
            return false;
        }
        self.panes.remove(i);
        self.ids.remove(i);
        if self.active >= self.panes.len() || self.active > i {
            self.active = self.active.saturating_sub(1);
        }
        self.ratio = 0.5;
        true
    }

    /// Shows `page` in the other pane (opening it when there is none) and
    /// makes that pane active.
    pub fn open_beside(&mut self, page: Page) {
        match self.other() {
            Some(other) => {
                self.active = other;
                self.history_mut().push(page);
            }
            None => {
                self.split(page);
            }
        }
    }

    pub fn ratio(&self) -> f32 {
        self.ratio
    }

    /// Sets the first pane's share, kept so neither pane gets too narrow.
    pub fn set_ratio(&mut self, ratio: f32) {
        if ratio.is_finite() {
            self.ratio = ratio.clamp(MIN_SHARE, 1. - MIN_SHARE);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panes_split_close_and_keep_their_own_history() {
        let mut p = Panes::new(Page::Clusters);
        assert!(!p.is_split());
        assert_eq!(p.other(), None);
        assert!(!p.close(0), "the last pane stays");
        p.history_mut().push(Page::Health);
        // The new pane opens beside the active one, active, with a history
        // of its own.
        assert!(p.split(Page::Health));
        assert!(!p.split(Page::Flux), "two at most");
        assert_eq!((p.len(), p.active()), (2, 1));
        assert!(!p.history().can_back());
        p.history_mut().push(Page::Resources(Kind::Pod));
        assert_eq!(p.page(0), Some(&Page::Health));
        assert_eq!(p.page(1), Some(&Page::Resources(Kind::Pod)));
        // The first pane's history is its own.
        assert!(p.activate(0));
        assert!(!p.activate(0));
        assert!(!p.activate(5));
        assert!(p.history_mut().back());
        assert_eq!(p.page(0), Some(&Page::Clusters));
        assert_eq!(p.page(1), Some(&Page::Resources(Kind::Pod)));
        // Beside: the other pane shows it, and is active.
        p.open_beside(Page::Connections);
        assert_eq!((p.active(), p.page(1)), (1, Some(&Page::Connections)));
        assert!(p.history().can_back());
        // Closing the first leaves the second, active.
        p.set_ratio(0.9);
        assert_eq!(p.ratio(), 0.8);
        p.set_ratio(f32::NAN);
        assert_eq!(p.ratio(), 0.8);
        let second = p.id(1);
        assert!(p.close(0));
        assert_eq!((p.len(), p.active()), (1, 0));
        // The pane left keeps its id (and so its view).
        assert_eq!(p.id(0), second);
        assert_eq!(p.page(0), Some(&Page::Connections));
        assert_eq!(p.ratio(), 0.5);
        // Closing the active second pane activates the first.
        p.open_beside(Page::Flux);
        assert_eq!((p.len(), p.active(), p.page(1)), (2, 1, Some(&Page::Flux)));
        assert!(p.close(1));
        assert_eq!((p.active(), p.page(0)), (0, Some(&Page::Connections)));
    }

    #[test]
    fn back_forward() {
        let mut h = History::new(Page::Clusters);
        h.push(Page::Health);
        h.push(Page::Resources(Kind::Pod));
        assert!(h.back());
        assert_eq!(*h.current(), Page::Health);
        assert!(h.forward());
        assert_eq!(*h.current(), Page::Resources(Kind::Pod));
        h.back();
        h.push(Page::Connections);
        assert!(!h.can_forward());
        h.push(Page::Connections);
        assert!(h.back());
        assert_eq!(*h.current(), Page::Health);
    }
}
