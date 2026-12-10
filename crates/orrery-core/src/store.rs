//! The shared resource store.
//!
//! Watchers of every cluster write here; views read from here. Writes bump a global
//! revision published on a `tokio::sync::watch` channel. A watch channel coalesces
//! bursts for free: the UI wakes once, then compares per-bucket revisions to see which
//! views need rebuilding.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Instant;

use tokio::sync::watch;

use crate::cluster::ClusterId;
use crate::history::{History, Sample};
use crate::kind::Kind;
use crate::object::{Object, ObjectKey};

type NameKey = (Option<Arc<str>>, Arc<str>);

/// `(namespace, pod)`.
pub type PodRef = (Arc<str>, Arc<str>);
/// Per-container usage for each pod.
pub type ContainerUsage = HashMap<PodRef, Vec<(String, Usage)>>;

#[derive(Default)]
struct Bucket {
    rev: u64,
    synced: bool,
    error: Option<String>,
    objects: HashMap<NameKey, Arc<Object>>,
}

/// Current CPU (millicores) and memory (bytes) usage from metrics.k8s.io.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub cpu_milli: u64,
    pub mem_bytes: u64,
}

type PodMap<T> = HashMap<Arc<str>, HashMap<Arc<str>, T>>;
type ContainerMetrics = Vec<(String, Usage)>;

#[derive(Default)]
struct ClusterMetrics {
    /// namespace -> pod -> per container usage summed.
    pods: PodMap<Usage>,
    /// namespace -> pod -> container name -> usage.
    containers: PodMap<ContainerMetrics>,
    nodes: HashMap<Arc<str>, Usage>,
    /// The last few minutes of readings.
    history: History,
    rev: u64,
}

/// Bucket status for one (cluster, kind).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BucketStatus {
    pub synced: bool,
    pub error: Option<String>,
    pub count: usize,
}

pub struct Store {
    buckets: RwLock<HashMap<(ClusterId, Kind), Bucket>>,
    metrics: RwLock<HashMap<ClusterId, ClusterMetrics>>,
    counter: AtomicU64,
    tx: watch::Sender<u64>,
    started: Instant,
    last_write_ms: AtomicU64,
}

impl Default for Store {
    fn default() -> Self {
        Self::new()
    }
}

impl Store {
    pub fn new() -> Self {
        let (tx, _) = watch::channel(0);
        Self {
            buckets: RwLock::new(HashMap::new()),
            metrics: RwLock::new(HashMap::new()),
            counter: AtomicU64::new(0),
            tx,
            started: Instant::now(),
            last_write_ms: AtomicU64::new(0),
        }
    }

    /// Receives the global revision after every write.
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.tx.subscribe()
    }

    pub fn revision(&self) -> u64 {
        self.counter.load(Ordering::Acquire)
    }

    /// Milliseconds since the store was created at which the last write happened.
    pub fn last_write_ms(&self) -> u64 {
        self.last_write_ms.load(Ordering::Relaxed)
    }

    pub fn elapsed_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    /// Publishes the latest revision to subscribers.
    fn bump(&self) {
        self.last_write_ms
            .store(self.elapsed_ms(), Ordering::Relaxed);
        let rev = self.counter.load(Ordering::Acquire);
        // Concurrent writers may publish out of order; keep the newest.
        self.tx.send_if_modified(|cur| {
            if rev > *cur {
                *cur = rev;
                true
            } else {
                false
            }
        });
    }

    /// Reserves a revision for one write. Every write gets a distinct value, so two
    /// concurrent writes to the same bucket can never leave its revision (and the
    /// UI's fingerprint) unchanged.
    fn next_rev(&self) -> u64 {
        self.counter.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Replaces the whole bucket (initial list or re-list after a watch restart).
    pub fn replace_all(&self, cluster: &ClusterId, kind: Kind, objects: Vec<Object>) {
        let rev = self.next_rev();
        {
            let mut buckets = self.buckets.write().unwrap();
            let bucket = buckets.entry((cluster.clone(), kind)).or_default();
            bucket.objects = objects
                .into_iter()
                .map(|o| ((o.key.namespace.clone(), o.key.name.clone()), Arc::new(o)))
                .collect();
            bucket.synced = true;
            bucket.error = None;
            bucket.rev = rev;
        }
        self.bump();
    }

    /// Ends an initial load that was applied progressively: removes objects that
    /// were not part of it (`seen` holds `(namespace, name)` of every loaded
    /// object) and marks the bucket synced.
    pub fn finish_initial(
        &self,
        cluster: &ClusterId,
        kind: Kind,
        seen: &std::collections::HashSet<(Option<Arc<str>>, Arc<str>)>,
    ) {
        let rev = self.next_rev();
        {
            let mut buckets = self.buckets.write().unwrap();
            let bucket = buckets.entry((cluster.clone(), kind)).or_default();
            bucket.objects.retain(|k, _| seen.contains(k));
            bucket.synced = true;
            bucket.error = None;
            bucket.rev = rev;
        }
        self.bump();
    }

    pub fn upsert(&self, object: Object) {
        let rev = self.next_rev();
        {
            let mut buckets = self.buckets.write().unwrap();
            let bucket = buckets
                .entry((object.key.cluster.clone(), object.key.kind))
                .or_default();
            bucket.objects.insert(
                (object.key.namespace.clone(), object.key.name.clone()),
                Arc::new(object),
            );
            bucket.rev = rev;
        }
        self.bump();
    }

    /// Applies many upserts/removals under one lock and one notification.
    pub fn apply_batch(&self, upserts: Vec<Object>, removals: Vec<ObjectKey>) {
        if upserts.is_empty() && removals.is_empty() {
            return;
        }
        let rev = self.next_rev();
        {
            let mut buckets = self.buckets.write().unwrap();
            for object in upserts {
                let bucket = buckets
                    .entry((object.key.cluster.clone(), object.key.kind))
                    .or_default();
                bucket.objects.insert(
                    (object.key.namespace.clone(), object.key.name.clone()),
                    Arc::new(object),
                );
                bucket.rev = rev;
            }
            for key in removals {
                if let Some(bucket) = buckets.get_mut(&(key.cluster.clone(), key.kind)) {
                    bucket
                        .objects
                        .remove(&(key.namespace.clone(), key.name.clone()));
                    bucket.rev = rev;
                }
            }
        }
        self.bump();
    }

    pub fn remove(&self, key: &ObjectKey) {
        let rev = self.next_rev();
        let removed = {
            let mut buckets = self.buckets.write().unwrap();
            match buckets.get_mut(&(key.cluster.clone(), key.kind)) {
                Some(bucket) => {
                    let removed = bucket
                        .objects
                        .remove(&(key.namespace.clone(), key.name.clone()))
                        .is_some();
                    if removed {
                        bucket.rev = rev;
                    }
                    removed
                }
                None => false,
            }
        };
        if removed {
            self.bump();
        }
    }

    /// Records a watch error on a bucket without dropping its data.
    pub fn set_error(&self, cluster: &ClusterId, kind: Kind, error: Option<String>) {
        let rev = self.next_rev();
        {
            let mut buckets = self.buckets.write().unwrap();
            let bucket = buckets.entry((cluster.clone(), kind)).or_default();
            if bucket.error == error {
                return;
            }
            bucket.error = error;
            bucket.rev = rev;
        }
        self.bump();
    }

    /// Drops one bucket (watch stopped after being idle).
    pub fn clear_bucket(&self, cluster: &ClusterId, kind: Kind) {
        let removed = self
            .buckets
            .write()
            .unwrap()
            .remove(&(cluster.clone(), kind))
            .is_some();
        if removed {
            self.next_rev();
            self.bump();
        }
    }

    /// Drops everything known about a cluster.
    pub fn clear_cluster(&self, cluster: &ClusterId) {
        self.buckets
            .write()
            .unwrap()
            .retain(|(c, _), _| c != cluster);
        self.metrics.write().unwrap().remove(cluster);
        self.next_rev();
        self.bump();
    }

    pub fn get(&self, key: &ObjectKey) -> Option<Arc<Object>> {
        let buckets = self.buckets.read().unwrap();
        buckets
            .get(&(key.cluster.clone(), key.kind))
            .and_then(|b| b.objects.get(&(key.namespace.clone(), key.name.clone())))
            .cloned()
    }

    /// All objects of `kind` in the given clusters.
    pub fn list(&self, clusters: &[ClusterId], kind: Kind) -> Vec<Arc<Object>> {
        let buckets = self.buckets.read().unwrap();
        let mut out = Vec::new();
        for cluster in clusters {
            if let Some(bucket) = buckets.get(&(cluster.clone(), kind)) {
                out.extend(bucket.objects.values().cloned());
            }
        }
        out
    }

    /// Kinds that currently hold objects in any of `clusters`.
    pub fn kinds(&self, clusters: &[ClusterId]) -> Vec<Kind> {
        let buckets = self.buckets.read().unwrap();
        let mut kinds: Vec<Kind> = buckets
            .iter()
            .filter(|((c, _), b)| clusters.contains(c) && !b.objects.is_empty())
            .map(|((_, k), _)| *k)
            .collect();
        kinds.sort();
        kinds.dedup();
        kinds
    }

    /// Visits objects without cloning the list. `f` runs under the store's read
    /// lock, so it must not call the store: a second read blocks behind a
    /// waiting writer, and the watch threads write all the time (deadlock).
    /// Use [`Store::list`] to work on objects with the store.
    pub fn for_each(&self, clusters: &[ClusterId], kind: Kind, mut f: impl FnMut(&Arc<Object>)) {
        let buckets = self.buckets.read().unwrap();
        for cluster in clusters {
            if let Some(bucket) = buckets.get(&(cluster.clone(), kind)) {
                bucket.objects.values().for_each(&mut f);
            }
        }
    }

    pub fn count(&self, cluster: &ClusterId, kind: Kind) -> usize {
        self.buckets
            .read()
            .unwrap()
            .get(&(cluster.clone(), kind))
            .map(|b| b.objects.len())
            .unwrap_or(0)
    }

    pub fn status(&self, cluster: &ClusterId, kind: Kind) -> Option<BucketStatus> {
        self.buckets
            .read()
            .unwrap()
            .get(&(cluster.clone(), kind))
            .map(|b| BucketStatus {
                synced: b.synced,
                error: b.error.clone(),
                count: b.objects.len(),
            })
    }

    /// A value that changes whenever any bucket of `kind` in `clusters` changes
    /// (including metrics for those clusters when `with_metrics`).
    pub fn fingerprint(&self, clusters: &[ClusterId], kind: Kind, with_metrics: bool) -> u64 {
        let mut fp: u64 = 0xcbf2_9ce4_8422_2325;
        let mix = |fp: &mut u64, v: u64| {
            *fp ^= v;
            *fp = fp.wrapping_mul(0x0000_0100_0000_01B3);
        };
        {
            let buckets = self.buckets.read().unwrap();
            for c in clusters {
                match buckets.get(&(c.clone(), kind)) {
                    Some(b) => mix(&mut fp, b.rev),
                    None => mix(&mut fp, u64::MAX),
                }
            }
        }
        if with_metrics {
            let metrics = self.metrics.read().unwrap();
            for c in clusters {
                mix(&mut fp, metrics.get(c).map(|m| m.rev).unwrap_or(0));
            }
        }
        mix(&mut fp, clusters.len() as u64);
        fp
    }

    // ---- metrics ----

    pub fn set_pod_metrics(&self, cluster: &ClusterId, containers: ContainerUsage) {
        self.set_pod_metrics_at(cluster, containers, self.history_now());
    }

    fn set_pod_metrics_at(&self, cluster: &ClusterId, containers: ContainerUsage, at: u32) {
        let pods: HashMap<PodRef, Usage> = containers
            .iter()
            .map(|(k, v)| {
                let mut u = Usage::default();
                for (_, c) in v {
                    u.cpu_milli += c.cpu_milli;
                    u.mem_bytes += c.mem_bytes;
                }
                (k.clone(), u)
            })
            .collect();
        // Each reading remembers the pod's owners and theirs (a ReplicaSet's
        // Deployment, a Job's CronJob), so a workload's history keeps the pods
        // a rollout replaced, even once their ReplicaSet is gone. While pods
        // are not loaded (only nodes are watched) no pod history is recorded:
        // pods that came and went would be missing from their workload's sum.
        let owners: Option<HashMap<PodRef, Vec<Arc<str>>>> = {
            let buckets = self.buckets.read().unwrap();
            let pods = buckets
                .get(&(cluster.clone(), Kind::Pod))
                .filter(|b| b.synced);
            pods.map(|b| {
                let middle = [Kind::ReplicaSet, Kind::Job]
                    .into_iter()
                    .filter_map(|kind| buckets.get(&(cluster.clone(), kind)))
                    .flat_map(|bucket| bucket.objects.values().map(Arc::as_ref));
                crate::owners::pod_ancestor_uids(b.objects.values().map(Arc::as_ref), middle)
            })
        };
        let rev = self.next_rev();
        {
            let mut metrics = self.metrics.write().unwrap();
            let m = metrics.entry(cluster.clone()).or_default();
            if let Some(owners) = owners {
                m.history.record_pods(
                    at,
                    pods.iter()
                        .map(|(k, u)| (k.clone(), owners.get(k).cloned().unwrap_or_default(), *u)),
                );
            }
            let mut nested_pods: PodMap<Usage> = HashMap::new();
            for ((ns, name), u) in pods {
                nested_pods.entry(ns).or_default().insert(name, u);
            }
            let mut nested_containers: PodMap<ContainerMetrics> = HashMap::new();
            for ((ns, name), cs) in containers {
                nested_containers.entry(ns).or_default().insert(name, cs);
            }
            m.pods = nested_pods;
            m.containers = nested_containers;
            m.rev = rev;
        }
        self.bump();
    }

    pub fn set_node_metrics(&self, cluster: &ClusterId, nodes: HashMap<Arc<str>, Usage>) {
        self.set_node_metrics_at(cluster, nodes, self.history_now());
    }

    fn set_node_metrics_at(&self, cluster: &ClusterId, nodes: HashMap<Arc<str>, Usage>, at: u32) {
        let rev = self.next_rev();
        {
            let mut metrics = self.metrics.write().unwrap();
            let m = metrics.entry(cluster.clone()).or_default();
            m.history
                .record_nodes(at, nodes.iter().map(|(n, u)| (n.clone(), *u)));
            m.nodes = nodes;
            m.rev = rev;
        }
        self.bump();
    }

    /// Now, on the clock history readings are recorded with.
    pub fn history_now(&self) -> u32 {
        u32::try_from(self.started.elapsed().as_secs()).unwrap_or(u32::MAX)
    }

    pub fn pod_history(&self, cluster: &ClusterId, namespace: &str, name: &str) -> Vec<Sample> {
        let metrics = self.metrics.read().unwrap();
        metrics
            .get(cluster)
            .map(|m| m.history.pod(self.history_now(), namespace, name))
            .unwrap_or_default()
    }

    pub fn node_history(&self, cluster: &ClusterId, name: &str) -> Vec<Sample> {
        let metrics = self.metrics.read().unwrap();
        metrics
            .get(cluster)
            .map(|m| m.history.node(self.history_now(), name))
            .unwrap_or_default()
    }

    /// The cluster's usage history: its nodes' readings summed per poll.
    pub fn cluster_history(&self, cluster: &ClusterId) -> Vec<Sample> {
        let metrics = self.metrics.read().unwrap();
        metrics
            .get(cluster)
            .map(|m| m.history.nodes_total(self.history_now()))
            .unwrap_or_default()
    }

    /// The summed history of the pods in `namespace` owned by any of `owners`.
    pub fn owned_history(
        &self,
        cluster: &ClusterId,
        namespace: &str,
        owners: &HashSet<&str>,
    ) -> Vec<Sample> {
        let metrics = self.metrics.read().unwrap();
        metrics
            .get(cluster)
            .map(|m| m.history.owned(self.history_now(), namespace, owners))
            .unwrap_or_default()
    }

    pub fn has_metrics(&self, cluster: &ClusterId) -> bool {
        self.metrics
            .read()
            .unwrap()
            .get(cluster)
            .is_some_and(|m| !m.pods.is_empty())
    }

    pub fn pod_usage(&self, cluster: &ClusterId, namespace: &str, name: &str) -> Option<Usage> {
        let metrics = self.metrics.read().unwrap();
        metrics
            .get(cluster)?
            .pods
            .get(namespace)?
            .get(name)
            .copied()
    }

    pub fn container_usage(
        &self,
        cluster: &ClusterId,
        namespace: &str,
        name: &str,
    ) -> Vec<(String, Usage)> {
        let metrics = self.metrics.read().unwrap();
        metrics
            .get(cluster)
            .and_then(|m| m.containers.get(namespace))
            .and_then(|ns| ns.get(name))
            .cloned()
            .unwrap_or_default()
    }

    /// Sum of node usage for a cluster, if node metrics are known.
    pub fn cluster_usage(&self, cluster: &ClusterId) -> Option<Usage> {
        let metrics = self.metrics.read().unwrap();
        let m = metrics.get(cluster)?;
        if m.nodes.is_empty() {
            return None;
        }
        let mut u = Usage::default();
        for n in m.nodes.values() {
            u.cpu_milli += n.cpu_milli;
            u.mem_bytes += n.mem_bytes;
        }
        Some(u)
    }

    /// Snapshot of node usage for a set of clusters.
    pub fn node_usage_map(&self, clusters: &[ClusterId]) -> HashMap<(ClusterId, Arc<str>), Usage> {
        let metrics = self.metrics.read().unwrap();
        let mut out = HashMap::new();
        for c in clusters {
            if let Some(m) = metrics.get(c) {
                for (name, u) in &m.nodes {
                    out.insert((c.clone(), name.clone()), *u);
                }
            }
        }
        out
    }

    /// Snapshot of pod usage for a set of clusters, for bulk table rendering.
    pub fn pod_usage_map(
        &self,
        clusters: &[ClusterId],
    ) -> HashMap<(ClusterId, Arc<str>, Arc<str>), Usage> {
        let metrics = self.metrics.read().unwrap();
        let mut out = HashMap::new();
        for c in clusters {
            if let Some(m) = metrics.get(c) {
                for (ns, by_name) in &m.pods {
                    for (name, u) in by_name {
                        out.insert((c.clone(), ns.clone(), name.clone()), *u);
                    }
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::testutil::pod;

    #[test]
    fn upsert_list_remove() {
        let store = Store::new();
        let a = ClusterId::new("a");
        let b = ClusterId::new("b");
        store.upsert(pod("a", "ns1", "p1", "Running"));
        store.upsert(pod("a", "ns1", "p2", "Running"));
        store.upsert(pod("b", "ns1", "p1", "Pending"));
        assert_eq!(store.list(std::slice::from_ref(&a), Kind::Pod).len(), 2);
        assert_eq!(store.list(&[a.clone(), b.clone()], Kind::Pod).len(), 3);
        assert_eq!(
            store.list(std::slice::from_ref(&b), Kind::Deployment).len(),
            0
        );

        // Same name in another cluster is a different key.
        let key = ObjectKey::new(b.clone(), Kind::Pod, Some("ns1"), "p1");
        assert_eq!(store.get(&key).unwrap().status_text(), "Pending");
        store.remove(&key);
        assert!(store.get(&key).is_none());
        assert_eq!(store.count(&a, Kind::Pod), 2);
    }

    #[test]
    fn concurrent_writes_get_distinct_revisions() {
        // Two writers used to read the same "next" revision before either
        // bumped the counter, so a bucket could keep its revision across a write.
        let store = Arc::new(Store::new());
        let revs: Vec<u64> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..8)
                .map(|_| s.spawn(|| (0..2000).map(|_| store.next_rev()).collect::<Vec<_>>()))
                .collect();
            handles
                .into_iter()
                .flat_map(|h| h.join().unwrap())
                .collect()
        });
        let unique: std::collections::HashSet<u64> = revs.iter().copied().collect();
        assert_eq!(unique.len(), revs.len());
    }

    #[test]
    fn every_write_changes_the_fingerprint_and_publishes_the_latest_revision() {
        let store = Arc::new(Store::new());
        let a = ClusterId::new("a");
        let rx = store.subscribe();
        std::thread::scope(|s| {
            for t in 0..4 {
                let (store, a) = (&store, &a);
                s.spawn(move || {
                    for i in 0..500 {
                        let before = store.fingerprint(std::slice::from_ref(a), Kind::Pod, false);
                        store.upsert(pod("a", "ns", &format!("p{t}-{i}"), "Running"));
                        let after = store.fingerprint(std::slice::from_ref(a), Kind::Pod, false);
                        assert_ne!(before, after);
                    }
                });
            }
        });
        assert_eq!(store.count(&a, Kind::Pod), 2000);
        // Out-of-order publishes never move the channel backwards.
        assert_eq!(*rx.borrow(), store.revision());
    }

    #[test]
    fn upsert_replaces_same_key() {
        let store = Store::new();
        store.upsert(pod("a", "ns", "p", "Pending"));
        store.upsert(pod("a", "ns", "p", "Running"));
        let all = store.list(&[ClusterId::new("a")], Kind::Pod);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].status_text(), "Running");
    }

    #[test]
    fn replace_all_resets_bucket() {
        let store = Store::new();
        let a = ClusterId::new("a");
        store.upsert(pod("a", "ns", "old", "Running"));
        store.replace_all(&a, Kind::Pod, vec![pod("a", "ns", "new", "Running")]);
        let names: Vec<_> = store
            .list(std::slice::from_ref(&a), Kind::Pod)
            .iter()
            .map(|o| o.name().to_string())
            .collect();
        assert_eq!(names, vec!["new"]);
        assert!(store.status(&a, Kind::Pod).unwrap().synced);

        // Progressive initial load: rows appear before the bucket is synced, and
        // objects missing from the new load are pruned at the end.
        let b = ClusterId::new("b");
        store.upsert(pod("b", "ns", "gone", "Running"));
        store.apply_batch(vec![pod("b", "ns", "kept", "Running")], vec![]);
        assert_eq!(store.count(&b, Kind::Pod), 2);
        assert!(!store.status(&b, Kind::Pod).unwrap().synced);
        let seen = [(Some(Arc::from("ns")), Arc::from("kept"))]
            .into_iter()
            .collect();
        store.finish_initial(&b, Kind::Pod, &seen);
        assert_eq!(store.count(&b, Kind::Pod), 1);
        assert!(store.status(&b, Kind::Pod).unwrap().synced);
    }

    #[test]
    fn fingerprint_changes_only_for_affected_scope() {
        let store = Store::new();
        let a = ClusterId::new("a");
        let b = ClusterId::new("b");
        store.upsert(pod("a", "ns", "p", "Running"));
        store.upsert(pod("b", "ns", "p", "Running"));
        let fa = store.fingerprint(std::slice::from_ref(&a), Kind::Pod, false);
        let fab = store.fingerprint(&[a.clone(), b.clone()], Kind::Pod, false);
        store.upsert(pod("b", "ns", "q", "Running"));
        assert_eq!(
            fa,
            store.fingerprint(std::slice::from_ref(&a), Kind::Pod, false)
        );
        assert_ne!(fab, store.fingerprint(&[a, b], Kind::Pod, false));
    }

    #[test]
    fn notifies_subscribers() {
        let store = Store::new();
        let mut rx = store.subscribe();
        let before = *rx.borrow_and_update();
        store.upsert(pod("a", "ns", "p", "Running"));
        assert!(rx.has_changed().unwrap());
        assert!(*rx.borrow_and_update() > before);
    }

    #[test]
    fn clear_cluster_only_drops_that_cluster() {
        let store = Store::new();
        store.upsert(pod("a", "ns", "p", "Running"));
        store.upsert(pod("b", "ns", "p", "Running"));
        store.clear_cluster(&ClusterId::new("a"));
        assert_eq!(store.count(&ClusterId::new("a"), Kind::Pod), 0);
        assert_eq!(store.count(&ClusterId::new("b"), Kind::Pod), 1);
    }

    #[test]
    fn metrics_sum_per_pod() {
        let store = Store::new();
        let a = ClusterId::new("a");
        let mut m = HashMap::new();
        m.insert(
            (Arc::from("ns"), Arc::from("p")),
            vec![
                (
                    "app".to_string(),
                    Usage {
                        cpu_milli: 10,
                        mem_bytes: 100,
                    },
                ),
                (
                    "sidecar".to_string(),
                    Usage {
                        cpu_milli: 5,
                        mem_bytes: 50,
                    },
                ),
            ],
        );
        store.set_pod_metrics(&a, m);
        assert_eq!(
            store.pod_usage(&a, "ns", "p"),
            Some(Usage {
                cpu_milli: 15,
                mem_bytes: 150
            })
        );
        assert_eq!(store.container_usage(&a, "ns", "p").len(), 2);
        assert_eq!(store.pod_usage(&a, "ns", "missing"), None);
        assert_eq!(store.pod_usage(&a, "other", "p"), None);
        assert_eq!(
            store.pod_usage_map(std::slice::from_ref(&a)).get(&(
                a.clone(),
                Arc::from("ns"),
                Arc::from("p")
            )),
            Some(&Usage {
                cpu_milli: 15,
                mem_bytes: 150
            })
        );
        assert!(store.has_metrics(&a));
    }

    #[test]
    fn history_remembers_each_pods_owners_and_each_nodes_readings() {
        use crate::object::{ObjectData, OwnerRef};
        let store = Store::new();
        let a = ClusterId::new("a");
        let owner = |kind: &str, uid: &str| OwnerRef {
            group: "apps".into(),
            kind: kind.into(),
            name: format!("{kind}-name"),
            uid: uid.into(),
            controller: true,
        };
        let usage = |cpu| Usage {
            cpu_milli: cpu,
            mem_bytes: 1,
        };
        let poll = |cpu| {
            HashMap::from([(
                (Arc::from("ns"), Arc::from("web-1")),
                vec![("app".to_string(), usage(cpu))],
            )])
        };
        // Pods are not loaded (only nodes are watched), or still loading: no
        // pod history, as the readings' owners are unknown.
        store.set_pod_metrics_at(&a, poll(5), 0);
        let mut web = pod("a", "ns", "web-1", "Running");
        web.owners = vec![owner("ReplicaSet", "rs-uid")];
        store.apply_batch(vec![web.clone()], vec![]);
        store.set_pod_metrics_at(&a, poll(5), 0);
        assert!(store.pod_history(&a, "ns", "web-1").is_empty());
        assert_eq!(store.pod_usage(&a, "ns", "web-1"), Some(usage(5)));
        store.replace_all(&a, Kind::Pod, vec![web]);
        let mut rs = pod("a", "ns", "web-1a", "Running");
        rs.key.kind = Kind::ReplicaSet;
        rs.uid = "rs-uid".into();
        rs.data = ObjectData::Meta;
        rs.owners = vec![owner("Deployment", "deploy-uid")];
        store.replace_all(&a, Kind::ReplicaSet, vec![rs]);
        store.set_pod_metrics_at(&a, poll(10), 15);
        // The pod and its ReplicaSet are gone by the next poll; the readings
        // stay with the Deployment.
        store.replace_all(&a, Kind::Pod, vec![]);
        store.replace_all(&a, Kind::ReplicaSet, vec![]);
        store.set_pod_metrics_at(&a, poll(20), 30);
        let cpu: Vec<u64> = store
            .owned_history(&a, "ns", &HashSet::from(["deploy-uid"]))
            .iter()
            .map(|s| s.usage.cpu_milli)
            .collect();
        assert_eq!(cpu, [10, 20]);
        assert_eq!(store.pod_history(&a, "ns", "web-1").len(), 2);
        store.set_node_metrics_at(&a, HashMap::from([(Arc::from("n1"), usage(5))]), 0);
        store.set_node_metrics_at(&a, HashMap::from([(Arc::from("n1"), usage(6))]), 15);
        assert_eq!(store.node_history(&a, "n1").len(), 2);
        assert!(
            store
                .pod_history(&ClusterId::new("b"), "ns", "web-1")
                .is_empty()
        );
    }
}
