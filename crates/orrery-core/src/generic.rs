//! Generic table rows for kinds without a dedicated summary type.
//!
//! Most kinds beyond workloads only need "a few columns of text": converters fill a
//! [`GenericInfo`] with one [`FieldValue`] per [`FieldSpec`] of the kind, an optional
//! status and detail lines. Custom resources use the same shape, with their fields
//! taken from the CRD's printer columns.

use crate::kind::Kind;
use crate::object::StatusClass;

/// One kind-specific column.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FieldSpec {
    pub title: &'static str,
    pub width: f32,
    /// Right-aligned and sorted numerically.
    pub numeric: bool,
}

const fn f(title: &'static str, width: f32) -> FieldSpec {
    FieldSpec {
        title,
        width,
        numeric: false,
    }
}

const fn n(title: &'static str, width: f32) -> FieldSpec {
    FieldSpec {
        title,
        width,
        numeric: true,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FieldValue {
    Text(String),
    /// Monospace (names, addresses, selectors).
    Mono(String),
    /// Text in the warning colour.
    Warn(String),
    Num(i64),
    Bytes(Option<u64>),
    /// Unix seconds, shown as an age.
    Time(Option<i64>),
    Empty,
}

impl FieldValue {
    /// Plain text used by filters and the detail page.
    pub fn text(&self, now: i64) -> String {
        match self {
            FieldValue::Text(s) | FieldValue::Mono(s) | FieldValue::Warn(s) => s.clone(),
            FieldValue::Num(v) => v.to_string(),
            FieldValue::Bytes(Some(b)) => crate::quantity::format_mem(*b),
            FieldValue::Time(Some(t)) if *t > now => {
                format!("in {}", crate::time::format_age(t - now))
            }
            FieldValue::Time(Some(t)) => format!("{} ago", crate::time::format_age(now - t)),
            FieldValue::Bytes(None) | FieldValue::Time(None) | FieldValue::Empty => "–".into(),
        }
    }

    pub fn opt_text(s: Option<String>) -> FieldValue {
        match s {
            Some(s) if !s.is_empty() => FieldValue::Text(s),
            _ => FieldValue::Empty,
        }
    }

    pub fn opt_mono(s: Option<String>) -> FieldValue {
        match s {
            Some(s) if !s.is_empty() => FieldValue::Mono(s),
            _ => FieldValue::Empty,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct GenericInfo {
    /// Status pill text and class; `None` when the kind has no status.
    pub status: Option<(String, StatusClass)>,
    /// One value per [`FieldSpec`] of the kind.
    pub fields: Vec<FieldValue>,
    /// Extra lines for the detail page (`label`, `value`), e.g. RBAC rules.
    pub details: Vec<(String, String)>,
}

/// Columns of a generic kind.
#[derive(Clone, Copy, Debug)]
pub struct GenericSpec {
    pub fields: &'static [FieldSpec],
    /// Whether the table has a Status column.
    pub status: bool,
}

const LEASE: &[FieldSpec] = &[f("Holder", 230.), n("Renewed", 100.)];
const ENDPOINTS: &[FieldSpec] = &[f("Service", 160.), f("Endpoints", 260.), f("Ports", 150.)];
const NETPOL: &[FieldSpec] = &[
    f("Pod selector", 200.),
    f("Policy types", 130.),
    n("Ingress rules", 100.),
    n("Egress rules", 100.),
];
const HPA: &[FieldSpec] = &[
    f("Reference", 190.),
    f("Targets", 170.),
    n("Min", 56.),
    n("Max", 56.),
    n("Replicas", 80.),
];
const PDB: &[FieldSpec] = &[
    f("Min available", 110.),
    f("Max unavailable", 120.),
    n("Allowed disruptions", 150.),
    f("Healthy", 90.),
];
const PVC: &[FieldSpec] = &[
    f("Volume", 170.),
    n("Capacity", 90.),
    f("Access modes", 110.),
    f("Storage class", 120.),
];
const PV: &[FieldSpec] = &[
    f("Claim", 200.),
    n("Capacity", 90.),
    f("Access modes", 110.),
    f("Reclaim", 90.),
    f("Storage class", 120.),
];
const SC: &[FieldSpec] = &[
    f("Provisioner", 220.),
    f("Reclaim policy", 110.),
    f("Binding mode", 160.),
    f("Expansion", 90.),
    f("Default", 70.),
];
const SA: &[FieldSpec] = &[n("Secrets", 80.), n("Pull secrets", 100.)];
const ROLE: &[FieldSpec] = &[f("Kind", 110.), n("Rules", 70.)];
const BINDING: &[FieldSpec] = &[f("Kind", 140.), f("Role", 210.), f("Subjects", 240.)];
const CRD: &[FieldSpec] = &[
    f("Group", 200.),
    f("Kind", 160.),
    f("Versions", 110.),
    f("Scope", 100.),
];
const WEBHOOK: &[FieldSpec] = &[
    f("Type", 100.),
    n("Webhooks", 90.),
    f("Target", 250.),
    f("Failure policy", 110.),
];
const PRIORITY: &[FieldSpec] = &[
    n("Value", 110.),
    f("Global default", 120.),
    f("Preemption", 170.),
];
const HELM: &[FieldSpec] = &[
    n("Revision", 90.),
    f("Chart", 190.),
    f("App version", 110.),
    n("Updated", 100.),
];

/// The generic columns of `kind`, or `None` for kinds with a dedicated summary.
pub fn spec(kind: Kind) -> Option<GenericSpec> {
    let (fields, status) = match kind {
        Kind::Lease => (LEASE, false),
        Kind::EndpointSlice => (ENDPOINTS, false),
        Kind::NetworkPolicy => (NETPOL, false),
        Kind::HorizontalPodAutoscaler => (HPA, false),
        Kind::PodDisruptionBudget => (PDB, false),
        Kind::PersistentVolumeClaim => (PVC, true),
        Kind::PersistentVolume => (PV, true),
        Kind::StorageClass => (SC, false),
        Kind::ServiceAccount => (SA, false),
        Kind::Role | Kind::ClusterRole => (ROLE, false),
        Kind::RoleBinding | Kind::ClusterRoleBinding => (BINDING, false),
        Kind::CustomResourceDefinition => (CRD, true),
        Kind::ValidatingWebhook | Kind::MutatingWebhook => (WEBHOOK, false),
        Kind::PriorityClass => (PRIORITY, false),
        Kind::HelmChartRelease => (HELM, true),
        Kind::Custom(_) => (crate::custom::fields(kind), false),
        _ => return None,
    };
    Some(GenericSpec { fields, status })
}
