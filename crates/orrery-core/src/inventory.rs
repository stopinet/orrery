//! The objects a Flux Kustomization applied, matched against the store.

use std::sync::Arc;

use crate::cluster::ClusterId;
use crate::kind::Kind;
use crate::object::{InventoryEntry, Object, ObjectKey, StatusClass};
use crate::store::Store;

/// What the store knows about one inventory entry.
#[derive(Clone, Debug)]
pub enum EntryState {
    /// The object as currently watched.
    Found(Arc<Object>),
    /// Its kind is loaded and the object is not there.
    Missing,
    /// Its kind is still loading (or failed to load).
    Loading,
    /// Orrery does not watch this kind (or the cluster does not serve it).
    NotWatched,
}

#[derive(Clone, Debug)]
pub struct InventoryRow {
    pub entry: InventoryEntry,
    pub key: Option<ObjectKey>,
    pub state: EntryState,
}

impl InventoryRow {
    /// Whether the object needs attention (unhealthy or gone).
    pub fn unhealthy(&self) -> bool {
        match &self.state {
            EntryState::Found(o) => o.status_class() == StatusClass::Problem,
            EntryState::Missing => true,
            _ => false,
        }
    }

    /// Sort rank: problems first, then missing, pending, loading, healthy, unknown.
    fn rank(&self) -> u8 {
        match &self.state {
            EntryState::Found(o) => match o.status_class() {
                StatusClass::Problem => 0,
                StatusClass::Pending => 2,
                StatusClass::Ok | StatusClass::Completed => 4,
            },
            EntryState::Missing => 1,
            EntryState::Loading => 3,
            EntryState::NotWatched => 5,
        }
    }
}

/// Distinct Orrery kinds among `entries` (to start their watches).
pub fn kinds(entries: &[InventoryEntry]) -> Vec<Kind> {
    let mut out: Vec<Kind> = Vec::new();
    for k in entries.iter().filter_map(InventoryEntry::orrery_kind) {
        if !out.contains(&k) {
            out.push(k);
        }
    }
    out
}

/// Inventory rows of `cluster`, unhealthy ones first, then by kind and name.
pub fn rows(store: &Store, cluster: &ClusterId, entries: &[InventoryEntry]) -> Vec<InventoryRow> {
    let mut rows: Vec<InventoryRow> = entries
        .iter()
        .map(|e| {
            let Some(kind) = e.orrery_kind() else {
                return InventoryRow {
                    entry: e.clone(),
                    key: None,
                    state: EntryState::NotWatched,
                };
            };
            let ns = if kind.namespaced() {
                e.namespace.as_deref()
            } else {
                None
            };
            let key = ObjectKey::new(cluster.clone(), kind, ns, &e.name);
            let state = match store.get(&key) {
                Some(o) => EntryState::Found(o),
                None => match store.status(cluster, kind) {
                    Some(s) if s.synced && s.error.is_none() => EntryState::Missing,
                    Some(_) => EntryState::Loading,
                    None => EntryState::Loading,
                },
            };
            InventoryRow {
                entry: e.clone(),
                key: Some(key),
                state,
            }
        })
        .collect();
    rows.sort_by(|a, b| {
        a.rank()
            .cmp(&b.rank())
            .then_with(|| a.entry.kind.cmp(&b.entry.kind))
            .then_with(|| a.entry.namespace.cmp(&b.entry.namespace))
            .then_with(|| a.entry.name.cmp(&b.entry.name))
    });
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::testutil::pod;

    fn entry(id: &str) -> InventoryEntry {
        InventoryEntry::parse(id, "v1").unwrap()
    }

    #[test]
    fn parses_ids() {
        let e = entry("payments_web_apps_Deployment");
        assert_eq!(e.namespace.as_deref(), Some("payments"));
        assert_eq!((e.name.as_str(), e.group.as_str()), ("web", "apps"));
        assert_eq!(e.orrery_kind(), Some(Kind::Deployment));
        assert_eq!(e.group_kind(), "apps/Deployment");

        let e = entry("payments_web__Service");
        assert_eq!(e.group_kind(), "Service");
        assert_eq!(e.orrery_kind(), Some(Kind::Service));

        let e = entry("_viewer_rbac.authorization.k8s.io_ClusterRole");
        assert_eq!(e.namespace, None);
        assert_eq!(e.orrery_kind(), Some(Kind::ClusterRole));

        // Secrets are Secrets, not Helm releases.
        assert_eq!(entry("ns_s__Secret").orrery_kind(), Some(Kind::Secret));
        assert_eq!(entry("ns_x_example.com_Widget").orrery_kind(), None);
        assert!(InventoryEntry::parse("bogus", "v1").is_none());
        assert!(InventoryEntry::parse("ns__apps_Deployment", "v1").is_none());
    }

    #[test]
    fn rows_rank_problems_first() {
        let store = Store::new();
        let c = ClusterId::new("a");
        store.replace_all(
            &c,
            Kind::Pod,
            vec![
                pod("a", "ns", "ok", "Running"),
                pod("a", "ns", "bad", "CrashLoopBackOff"),
                pod("a", "ns", "wait", "Pending"),
            ],
        );
        let entries = vec![
            entry("ns_ok__Pod"),
            entry("ns_x_example.com_Widget"),
            entry("ns_web_apps_Deployment"),
            entry("ns_wait__Pod"),
            entry("ns_gone__Pod"),
            entry("ns_bad__Pod"),
        ];
        let rows = rows(&store, &c, &entries);
        let names: Vec<&str> = rows.iter().map(|r| r.entry.name.as_str()).collect();
        // bad (problem), gone (missing), wait (pending), web (deployments not
        // loaded), ok (healthy), x (unknown kind).
        assert_eq!(names, ["bad", "gone", "wait", "web", "ok", "x"]);
        assert!(matches!(rows[1].state, EntryState::Missing));
        assert!(matches!(rows[3].state, EntryState::Loading));
        assert!(matches!(rows[5].state, EntryState::NotWatched));
        assert!(rows[5].key.is_none());
        assert_eq!(rows.iter().filter(|r| r.unhealthy()).count(), 2);
        assert_eq!(kinds(&entries), [Kind::Pod, Kind::Deployment]);
    }
}
