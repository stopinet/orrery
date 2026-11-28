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
    /// Its kind is still loading.
    Loading,
    /// Its kind's list failed before it ever completed (e.g. forbidden); the error.
    Failed(String),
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
            EntryState::Failed(_) | EntryState::NotWatched => 5,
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

/// Where the store is with one kind of one cluster. Everything that asks
/// whether a kind is loaded (inventory rows, graph nodes, whether a graph is
/// still loading) goes through this, so they agree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Listing {
    /// The cluster does not serve the kind.
    NotServed,
    /// Its first list has not completed (or has not started).
    Listing,
    /// Its first list failed (e.g. forbidden); the error. A watch retrying
    /// after a timeout lands here too until it lists.
    Failed(String),
    /// It has listed. An error after that is a watch reconnecting: the last
    /// list stands.
    Listed,
}

pub fn listing(
    store: &Store,
    cluster: &ClusterId,
    kind: Kind,
    served: &dyn Fn(Kind) -> bool,
) -> Listing {
    if !served(kind) {
        return Listing::NotServed;
    }
    match store.status(cluster, kind) {
        Some(s) if s.synced => Listing::Listed,
        Some(s) if s.error.is_some() => Listing::Failed(s.error.unwrap_or_default()),
        _ => Listing::Listing,
    }
}

/// Why an object of `kind` is not in the store (see [`Listing`]).
pub fn absent(
    store: &Store,
    cluster: &ClusterId,
    kind: Kind,
    served: &dyn Fn(Kind) -> bool,
) -> EntryState {
    match listing(store, cluster, kind, served) {
        Listing::NotServed => EntryState::NotWatched,
        Listing::Listing => EntryState::Loading,
        Listing::Failed(e) => EntryState::Failed(e),
        Listing::Listed => EntryState::Missing,
    }
}

/// Inventory rows of `cluster`, unhealthy ones first, then by kind and name.
/// Kinds `served` rejects (the cluster lacks them) are not watched rather than
/// loading forever.
pub fn rows(
    store: &Store,
    cluster: &ClusterId,
    entries: &[InventoryEntry],
    served: &dyn Fn(Kind) -> bool,
) -> Vec<InventoryRow> {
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
                None => absent(store, cluster, kind, served),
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
        let rows = rows(&store, &c, &entries, &|_| true);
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

    #[test]
    fn unserved_and_failed_kinds_do_not_load_forever() {
        let store = Store::new();
        let c = ClusterId::new("a");
        store.set_error(&c, Kind::Secret, Some("secrets is forbidden".into()));
        let entries = vec![
            entry("ns_repo_source.toolkit.fluxcd.io_HelmRepository"),
            entry("ns_creds__Secret"),
            entry("ns_web_apps_Deployment"),
        ];
        let served = |k: Kind| k != Kind::HelmRepository;
        let rows = rows(&store, &c, &entries, &served);
        let state = |name: &str| &rows.iter().find(|r| r.entry.name == name).unwrap().state;
        assert!(matches!(state("repo"), EntryState::NotWatched));
        assert!(matches!(state("creds"), EntryState::Failed(e) if e.contains("forbidden")));
        assert!(matches!(state("web"), EntryState::Loading));

        // An error on a kind that already listed is a watch reconnecting: the
        // last list stands, so the object is missing, not "Couldn't load".
        store.replace_all(&c, Kind::Deployment, vec![]);
        store.set_error(&c, Kind::Deployment, Some("connection reset".into()));
        assert!(matches!(
            absent(&store, &c, Kind::Deployment, &served),
            EntryState::Missing
        ));
    }
}
