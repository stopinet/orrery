//! Health page aggregation: per-cluster summaries, namespace table and the
//! "Needs attention" list.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use crate::cluster::ClusterId;
use crate::gauge;
use crate::kind::Kind;
use crate::object::{ContainerState, Object, ObjectData, ObjectKey, PodPhase, StatusClass};
use crate::quantity::{format_cpu, format_mem};
use crate::store::{Store, Usage};
use crate::time::format_age;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PodCounts {
    pub ready: usize,
    pub not_ready: usize,
    pub pending: usize,
    pub completed: usize,
}

impl PodCounts {
    pub fn total(&self) -> usize {
        self.ready + self.not_ready + self.pending + self.completed
    }

    pub fn add(&mut self, class: StatusClass) {
        match class {
            StatusClass::Ok => self.ready += 1,
            StatusClass::Problem => self.not_ready += 1,
            StatusClass::Pending => self.pending += 1,
            StatusClass::Completed => self.completed += 1,
        }
    }
}

/// Used / requested / allocatable for one resource.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Capacity {
    pub used: Option<u64>,
    pub requested: u64,
    pub allocatable: u64,
}

impl Capacity {
    pub fn used_fraction(&self) -> Option<f64> {
        let u = self.used?;
        (self.allocatable > 0).then_some(u as f64 / self.allocatable as f64)
    }

    pub fn requested_fraction(&self) -> Option<f64> {
        (self.allocatable > 0).then_some(self.requested as f64 / self.allocatable as f64)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ClusterHealth {
    pub cluster: ClusterId,
    pub pods: PodCounts,
    pub nodes_ready: usize,
    pub nodes_total: usize,
    pub warnings_1h: usize,
    pub cpu: Capacity,
    pub memory: Capacity,
}

#[derive(Clone, Debug, PartialEq)]
pub struct NamespaceRow {
    pub namespace: String,
    /// Clusters contributing to this row (one in "By cluster" mode).
    pub clusters: Vec<ClusterId>,
    pub pods: PodCounts,
    pub restarts: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Severity {
    Critical,
    Warning,
    Info,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum IssueKind {
    CrashLoop,
    OomKilled,
    NodeNotReady,
    FluxFailed,
    ImagePull,
    Pending,
    OverRequest,
    NearLimit,
    RequestsHigh,
    UnusedRequest,
}

impl IssueKind {
    pub fn severity(self) -> Severity {
        match self {
            IssueKind::CrashLoop
            | IssueKind::OomKilled
            | IssueKind::NodeNotReady
            | IssueKind::FluxFailed
            | IssueKind::ImagePull => Severity::Critical,
            IssueKind::Pending
            | IssueKind::OverRequest
            | IssueKind::NearLimit
            | IssueKind::RequestsHigh => Severity::Warning,
            IssueKind::UnusedRequest => Severity::Info,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Issue {
    pub kind: IssueKind,
    /// Subject, e.g. a workload or node name.
    pub what: String,
    /// Short reason, e.g. `CrashLoopBackOff`.
    pub why: String,
    /// Where and detail line.
    pub detail: String,
    /// The object to open when clicked.
    pub target: Option<ObjectKey>,
    /// For ordering within a kind: higher first.
    pub weight: i64,
}

impl Issue {
    pub fn severity(&self) -> Severity {
        self.kind.severity()
    }
}

/// Everything the health page renders.
#[derive(Clone, Debug, Default)]
pub struct HealthReport {
    pub clusters: Vec<ClusterHealth>,
    pub by_cluster: Vec<NamespaceRow>,
    pub by_namespace: Vec<NamespaceRow>,
    pub issues: Vec<Issue>,
    pub pods_not_ready: usize,
    pub nodes_down: usize,
    pub flux_failing: usize,
}

/// Name of the workload owning a pod: the `app.kubernetes.io/name` or `app` label,
/// or the controller name with the ReplicaSet hash removed.
pub fn workload_name(o: &Object) -> String {
    if let Some(v) = o.label("app.kubernetes.io/name").or_else(|| o.label("app")) {
        return v.to_string();
    }
    if let Some(owner) = o.controller() {
        if owner.kind == "ReplicaSet"
            && let Some((base, hash)) = owner.name.rsplit_once('-')
            && hash.len() >= 5
            && hash.chars().all(|c| c.is_ascii_alphanumeric())
        {
            return base.to_string();
        }
        if owner.kind == "Job"
            && let Some((base, n)) = owner.name.rsplit_once('-')
            && n.chars().all(|c| c.is_ascii_digit())
        {
            return base.to_string();
        }
        return owner.name.clone();
    }
    o.name().to_string()
}

pub struct HealthInput<'a> {
    pub clusters: &'a [ClusterId],
    pub pods: &'a [Arc<Object>],
    pub nodes: &'a [Arc<Object>],
    pub events: &'a [Arc<Object>],
    pub flux: &'a [Arc<Object>],
    pub pod_usage: &'a HashMap<(ClusterId, Arc<str>, Arc<str>), Usage>,
    pub cluster_usage: &'a HashMap<ClusterId, Usage>,
    pub now: i64,
}

pub fn build_report(input: &HealthInput<'_>) -> HealthReport {
    let mut report = HealthReport::default();

    // ---- per cluster ----
    for c in input.clusters {
        let mut h = ClusterHealth {
            cluster: c.clone(),
            pods: PodCounts::default(),
            nodes_ready: 0,
            nodes_total: 0,
            warnings_1h: 0,
            cpu: Capacity::default(),
            memory: Capacity::default(),
        };
        for p in input.pods.iter().filter(|o| &o.key.cluster == c) {
            h.pods.add(p.status_class());
            if let Some(pi) = p.pod() {
                // Like `kubectl describe node`: only scheduled, non-terminated pods
                // hold requests against allocatable.
                if pi.node.is_some() && matches!(pi.phase, PodPhase::Running | PodPhase::Pending) {
                    h.cpu.requested += pi.requests.cpu_milli.unwrap_or(0);
                    h.memory.requested += pi.requests.mem_bytes.unwrap_or(0);
                }
            }
        }
        for n in input.nodes.iter().filter(|o| &o.key.cluster == c) {
            h.nodes_total += 1;
            if let Some(ni) = n.node() {
                if ni.ready {
                    h.nodes_ready += 1;
                }
                h.cpu.allocatable += ni.allocatable.cpu_milli.unwrap_or(0);
                h.memory.allocatable += ni.allocatable.mem_bytes.unwrap_or(0);
            }
        }
        h.warnings_1h = input
            .events
            .iter()
            .filter(|o| &o.key.cluster == c)
            .filter_map(|o| o.event())
            .filter(|e| e.warning && e.last_seen.is_some_and(|t| input.now - t <= 3600))
            .count();
        if let Some(u) = input.cluster_usage.get(c) {
            h.cpu.used = Some(u.cpu_milli);
            h.memory.used = Some(u.mem_bytes);
        }
        report.pods_not_ready += h.pods.not_ready;
        report.nodes_down += h.nodes_total - h.nodes_ready;
        report.clusters.push(h);
    }

    // ---- namespace tables ----
    let mut by_cluster: BTreeMap<(String, ClusterId), NamespaceRow> = BTreeMap::new();
    let mut by_ns: BTreeMap<String, (BTreeSet<ClusterId>, PodCounts, u32)> = BTreeMap::new();
    for p in input.pods {
        let ns = p.namespace().to_string();
        let class = p.status_class();
        let restarts = p.pod().map(|x| x.restarts).unwrap_or(0);
        let row = by_cluster
            .entry((ns.clone(), p.key.cluster.clone()))
            .or_insert_with(|| NamespaceRow {
                namespace: ns.clone(),
                clusters: vec![p.key.cluster.clone()],
                pods: PodCounts::default(),
                restarts: 0,
            });
        row.pods.add(class);
        row.restarts += restarts;
        let e = by_ns.entry(ns).or_default();
        e.0.insert(p.key.cluster.clone());
        e.1.add(class);
        e.2 += restarts;
    }
    let problem_order = |a: &NamespaceRow, b: &NamespaceRow| {
        let pa = a.pods.not_ready * 2 + a.pods.pending;
        let pb = b.pods.not_ready * 2 + b.pods.pending;
        pb.cmp(&pa)
            .then(b.restarts.cmp(&a.restarts))
            .then(a.namespace.cmp(&b.namespace))
            .then(a.clusters.cmp(&b.clusters))
    };
    report.by_cluster = by_cluster.into_values().collect();
    report.by_cluster.sort_by(problem_order);
    report.by_namespace = by_ns
        .into_iter()
        .map(|(ns, (clusters, pods, restarts))| NamespaceRow {
            namespace: ns,
            clusters: clusters.into_iter().collect(),
            pods,
            restarts,
        })
        .collect();
    report.by_namespace.sort_by(problem_order);

    // ---- needs attention ----
    report.issues = issues(input, &report);
    report.flux_failing = input
        .flux
        .iter()
        .filter(
            |f| matches!(&f.data, ObjectData::Flux(fi) if fi.ready == Some(false) && !fi.suspended),
        )
        .count();
    report
}

fn pod_reason(o: &Object) -> Option<(IssueKind, &'static str)> {
    let p = o.pod()?;
    let status = &*p.status;
    if status == "CrashLoopBackOff" || status.ends_with("CrashLoopBackOff") {
        return Some((IssueKind::CrashLoop, "CrashLoopBackOff"));
    }
    // Between back-offs a crash-looping container shows its last exit reason.
    if (status == "Error" || status.starts_with("ExitCode:")) && p.restarts > 0 {
        return Some((IssueKind::CrashLoop, "crash looping"));
    }
    if status == "OOMKilled" || p.oom_killed {
        return Some((IssueKind::OomKilled, "OOMKilled"));
    }
    if status.contains("ImagePull") || status.contains("ErrImage") {
        return Some((IssueKind::ImagePull, "image pull failing"));
    }
    if p.phase == PodPhase::Pending && o.status_class() == StatusClass::Pending {
        return Some((IssueKind::Pending, "Pending"));
    }
    None
}

fn issues(input: &HealthInput<'_>, report: &HealthReport) -> Vec<Issue> {
    let mut out: Vec<Issue> = Vec::new();

    // Group pod problems by (kind, workload, namespace) across clusters.
    #[derive(Default)]
    struct Group {
        pods: Vec<Arc<Object>>,
        clusters: BTreeSet<String>,
    }
    let mut groups: BTreeMap<(IssueKind, String, String), Group> = BTreeMap::new();
    for p in input.pods {
        if let Some((kind, _)) = pod_reason(p) {
            let g = groups
                .entry((kind, workload_name(p), p.namespace().to_string()))
                .or_default();
            g.clusters.insert(p.key.cluster.to_string());
            g.pods.push(p.clone());
        }
    }
    for ((kind, name, ns), mut g) in groups {
        g.pods.sort_by(|a, b| {
            a.key
                .cluster
                .cmp(&b.key.cluster)
                .then_with(|| a.namespace().cmp(b.namespace()))
                .then_with(|| a.name().cmp(b.name()))
        });
        let n = g.pods.len();
        let clusters = g.clusters.iter().cloned().collect::<Vec<_>>().join(", ");
        let first = &g.pods[0];
        let mut detail = format!(
            "{} {} · {} · {}",
            n,
            if n == 1 { "pod" } else { "pods" },
            clusters,
            ns
        );
        let why = pod_reason(first).map(|r| r.1).unwrap_or("");
        if kind == IssueKind::OomKilled
            && let (Some(pi), Some(u)) = (
                first.pod(),
                input.pod_usage.get(&(
                    first.key.cluster.clone(),
                    first.key.namespace.clone().unwrap_or_default(),
                    first.key.name.clone(),
                )),
            )
            && let Some(l) = pi.limits.mem_bytes.filter(|l| *l > 0)
        {
            detail = format!(
                "{} · {} · memory at {:.0}% of limit",
                clusters,
                ns,
                u.mem_bytes as f64 * 100.0 / l as f64
            );
        }
        if kind == IssueKind::Pending {
            let age = first
                .created
                .map(|c| format_age(input.now - c))
                .unwrap_or_default();
            detail = format!("{detail} · waiting {age}");
        }
        let restarts: u32 = g
            .pods
            .iter()
            .filter_map(|p| p.pod())
            .map(|p| p.restarts)
            .sum();
        out.push(Issue {
            kind,
            what: name,
            why: why.to_string(),
            detail,
            target: Some(first.key.clone()),
            weight: n as i64 * 1000 + restarts as i64,
        });
    }

    // Nodes not ready.
    for n in input.nodes {
        if let Some(ni) = n.node()
            && !ni.ready
        {
            let since = ni
                .ready_transition
                .map(|t| format!(" {} ago", format_age(input.now - t)))
                .unwrap_or_default();
            let reason = ni
                .not_ready_reason
                .clone()
                .unwrap_or_else(|| "kubelet stopped posting status".into());
            out.push(Issue {
                kind: IssueKind::NodeNotReady,
                what: n.name().to_string(),
                why: "node NotReady".into(),
                detail: format!("{} · {}{}", n.key.cluster, reason, since),
                target: Some(n.key.clone()),
                weight: 0,
            });
        }
    }

    // Failed Flux objects, grouped per (cluster, namespace, kind).
    let mut flux_groups: BTreeMap<(String, String, Kind), Vec<Arc<Object>>> = BTreeMap::new();
    for f in input.flux {
        if let ObjectData::Flux(fi) = &f.data
            && fi.ready == Some(false)
            && !fi.suspended
        {
            flux_groups
                .entry((
                    f.key.cluster.to_string(),
                    f.namespace().to_string(),
                    f.key.kind,
                ))
                .or_default()
                .push(f.clone());
        }
    }
    for ((cluster, ns, kind), mut objs) in flux_groups {
        objs.sort_by(|a, b| a.name().cmp(b.name()));
        let names = objs
            .iter()
            .map(|o| o.name().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        out.push(Issue {
            kind: IssueKind::FluxFailed,
            what: names,
            why: format!("{} failed", kind.kind_name()),
            detail: format!("Flux · {cluster} · {ns}"),
            target: objs.first().map(|o| o.key.clone()),
            weight: objs.len() as i64,
        });
    }

    // Usage-based issues (need metrics).
    let mut over_request: BTreeMap<(String, String, String), (usize, f64, ObjectKey)> =
        BTreeMap::new();
    for p in input.pods {
        let Some(pi) = p.pod() else { continue };
        if pi.phase != PodPhase::Running {
            continue;
        }
        let Some(u) = input.pod_usage.get(&(
            p.key.cluster.clone(),
            p.key.namespace.clone().unwrap_or_default(),
            p.key.name.clone(),
        )) else {
            continue;
        };
        // near a limit (≥ 90%)
        let mem_near = pi
            .limits
            .mem_bytes
            .filter(|l| *l > 0)
            .map(|l| u.mem_bytes as f64 / l as f64)
            .filter(|f| *f >= 0.9);
        let cpu_near = pi
            .limits
            .cpu_milli
            .filter(|l| *l > 0)
            .map(|l| u.cpu_milli as f64 / l as f64)
            .filter(|f| *f >= 0.9);
        if let Some(f) = mem_near.or(cpu_near) {
            let what = if mem_near.is_some() { "memory" } else { "CPU" };
            out.push(Issue {
                kind: IssueKind::NearLimit,
                what: p.name().to_string(),
                why: "near limit".into(),
                detail: format!(
                    "{} · {} · {} at {:.0}% of limit",
                    p.key.cluster,
                    p.namespace(),
                    what,
                    f * 100.0
                ),
                target: Some(p.key.clone()),
                weight: (f * 1000.0) as i64,
            });
            continue;
        }
        if let Some(r) = pi.requests.mem_bytes.filter(|r| *r > 0)
            && u.mem_bytes > r
        {
            let ratio = u.mem_bytes as f64 / r as f64;
            let e = over_request
                .entry((
                    workload_name(p),
                    p.key.cluster.to_string(),
                    p.namespace().to_string(),
                ))
                .or_insert((0, 0.0, p.key.clone()));
            e.0 += 1;
            if ratio > e.1 || (ratio == e.1 && p.key < e.2) {
                e.1 = ratio;
                e.2 = p.key.clone();
            }
        }
        if let Some(r) = pi.requests.cpu_milli.filter(|r| *r >= 100)
            && (u.cpu_milli as f64) < r as f64 * 0.1
        {
            out.push(Issue {
                kind: IssueKind::UnusedRequest,
                what: workload_name(p),
                why: "unused request".into(),
                detail: format!(
                    "{} · {} · uses {:.0}% of CPU request ({} of {})",
                    p.key.cluster,
                    p.namespace(),
                    u.cpu_milli as f64 * 100.0 / r as f64,
                    format_cpu(u.cpu_milli),
                    format_cpu(r)
                ),
                target: Some(p.key.clone()),
                weight: r as i64 - u.cpu_milli as i64,
            });
        }
    }
    for ((name, cluster, ns), (n, ratio, key)) in over_request {
        out.push(Issue {
            kind: IssueKind::OverRequest,
            what: name,
            why: "over memory request".into(),
            detail: format!(
                "{cluster} · {ns} · {n} {} using about {:.0}% of request",
                if n == 1 { "pod" } else { "pods" },
                ratio * 100.0
            ),
            target: Some(key),
            weight: (ratio * 100.0) as i64,
        });
    }

    // Clusters with little room left to schedule.
    for h in &report.clusters {
        if let Some(f) = h.memory.requested_fraction()
            && f >= 0.85
        {
            out.push(Issue {
                kind: IssueKind::RequestsHigh,
                what: h.cluster.to_string(),
                why: format!("memory {:.0}% requested", f * 100.0),
                detail: format!(
                    "little room left to schedule new pods ({} of {})",
                    format_mem(h.memory.requested),
                    format_mem(h.memory.allocatable)
                ),
                target: None,
                weight: (f * 100.0) as i64,
            });
        }
    }

    out.sort_by(|a, b| {
        a.kind
            .cmp(&b.kind)
            .then(b.weight.cmp(&a.weight))
            .then(a.what.cmp(&b.what))
    });
    // Keep the "unused request" tail short.
    let mut unused = 0;
    out.retain(|i| {
        if i.kind == IssueKind::UnusedRequest {
            unused += 1;
            unused <= 5
        } else {
            true
        }
    });
    out
}

/// Collects the inputs from the store and builds the report.
pub fn report_from_store(store: &Store, clusters: &[ClusterId], now: i64) -> HealthReport {
    let pods = store.list(clusters, Kind::Pod);
    let nodes = store.list(clusters, Kind::Node);
    let events = store.list(clusters, Kind::Event);
    let mut flux = Vec::new();
    for kind in Kind::FLUX {
        flux.extend(store.list(clusters, kind));
    }
    let pod_usage = store.pod_usage_map(clusters);
    let cluster_usage: HashMap<ClusterId, Usage> = clusters
        .iter()
        .filter_map(|c| store.cluster_usage(c).map(|u| (c.clone(), u)))
        .collect();
    build_report(&HealthInput {
        clusters,
        pods: &pods,
        nodes: &nodes,
        events: &events,
        flux: &flux,
        pod_usage: &pod_usage,
        cluster_usage: &cluster_usage,
        now,
    })
}

/// Bar colour for cluster-wide usage.
pub fn capacity_level(c: &Capacity) -> gauge::GaugeLevel {
    gauge::cluster_level(c.used_fraction().unwrap_or(0.0))
}

/// Whether a container is currently in a waiting state with this reason.
pub fn container_waiting(o: &Object, reason: &str) -> bool {
    o.pod().is_some_and(|p| {
        p.containers
            .iter()
            .any(|c| matches!(&c.state, ContainerState::Waiting { reason: r, .. } if r == reason))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::testutil::pod;
    use crate::object::{NodeInfo, OwnerRef, Resources};

    fn node(cluster: &str, name: &str, ready: bool) -> Arc<Object> {
        Arc::new(Object {
            key: ObjectKey::new(ClusterId::new(cluster), Kind::Node, None, name),
            uid: name.into(),
            resource_version: "1".into(),
            created: Some(0),
            labels: vec![],
            owners: vec![],
            data: ObjectData::Node(NodeInfo {
                ready,
                allocatable: Resources {
                    cpu_milli: Some(4000),
                    mem_bytes: Some(8 << 30),
                },
                ..Default::default()
            }),
        })
    }

    #[test]
    fn report_counts_and_ranking() {
        let clusters = vec![ClusterId::new("a"), ClusterId::new("b")];
        let mut crash = pod(
            "a",
            "payments",
            "payment-api-7d9f8c6b5-x2k4q",
            "CrashLoopBackOff",
        );
        crash.labels.clear();
        crash.owners = vec![OwnerRef {
            group: "apps".into(),
            kind: "ReplicaSet".into(),
            name: "payment-api-7d9f8c6b5".into(),
            uid: "rs".into(),
            controller: true,
        }];
        let mut crash_b = crash.clone();
        crash_b.key.cluster = ClusterId::new("b");
        let pods: Vec<Arc<Object>> = vec![
            Arc::new(crash),
            Arc::new(crash_b),
            Arc::new(pod("a", "checkout", "checkout-web-1", "Pending")),
            Arc::new(pod("a", "search", "indexer-0", "Running")),
            Arc::new(pod("b", "jobs", "report-1", "Completed")),
        ];
        let nodes = vec![node("a", "n1", true), node("b", "n2", false)];
        let report = build_report(&HealthInput {
            clusters: &clusters,
            pods: &pods,
            nodes: &nodes,
            events: &[],
            flux: &[],
            pod_usage: &HashMap::new(),
            cluster_usage: &HashMap::new(),
            now: 1_700_000_000,
        });
        assert_eq!(
            report.clusters[0].pods,
            PodCounts {
                ready: 1,
                not_ready: 1,
                pending: 1,
                completed: 0
            }
        );
        assert_eq!(report.clusters[1].nodes_ready, 0);
        assert_eq!(report.nodes_down, 1);
        assert_eq!(report.pods_not_ready, 2);
        // CrashLoop first (grouped over two clusters), then node, then pending.
        assert_eq!(report.issues[0].kind, IssueKind::CrashLoop);
        assert_eq!(report.issues[0].what, "payment-api");
        assert!(
            report.issues[0]
                .detail
                .starts_with("2 pods · a, b · payments")
        );
        assert_eq!(report.issues[1].kind, IssueKind::NodeNotReady);
        assert_eq!(report.issues[2].kind, IssueKind::Pending);
        // Namespace table: problems first.
        assert_eq!(report.by_namespace[0].namespace, "payments");
        assert_eq!(report.by_namespace[0].clusters.len(), 2);
        assert_eq!(report.by_cluster.len(), 5);
    }

    #[test]
    fn usage_issues() {
        let clusters = vec![ClusterId::new("a")];
        let mut p = pod("a", "ns", "api-1", "Running");
        if let ObjectData::Pod(pi) = &mut p.data {
            pi.requests = Resources {
                cpu_milli: Some(1000),
                mem_bytes: Some(100),
            };
            pi.limits = Resources {
                cpu_milli: None,
                mem_bytes: Some(1000),
            };
        }
        let mut near = pod("a", "ns", "indexer-0", "Running");
        if let ObjectData::Pod(pi) = &mut near.data {
            pi.requests = Resources {
                cpu_milli: Some(10),
                mem_bytes: Some(100),
            };
            pi.limits = Resources {
                cpu_milli: None,
                mem_bytes: Some(1000),
            };
        }
        let pods = vec![Arc::new(p), Arc::new(near)];
        let mut usage = HashMap::new();
        usage.insert(
            (ClusterId::new("a"), Arc::from("ns"), Arc::from("api-1")),
            Usage {
                cpu_milli: 5,
                mem_bytes: 160,
            },
        );
        usage.insert(
            (ClusterId::new("a"), Arc::from("ns"), Arc::from("indexer-0")),
            Usage {
                cpu_milli: 5,
                mem_bytes: 950,
            },
        );
        let report = build_report(&HealthInput {
            clusters: &clusters,
            pods: &pods,
            nodes: &[],
            events: &[],
            flux: &[],
            pod_usage: &usage,
            cluster_usage: &HashMap::new(),
            now: 0,
        });
        let kinds: Vec<_> = report.issues.iter().map(|i| i.kind).collect();
        assert_eq!(
            kinds,
            vec![
                IssueKind::OverRequest,
                IssueKind::NearLimit,
                IssueKind::UnusedRequest
            ]
        );
    }

    #[test]
    fn workload_names() {
        let mut p = pod("a", "ns", "web-5f6d7b8c9-qq2hn", "Running");
        p.labels.clear();
        p.owners = vec![OwnerRef {
            group: "apps".into(),
            kind: "ReplicaSet".into(),
            name: "web-5f6d7b8c9".into(),
            uid: "x".into(),
            controller: true,
        }];
        assert_eq!(workload_name(&p), "web");
        p.labels
            .push(("app.kubernetes.io/name".into(), "frontend".into()));
        assert_eq!(workload_name(&p), "frontend");
    }

    #[test]
    fn flux_failing_counts_objects_and_includes_sources() {
        use crate::object::FluxInfo;
        let store = Store::new();
        let c = ClusterId::new("a");
        let failed = |kind: Kind, name: &str| Object {
            key: ObjectKey::new(c.clone(), kind, Some("flux-system"), name),
            uid: name.into(),
            resource_version: "1".into(),
            created: Some(0),
            labels: vec![],
            owners: vec![],
            data: ObjectData::Flux(FluxInfo {
                ready: Some(false),
                suspended: false,
                ..Default::default()
            }),
        };
        store.replace_all(
            &c,
            Kind::Kustomization,
            vec![
                failed(Kind::Kustomization, "b"),
                failed(Kind::Kustomization, "a"),
            ],
        );
        store.replace_all(
            &c,
            Kind::GitRepository,
            vec![failed(Kind::GitRepository, "repo")],
        );
        let report = report_from_store(&store, std::slice::from_ref(&c), 0);
        assert_eq!(report.flux_failing, 3);
        let ks = report
            .issues
            .iter()
            .find(|i| i.why == "Kustomization failed")
            .unwrap();
        assert_eq!(ks.what, "a, b");
        assert!(
            report
                .issues
                .iter()
                .any(|i| i.why == "GitRepository failed")
        );
    }
}
