//! Pages and back/forward history.

use orrery_core::{Kind, ObjectKey};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Page {
    /// Cluster hub (start screen).
    Clusters,
    Health,
    Resources(Kind),
    Detail(ObjectKey),
    Connections,
}

impl Page {
    pub fn title(&self) -> String {
        match self {
            Page::Clusters => "Clusters".into(),
            Page::Health => "Health".into(),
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
            Page::Resources(k) => SidebarItem::Kind(*k),
            Page::Detail(k) => SidebarItem::Kind(k.kind),
            Page::Connections => SidebarItem::Connections,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SidebarItem {
    Health,
    Clusters,
    Kind(Kind),
    Connections,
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

#[cfg(test)]
mod tests {
    use super::*;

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
