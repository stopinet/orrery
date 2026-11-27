//! Resource kinds Orrery knows how to show.
//!
//! Built-in kinds are enum variants described by a static [`KindMeta`] table.
//! Custom resources discovered at runtime are [`Kind::Custom`] with an id into the
//! [`crate::custom`] registry, which hands out `'static` metadata as well, so every
//! kind answers the same questions (title, plural, scope, sidebar section).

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

/// Sidebar section a kind belongs to (also the page breadcrumb).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Section {
    Cluster,
    GitOps,
    Workloads,
    Helm,
    Networking,
    Configuration,
    Storage,
    AccessControl,
    CustomResources,
    Administration,
}

impl Section {
    pub fn title(self) -> &'static str {
        match self {
            Section::Cluster => "Cluster",
            Section::GitOps => "GitOps",
            Section::Workloads => "Workloads",
            Section::Helm => "Helm",
            Section::Networking => "Networking",
            Section::Configuration => "Configuration",
            Section::Storage => "Storage",
            Section::AccessControl => "Access Control",
            Section::CustomResources => "Custom Resources",
            Section::Administration => "Administration",
        }
    }
}

/// Static description of a kind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KindMeta {
    /// API group (`""` for core).
    pub group: &'static str,
    /// API version for built-in kinds; empty when discovery picks it per cluster.
    pub version: &'static str,
    /// Kubernetes kind name.
    pub kind: &'static str,
    /// Resource (plural) name in the API path.
    pub plural: &'static str,
    /// Plural shown in the sidebar and page title.
    pub title: &'static str,
    /// Short label for palette pills.
    pub short: &'static str,
    /// Stable identifier (navigation, tests).
    pub slug: &'static str,
    pub namespaced: bool,
    pub section: Section,
}

#[allow(clippy::too_many_arguments)] // a table row, read positionally
const fn m(
    group: &'static str,
    version: &'static str,
    kind: &'static str,
    plural: &'static str,
    title: &'static str,
    short: &'static str,
    namespaced: bool,
    section: Section,
) -> KindMeta {
    KindMeta {
        group,
        version,
        kind,
        plural,
        title,
        short,
        slug: plural,
        namespaced,
        section,
    }
}

/// The kinds Orrery shows. Flux kinds are only offered when discovery finds their
/// CRDs; custom kinds come from discovery.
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
    Lease,
    Service,
    Ingress,
    EndpointSlice,
    NetworkPolicy,
    ConfigMap,
    Secret,
    HorizontalPodAutoscaler,
    PodDisruptionBudget,
    PersistentVolumeClaim,
    PersistentVolume,
    StorageClass,
    ServiceAccount,
    Role,
    ClusterRole,
    RoleBinding,
    ClusterRoleBinding,
    CustomResourceDefinition,
    ValidatingWebhook,
    MutatingWebhook,
    PriorityClass,
    /// A Helm release, read from the labels of Helm's release Secrets.
    HelmChartRelease,
    Kustomization,
    HelmRelease,
    GitRepository,
    HelmRepository,
    OciRepository,
    /// A custom resource kind, registered at runtime (see [`crate::custom`]).
    Custom(u32),
}

use Section as S;

impl Kind {
    /// Every built-in kind (custom kinds are not listed).
    pub const ALL: [Kind; 37] = [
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
        Kind::Lease,
        Kind::Service,
        Kind::Ingress,
        Kind::EndpointSlice,
        Kind::NetworkPolicy,
        Kind::ConfigMap,
        Kind::Secret,
        Kind::HorizontalPodAutoscaler,
        Kind::PodDisruptionBudget,
        Kind::PersistentVolumeClaim,
        Kind::PersistentVolume,
        Kind::StorageClass,
        Kind::ServiceAccount,
        Kind::Role,
        Kind::ClusterRole,
        Kind::RoleBinding,
        Kind::ClusterRoleBinding,
        Kind::CustomResourceDefinition,
        Kind::ValidatingWebhook,
        Kind::MutatingWebhook,
        Kind::PriorityClass,
        Kind::HelmChartRelease,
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

    /// Kinds the command palette watches (and searches) while it is open. Other
    /// kinds are searched too when a table already loaded them (see
    /// [`Kind::palette_searchable`]).
    pub const SEARCHABLE: [Kind; 13] = [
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
        Kind::HelmChartRelease,
    ];

    /// Whether palette search includes this kind once its objects are loaded.
    /// Events, endpoint slices, leases and replica sets have generated names
    /// that would crowd out the objects people look for.
    pub fn palette_searchable(self) -> bool {
        !matches!(
            self,
            Kind::Event | Kind::EndpointSlice | Kind::Lease | Kind::ReplicaSet
        )
    }

    pub fn meta(self) -> &'static KindMeta {
        static POD: KindMeta = m("", "v1", "Pod", "pods", "Pods", "Pod", true, S::Workloads);
        static DEPLOY: KindMeta = m(
            "apps",
            "v1",
            "Deployment",
            "deployments",
            "Deployments",
            "Deploy",
            true,
            S::Workloads,
        );
        static RS: KindMeta = m(
            "apps",
            "v1",
            "ReplicaSet",
            "replicasets",
            "ReplicaSets",
            "RS",
            true,
            S::Workloads,
        );
        static DS: KindMeta = m(
            "apps",
            "v1",
            "DaemonSet",
            "daemonsets",
            "DaemonSets",
            "DS",
            true,
            S::Workloads,
        );
        static STS: KindMeta = m(
            "apps",
            "v1",
            "StatefulSet",
            "statefulsets",
            "StatefulSets",
            "STS",
            true,
            S::Workloads,
        );
        static JOB: KindMeta = m(
            "batch",
            "v1",
            "Job",
            "jobs",
            "Jobs",
            "Job",
            true,
            S::Workloads,
        );
        static CRON: KindMeta = m(
            "batch",
            "v1",
            "CronJob",
            "cronjobs",
            "CronJobs",
            "CronJob",
            true,
            S::Workloads,
        );
        static NODE: KindMeta = m(
            "",
            "v1",
            "Node",
            "nodes",
            "Nodes",
            "Node",
            false,
            S::Cluster,
        );
        static NS: KindMeta = m(
            "",
            "v1",
            "Namespace",
            "namespaces",
            "Namespaces",
            "NS",
            false,
            S::Cluster,
        );
        static EVENT: KindMeta = m(
            "",
            "v1",
            "Event",
            "events",
            "Events",
            "Event",
            true,
            S::Cluster,
        );
        static LEASE: KindMeta = m(
            "coordination.k8s.io",
            "v1",
            "Lease",
            "leases",
            "Leases",
            "Lease",
            true,
            S::Cluster,
        );
        static SVC: KindMeta = m(
            "",
            "v1",
            "Service",
            "services",
            "Services",
            "Service",
            true,
            S::Networking,
        );
        static ING: KindMeta = m(
            "networking.k8s.io",
            "v1",
            "Ingress",
            "ingresses",
            "Ingresses",
            "Ingress",
            true,
            S::Networking,
        );
        static EPS: KindMeta = m(
            "discovery.k8s.io",
            "v1",
            "EndpointSlice",
            "endpointslices",
            "Endpoints",
            "EPSlice",
            true,
            S::Networking,
        );
        static NETPOL: KindMeta = m(
            "networking.k8s.io",
            "v1",
            "NetworkPolicy",
            "networkpolicies",
            "Network policies",
            "NetPol",
            true,
            S::Networking,
        );
        static CM: KindMeta = m(
            "",
            "v1",
            "ConfigMap",
            "configmaps",
            "ConfigMaps",
            "ConfigMap",
            true,
            S::Configuration,
        );
        static SECRET: KindMeta = m(
            "",
            "v1",
            "Secret",
            "secrets",
            "Secrets",
            "Secret",
            true,
            S::Configuration,
        );
        static HPA: KindMeta = m(
            "autoscaling",
            "v2",
            "HorizontalPodAutoscaler",
            "horizontalpodautoscalers",
            "Autoscalers",
            "HPA",
            true,
            S::Configuration,
        );
        static PDB: KindMeta = m(
            "policy",
            "v1",
            "PodDisruptionBudget",
            "poddisruptionbudgets",
            "Disruption budgets",
            "PDB",
            true,
            S::Configuration,
        );
        static PVC: KindMeta = m(
            "",
            "v1",
            "PersistentVolumeClaim",
            "persistentvolumeclaims",
            "Volume claims",
            "PVC",
            true,
            S::Storage,
        );
        static PV: KindMeta = m(
            "",
            "v1",
            "PersistentVolume",
            "persistentvolumes",
            "Volumes",
            "PV",
            false,
            S::Storage,
        );
        static SC: KindMeta = m(
            "storage.k8s.io",
            "v1",
            "StorageClass",
            "storageclasses",
            "Storage classes",
            "SC",
            false,
            S::Storage,
        );
        static SA: KindMeta = m(
            "",
            "v1",
            "ServiceAccount",
            "serviceaccounts",
            "Service accounts",
            "SA",
            true,
            S::AccessControl,
        );
        static ROLE: KindMeta = m(
            "rbac.authorization.k8s.io",
            "v1",
            "Role",
            "roles",
            "Roles",
            "Role",
            true,
            S::AccessControl,
        );
        static CROLE: KindMeta = m(
            "rbac.authorization.k8s.io",
            "v1",
            "ClusterRole",
            "clusterroles",
            "Cluster roles",
            "CRole",
            false,
            S::AccessControl,
        );
        static RB: KindMeta = m(
            "rbac.authorization.k8s.io",
            "v1",
            "RoleBinding",
            "rolebindings",
            "Role bindings",
            "RB",
            true,
            S::AccessControl,
        );
        static CRB: KindMeta = m(
            "rbac.authorization.k8s.io",
            "v1",
            "ClusterRoleBinding",
            "clusterrolebindings",
            "Cluster role bindings",
            "CRB",
            false,
            S::AccessControl,
        );
        static CRD: KindMeta = m(
            "apiextensions.k8s.io",
            "v1",
            "CustomResourceDefinition",
            "customresourcedefinitions",
            "CRDs",
            "CRD",
            false,
            S::Administration,
        );
        static VWH: KindMeta = m(
            "admissionregistration.k8s.io",
            "v1",
            "ValidatingWebhookConfiguration",
            "validatingwebhookconfigurations",
            "Webhooks",
            "VWebhook",
            false,
            S::Administration,
        );
        static MWH: KindMeta = m(
            "admissionregistration.k8s.io",
            "v1",
            "MutatingWebhookConfiguration",
            "mutatingwebhookconfigurations",
            "Mutating webhooks",
            "MWebhook",
            false,
            S::Administration,
        );
        static PC: KindMeta = m(
            "scheduling.k8s.io",
            "v1",
            "PriorityClass",
            "priorityclasses",
            "Priority classes",
            "PC",
            false,
            S::Administration,
        );
        // Helm stores each release revision as a Secret labelled owner=helm.
        static HELM: KindMeta = KindMeta {
            group: "",
            version: "v1",
            kind: "Secret",
            plural: "secrets",
            title: "Releases",
            short: "Release",
            slug: "helm-releases",
            namespaced: true,
            section: S::Helm,
        };
        static KS: KindMeta = m(
            "kustomize.toolkit.fluxcd.io",
            "",
            "Kustomization",
            "kustomizations",
            "Kustomizations",
            "Ks",
            true,
            S::GitOps,
        );
        static HR: KindMeta = m(
            "helm.toolkit.fluxcd.io",
            "",
            "HelmRelease",
            "helmreleases",
            "HelmReleases",
            "HR",
            true,
            S::GitOps,
        );
        static GIT: KindMeta = m(
            "source.toolkit.fluxcd.io",
            "",
            "GitRepository",
            "gitrepositories",
            "Git repositories",
            "GitRepo",
            true,
            S::GitOps,
        );
        static HREPO: KindMeta = m(
            "source.toolkit.fluxcd.io",
            "",
            "HelmRepository",
            "helmrepositories",
            "Helm repositories",
            "HelmRepo",
            true,
            S::GitOps,
        );
        static OCI: KindMeta = m(
            "source.toolkit.fluxcd.io",
            "",
            "OCIRepository",
            "ocirepositories",
            "OCI repositories",
            "OCIRepo",
            true,
            S::GitOps,
        );
        match self {
            Kind::Pod => &POD,
            Kind::Deployment => &DEPLOY,
            Kind::ReplicaSet => &RS,
            Kind::DaemonSet => &DS,
            Kind::StatefulSet => &STS,
            Kind::Job => &JOB,
            Kind::CronJob => &CRON,
            Kind::Node => &NODE,
            Kind::Namespace => &NS,
            Kind::Event => &EVENT,
            Kind::Lease => &LEASE,
            Kind::Service => &SVC,
            Kind::Ingress => &ING,
            Kind::EndpointSlice => &EPS,
            Kind::NetworkPolicy => &NETPOL,
            Kind::ConfigMap => &CM,
            Kind::Secret => &SECRET,
            Kind::HorizontalPodAutoscaler => &HPA,
            Kind::PodDisruptionBudget => &PDB,
            Kind::PersistentVolumeClaim => &PVC,
            Kind::PersistentVolume => &PV,
            Kind::StorageClass => &SC,
            Kind::ServiceAccount => &SA,
            Kind::Role => &ROLE,
            Kind::ClusterRole => &CROLE,
            Kind::RoleBinding => &RB,
            Kind::ClusterRoleBinding => &CRB,
            Kind::CustomResourceDefinition => &CRD,
            Kind::ValidatingWebhook => &VWH,
            Kind::MutatingWebhook => &MWH,
            Kind::PriorityClass => &PC,
            Kind::HelmChartRelease => &HELM,
            Kind::Kustomization => &KS,
            Kind::HelmRelease => &HR,
            Kind::GitRepository => &GIT,
            Kind::HelmRepository => &HREPO,
            Kind::OciRepository => &OCI,
            Kind::Custom(id) => crate::custom::meta(id),
        }
    }

    /// The kind serving `group`/`kind` objects: built-in kinds first, then
    /// registered custom resources. Helm releases are Secrets, so a Secret
    /// reference resolves to [`Kind::Secret`].
    pub fn from_group_kind(group: &str, kind: &str) -> Option<Kind> {
        Kind::ALL
            .iter()
            .copied()
            .filter(|k| *k != Kind::HelmChartRelease)
            .find(|k| {
                let m = k.meta();
                m.group == group && m.kind == kind
            })
            .or_else(|| crate::custom::lookup(group, kind))
    }

    /// API group and the Kubernetes kind name.
    pub fn group_kind(self) -> (&'static str, &'static str) {
        let m = self.meta();
        (m.group, m.kind)
    }

    pub fn title(self) -> &'static str {
        self.meta().title
    }

    pub fn short(self) -> &'static str {
        self.meta().short
    }

    pub fn kind_name(self) -> &'static str {
        self.meta().kind
    }

    pub fn namespaced(self) -> bool {
        self.meta().namespaced
    }

    pub fn section(self) -> Section {
        self.meta().section
    }

    pub fn slug(self) -> &'static str {
        self.meta().slug
    }

    pub fn is_flux(self) -> bool {
        Self::FLUX.contains(&self)
    }

    pub fn is_custom(self) -> bool {
        matches!(self, Kind::Custom(_))
    }

    /// Kinds whose availability depends on discovery (Flux and custom kinds).
    pub fn is_optional(self) -> bool {
        self.is_flux() || self.is_custom()
    }

    /// List views that need only metadata use metadata-only watches. ConfigMaps and
    /// Secrets also never transfer their values this way (Helm releases are Secrets).
    pub fn metadata_only(self) -> bool {
        matches!(
            self,
            Kind::ConfigMap | Kind::Secret | Kind::HelmChartRelease
        )
    }

    /// Kinds shown in one table: a page for `self` also lists its cluster-scoped
    /// counterpart (Roles with ClusterRoles, Webhooks of both types).
    pub fn page_kinds(self) -> &'static [Kind] {
        match self {
            Kind::Role => &[Kind::Role, Kind::ClusterRole],
            Kind::RoleBinding => &[Kind::RoleBinding, Kind::ClusterRoleBinding],
            Kind::ValidatingWebhook => &[Kind::ValidatingWebhook, Kind::MutatingWebhook],
            _ => self.single(),
        }
    }

    fn single(self) -> &'static [Kind] {
        // `Kind::ALL` holds every built-in kind; custom kinds are leaked by the
        // registry so a one-element slice of them is 'static too.
        match Self::ALL.iter().position(|k| *k == self) {
            Some(i) => &Self::ALL[i..=i],
            None => crate::custom::single(self),
        }
    }

    /// The page (and sidebar item) an object of this kind belongs to.
    pub fn page_kind(self) -> Kind {
        match self {
            Kind::ClusterRole => Kind::Role,
            Kind::ClusterRoleBinding => Kind::RoleBinding,
            Kind::MutatingWebhook => Kind::ValidatingWebhook,
            k => k,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs_are_unique() {
        let mut seen = std::collections::HashSet::new();
        for k in Kind::ALL {
            assert!(seen.insert(k.slug()), "{k:?}");
        }
    }

    #[test]
    fn page_kinds_group_cluster_scoped_counterparts() {
        assert_eq!(Kind::Role.page_kinds(), &[Kind::Role, Kind::ClusterRole]);
        assert_eq!(Kind::Pod.page_kinds(), &[Kind::Pod]);
        assert_eq!(Kind::Lease.page_kinds(), &[Kind::Lease]);
        assert_eq!(Kind::ClusterRole.page_kind(), Kind::Role);
    }
}
