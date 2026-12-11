//! Table view models: columns per kind, filtering, status tabs and sorting.
//!
//! The UI asks for a [`TableView`] by running a [`TableQuery`] against the store and
//! renders [`Cell`]s. Everything here is UI-agnostic and unit tested.

use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use crate::cluster::ClusterId;
use crate::gauge::{Gauge, gauge};
use crate::generic::{self, FieldValue};
use crate::kind::Kind;
use crate::object::{Object, ObjectData, ObjectKey, StatusClass};
use crate::quantity::{format_cpu, format_mem};
use crate::store::{Store, Usage};
use crate::time::{age_since, format_age};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StatusTab {
    All,
    Problems,
    Pending,
    Completed,
}

impl StatusTab {
    pub const ALL: [StatusTab; 4] = [
        StatusTab::All,
        StatusTab::Problems,
        StatusTab::Pending,
        StatusTab::Completed,
    ];

    pub fn label(self) -> &'static str {
        match self {
            StatusTab::All => "All",
            StatusTab::Problems => "Problems",
            StatusTab::Pending => "Pending",
            StatusTab::Completed => "Completed",
        }
    }

    pub fn matches(self, class: StatusClass) -> bool {
        match self {
            StatusTab::All => true,
            StatusTab::Problems => class == StatusClass::Problem,
            StatusTab::Pending => class == StatusClass::Pending,
            StatusTab::Completed => class == StatusClass::Completed,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ColumnId {
    Cluster,
    Namespace,
    Name,
    Status,
    Ready,
    Restarts,
    Cpu,
    Memory,
    Age,
    UpToDate,
    Available,
    Desired,
    Current,
    Completions,
    Duration,
    Schedule,
    Active,
    LastSchedule,
    Roles,
    Version,
    InternalIp,
    Type,
    ClusterIp,
    ExternalIp,
    Ports,
    Class,
    Hosts,
    Address,
    Reason,
    Object,
    Message,
    Count,
    LastSeen,
    Node,
    /// The n-th kind-specific field of a generic kind (see [`crate::generic`]).
    Field(u8),
}

impl ColumnId {
    pub fn title(self) -> &'static str {
        match self {
            ColumnId::Cluster => "Cluster",
            ColumnId::Namespace => "Namespace",
            ColumnId::Name => "Name",
            ColumnId::Status => "Status",
            ColumnId::Ready => "Ready",
            ColumnId::Restarts => "Restarts",
            ColumnId::Cpu => "CPU",
            ColumnId::Memory => "Memory",
            ColumnId::Age => "Age",
            ColumnId::UpToDate => "Up-to-date",
            ColumnId::Available => "Available",
            ColumnId::Desired => "Desired",
            ColumnId::Current => "Current",
            ColumnId::Completions => "Completions",
            ColumnId::Duration => "Duration",
            ColumnId::Schedule => "Schedule",
            ColumnId::Active => "Active",
            ColumnId::LastSchedule => "Last schedule",
            ColumnId::Roles => "Roles",
            ColumnId::Version => "Version",
            ColumnId::InternalIp => "Internal IP",
            ColumnId::Type => "Type",
            ColumnId::ClusterIp => "Cluster IP",
            ColumnId::ExternalIp => "External IP",
            ColumnId::Ports => "Ports",
            ColumnId::Class => "Class",
            ColumnId::Hosts => "Hosts",
            ColumnId::Address => "Address",
            ColumnId::Reason => "Reason",
            ColumnId::Object => "Object",
            ColumnId::Message => "Message",
            ColumnId::Count => "Count",
            ColumnId::LastSeen => "Last seen",
            ColumnId::Node => "Node",
            ColumnId::Field(_) => "",
        }
    }

    /// Default width in logical pixels.
    pub fn width(self) -> f32 {
        match self {
            ColumnId::Cluster => 140.,
            ColumnId::Namespace => 120.,
            ColumnId::Name => 240.,
            ColumnId::Status => 140.,
            ColumnId::Ready => 64.,
            ColumnId::Restarts => 76.,
            ColumnId::Age => 64.,
            ColumnId::Cpu | ColumnId::Memory => 150.,
            ColumnId::Message => 420.,
            ColumnId::Object => 260.,
            ColumnId::Hosts | ColumnId::Ports => 200.,
            ColumnId::Schedule | ColumnId::Reason | ColumnId::Node => 140.,
            ColumnId::Roles | ColumnId::InternalIp | ColumnId::ClusterIp => 130.,
            ColumnId::ExternalIp | ColumnId::Address | ColumnId::Version => 130.,
            ColumnId::LastSchedule | ColumnId::LastSeen | ColumnId::Completions => 110.,
            ColumnId::UpToDate | ColumnId::Available | ColumnId::Duration => 96.,
            _ => 80.,
        }
    }

    pub fn numeric(self) -> bool {
        matches!(
            self,
            ColumnId::Restarts
                | ColumnId::Cpu
                | ColumnId::Memory
                | ColumnId::Age
                | ColumnId::UpToDate
                | ColumnId::Available
                | ColumnId::Desired
                | ColumnId::Current
                | ColumnId::Active
                | ColumnId::Count
                | ColumnId::LastSeen
                | ColumnId::LastSchedule
                | ColumnId::Duration
        )
    }
}

/// Width available to a table in a 1440 px window (sidebar, page padding and
/// borders taken off). Default column widths must fit it.
pub const TABLE_WIDTH_BUDGET: f32 = 1150.;

/// Column header for a kind (generic fields are named by the kind).
pub fn column_title(kind: Kind, col: ColumnId) -> &'static str {
    match col {
        ColumnId::Field(i) => generic::spec(kind)
            .and_then(|s| s.fields.get(i as usize))
            .map(|f| f.title)
            .unwrap_or(""),
        c => c.title(),
    }
}

/// Whether a column is right-aligned and sorted numerically.
pub fn column_numeric(kind: Kind, col: ColumnId) -> bool {
    match col {
        ColumnId::Field(i) => generic::spec(kind)
            .and_then(|s| s.fields.get(i as usize))
            .is_some_and(|f| f.numeric),
        c => c.numeric(),
    }
}

/// Column width for a kind: the column default, narrowed where a kind has many
/// columns so the table fits [`TABLE_WIDTH_BUDGET`].
pub fn column_width(kind: Kind, col: ColumnId) -> f32 {
    use ColumnId::*;
    if let Some(spec) = generic::spec(kind) {
        match col {
            Field(i) => return spec.fields.get(i as usize).map(|f| f.width).unwrap_or(120.),
            Name => return 220.,
            Status => return 110.,
            _ => {}
        }
    }
    match (kind, col) {
        (Kind::Node, Name) => 220.,
        (Kind::Node, Status) => 120.,
        (Kind::Node, Roles) => 110.,
        (Kind::Node, Version) => 96.,
        (Kind::Node, InternalIp) => 110.,
        (Kind::Node, Cpu | Memory) => 140.,
        (Kind::Event, Namespace) => 110.,
        (Kind::Event, Status) => 96.,
        (Kind::Event, Reason) => 130.,
        (Kind::Event, Object) => 220.,
        (Kind::Event, Message) => 300.,
        (Kind::Event, Count) => 64.,
        (Kind::Event, LastSeen) => 90.,
        _ => col.width(),
    }
}

/// The columns shown for a kind.
pub fn columns(kind: Kind) -> Vec<ColumnId> {
    use ColumnId::*;
    if let Some(spec) = generic::spec(kind) {
        let mut cols = vec![Cluster];
        if kind.namespaced() {
            cols.push(Namespace);
        }
        cols.push(Name);
        if spec.status {
            cols.push(Status);
        }
        cols.extend((0..spec.fields.len().min(u8::MAX as usize)).map(|i| Field(i as u8)));
        cols.push(Age);
        return cols;
    }
    match kind {
        Kind::Pod => vec![
            Cluster, Namespace, Name, Status, Ready, Restarts, Cpu, Memory, Age,
        ],
        Kind::Deployment => vec![
            Cluster, Namespace, Name, Status, Ready, UpToDate, Available, Age,
        ],
        Kind::ReplicaSet => vec![
            Cluster, Namespace, Name, Status, Desired, Current, Ready, Age,
        ],
        Kind::DaemonSet => {
            vec![
                Cluster, Namespace, Name, Status, Desired, Current, Ready, UpToDate, Available, Age,
            ]
        }
        Kind::StatefulSet => vec![Cluster, Namespace, Name, Status, Ready, Age],
        Kind::Job => vec![Cluster, Namespace, Name, Status, Completions, Duration, Age],
        Kind::CronJob => {
            vec![
                Cluster,
                Namespace,
                Name,
                Status,
                Schedule,
                Active,
                LastSchedule,
                Age,
            ]
        }
        Kind::Node => vec![
            Cluster, Name, Status, Roles, Version, InternalIp, Cpu, Memory, Age,
        ],
        Kind::Namespace => vec![Cluster, Name, Status, Age],
        Kind::Event => vec![
            Cluster, Namespace, Status, Reason, Object, Message, Count, LastSeen,
        ],
        Kind::Service => {
            vec![
                Cluster, Namespace, Name, Type, ClusterIp, ExternalIp, Ports, Age,
            ]
        }
        Kind::Ingress => vec![Cluster, Namespace, Name, Class, Hosts, Address, Age],
        Kind::ConfigMap | Kind::Secret => vec![Cluster, Namespace, Name, Age],
        Kind::Kustomization
        | Kind::HelmRelease
        | Kind::GitRepository
        | Kind::HelmRepository
        | Kind::OciRepository => vec![Cluster, Namespace, Name, Status, Message, Age],
        _ => vec![Cluster, Namespace, Name, Age],
    }
}

/// Semantic colour of a status pill or text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Ok,
    Warning,
    Danger,
    Info,
    Neutral,
    Default,
    Muted,
}

pub fn class_tone(class: StatusClass) -> Tone {
    match class {
        StatusClass::Ok => Tone::Ok,
        StatusClass::Problem => Tone::Danger,
        StatusClass::Pending => Tone::Warning,
        StatusClass::Completed => Tone::Neutral,
    }
}

/// A rendered cell.
#[derive(Clone, Debug, PartialEq)]
pub enum Cell {
    Cluster(ClusterId),
    /// Monospace resource name.
    Name(String),
    Text(String, Tone),
    Pill(String, Tone),
    /// Usage bar with its label; `None` means "no metrics" (`–`).
    Gauge(Option<Gauge>, GaugeKind),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GaugeKind {
    Cpu,
    Memory,
}

impl GaugeKind {
    pub fn format(self, v: u64) -> String {
        match self {
            GaugeKind::Cpu => format_cpu(v),
            GaugeKind::Memory => format_mem(v),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            GaugeKind::Cpu => "CPU",
            GaugeKind::Memory => "Memory",
        }
    }
}

/// Context needed to render cells.
pub struct CellContext<'a> {
    pub now: i64,
    pub usage: &'a HashMap<(ClusterId, Arc<str>, Arc<str>), Usage>,
    pub node_usage: &'a HashMap<(ClusterId, Arc<str>), Usage>,
}

fn pod_usage(o: &Object, ctx: &CellContext<'_>) -> Option<Usage> {
    ctx.usage
        .get(&(
            o.key.cluster.clone(),
            o.key.namespace.clone().unwrap_or_else(|| "".into()),
            o.key.name.clone(),
        ))
        .copied()
}

fn node_usage(o: &Object, ctx: &CellContext<'_>) -> Option<Usage> {
    ctx.node_usage
        .get(&(o.key.cluster.clone(), o.key.name.clone()))
        .copied()
}

pub fn cell(o: &Object, col: ColumnId, ctx: &CellContext<'_>) -> Cell {
    use ColumnId as C;
    let plain = |s: String| Cell::Text(s, Tone::Default);
    let muted = |s: String| Cell::Text(s, Tone::Muted);
    match col {
        C::Cluster => Cell::Cluster(o.key.cluster.clone()),
        C::Namespace => muted(o.namespace().to_string()),
        C::Name => Cell::Name(o.display_name().to_string()),
        C::Age => muted(age_since(o.created, ctx.now)),
        C::Status => {
            let tone = match &o.data {
                ObjectData::Event(e) => {
                    if e.warning {
                        Tone::Warning
                    } else {
                        Tone::Neutral
                    }
                }
                ObjectData::Service(_) | ObjectData::Meta => Tone::Neutral,
                ObjectData::Generic(g) if g.status.is_none() => {
                    return muted("–".into());
                }
                _ => class_tone(o.status_class()),
            };
            Cell::Pill(o.status_text(), tone)
        }
        C::Ready => match &o.data {
            ObjectData::Pod(p) => plain(format!("{}/{}", p.ready, p.total)),
            ObjectData::Workload(w) => {
                let tone = if w.ready < w.desired {
                    Tone::Warning
                } else {
                    Tone::Default
                };
                Cell::Text(format!("{}/{}", w.ready, w.desired), tone)
            }
            _ => muted(String::new()),
        },
        C::Restarts => match &o.data {
            ObjectData::Pod(p) => Cell::Text(
                p.restarts.to_string(),
                if p.restarts > 2 {
                    Tone::Warning
                } else {
                    Tone::Default
                },
            ),
            _ => muted(String::new()),
        },
        C::Cpu | C::Memory => {
            let kind = if col == C::Cpu {
                GaugeKind::Cpu
            } else {
                GaugeKind::Memory
            };
            match &o.data {
                ObjectData::Pod(p) => {
                    let g = pod_usage(o, ctx).map(|u| {
                        if kind == GaugeKind::Cpu {
                            gauge(u.cpu_milli, p.requests.cpu_milli, p.limits.cpu_milli)
                        } else {
                            gauge(u.mem_bytes, p.requests.mem_bytes, p.limits.mem_bytes)
                        }
                    });
                    Cell::Gauge(g, kind)
                }
                ObjectData::Node(n) => {
                    let g = node_usage(o, ctx).map(|u| {
                        if kind == GaugeKind::Cpu {
                            gauge(u.cpu_milli, None, n.allocatable.cpu_milli)
                        } else {
                            gauge(u.mem_bytes, None, n.allocatable.mem_bytes)
                        }
                    });
                    Cell::Gauge(g, kind)
                }
                _ => Cell::Gauge(None, kind),
            }
        }
        C::UpToDate => wl(o, |w| w.up_to_date.to_string()),
        C::Available => wl(o, |w| w.available.to_string()),
        C::Desired => wl(o, |w| w.desired.to_string()),
        C::Current => wl(o, |w| w.current.to_string()),
        C::Completions => wl(o, |w| {
            format!("{}/{}", w.succeeded, w.completions.unwrap_or(1))
        }),
        C::Duration => wl(o, |w| match (w.started, w.finished) {
            (Some(s), Some(f)) => format_age(f - s),
            (Some(s), None) => format_age(ctx.now - s),
            _ => "–".into(),
        }),
        C::Schedule => match o.workload().and_then(|w| w.schedule.clone()) {
            Some(s) => Cell::Name(s),
            None => muted(String::new()),
        },
        C::Active => wl(o, |w| w.active.to_string()),
        C::LastSchedule => muted(
            o.workload()
                .map(|w| age_since(w.last_schedule, ctx.now))
                .unwrap_or_default(),
        ),
        C::Roles => muted(
            o.node()
                .map(|n| {
                    if n.roles.is_empty() {
                        "<none>".into()
                    } else {
                        n.roles.join(",")
                    }
                })
                .unwrap_or_default(),
        ),
        C::Version => muted(o.node().map(|n| n.version.clone()).unwrap_or_default()),
        C::InternalIp => match o.node().and_then(|n| n.internal_ip.clone()) {
            Some(ip) => Cell::Name(ip),
            None => muted("–".into()),
        },
        C::Type => match &o.data {
            ObjectData::Service(s) => plain(s.type_.clone()),
            _ => muted(String::new()),
        },
        C::ClusterIp => match &o.data {
            ObjectData::Service(s) => {
                Cell::Name(s.cluster_ip.clone().unwrap_or_else(|| "None".into()))
            }
            _ => muted(String::new()),
        },
        C::ExternalIp => match &o.data {
            ObjectData::Service(s) => muted(s.external.clone().unwrap_or_else(|| "–".into())),
            _ => muted(String::new()),
        },
        C::Ports => match &o.data {
            ObjectData::Service(s) => Cell::Name(s.ports.clone()),
            _ => muted(String::new()),
        },
        C::Class => match &o.data {
            ObjectData::Ingress(i) => muted(i.class.clone().unwrap_or_else(|| "–".into())),
            _ => muted(String::new()),
        },
        C::Hosts => match &o.data {
            ObjectData::Ingress(i) => Cell::Name(if i.hosts.is_empty() {
                "*".into()
            } else {
                i.hosts.join(", ")
            }),
            _ => muted(String::new()),
        },
        C::Address => match &o.data {
            ObjectData::Ingress(i) => muted(i.address.clone().unwrap_or_else(|| "–".into())),
            _ => muted(String::new()),
        },
        C::Reason => match o.event() {
            Some(e) => plain(e.reason.clone()),
            None => muted(String::new()),
        },
        C::Object => match o.event() {
            Some(e) => Cell::Name(format!(
                "{}/{}",
                e.involved_kind.to_lowercase(),
                e.involved_name
            )),
            None => muted(String::new()),
        },
        C::Message => match &o.data {
            ObjectData::Event(e) => plain(e.message.clone()),
            ObjectData::Flux(f) => muted(f.message.clone().unwrap_or_default()),
            _ => muted(String::new()),
        },
        C::Count => match o.event() {
            Some(e) => plain(e.count.to_string()),
            None => muted(String::new()),
        },
        C::LastSeen => match o.event() {
            Some(e) => muted(age_since(e.last_seen, ctx.now)),
            None => muted(String::new()),
        },
        C::Node => match o.pod().and_then(|p| p.node.clone()) {
            Some(n) => Cell::Name(n),
            None => muted("–".into()),
        },
        C::Field(i) => match o.generic().and_then(|g| g.fields.get(i as usize)) {
            Some(FieldValue::Text(s)) => plain(s.clone()),
            Some(FieldValue::Mono(s)) => Cell::Name(s.clone()),
            Some(FieldValue::Warn(s)) => Cell::Text(s.clone(), Tone::Warning),
            Some(FieldValue::Num(v)) => plain(v.to_string()),
            Some(FieldValue::Bytes(Some(b))) => plain(format_mem(*b)),
            Some(FieldValue::Time(Some(t))) if *t > ctx.now => {
                muted(format!("in {}", format_age(*t - ctx.now)))
            }
            Some(FieldValue::Time(t)) => muted(age_since(*t, ctx.now)),
            Some(FieldValue::Bytes(None) | FieldValue::Empty) | None => muted("–".into()),
        },
    }
}

fn wl(o: &Object, f: impl Fn(&crate::object::WorkloadInfo) -> String) -> Cell {
    match o.workload() {
        Some(w) => Cell::Text(f(w), Tone::Default),
        None => Cell::Text(String::new(), Tone::Muted),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum SortKey {
    Num(i64),
    Str(String),
}

fn sort_key(o: &Object, col: ColumnId, ctx: &CellContext<'_>) -> SortKey {
    use ColumnId as C;
    let num = |v: i64| SortKey::Num(v);
    match col {
        C::Cluster => SortKey::Str(o.key.cluster.to_string()),
        C::Namespace => SortKey::Str(o.namespace().to_string()),
        C::Name => SortKey::Str(o.display_name().to_string()),
        // Newest last when ascending by age means oldest first: sort by -created.
        C::Age => num(-o.created.unwrap_or(i64::MAX)),
        C::Status => SortKey::Str(o.status_text()),
        C::Restarts => num(o.pod().map(|p| p.restarts as i64).unwrap_or(0)),
        C::Ready => match &o.data {
            ObjectData::Pod(p) => num(((p.ready as i64) << 32) | p.total as i64),
            ObjectData::Workload(w) => {
                num(((w.ready.min(i32::MAX as u32) as i64) << 32) | w.desired as i64)
            }
            _ => num(0),
        },
        C::Cpu => num(match &o.data {
            ObjectData::Node(_) => node_usage(o, ctx).map(|u| u.cpu_milli as i64).unwrap_or(-1),
            _ => pod_usage(o, ctx).map(|u| u.cpu_milli as i64).unwrap_or(-1),
        }),
        C::Memory => num(match &o.data {
            ObjectData::Node(_) => node_usage(o, ctx).map(|u| u.mem_bytes as i64).unwrap_or(-1),
            _ => pod_usage(o, ctx).map(|u| u.mem_bytes as i64).unwrap_or(-1),
        }),
        C::UpToDate => num(o.workload().map(|w| w.up_to_date as i64).unwrap_or(0)),
        C::Available => num(o.workload().map(|w| w.available as i64).unwrap_or(0)),
        C::Desired => num(o.workload().map(|w| w.desired as i64).unwrap_or(0)),
        C::Current => num(o.workload().map(|w| w.current as i64).unwrap_or(0)),
        C::Active => num(o.workload().map(|w| w.active as i64).unwrap_or(0)),
        C::Count => num(o.event().map(|e| e.count as i64).unwrap_or(0)),
        C::LastSeen => num(-o.event().and_then(|e| e.last_seen).unwrap_or(i64::MAX)),
        C::LastSchedule => num(-o
            .workload()
            .and_then(|w| w.last_schedule)
            .unwrap_or(i64::MAX)),
        C::Field(i) => match o.generic().and_then(|g| g.fields.get(i as usize)) {
            Some(FieldValue::Num(v)) => num(*v),
            Some(FieldValue::Bytes(b)) => num(b.map(|b| b as i64).unwrap_or(-1)),
            Some(FieldValue::Time(t)) => num(-t.unwrap_or(i64::MAX)),
            Some(FieldValue::Text(s) | FieldValue::Mono(s) | FieldValue::Warn(s)) => {
                // Numbers in text columns ("3", "50%") still sort numerically.
                match s.trim_end_matches('%').parse::<i64>() {
                    Ok(v) => num(v),
                    Err(_) => SortKey::Str(s.clone()),
                }
            }
            Some(FieldValue::Empty) | None => SortKey::Str(String::new()),
        },
        C::Duration => num(o
            .workload()
            .and_then(|w| w.started.map(|s| w.finished.unwrap_or(ctx.now) - s))
            .unwrap_or(-1)),
        other => match cell(o, other, ctx) {
            Cell::Text(s, _) | Cell::Pill(s, _) | Cell::Name(s) => SortKey::Str(s),
            Cell::Cluster(c) => SortKey::Str(c.to_string()),
            Cell::Gauge(..) => num(0),
        },
    }
}

/// A parsed text filter.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TextFilter {
    terms: Vec<FilterTerm>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum FilterTerm {
    /// Free text: matches name, namespace, label keys or values (case-insensitive).
    Contains(String),
    /// `key=value` / `key!=value`. Keys: status, ns|namespace, cluster, node, name;
    /// anything else is a label key.
    Field {
        key: String,
        value: String,
        negate: bool,
    },
}

impl TextFilter {
    pub fn parse(input: &str) -> Self {
        let mut terms = Vec::new();
        for tok in input.split_whitespace() {
            if let Some((k, v)) = tok.split_once("!=") {
                terms.push(FilterTerm::Field {
                    key: k.to_lowercase(),
                    value: v.to_lowercase(),
                    negate: true,
                });
            } else if let Some((k, v)) = tok.split_once('=') {
                let v = v.trim_start_matches('=');
                terms.push(FilterTerm::Field {
                    key: k.to_lowercase(),
                    value: v.to_lowercase(),
                    negate: false,
                });
            } else {
                terms.push(FilterTerm::Contains(tok.to_lowercase()));
            }
        }
        Self { terms }
    }

    pub fn is_empty(&self) -> bool {
        self.terms.is_empty()
    }

    pub fn matches(&self, o: &Object) -> bool {
        self.terms.iter().all(|t| match t {
            FilterTerm::Contains(s) => {
                contains_ci(o.display_name(), s)
                    || contains_ci(o.namespace(), s)
                    || o.labels
                        .iter()
                        .any(|(k, v)| contains_ci(k, s) || contains_ci(v, s))
                    || o.event().is_some_and(|e| {
                        contains_ci(&e.involved_name, s) || contains_ci(&e.reason, s)
                    })
                    || o.generic().is_some_and(|g| {
                        g.fields.iter().any(|f| match f {
                            FieldValue::Text(t) | FieldValue::Mono(t) | FieldValue::Warn(t) => {
                                contains_ci(t, s)
                            }
                            _ => false,
                        })
                    })
            }
            FilterTerm::Field { key, value, negate } => {
                let eq = match key.as_str() {
                    "status" => eq_ci(&o.status_text(), value),
                    "ns" | "namespace" => eq_ci(o.namespace(), value),
                    "cluster" => eq_ci(o.key.cluster.as_str(), value),
                    "node" => o
                        .pod()
                        .and_then(|p| p.node.as_deref())
                        .is_some_and(|n| eq_ci(n, value)),
                    "name" => eq_ci(o.display_name(), value),
                    label => o
                        .labels
                        .iter()
                        .any(|(k, v)| eq_ci(k, label) && eq_ci(v, value)),
                };
                eq != *negate
            }
        })
    }
}

fn eq_ci(actual: &str, needle_lower: &str) -> bool {
    if actual.is_ascii() && needle_lower.is_ascii() {
        actual.eq_ignore_ascii_case(needle_lower)
    } else {
        actual.to_lowercase() == needle_lower
    }
}

fn contains_ci(hay: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if hay.is_ascii() && needle_lower.is_ascii() {
        let h = hay.as_bytes();
        let n = needle_lower.as_bytes();
        if n.len() > h.len() {
            return false;
        }
        return h
            .windows(n.len())
            .any(|w| w.iter().zip(n).all(|(a, b)| a.to_ascii_lowercase() == *b));
    }
    hay.to_lowercase().contains(needle_lower)
}

/// Maximum number of leading rows kept frozen below the table header so pinned
/// problems or rows never crowd out the scrollable table body.
pub const MAX_PINNED_ROWS: usize = 5;

#[derive(Clone, Debug, PartialEq)]
pub struct TableQuery {
    pub kind: Kind,
    pub clusters: Vec<ClusterId>,
    /// `None` = all namespaces.
    pub namespace: Option<String>,
    pub text: String,
    pub tab: StatusTab,
    /// Active sort columns in priority order (highest priority first);
    /// `(col, true)` sorts descending. Empty = default order.
    pub sort: Vec<(ColumnId, bool)>,
    /// Keep problem rows (`StatusClass::Problem`) pinned at the top of the
    /// `All` tab (up to [`MAX_PINNED_ROWS`] frozen while scrolling).
    pub pin_problems: bool,
    /// Explicitly pinned objects, kept at the very top in pin order (up to
    /// [`MAX_PINNED_ROWS`] frozen) when present in the filtered rows.
    pub pinned: Vec<ObjectKey>,
}

impl TableQuery {
    pub fn new(kind: Kind, clusters: Vec<ClusterId>) -> Self {
        Self {
            kind,
            clusters,
            namespace: None,
            text: String::new(),
            tab: StatusTab::All,
            sort: Vec::new(),
            pin_problems: false,
            pinned: Vec::new(),
        }
    }
}

/// Result of a query: the visible rows plus counts per tab.
#[derive(Clone, Debug, Default)]
pub struct TableView {
    pub rows: Vec<Arc<Object>>,
    pub total: usize,
    pub tab_counts: [usize; 4],
    pub namespaces: Vec<String>,
    /// Number of leading rows in `rows` that should stay frozen below the
    /// header while scrolling.
    pub pinned_count: usize,
}

pub fn run_query(
    objects: Vec<Arc<Object>>,
    query: &TableQuery,
    ctx: &CellContext<'_>,
) -> TableView {
    let filter = TextFilter::parse(&query.text);
    let objects = if query.kind == Kind::HelmChartRelease {
        latest_helm_revisions(objects)
    } else {
        objects
    };
    let total = objects.len();
    let mut namespaces = BTreeSet::new();
    let mut tab_counts = [0usize; 4];
    let mut rows: Vec<Arc<Object>> = Vec::with_capacity(objects.len());
    for o in objects {
        if let Some(ns) = &o.key.namespace
            && !namespaces.contains(&**ns)
        {
            namespaces.insert(ns.to_string());
        }
        if let Some(ns) = &query.namespace
            && o.namespace() != ns
        {
            continue;
        }
        if !filter.is_empty() && !filter.matches(&o) {
            continue;
        }
        let class = o.status_class();
        for (i, tab) in StatusTab::ALL.iter().enumerate() {
            if tab.matches(class) {
                tab_counts[i] += 1;
            }
        }
        if query.tab.matches(class) {
            rows.push(o);
        }
    }

    let default_order = |a: &Arc<Object>, b: &Arc<Object>| -> Ordering {
        a.key
            .cluster
            .cmp(&b.key.cluster)
            .then_with(|| a.key.namespace.cmp(&b.key.namespace))
            .then_with(|| a.key.name.cmp(&b.key.name))
    };
    if query.sort.is_empty() {
        if query.kind == Kind::Event {
            rows.sort_by(|a, b| {
                let la = a.event().and_then(|e| e.last_seen).unwrap_or(0);
                let lb = b.event().and_then(|e| e.last_seen).unwrap_or(0);
                lb.cmp(&la).then_with(|| default_order(a, b))
            });
        } else {
            rows.sort_by(default_order);
        }
    } else if let &[(col, desc)] = query.sort.as_slice() {
        let mut keyed: Vec<(SortKey, Arc<Object>)> = rows
            .into_iter()
            .map(|o| (sort_key(&o, col, ctx), o))
            .collect();
        keyed.sort_by(|(ka, a), (kb, b)| {
            let ord = ka.cmp(kb);
            let ord = if desc { ord.reverse() } else { ord };
            ord.then_with(|| default_order(a, b))
        });
        rows = keyed.into_iter().map(|(_, o)| o).collect();
    } else {
        let cols = &query.sort;
        let stride = cols.len();
        let mut keys = Vec::with_capacity(rows.len() * stride);
        for o in &rows {
            for &(col, _) in cols {
                keys.push(sort_key(o, col, ctx));
            }
        }
        let mut order: Vec<usize> = (0..rows.len()).collect();
        order.sort_by(|&ia, &ib| {
            let ka = &keys[ia * stride..(ia + 1) * stride];
            let kb = &keys[ib * stride..(ib + 1) * stride];
            for ((a_key, b_key), &(_, desc)) in ka.iter().zip(kb).zip(cols) {
                let ord = a_key.cmp(b_key);
                let ord = if desc { ord.reverse() } else { ord };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            default_order(&rows[ia], &rows[ib])
        });
        rows = order.into_iter().map(|i| Arc::clone(&rows[i])).collect();
    }

    let pin_problems = query.pin_problems && query.tab == StatusTab::All;
    let pinned_count = if query.pinned.is_empty() && !pin_problems {
        0
    } else {
        let mut pin_rank: HashMap<&ObjectKey, usize> = HashMap::with_capacity(query.pinned.len());
        for (i, key) in query.pinned.iter().enumerate() {
            pin_rank.entry(key).or_insert(i);
        }
        let mut manual: Vec<(usize, Arc<Object>)> = Vec::new();
        let mut problems: Vec<Arc<Object>> = Vec::new();
        let mut rest: Vec<Arc<Object>> = Vec::with_capacity(rows.len());
        for o in rows {
            if let Some(&rank) = pin_rank.get(&o.key) {
                manual.push((rank, o));
            } else if pin_problems && o.status_class() == StatusClass::Problem {
                problems.push(o);
            } else {
                rest.push(o);
            }
        }
        manual.sort_by_key(|(rank, _)| *rank);
        let manual_len = manual.len();
        let problems_len = problems.len();
        let rest_empty = rest.is_empty();
        let mut ordered = Vec::with_capacity(manual_len + problems_len + rest.len());
        ordered.extend(manual.into_iter().map(|(_, o)| o));
        ordered.extend(problems);
        ordered.extend(rest);
        rows = ordered;
        if rest_empty {
            if manual_len > 0 && problems_len > 0 {
                manual_len.min(MAX_PINNED_ROWS)
            } else {
                0
            }
        } else {
            (manual_len + problems_len).min(MAX_PINNED_ROWS)
        }
    };

    TableView {
        rows,
        total,
        tab_counts,
        namespaces: namespaces.into_iter().collect(),
        pinned_count,
    }
}

/// Helm keeps one Secret per release revision; tables show the newest one.
fn latest_helm_revisions(objects: Vec<Arc<Object>>) -> Vec<Arc<Object>> {
    let revision =
        |o: &Object| -> i64 { o.label("version").and_then(|v| v.parse().ok()).unwrap_or(0) };
    let mut latest: HashMap<(ClusterId, String, String), Arc<Object>> = HashMap::new();
    for o in objects {
        let key = (
            o.key.cluster.clone(),
            o.namespace().to_string(),
            o.display_name().to_string(),
        );
        match latest.get(&key) {
            Some(cur) if revision(cur) >= revision(&o) => {}
            _ => {
                latest.insert(key, o);
            }
        }
    }
    latest.into_values().collect()
}

/// Objects of every kind a page shows (see [`Kind::page_kinds`]).
pub fn list_page(store: &Store, clusters: &[ClusterId], kind: Kind) -> Vec<Arc<Object>> {
    let kinds = kind.page_kinds();
    if kinds.len() == 1 {
        return store.list(clusters, kind);
    }
    kinds
        .iter()
        .flat_map(|k| store.list(clusters, *k))
        .collect()
}

/// Convenience: run a query directly against the store.
pub fn query_store(store: &Store, query: &TableQuery, now: i64) -> TableView {
    let objects = list_page(store, &query.clusters, query.kind);
    let usage = if matches!(query.kind, Kind::Pod) {
        store.pod_usage_map(&query.clusters)
    } else {
        HashMap::new()
    };
    let node_usage = if matches!(query.kind, Kind::Node) {
        store.node_usage_map(&query.clusters)
    } else {
        HashMap::new()
    };
    let ctx = CellContext {
        now,
        usage: &usage,
        node_usage: &node_usage,
    };
    run_query(objects, query, &ctx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::testutil::pod;

    fn ctx_empty<'a>(
        usage: &'a HashMap<(ClusterId, Arc<str>, Arc<str>), Usage>,
        nodes: &'a HashMap<(ClusterId, Arc<str>), Usage>,
    ) -> CellContext<'a> {
        CellContext {
            now: 1_700_000_100,
            usage,
            node_usage: nodes,
        }
    }

    fn sample() -> Vec<Arc<Object>> {
        vec![
            Arc::new(pod(
                "prod-eu-1",
                "payments",
                "payment-api-x2k4q",
                "CrashLoopBackOff",
            )),
            Arc::new(pod(
                "staging-eu",
                "payments",
                "payment-api-pl9zd",
                "CrashLoopBackOff",
            )),
            Arc::new(pod("prod-eu-1", "search", "indexer-0", "Running")),
            Arc::new(pod(
                "staging-eu",
                "checkout",
                "checkout-web-qq2hn",
                "Pending",
            )),
            Arc::new(pod("dev-k3s", "jobs", "nightly-report-4hbtx", "Completed")),
        ]
    }

    #[test]
    fn tabs_and_counts() {
        let (u, n) = (HashMap::new(), HashMap::new());
        let ctx = ctx_empty(&u, &n);
        let mut q = TableQuery::new(Kind::Pod, vec![]);
        let v = run_query(sample(), &q, &ctx);
        assert_eq!(v.rows.len(), 5);
        assert_eq!(v.tab_counts, [5, 2, 1, 1]);
        q.tab = StatusTab::Problems;
        let v = run_query(sample(), &q, &ctx);
        assert_eq!(v.rows.len(), 2);
        assert!(v.rows.iter().all(|r| r.status_text() == "CrashLoopBackOff"));
    }

    #[test]
    fn namespace_and_text_filter() {
        let (u, n) = (HashMap::new(), HashMap::new());
        let ctx = ctx_empty(&u, &n);
        let mut q = TableQuery::new(Kind::Pod, vec![]);
        q.namespace = Some("payments".into());
        assert_eq!(run_query(sample(), &q, &ctx).rows.len(), 2);
        q.namespace = None;
        q.text = "INDEXER".into();
        assert_eq!(run_query(sample(), &q, &ctx).rows.len(), 1);
        q.text = "status!=Running".into();
        assert_eq!(run_query(sample(), &q, &ctx).rows.len(), 4);
        q.text = "status=running ns=search".into();
        assert_eq!(run_query(sample(), &q, &ctx).rows.len(), 1);
        q.text = "cluster=staging-eu payment".into();
        assert_eq!(run_query(sample(), &q, &ctx).rows.len(), 1);
        // label key filter (testutil sets app=<first name segment>)
        q.text = "app=payment".into();
        assert_eq!(run_query(sample(), &q, &ctx).rows.len(), 2);
    }

    #[test]
    fn namespaces_listed_before_filtering() {
        let (u, n) = (HashMap::new(), HashMap::new());
        let ctx = ctx_empty(&u, &n);
        let mut q = TableQuery::new(Kind::Pod, vec![]);
        q.namespace = Some("search".into());
        let v = run_query(sample(), &q, &ctx);
        assert_eq!(v.namespaces, vec!["checkout", "jobs", "payments", "search"]);
    }

    #[test]
    fn default_sort_is_cluster_namespace_name() {
        let (u, n) = (HashMap::new(), HashMap::new());
        let ctx = ctx_empty(&u, &n);
        let q = TableQuery::new(Kind::Pod, vec![]);
        let v = run_query(sample(), &q, &ctx);
        let names: Vec<_> = v.rows.iter().map(|r| r.key.cluster.to_string()).collect();
        assert_eq!(
            names,
            vec![
                "dev-k3s",
                "prod-eu-1",
                "prod-eu-1",
                "staging-eu",
                "staging-eu"
            ]
        );
    }

    #[test]
    fn sort_by_name_desc_and_by_cpu() {
        let mut usage = HashMap::new();
        usage.insert(
            (
                ClusterId::new("prod-eu-1"),
                Arc::from("search"),
                Arc::from("indexer-0"),
            ),
            Usage {
                cpu_milli: 1900,
                mem_bytes: 1,
            },
        );
        usage.insert(
            (
                ClusterId::new("prod-eu-1"),
                Arc::from("payments"),
                Arc::from("payment-api-x2k4q"),
            ),
            Usage {
                cpu_milli: 12,
                mem_bytes: 1,
            },
        );
        let n = HashMap::new();
        let ctx = ctx_empty(&usage, &n);
        let mut q = TableQuery::new(Kind::Pod, vec![]);
        q.sort = vec![(ColumnId::Name, true)];
        let v = run_query(sample(), &q, &ctx);
        assert_eq!(v.rows[0].name(), "payment-api-x2k4q");
        assert_eq!(v.rows[4].name(), "checkout-web-qq2hn");

        q.sort = vec![(ColumnId::Cpu, true)];
        let v = run_query(sample(), &q, &ctx);
        assert_eq!(v.rows[0].name(), "indexer-0");
        assert_eq!(v.rows[1].name(), "payment-api-x2k4q");
    }

    #[test]
    fn gauge_cell_without_metrics_is_dash() {
        let (u, n) = (HashMap::new(), HashMap::new());
        let ctx = ctx_empty(&u, &n);
        let o = pod("a", "ns", "p", "Running");
        assert_eq!(
            cell(&o, ColumnId::Cpu, &ctx),
            Cell::Gauge(None, GaugeKind::Cpu)
        );
    }

    #[test]
    fn every_table_fits_a_1440px_window() {
        let mut over = Vec::new();
        for k in Kind::ALL {
            let total: f32 = columns(k).iter().map(|c| column_width(k, *c)).sum();
            if total > TABLE_WIDTH_BUDGET {
                over.push(format!("{k:?} needs {total} px"));
            }
        }
        assert!(over.is_empty(), "{over:?}");
    }

    #[test]
    fn every_kind_has_cluster_column_first() {
        for k in Kind::ALL {
            assert_eq!(columns(k)[0], ColumnId::Cluster, "{k:?}");
        }
    }

    #[test]
    fn generic_columns_cells_and_sorting() {
        use crate::generic::{FieldValue, GenericInfo};
        let pvc = |name: &str, phase: &str, bytes: u64, class: StatusClass| {
            let mut o = pod("c", "ns", name, "Running");
            o.key.kind = Kind::PersistentVolumeClaim;
            o.data = ObjectData::Generic(GenericInfo {
                status: Some((phase.into(), class)),
                fields: vec![
                    FieldValue::Mono(format!("pv-{name}")),
                    FieldValue::Bytes(Some(bytes)),
                    FieldValue::Text("RWO".into()),
                    FieldValue::Empty,
                ],
                details: vec![],
            });
            Arc::new(o)
        };
        let cols = columns(Kind::PersistentVolumeClaim);
        assert_eq!(cols[3], ColumnId::Status);
        assert_eq!(
            column_title(Kind::PersistentVolumeClaim, cols[5]),
            "Capacity"
        );
        assert!(column_numeric(Kind::PersistentVolumeClaim, cols[5]));

        let (u, n) = (HashMap::new(), HashMap::new());
        let ctx = ctx_empty(&u, &n);
        let rows = vec![
            pvc("small", "Bound", 1 << 20, StatusClass::Ok),
            pvc("big", "Pending", 1 << 30, StatusClass::Pending),
        ];
        assert_eq!(
            cell(&rows[0], ColumnId::Field(0), &ctx),
            Cell::Name("pv-small".into())
        );
        assert_eq!(
            cell(&rows[0], ColumnId::Field(3), &ctx),
            Cell::Text("–".into(), Tone::Muted)
        );
        let mut q = TableQuery::new(Kind::PersistentVolumeClaim, vec![]);
        q.sort = vec![(ColumnId::Field(1), true)];
        let v = run_query(rows.clone(), &q, &ctx);
        assert_eq!(v.rows[0].name(), "big");
        assert_eq!(v.tab_counts, [2, 0, 1, 0]);
        q.text = "pv-small".into();
        assert_eq!(run_query(rows, &q, &ctx).rows.len(), 1);
    }

    #[test]
    fn future_times_read_as_in() {
        use crate::generic::{FieldValue, GenericInfo};
        let mut o = pod("c", "ns", "cert", "Running");
        o.key.kind = Kind::Lease;
        o.data = ObjectData::Generic(GenericInfo {
            status: None,
            fields: vec![
                FieldValue::Empty,
                FieldValue::Time(Some(1_700_000_100 + 3 * 86400)),
            ],
            details: vec![],
        });
        let (u, n) = (HashMap::new(), HashMap::new());
        let ctx = ctx_empty(&u, &n);
        assert_eq!(
            cell(&o, ColumnId::Field(1), &ctx),
            Cell::Text("in 3d".into(), Tone::Muted)
        );
        // Kinds without a status column show a dash if asked anyway.
        assert_eq!(
            cell(&o, ColumnId::Status, &ctx),
            Cell::Text("–".into(), Tone::Muted)
        );
    }

    #[test]
    fn helm_tables_show_the_latest_revision() {
        let rel = |name: &str, rev: &str| {
            let mut o = pod(
                "c",
                "apps",
                &format!("sh.helm.release.v1.{name}.v{rev}"),
                "Running",
            );
            o.key.kind = Kind::HelmChartRelease;
            o.labels = vec![("name".into(), name.into()), ("version".into(), rev.into())];
            Arc::new(o)
        };
        let (u, n) = (HashMap::new(), HashMap::new());
        let ctx = ctx_empty(&u, &n);
        let q = TableQuery::new(Kind::HelmChartRelease, vec![]);
        let v = run_query(
            vec![
                rel("web", "1"),
                rel("web", "10"),
                rel("web", "2"),
                rel("db", "1"),
            ],
            &q,
            &ctx,
        );
        let names: Vec<_> = v.rows.iter().map(|r| r.name().to_string()).collect();
        assert_eq!(
            names,
            vec!["sh.helm.release.v1.db.v1", "sh.helm.release.v1.web.v10"]
        );
        assert_eq!(v.rows[1].display_name(), "web");
    }

    #[test]
    fn text_filter_matches_uppercase_label_keys() {
        let mut o = pod("c", "ns", "web", "Running");
        o.labels = vec![("appName".into(), "BillingApi".into())];
        assert!(TextFilter::parse("appName=billingapi").matches(&o));
        assert!(TextFilter::parse("appname=BillingApi").matches(&o));
        assert!(!TextFilter::parse("appName!=billingapi").matches(&o));
        assert!(TextFilter::parse("appName!=other").matches(&o));
    }

    #[test]
    fn ready_column_sort_handles_large_replica_counts() {
        use crate::object::WorkloadInfo;
        let dep = |name: &str, ready: u32, desired: u32| {
            let mut o = pod("c", "ns", name, "Running");
            o.key.kind = Kind::Deployment;
            o.data = ObjectData::Workload(WorkloadInfo {
                ready,
                desired,
                ..Default::default()
            });
            Arc::new(o)
        };
        let (u, n) = (HashMap::new(), HashMap::new());
        let ctx = ctx_empty(&u, &n);
        let mut q = TableQuery::new(Kind::Deployment, vec![]);
        q.sort = vec![(ColumnId::Ready, false)];
        let v = run_query(vec![dep("one", 1, 1), dep("big", 0, 2000)], &q, &ctx);
        let names: Vec<_> = v.rows.iter().map(|r| r.name().to_string()).collect();
        assert_eq!(names, vec!["big", "one"]);
        q.sort = vec![(ColumnId::Ready, true)];
        let v = run_query(vec![dep("big", 0, 2000), dep("one", 1, 1)], &q, &ctx);
        let names: Vec<_> = v.rows.iter().map(|r| r.name().to_string()).collect();
        assert_eq!(names, vec!["one", "big"]);
    }

    #[test]
    fn multi_column_sort_orders_by_priority_then_default() {
        let pod_with = |cluster: &str, ns: &str, name: &str, status: &str, restarts: u32| {
            let mut o = pod(cluster, ns, name, status);
            if let ObjectData::Pod(ref mut p) = o.data {
                p.restarts = restarts;
            }
            Arc::new(o)
        };
        let rows = vec![
            pod_with("prod", "app", "a", "Running", 1),
            pod_with("prod", "app", "b", "CrashLoopBackOff", 2),
            pod_with("prod", "app", "c", "CrashLoopBackOff", 9),
            pod_with("staging", "app", "d", "Running", 5),
            pod_with("prod", "app", "e", "CrashLoopBackOff", 9),
        ];
        let (u, n) = (HashMap::new(), HashMap::new());
        let ctx = ctx_empty(&u, &n);
        let mut q = TableQuery::new(Kind::Pod, vec![]);
        // Primary: Status asc ("CrashLoopBackOff" < "Running")
        // Secondary: Restarts desc
        // Tie-breaker: default order (cluster, ns, name) -> "c" before "e"
        q.sort = vec![(ColumnId::Status, false), (ColumnId::Restarts, true)];
        let v = run_query(rows.clone(), &q, &ctx);
        let names: Vec<_> = v.rows.iter().map(|r| r.name().to_string()).collect();
        assert_eq!(names, vec!["c", "e", "b", "d", "a"]);

        // Three-column sort: Cluster desc -> Namespace asc -> Status asc
        q.sort = vec![
            (ColumnId::Cluster, true),
            (ColumnId::Namespace, false),
            (ColumnId::Status, false),
        ];
        let v = run_query(rows, &q, &ctx);
        let names: Vec<_> = v.rows.iter().map(|r| r.name().to_string()).collect();
        assert_eq!(names, vec!["d", "b", "c", "e", "a"]);
    }

    #[test]
    fn pin_problems_keeps_failing_rows_at_top_and_caps_frozen_count() {
        let (u, n) = (HashMap::new(), HashMap::new());
        let ctx = ctx_empty(&u, &n);
        let mut q = TableQuery::new(Kind::Pod, vec![]);
        q.pin_problems = true;
        q.sort = vec![(ColumnId::Name, true)];

        // Two CrashLoopBackOff pods out of five -> both pinned at top in active sort order.
        let v = run_query(sample(), &q, &ctx);
        assert_eq!(v.pinned_count, 2);
        assert_eq!(v.rows[0].name(), "payment-api-x2k4q");
        assert_eq!(v.rows[1].name(), "payment-api-pl9zd");
        assert_eq!(v.rows[2].name(), "nightly-report-4hbtx");

        // When no problem rows exist, pinned_count is 0.
        let only_ok = vec![
            Arc::new(pod("c", "ns", "a", "Running")),
            Arc::new(pod("c", "ns", "b", "Running")),
        ];
        let v = run_query(only_ok, &q, &ctx);
        assert_eq!(v.pinned_count, 0);

        // On the Problems tab every row is a problem, so nothing is frozen.
        q.tab = StatusTab::Problems;
        let v = run_query(sample(), &q, &ctx);
        assert_eq!(v.pinned_count, 0);
        assert_eq!(v.rows.len(), 2);

        // When more than MAX_PINNED_ROWS problems exist alongside healthy rows,
        // all problems stay grouped first and frozen count caps at MAX_PINNED_ROWS.
        q.tab = StatusTab::All;
        let mut many: Vec<Arc<Object>> = (0..8)
            .map(|i| Arc::new(pod("c", "ns", &format!("bad-{i}"), "CrashLoopBackOff")))
            .collect();
        many.push(Arc::new(pod("c", "ns", "good-0", "Running")));
        let v = run_query(many, &q, &ctx);
        assert_eq!(v.pinned_count, MAX_PINNED_ROWS);
        assert!(
            v.rows[..8]
                .iter()
                .all(|o| o.status_class() == StatusClass::Problem)
        );
        assert_eq!(v.rows[8].name(), "good-0");

        // If every visible row on All is a problem, pinned_count is 0.
        let all_bad: Vec<Arc<Object>> = (0..3)
            .map(|i| Arc::new(pod("c", "ns", &format!("bad-{i}"), "CrashLoopBackOff")))
            .collect();
        let v = run_query(all_bad, &q, &ctx);
        assert_eq!(v.pinned_count, 0);
    }

    #[test]
    fn explicit_pinned_rows_precede_problems_and_respect_pin_order() {
        let (u, n) = (HashMap::new(), HashMap::new());
        let ctx = ctx_empty(&u, &n);
        let rows = sample();
        let k_completed = rows[4].key.clone();
        let k_running = rows[2].key.clone();
        let k_missing = ObjectKey::new(ClusterId::new("gone"), Kind::Pod, Some("ns"), "missing");

        let mut q = TableQuery::new(Kind::Pod, vec![]);
        q.pin_problems = true;
        q.pinned = vec![
            k_completed.clone(),
            k_missing,
            k_running.clone(),
            k_completed.clone(),
        ];

        let v = run_query(rows, &q, &ctx);
        // 2 manual + 2 problems = 4 pinned; 1 Pending row remains scrollable.
        assert_eq!(v.pinned_count, 4);
        assert_eq!(v.rows[0].key, k_completed);
        assert_eq!(v.rows[1].key, k_running);
        assert_eq!(v.rows[2].status_class(), StatusClass::Problem);
        assert_eq!(v.rows[3].status_class(), StatusClass::Problem);
        assert_eq!(v.rows[4].status_text(), "Pending");

        // When pin_problems is true and all non-manual rows are problems,
        // only the manually pinned row is frozen.
        let mut only_bad = vec![
            Arc::new(pod("c", "ns", "bad-1", "CrashLoopBackOff")),
            Arc::new(pod("c", "ns", "bad-2", "CrashLoopBackOff")),
            Arc::new(pod("c", "ns", "bad-3", "CrashLoopBackOff")),
        ];
        let k_manual_bad = only_bad[1].key.clone();
        q.pinned = vec![k_manual_bad.clone()];
        let v = run_query(std::mem::take(&mut only_bad), &q, &ctx);
        assert_eq!(v.pinned_count, 1);
        assert_eq!(v.rows[0].key, k_manual_bad);

        // When every visible row is manually pinned, pin order is preserved
        // and pinned_count is 0 (no scrollable rows remain).
        let two = vec![
            Arc::new(pod("c", "ns", "a", "Running")),
            Arc::new(pod("c", "ns", "b", "Running")),
        ];
        q.pin_problems = false;
        q.pinned = vec![two[1].key.clone(), two[0].key.clone()];
        let v = run_query(two, &q, &ctx);
        assert_eq!(v.pinned_count, 0);
        assert_eq!(v.rows[0].name(), "b");
        assert_eq!(v.rows[1].name(), "a");
    }
}
