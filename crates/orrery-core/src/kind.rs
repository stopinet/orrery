//! Resource kinds Orrery knows how to show.

/// Group/version/kind. The version is resolved per cluster by discovery.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Gvk {
    pub group: String,
    pub version: String,
    pub kind: String,
}

impl Gvk {
    pub fn new(group: &str, version: &str, kind: &str) -> Self {
        Self {
            group: group.into(),
            version: version.into(),
            kind: kind.into(),
        }
    }

    pub fn api_version(&self) -> String {
        if self.group.is_empty() {
            self.version.clone()
        } else {
            format!("{}/{}", self.group, self.version)
        }
    }
}

/// The kinds shown in the sidebar. Flux kinds are only offered when discovery
/// finds their CRDs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Kind {
    Pod,
    Deployment,
    ReplicaSet,
    DaemonSet,
    StatefulSet,
    Job,
    CronJob,
    Node,
    Namespace,
    Event,
    Service,
    Ingress,
    ConfigMap,
    Secret,
    Kustomization,
    HelmRelease,
    GitRepository,
    HelmRepository,
    OciRepository,
}

impl Kind {
    pub const ALL: [Kind; 19] = [
        Kind::Pod,
        Kind::Deployment,
        Kind::ReplicaSet,
        Kind::DaemonSet,
        Kind::StatefulSet,
        Kind::Job,
        Kind::CronJob,
        Kind::Node,
        Kind::Namespace,
        Kind::Event,
        Kind::Service,
        Kind::Ingress,
        Kind::ConfigMap,
        Kind::Secret,
        Kind::Kustomization,
        Kind::HelmRelease,
        Kind::GitRepository,
        Kind::HelmRepository,
        Kind::OciRepository,
    ];

    pub const WORKLOADS: [Kind; 7] = [
        Kind::Deployment,
        Kind::Pod,
        Kind::ReplicaSet,
        Kind::DaemonSet,
        Kind::StatefulSet,
        Kind::Job,
        Kind::CronJob,
    ];

    pub const FLUX: [Kind; 5] = [
        Kind::Kustomization,
        Kind::HelmRelease,
        Kind::GitRepository,
        Kind::HelmRepository,
        Kind::OciRepository,
    ];

    /// Kinds the command palette searches.
    pub const SEARCHABLE: [Kind; 12] = [
        Kind::Deployment,
        Kind::Pod,
        Kind::StatefulSet,
        Kind::DaemonSet,
        Kind::Job,
        Kind::CronJob,
        Kind::Service,
        Kind::Ingress,
        Kind::ConfigMap,
        Kind::Secret,
        Kind::Node,
        Kind::Namespace,
    ];

    /// API group and the Kubernetes kind name.
    pub fn group_kind(self) -> (&'static str, &'static str) {
        match self {
            Kind::Pod => ("", "Pod"),
            Kind::Deployment => ("apps", "Deployment"),
            Kind::ReplicaSet => ("apps", "ReplicaSet"),
            Kind::DaemonSet => ("apps", "DaemonSet"),
            Kind::StatefulSet => ("apps", "StatefulSet"),
            Kind::Job => ("batch", "Job"),
            Kind::CronJob => ("batch", "CronJob"),
            Kind::Node => ("", "Node"),
            Kind::Namespace => ("", "Namespace"),
            Kind::Event => ("", "Event"),
            Kind::Service => ("", "Service"),
            Kind::Ingress => ("networking.k8s.io", "Ingress"),
            Kind::ConfigMap => ("", "ConfigMap"),
            Kind::Secret => ("", "Secret"),
            Kind::Kustomization => ("kustomize.toolkit.fluxcd.io", "Kustomization"),
            Kind::HelmRelease => ("helm.toolkit.fluxcd.io", "HelmRelease"),
            Kind::GitRepository => ("source.toolkit.fluxcd.io", "GitRepository"),
            Kind::HelmRepository => ("source.toolkit.fluxcd.io", "HelmRepository"),
            Kind::OciRepository => ("source.toolkit.fluxcd.io", "OCIRepository"),
        }
    }

    /// Plural shown in the sidebar and page title.
    pub fn title(self) -> &'static str {
        match self {
            Kind::Pod => "Pods",
            Kind::Deployment => "Deployments",
            Kind::ReplicaSet => "ReplicaSets",
            Kind::DaemonSet => "DaemonSets",
            Kind::StatefulSet => "StatefulSets",
            Kind::Job => "Jobs",
            Kind::CronJob => "CronJobs",
            Kind::Node => "Nodes",
            Kind::Namespace => "Namespaces",
            Kind::Event => "Events",
            Kind::Service => "Services",
            Kind::Ingress => "Ingresses",
            Kind::ConfigMap => "ConfigMaps",
            Kind::Secret => "Secrets",
            Kind::Kustomization => "Kustomizations",
            Kind::HelmRelease => "HelmReleases",
            Kind::GitRepository => "Git repositories",
            Kind::HelmRepository => "Helm repositories",
            Kind::OciRepository => "OCI repositories",
        }
    }

    /// Short label for palette result pills.
    pub fn short(self) -> &'static str {
        match self {
            Kind::Pod => "Pod",
            Kind::Deployment => "Deploy",
            Kind::ReplicaSet => "RS",
            Kind::DaemonSet => "DS",
            Kind::StatefulSet => "STS",
            Kind::Job => "Job",
            Kind::CronJob => "CronJob",
            Kind::Node => "Node",
            Kind::Namespace => "NS",
            Kind::Event => "Event",
            Kind::Service => "Service",
            Kind::Ingress => "Ingress",
            Kind::ConfigMap => "ConfigMap",
            Kind::Secret => "Secret",
            Kind::Kustomization => "Ks",
            Kind::HelmRelease => "HR",
            Kind::GitRepository => "GitRepo",
            Kind::HelmRepository => "HelmRepo",
            Kind::OciRepository => "OCIRepo",
        }
    }

    pub fn kind_name(self) -> &'static str {
        self.group_kind().1
    }

    pub fn namespaced(self) -> bool {
        !matches!(self, Kind::Node | Kind::Namespace)
    }

    pub fn is_flux(self) -> bool {
        Self::FLUX.contains(&self)
    }

    /// List views that need only metadata use metadata-only watches. ConfigMaps and
    /// Secrets also never transfer their values this way.
    pub fn metadata_only(self) -> bool {
        matches!(self, Kind::ConfigMap | Kind::Secret)
    }

    /// Stable lower-case identifier (used in navigation and tests).
    pub fn slug(self) -> &'static str {
        match self {
            Kind::Pod => "pods",
            Kind::Deployment => "deployments",
            Kind::ReplicaSet => "replicasets",
            Kind::DaemonSet => "daemonsets",
            Kind::StatefulSet => "statefulsets",
            Kind::Job => "jobs",
            Kind::CronJob => "cronjobs",
            Kind::Node => "nodes",
            Kind::Namespace => "namespaces",
            Kind::Event => "events",
            Kind::Service => "services",
            Kind::Ingress => "ingresses",
            Kind::ConfigMap => "configmaps",
            Kind::Secret => "secrets",
            Kind::Kustomization => "kustomizations",
            Kind::HelmRelease => "helmreleases",
            Kind::GitRepository => "gitrepositories",
            Kind::HelmRepository => "helmrepositories",
            Kind::OciRepository => "ocirepositories",
        }
    }
}
