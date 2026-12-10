//! The resource tree of a Flux object (Argo CD style): its source, the objects it
//! applied, what those created (owner references), the pods each Service selects,
//! and nested Kustomizations / HelmReleases that open in place.
//!
//! Workloads, Services and Ingresses have one too: a workload's ReplicaSets and
//! pods, the ConfigMaps, Secrets and claims its pods use and the Services (and
//! Ingresses) in front of it; a Service's pods and the Ingresses routing to it;
//! an Ingress's Services and their pods; a pod's owners (left of it, like a
//! Flux object's source), what it uses and the Services selecting it.
//!
//! [`build`] produces nodes in pre-order with a layered left-to-right layout: a
//! node's column is its depth and its row is the middle of its children's rows.
//! [`causes`] walks the red paths down to what is actually broken.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::cluster::ClusterId;
use crate::inventory::{self, EntryState};
use crate::kind::Kind;
use crate::object::{Object, ObjectData, ObjectKey, StatusClass};
use crate::owners::{self, OwnerStep};
use crate::store::Store;

/// Children of one kind shown before the rest collapse into a group node.
pub const GROUP_AFTER: usize = 5;
/// Shown when a group collapses (the group node takes the last slot).
const SHOWN_WHEN_GROUPED: usize = GROUP_AFTER - 1;
/// Levels of nested Kustomizations / HelmReleases followed.
const MAX_NESTING: usize = 4;
/// Prefix of the `expanded` ids that open a nested Flux object.
pub const OPEN_PREFIX: &str = "open:";

/// Kinds followed through owner references.
pub const OWNED_KINDS: [Kind; 3] = [Kind::ReplicaSet, Kind::Job, Kind::Pod];

/// Workload kinds with a graph of their own.
pub const WORKLOAD_KINDS: [Kind; 5] = [
    Kind::Deployment,
    Kind::StatefulSet,
    Kind::DaemonSet,
    Kind::Job,
    Kind::CronJob,
];

/// Kinds a workload's graph looks up besides [`OWNED_KINDS`].
const WORKLOAD_LINKED: [Kind; 5] = [
    Kind::Service,
    Kind::Ingress,
    Kind::ConfigMap,
    Kind::Secret,
    Kind::PersistentVolumeClaim,
];

/// Whether objects of `kind` have a graph.
pub fn has_graph(kind: Kind) -> bool {
    matches!(
        kind,
        Kind::Kustomization
            | Kind::HelmRelease
            | Kind::Service
            | Kind::Ingress
            | Kind::Pod
            | Kind::Node
    ) || WORKLOAD_KINDS.contains(&kind)
}

/// Kinds searched for objects a HelmRelease installed (by helm-controller's labels).
pub const HELM_KINDS: [Kind; 12] = [
    Kind::Deployment,
    Kind::StatefulSet,
    Kind::DaemonSet,
    Kind::CronJob,
    Kind::Job,
    Kind::Service,
    Kind::Ingress,
    Kind::ConfigMap,
    Kind::Secret,
    Kind::ServiceAccount,
    Kind::PersistentVolumeClaim,
    Kind::PodDisruptionBudget,
];

#[derive(Clone, Debug)]
pub enum NodeState {
    Found(Arc<Object>),
    /// The kind is loaded and the object is not there.
    Missing,
    /// The kind is still loading.
    Loading,
    /// Orrery does not watch this kind.
    NotWatched,
    /// The kind's list failed before it ever completed (e.g. forbidden); the error.
    Failed(String),
    /// Collapsed siblings of one kind.
    Group {
        hidden: usize,
        problems: usize,
    },
}

impl NodeState {
    /// The node state of an object that is not in the store.
    fn absent(state: EntryState) -> NodeState {
        match state {
            EntryState::Found(o) => NodeState::Found(o),
            EntryState::Missing => NodeState::Missing,
            EntryState::Loading => NodeState::Loading,
            EntryState::Failed(e) => NodeState::Failed(e),
            EntryState::NotWatched => NodeState::NotWatched,
        }
    }
}

/// A Kustomization or HelmRelease inside another one, which opens in place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Nested {
    pub open: bool,
    /// Objects it applied (its direct children).
    pub objects: usize,
    /// Objects below it that need attention.
    pub problems: usize,
}

#[derive(Clone, Debug)]
pub struct Node {
    /// Stable id (`Kind/namespace/name`, or the parent's id and `#Kind` for a group).
    pub id: String,
    pub parent: Option<usize>,
    pub depth: usize,
    /// Vertical position in rows (fractional for parents).
    pub row: f32,
    /// Kubernetes kind name.
    pub kind: String,
    /// API group, empty for the core group.
    pub group: String,
    pub name: String,
    pub namespace: Option<String>,
    /// Where clicking leads (objects that exist).
    pub key: Option<ObjectKey>,
    pub state: NodeState,
    /// This node needs attention.
    pub problem: bool,
    /// This node or something below it needs attention.
    pub problem_below: bool,
    /// Shown instead of the object's status (e.g. a Service selecting no pods).
    pub note: Option<String>,
    /// Worth a look without being broken (shown in the warning colour).
    pub warning: bool,
    /// Linked by a selector, a route or a reference rather than ownership
    /// (a Service's pods, the Services in front of a workload, its ConfigMaps).
    pub selected: bool,
    /// Set for nested Kustomizations and HelmReleases.
    pub nested: Option<Nested>,
    /// On a node's graph, a workload's status from its pods on that node
    /// (its own covers pods elsewhere too); used for colour and order.
    pub here: Option<StatusClass>,
}

impl Node {
    fn new(id: String, kind: String, group: String, name: String, state: NodeState) -> Node {
        Node {
            id,
            parent: None,
            depth: 0,
            row: 0.,
            kind,
            group,
            name,
            namespace: None,
            key: None,
            state,
            problem: false,
            problem_below: false,
            note: None,
            warning: false,
            selected: false,
            nested: None,
            here: None,
        }
    }

    /// Status bucket for colouring; `None` when there is nothing to say.
    pub fn class(&self) -> Option<StatusClass> {
        if self.here.is_some() {
            return self.here;
        }
        match &self.state {
            NodeState::Found(o) => Some(o.status_class()),
            NodeState::Missing => Some(StatusClass::Problem),
            NodeState::Group { problems, .. } if *problems > 0 => Some(StatusClass::Problem),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Graph {
    pub nodes: Vec<Node>,
    /// Number of columns (deepest depth + 1).
    pub columns: usize,
    /// Number of rows.
    pub rows: usize,
    /// Index of the object the graph is for (1 when its source is shown).
    pub root: usize,
    /// Distinct objects that need attention, including those inside closed
    /// nested objects and groups.
    problem_ids: HashSet<String>,
    /// Kinds the graph depends on whose first list has not completed: objects
    /// (and problems) may still appear. Whether they will depends on the kind
    /// being watched at all (the cluster may be unreachable), which the caller
    /// knows.
    pub listing: Vec<Kind>,
}

impl Graph {
    /// Indices of the node at `index` with `id` and everything below it. One
    /// object can appear more than once (a Kustomization listing itself, a pod
    /// under its ReplicaSet and a Service), so `index` picks the occurrence;
    /// `id` is looked up only if a rebuild moved it.
    pub fn subtree(&self, index: usize, id: &str) -> Option<Vec<usize>> {
        let root = self.find(index, id)?;
        // Nodes are in pre-order: what is below a node directly follows it.
        let depth = self.nodes[root].depth;
        let end = (root + 1..self.nodes.len())
            .find(|&i| self.nodes[i].depth <= depth)
            .unwrap_or(self.nodes.len());
        Some((root..end).collect())
    }

    /// The members of the expanded "N more" group of `kind` (in API `group`)
    /// under the node at `parent` with `parent_id` that the group used to hide.
    pub fn group_members(
        &self,
        parent: usize,
        parent_id: &str,
        kind: &str,
        group: &str,
    ) -> Vec<usize> {
        let Some(below) = self.subtree(parent, parent_id) else {
            return Vec::new();
        };
        let depth = self.nodes[below[0]].depth + 1;
        below
            .into_iter()
            .filter(|&i| {
                let n = &self.nodes[i];
                n.depth == depth && n.kind == kind && n.group == group
            })
            .skip(SHOWN_WHEN_GROUPED)
            .collect()
    }

    /// The node at `index` if it has `id`, else the first node with `id`.
    fn find(&self, index: usize, id: &str) -> Option<usize> {
        match self.nodes.get(index) {
            Some(n) if n.id == id => Some(index),
            _ => self.nodes.iter().position(|n| n.id == id),
        }
    }

    /// Distinct objects that need attention (a pod under both its ReplicaSet
    /// and a Service counts once).
    ///
    /// Objects inside closed nested Flux objects and "N more" groups count too,
    /// so the number does not depend on what is open.
    pub fn problems(&self) -> usize {
        self.problem_ids.len()
    }

    /// The nodes showing the same object as node `i`, `i` included, when the
    /// object is drawn more than once (a pod under its ReplicaSet and under
    /// each Service that selects it); empty otherwise.
    /// "N more" groups are not objects and never count.
    pub fn copies(&self, i: usize) -> Vec<usize> {
        let Some(n) = self.nodes.get(i).filter(|n| is_object(n)) else {
            return Vec::new();
        };
        let copies: Vec<usize> = (0..self.nodes.len())
            .filter(|&j| self.nodes[j].id == n.id)
            .collect();
        if copies.len() > 1 { copies } else { Vec::new() }
    }

    /// For each node, whether its object is drawn more than once: one pass,
    /// for painting every frame (see [`Graph::copies`]).
    pub fn copied(&self) -> Vec<bool> {
        let mut count: HashMap<&str, usize> = HashMap::new();
        for n in self.nodes.iter().filter(|n| is_object(n)) {
            *count.entry(n.id.as_str()).or_default() += 1;
        }
        self.nodes
            .iter()
            .map(|n| is_object(n) && count.get(n.id.as_str()).is_some_and(|&c| c > 1))
            .collect()
    }

    /// Where the copies of node `i` sit, for the graph's hint line:
    /// "Pod web-1 is drawn 2×: under ReplicaSet web-7d9f8 and Service web".
    pub fn copies_caption(&self, i: usize) -> Option<String> {
        let copies = self.copies(i);
        if copies.is_empty() {
            return None;
        }
        let places: Vec<String> = copies
            .iter()
            .map(|&j| match self.nodes[j].parent.map(|p| &self.nodes[p]) {
                Some(p) => format!("{} {}", p.kind, p.name),
                None => "the top".into(),
            })
            .collect();
        let places = match places.split_last() {
            Some((last, [])) => last.clone(),
            Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
            None => String::new(),
        };
        let n = &self.nodes[i];
        Some(format!(
            "{} {} is drawn {}×: under {places}",
            n.kind,
            n.name,
            copies.len()
        ))
    }
}

fn is_object(n: &Node) -> bool {
    !matches!(n.state, NodeState::Group { .. })
}

/// How to build a graph.
pub struct Options<'a> {
    /// Ids of group nodes, and (with [`OPEN_PREFIX`]) nested Flux objects, the
    /// user opened.
    pub expanded: &'a HashSet<String>,
    /// Open everything: no groups, nested objects open (for [`causes`]).
    pub expand_all: bool,
    /// Whether the cluster serves a kind (unserved kinds show as not watched,
    /// not loading).
    pub served: &'a dyn Fn(Kind) -> bool,
}

/// Kinds the graph of `root` needs watched, following nested Kustomizations and
/// HelmReleases already in the store.
pub fn watch_kinds(store: &Store, root: &Object) -> Vec<Kind> {
    needed_kinds(store, Arc::new(root.clone()))
}

fn needed_kinds(store: &Store, root: Arc<Object>) -> Vec<Kind> {
    // A Service's or an Ingress's graph has no owner references to follow.
    if matches!(root.key.kind, Kind::Service | Kind::Ingress) {
        return vec![Kind::Pod, Kind::Service, Kind::Ingress];
    }
    // A node's pods and the workloads they belong to.
    if root.key.kind == Kind::Node {
        let mut kinds = OWNED_KINDS.to_vec();
        kinds.extend(WORKLOAD_KINDS);
        return dedup(kinds);
    }
    let mut kinds: Vec<Kind> = OWNED_KINDS.to_vec();
    kinds.push(Kind::Service);
    if WORKLOAD_KINDS.contains(&root.key.kind) || root.key.kind == Kind::Pod {
        kinds.extend(WORKLOAD_LINKED);
    }
    // A pod's owners, as far up as they are loaded.
    if root.key.kind == Kind::Pod {
        for step in owners::owner_chain(store, &root) {
            match step {
                OwnerStep::Found(o) => kinds.push(o.key.kind),
                OwnerStep::Unresolved { kind, .. } => kinds.extend(kind),
            }
        }
    }
    let mut seen: HashSet<ObjectKey> = HashSet::new();
    let mut todo: Vec<Arc<Object>> = vec![root];
    while let Some(o) = todo.pop() {
        if !seen.insert(o.key.clone()) || seen.len() > 200 {
            continue;
        }
        kinds.extend(flux_kinds(&o));
        if let ObjectData::Flux(f) = &o.data
            && o.key.kind == Kind::Kustomization
        {
            for e in f.inventory.as_deref().unwrap_or_default() {
                if let Some(k @ (Kind::Kustomization | Kind::HelmRelease)) = e.orrery_kind() {
                    let key =
                        ObjectKey::new(o.key.cluster.clone(), k, e.namespace.as_deref(), &e.name);
                    todo.extend(store.get(&key));
                }
            }
        }
    }
    dedup(kinds)
}

/// What one Flux object's graph needs besides what every graph does, not
/// counting nested objects: its source and what it applied or installed.
fn flux_kinds(o: &Object) -> Vec<Kind> {
    let ObjectData::Flux(f) = &o.data else {
        return Vec::new();
    };
    let mut kinds = Vec::new();
    if let Some(src) = &f.source
        && let Some(k) = flux_kind(&src.kind)
    {
        kinds.push(k);
    }
    match o.key.kind {
        Kind::Kustomization => {
            kinds.extend(inventory::kinds(f.inventory.as_deref().unwrap_or_default()))
        }
        Kind::HelmRelease => kinds.extend(HELM_KINDS),
        _ => {}
    }
    kinds
}

/// What the graphs of every Flux object in `clusters` need: the union of their
/// [`watch_kinds`], worked out without walking each one's nested objects
/// (those are among them).
pub fn flux_watch_kinds(store: &Store, clusters: &[ClusterId]) -> Vec<Kind> {
    let mut kinds: Vec<Kind> = Vec::new();
    let mut any = false;
    for kind in [Kind::Kustomization, Kind::HelmRelease] {
        store.for_each(clusters, kind, |o| {
            any = true;
            kinds.extend(flux_kinds(o));
        });
    }
    // What every graph needs, only when there are graphs.
    if any {
        kinds.extend(OWNED_KINDS);
        kinds.push(Kind::Service);
    }
    dedup(kinds)
}

fn dedup(kinds: Vec<Kind>) -> Vec<Kind> {
    let mut out = Vec::new();
    for k in kinds {
        if !out.contains(&k) {
            out.push(k);
        }
    }
    out
}

fn flux_kind(name: &str) -> Option<Kind> {
    Kind::FLUX.iter().copied().find(|k| k.kind_name() == name)
}

mod builder;
mod causes;
#[cfg(test)]
pub(crate) mod tests;

pub use builder::{Index, build, build_with, group_id};
pub use causes::{Cause, causes, latest_warnings};
