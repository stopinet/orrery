//! Compact, per-kind summaries of Kubernetes objects.
//!
//! Watchers convert full API objects into these summaries so the shared store stays
//! small (10k pods is a few MB) and views never parse JSON. The full object is fetched
//! on demand for the YAML tab.

use std::sync::Arc;

use crate::cluster::ClusterId;
use crate::kind::Kind;

/// Store key: `(cluster, kind, namespace, name)`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ObjectKey {
    pub cluster: ClusterId,
    pub kind: Kind,
    pub namespace: Option<Arc<str>>,
    pub name: Arc<str>,
}

impl ObjectKey {
    pub fn new(cluster: ClusterId, kind: Kind, namespace: Option<&str>, name: &str) -> Self {
        Self {
            cluster,
            kind,
            namespace: namespace.map(Arc::from),
            name: Arc::from(name),
        }
    }

    pub fn namespace(&self) -> &str {
        self.namespace.as_deref().unwrap_or("")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnerRef {
    /// API group (empty for the core group): a custom `Job` is not a batch Job.
    pub group: String,
    pub kind: String,
    pub name: String,
    pub uid: String,
    pub controller: bool,
}

/// CPU in millicores and memory in bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Resources {
    pub cpu_milli: Option<u64>,
    pub mem_bytes: Option<u64>,
}

impl Resources {
    /// Adds per-container values; a pod-level value is only known if every container
    /// sets it (otherwise it is `None`, matching how the scheduler sees it for limits).
    pub fn sum<'a>(items: impl IntoIterator<Item = &'a Resources>) -> Resources {
        let mut cpu = Some(0u64);
        let mut mem = Some(0u64);
        let mut any = false;
        for r in items {
            any = true;
            cpu = cpu.zip(r.cpu_milli).map(|(a, b)| a + b);
            mem = mem.zip(r.mem_bytes).map(|(a, b)| a + b);
        }
        if !any {
            return Resources::default();
        }
        Resources {
            cpu_milli: cpu,
            mem_bytes: mem,
        }
    }

    /// Like [`Resources::sum`] but treats missing values as zero, returning `None`
    /// only when no container sets the value. Used for requests.
    pub fn sum_partial<'a>(items: impl IntoIterator<Item = &'a Resources>) -> Resources {
        let mut out = Resources::default();
        for r in items {
            if let Some(c) = r.cpu_milli {
                *out.cpu_milli.get_or_insert(0) += c;
            }
            if let Some(m) = r.mem_bytes {
                *out.mem_bytes.get_or_insert(0) += m;
            }
        }
        out
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContainerState {
    Running {
        started_at: Option<i64>,
    },
    Waiting {
        reason: String,
        message: Option<String>,
    },
    Terminated {
        exit_code: i32,
        reason: String,
        finished_at: Option<i64>,
    },
    Unknown,
}

/// How a container runs within its pod.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContainerRole {
    /// Regular application container (`spec.containers`).
    App,
    /// Native sidecar (`spec.initContainers` with `restartPolicy: Always`).
    Sidecar,
    /// One-shot init container (`spec.initContainers` without `restartPolicy: Always`).
    Init,
}

impl ContainerRole {
    /// Whether the container runs alongside the pod's main workload.
    pub fn serves(self) -> bool {
        !matches!(self, Self::Init)
    }

    /// Short UI badge label (`None` for regular app containers).
    pub fn tag(self) -> Option<&'static str> {
        match self {
            Self::App => None,
            Self::Sidecar => Some("sidecar"),
            Self::Init => Some("init"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContainerInfo {
    pub name: String,
    pub image: String,
    pub role: ContainerRole,
    pub ready: bool,
    pub restarts: u32,
    pub state: ContainerState,
    /// Exit code and reason of the previous instance, if it terminated.
    pub last_terminated: Option<(i32, String)>,
    pub requests: Resources,
    pub limits: Resources,
    /// The TCP ports the container declares (the ones a forward can reach).
    pub ports: Vec<ContainerPort>,
}

impl ContainerInfo {
    /// Whether the container serves while the pod runs: an app container or
    /// native sidecar, not a one-shot init container.
    pub fn serves(&self) -> bool {
        self.role.serves()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContainerPort {
    pub port: u16,
    /// The port's name, when it has one (`http`, `metrics`).
    pub name: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PodPhase {
    Pending,
    Running,
    Succeeded,
    Failed,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PodInfo {
    pub phase: PodPhase,
    /// kubectl-style status (`Running`, `CrashLoopBackOff`, `OOMKilled`, `Completed`, ...).
    pub status: Arc<str>,
    pub ready: u16,
    pub total: u16,
    pub restarts: u32,
    pub node: Option<String>,
    pub pod_ip: Option<String>,
    pub qos: Option<String>,
    pub containers: Vec<ContainerInfo>,
    pub requests: Resources,
    pub limits: Resources,
    pub deleting: bool,
    /// Last state of some container was OOMKilled.
    pub oom_killed: bool,
    /// Ephemeral containers running with a terminal (debug containers),
    /// whose shell can be attached to again.
    pub attachable: Vec<String>,
    /// The ConfigMaps, Secrets and claims its spec uses (no labels: the
    /// pod's own are on the object).
    pub refs: PodRefs,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct WorkloadInfo {
    /// A Deployment whose rollout is paused (`spec.paused`).
    pub paused: bool,
    /// A StatefulSet or DaemonSet that replaces pods only when they are
    /// deleted (`updateStrategy.type: OnDelete`).
    pub on_delete: bool,
    pub desired: u32,
    pub ready: u32,
    pub current: u32,
    pub up_to_date: u32,
    pub available: u32,
    pub images: Vec<String>,
    /// For Jobs: succeeded / failed / active, completions target.
    pub succeeded: u32,
    pub failed: u32,
    pub active: u32,
    pub completions: Option<u32>,
    pub finished: Option<i64>,
    pub started: Option<i64>,
    /// For Jobs: `Complete` or `Failed` condition set.
    pub complete: bool,
    pub job_failed: bool,
    /// For CronJobs.
    pub schedule: Option<String>,
    pub suspend: bool,
    pub last_schedule: Option<i64>,
    /// Pod template requests summed per pod (for capacity views).
    pub selector: Vec<(String, String)>,
    /// What the pod template refers to (for the workload graph).
    pub refs: PodRefs,
}

/// A ConfigMap or Secret a pod template uses.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Ref {
    pub name: String,
    /// Every use is marked optional: pods start without it.
    pub optional: bool,
}

/// What a pod template refers to by name.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct PodRefs {
    pub config_maps: Vec<Ref>,
    pub secrets: Vec<Ref>,
    /// PersistentVolumeClaims mounted by name.
    pub claims: Vec<String>,
    /// StatefulSet volume claim templates: claims named `<template>-<set>-<ordinal>`.
    pub claim_templates: Vec<String>,
    /// Labels the template gives its pods (what Services select).
    pub labels: Vec<(String, String)>,
}

impl PodRefs {
    pub fn add_config_map(&mut self, name: &str, optional: bool) {
        add_ref(&mut self.config_maps, name, optional);
    }

    pub fn add_secret(&mut self, name: &str, optional: bool) {
        add_ref(&mut self.secrets, name, optional);
    }

    pub fn add_claim(&mut self, name: &str) {
        if !name.is_empty() && !self.claims.iter().any(|c| c == name) {
            self.claims.push(name.to_string());
        }
    }
}

/// Adds a use of `name`; it stays optional only while every use is.
fn add_ref(refs: &mut Vec<Ref>, name: &str, optional: bool) {
    if name.is_empty() {
        return;
    }
    match refs.iter_mut().find(|r| r.name == name) {
        Some(r) => r.optional &= optional,
        None => refs.push(Ref {
            name: name.to_string(),
            optional,
        }),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct NodeInfo {
    pub ready: bool,
    pub unschedulable: bool,
    pub roles: Vec<String>,
    pub version: String,
    pub internal_ip: Option<String>,
    pub allocatable: Resources,
    pub capacity: Resources,
    pub os_image: String,
    /// Reason / message of the Ready condition when not ready.
    pub not_ready_reason: Option<String>,
    pub ready_transition: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct EventInfo {
    pub warning: bool,
    pub reason: String,
    pub message: String,
    pub involved_kind: String,
    pub involved_name: String,
    pub involved_namespace: Option<String>,
    pub count: u32,
    pub last_seen: Option<i64>,
    pub source: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct ServiceInfo {
    pub type_: String,
    pub cluster_ip: Option<String>,
    pub external: Option<String>,
    pub ports: String,
    /// The TCP ports, which can be forwarded.
    pub tcp_ports: Vec<ContainerPort>,
    /// `spec.selector`: the pods this Service sends traffic to (empty when it has
    /// none, e.g. ExternalName or manually managed endpoints).
    pub selector: Vec<(String, String)>,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct IngressInfo {
    pub class: Option<String>,
    pub hosts: Vec<String>,
    pub address: Option<String>,
    /// Services it routes to (the default backend and every path), each once.
    pub backends: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Condition {
    pub type_: String,
    /// `True`, `False` or `Unknown`.
    pub status: String,
    pub reason: Option<String>,
    pub message: Option<String>,
    pub since: Option<i64>,
}

/// A reference to another Flux object (`sourceRef`, `dependsOn`).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct FluxRef {
    pub kind: String,
    pub namespace: Option<String>,
    pub name: String,
}

/// One object in a Kustomization's inventory.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct InventoryEntry {
    /// `None` for cluster-scoped objects.
    pub namespace: Option<String>,
    pub name: String,
    /// API group (empty for the core group).
    pub group: String,
    pub kind: String,
    pub version: String,
}

impl InventoryEntry {
    /// Parses an inventory id, `<namespace>_<name>_<group>_<kind>` (Flux's
    /// object-metadata id; namespace and group may be empty).
    pub fn parse(id: &str, version: &str) -> Option<InventoryEntry> {
        let (namespace, rest) = id.split_once('_')?;
        let (rest, kind) = rest.rsplit_once('_')?;
        let (name, group) = rest.rsplit_once('_')?;
        if name.is_empty() || kind.is_empty() {
            return None;
        }
        Some(InventoryEntry {
            namespace: (!namespace.is_empty()).then(|| namespace.to_string()),
            name: name.to_string(),
            group: group.to_string(),
            kind: kind.to_string(),
            version: version.to_string(),
        })
    }

    /// The Orrery kind of this entry, when it is one Orrery knows.
    pub fn orrery_kind(&self) -> Option<Kind> {
        Kind::from_group_kind(&self.group, &self.kind)
    }

    /// `apps/Deployment`, or `Service` for the core group.
    pub fn group_kind(&self) -> String {
        if self.group.is_empty() {
            self.kind.clone()
        } else {
            format!("{}/{}", self.group, self.kind)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct FluxInfo {
    pub ready: Option<bool>,
    pub reason: Option<String>,
    pub message: Option<String>,
    pub suspended: bool,
    /// Last applied (Kustomization, HelmRelease) or fetched (sources) revision.
    pub revision: Option<String>,
    pub attempted_revision: Option<String>,
    pub conditions: Vec<Condition>,
    /// Kustomization / HelmRelease source.
    pub source: Option<FluxRef>,
    pub depends_on: Vec<FluxRef>,
    pub interval: Option<String>,
    /// Kustomization path.
    pub path: Option<String>,
    /// HelmRelease chart and version constraint.
    pub chart: Option<String>,
    /// Source URL (Git, Helm and OCI repositories).
    pub url: Option<String>,
    /// Git branch / tag / semver, OCI tag.
    pub reference: Option<String>,
    /// Objects a Kustomization applied (`status.inventory`).
    pub inventory: Option<Vec<InventoryEntry>>,
    /// HelmRelease: installed chart version and its Helm release revision.
    pub chart_version: Option<String>,
    /// A HelmRepository of `type: oci`: Flux keeps no artifact for it and
    /// never reconciles it, so reconcile, suspend and resume do nothing.
    pub static_source: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ObjectData {
    Pod(PodInfo),
    Workload(WorkloadInfo),
    Node(NodeInfo),
    Event(EventInfo),
    Service(ServiceInfo),
    Ingress(IngressInfo),
    Namespace {
        phase: String,
    },
    /// ConfigMaps and Secrets are watched metadata-only.
    Meta,
    Flux(FluxInfo),
    /// Kinds without a dedicated summary (see [`crate::generic`]).
    Generic(crate::generic::GenericInfo),
}

/// Coarse status buckets used by the status tabs and the health page.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StatusClass {
    Ok,
    Problem,
    Pending,
    Completed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Object {
    pub key: ObjectKey,
    pub uid: String,
    pub resource_version: String,
    /// Creation timestamp, unix seconds.
    pub created: Option<i64>,
    pub labels: Vec<(String, String)>,
    pub owners: Vec<OwnerRef>,
    pub data: ObjectData,
}

impl Object {
    pub fn name(&self) -> &str {
        &self.key.name
    }

    pub fn namespace(&self) -> &str {
        self.key.namespace()
    }

    pub fn pod(&self) -> Option<&PodInfo> {
        match &self.data {
            ObjectData::Pod(p) => Some(p),
            _ => None,
        }
    }

    pub fn workload(&self) -> Option<&WorkloadInfo> {
        match &self.data {
            ObjectData::Workload(w) => Some(w),
            _ => None,
        }
    }

    pub fn node(&self) -> Option<&NodeInfo> {
        match &self.data {
            ObjectData::Node(n) => Some(n),
            _ => None,
        }
    }

    pub fn generic(&self) -> Option<&crate::generic::GenericInfo> {
        match &self.data {
            ObjectData::Generic(g) => Some(g),
            _ => None,
        }
    }

    /// The name shown in tables: Helm releases show the release, not its Secret.
    pub fn display_name(&self) -> &str {
        if self.key.kind == Kind::HelmChartRelease {
            self.label("name").unwrap_or(self.name())
        } else {
            self.name()
        }
    }

    pub fn event(&self) -> Option<&EventInfo> {
        match &self.data {
            ObjectData::Event(e) => Some(e),
            _ => None,
        }
    }

    pub fn controller(&self) -> Option<&OwnerRef> {
        self.owners
            .iter()
            .find(|o| o.controller)
            .or(self.owners.first())
    }

    pub fn label(&self, key: &str) -> Option<&str> {
        self.labels
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    /// Text for the Status column.
    pub fn status_text(&self) -> String {
        match &self.data {
            ObjectData::Pod(p) => {
                if p.deleting {
                    "Terminating".into()
                } else {
                    p.status.to_string()
                }
            }
            ObjectData::Workload(w) => match self.key.kind {
                Kind::Job => {
                    if w.complete {
                        "Complete".into()
                    } else if w.job_failed {
                        "Failed".into()
                    } else if w.active > 0 {
                        "Running".into()
                    } else {
                        "Pending".into()
                    }
                }
                Kind::CronJob => {
                    if w.suspend {
                        "Suspended".into()
                    } else if w.active > 0 {
                        "Active".into()
                    } else {
                        "Scheduled".into()
                    }
                }
                _ => {
                    if w.desired == 0 {
                        "Scaled to 0".into()
                    } else if w.ready >= w.desired && w.up_to_date >= w.desired {
                        "Ready".into()
                    } else if w.ready == 0 {
                        "Unavailable".into()
                    } else if w.up_to_date < w.desired {
                        "Progressing".into()
                    } else {
                        "Degraded".into()
                    }
                }
            },
            ObjectData::Node(n) => {
                let mut s = if n.ready {
                    "Ready".to_string()
                } else {
                    "NotReady".to_string()
                };
                if n.unschedulable {
                    s.push_str(", SchedulingDisabled");
                }
                s
            }
            ObjectData::Event(e) => if e.warning { "Warning" } else { "Normal" }.into(),
            ObjectData::Service(s) => s.type_.clone(),
            ObjectData::Ingress(_) => "Ready".into(),
            ObjectData::Namespace { phase } => phase.clone(),
            ObjectData::Meta => String::new(),
            ObjectData::Generic(g) => g.status.as_ref().map(|s| s.0.clone()).unwrap_or_default(),
            ObjectData::Flux(f) => {
                if f.suspended {
                    "Suspended".into()
                } else {
                    match f.ready {
                        Some(true) => "Ready".into(),
                        Some(false) => f.reason.clone().unwrap_or_else(|| "Failed".into()),
                        None => "Reconciling".into(),
                    }
                }
            }
        }
    }

    /// Bucket for the status tabs (All / Problems / Pending / Completed).
    pub fn status_class(&self) -> StatusClass {
        match &self.data {
            ObjectData::Pod(p) => pod_status_class(p),
            ObjectData::Workload(w) => match self.key.kind {
                Kind::Job => {
                    if w.complete {
                        StatusClass::Completed
                    } else if w.job_failed {
                        StatusClass::Problem
                    } else if w.active == 0 {
                        StatusClass::Pending
                    } else {
                        StatusClass::Ok
                    }
                }
                Kind::CronJob => StatusClass::Ok,
                _ => {
                    if w.desired == 0 || (w.ready >= w.desired && w.up_to_date >= w.desired) {
                        StatusClass::Ok
                    } else if w.ready > 0 {
                        // Rolling out or scaling up: some replicas serve traffic.
                        StatusClass::Pending
                    } else {
                        StatusClass::Problem
                    }
                }
            },
            ObjectData::Node(n) => {
                if n.ready {
                    StatusClass::Ok
                } else {
                    StatusClass::Problem
                }
            }
            ObjectData::Event(e) => {
                if e.warning {
                    StatusClass::Problem
                } else {
                    StatusClass::Ok
                }
            }
            ObjectData::Flux(f) => match (f.suspended, f.ready) {
                (true, _) => StatusClass::Ok,
                (_, Some(true)) => StatusClass::Ok,
                (_, Some(false)) => StatusClass::Problem,
                (_, None) => StatusClass::Pending,
            },
            ObjectData::Namespace { phase } if phase == "Terminating" => StatusClass::Pending,
            ObjectData::Generic(g) => g.status.as_ref().map(|s| s.1).unwrap_or(StatusClass::Ok),
            _ => StatusClass::Ok,
        }
    }
}

/// Classifies a pod for tabs and the health page.
pub fn pod_status_class(p: &PodInfo) -> StatusClass {
    match p.phase {
        PodPhase::Succeeded => StatusClass::Completed,
        PodPhase::Failed => {
            if &*p.status == "Completed" {
                StatusClass::Completed
            } else {
                StatusClass::Problem
            }
        }
        PodPhase::Pending => {
            if is_problem_reason(&p.status) {
                StatusClass::Problem
            } else {
                StatusClass::Pending
            }
        }
        PodPhase::Running => {
            if p.deleting || (p.ready >= p.total && !is_problem_reason(&p.status)) {
                StatusClass::Ok
            } else {
                StatusClass::Problem
            }
        }
        PodPhase::Unknown => StatusClass::Problem,
    }
}

/// Container waiting / terminated reasons that mean something is broken.
pub fn is_problem_reason(reason: &str) -> bool {
    matches!(
        reason,
        "CrashLoopBackOff"
            | "Error"
            | "OOMKilled"
            | "ImagePullBackOff"
            | "ErrImagePull"
            | "InvalidImageName"
            | "CreateContainerConfigError"
            | "CreateContainerError"
            | "RunContainerError"
            | "ContainerCannotRun"
            | "Evicted"
            | "Unknown"
            | "NotReady"
    ) || reason.starts_with("Init:Error")
        || reason.starts_with("Init:CrashLoopBackOff")
        || reason.starts_with("Init:ImagePull")
        || reason.starts_with("Init:ErrImagePull")
}

#[cfg(test)]
pub(crate) mod testutil {
    use super::*;

    pub fn pod(cluster: &str, ns: &str, name: &str, status: &str) -> Object {
        let (phase, ready) = match status {
            "Running" => (PodPhase::Running, 1),
            "Pending" | "ContainerCreating" => (PodPhase::Pending, 0),
            "Completed" => (PodPhase::Succeeded, 0),
            "CrashLoopBackOff" | "OOMKilled" | "Error" => (PodPhase::Running, 0),
            _ => (PodPhase::Unknown, 0),
        };
        Object {
            key: ObjectKey::new(ClusterId::new(cluster), Kind::Pod, Some(ns), name),
            uid: format!("uid-{cluster}-{ns}-{name}"),
            resource_version: "1".into(),
            created: Some(1_700_000_000),
            labels: vec![("app".into(), name.split('-').next().unwrap_or(name).into())],
            owners: vec![],
            data: ObjectData::Pod(PodInfo {
                phase,
                status: Arc::from(status),
                ready,
                total: 1,
                restarts: 0,
                node: Some("node-1".into()),
                pod_ip: None,
                qos: None,
                containers: vec![],
                requests: Resources::default(),
                limits: Resources::default(),
                deleting: false,
                oom_killed: status == "OOMKilled",
                attachable: Vec::new(),
                refs: PodRefs::default(),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testutil::pod;
    use super::*;

    #[test]
    fn native_sidecars_serve_and_regular_init_containers_do_not() {
        let container = |role, state| ContainerInfo {
            name: "c".into(),
            image: String::new(),
            role,
            ready: true,
            restarts: 0,
            state,
            last_terminated: None,
            requests: Resources::default(),
            limits: Resources::default(),
            ports: Vec::new(),
        };
        let running = || ContainerState::Running { started_at: None };
        let done = || ContainerState::Terminated {
            exit_code: 0,
            reason: "Completed".into(),
            finished_at: None,
        };
        assert!(container(ContainerRole::App, running()).serves());
        assert!(
            container(ContainerRole::App, done()).serves(),
            "an app container, even stopped"
        );
        assert!(
            container(ContainerRole::Sidecar, running()).serves(),
            "a native sidecar"
        );
        assert!(
            container(ContainerRole::Sidecar, done()).serves(),
            "a native sidecar, even while restarting"
        );
        assert!(!container(ContainerRole::Init, running()).serves());
        assert!(!container(ContainerRole::Init, done()).serves());
        assert_eq!(ContainerRole::App.tag(), None);
        assert_eq!(ContainerRole::Sidecar.tag(), Some("sidecar"));
        assert_eq!(ContainerRole::Init.tag(), Some("init"));
    }

    #[test]
    fn pod_classes() {
        assert_eq!(
            pod("c", "ns", "a", "Running").status_class(),
            StatusClass::Ok
        );
        assert_eq!(
            pod("c", "ns", "a", "CrashLoopBackOff").status_class(),
            StatusClass::Problem
        );
        assert_eq!(
            pod("c", "ns", "a", "Pending").status_class(),
            StatusClass::Pending
        );
        assert_eq!(
            pod("c", "ns", "a", "Completed").status_class(),
            StatusClass::Completed
        );
    }

    #[test]
    fn resource_sums() {
        let a = Resources {
            cpu_milli: Some(100),
            mem_bytes: Some(10),
        };
        let b = Resources {
            cpu_milli: None,
            mem_bytes: Some(5),
        };
        assert_eq!(
            Resources::sum([&a, &b]),
            Resources {
                cpu_milli: None,
                mem_bytes: Some(15)
            }
        );
        assert_eq!(
            Resources::sum_partial([&a, &b]),
            Resources {
                cpu_milli: Some(100),
                mem_bytes: Some(15)
            }
        );
        assert_eq!(Resources::sum(std::iter::empty()), Resources::default());
    }
}
