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

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::cluster::ClusterId;
use crate::inventory::{self, EntryState, Listing};
use crate::kind::Kind;
use crate::object::{ContainerState, Object, ObjectData, ObjectKey, PodRefs, StatusClass};
use crate::store::Store;

/// Children of one kind shown before the rest collapse into a group node.
pub const GROUP_AFTER: usize = 5;
/// Shown when a group collapses (the group node takes the last slot).
const SHOWN_WHEN_GROUPED: usize = GROUP_AFTER - 1;
/// Levels of owner references followed below an applied object.
const MAX_OWNER_DEPTH: usize = 3;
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

/// Kinds a pod's owner chain can go through (static pods are owned by their
/// Node).
const OWNER_KINDS: [Kind; 7] = [
    Kind::ReplicaSet,
    Kind::Job,
    Kind::Deployment,
    Kind::StatefulSet,
    Kind::DaemonSet,
    Kind::CronJob,
    Kind::Node,
];

/// The Orrery kind an owner reference points at, when it is one a pod's owner
/// chain is followed through.
fn owner_kind(r: &crate::object::OwnerRef) -> Option<Kind> {
    OWNER_KINDS
        .into_iter()
        .find(|k| k.kind_name() == r.kind && k.group_kind().0 == r.group)
}

/// The owner reference to follow up from `o`: its controller, else the first.
fn owner_ref(o: &Object) -> Option<&crate::object::OwnerRef> {
    o.owners.iter().find(|r| r.controller).or(o.owners.first())
}

/// The object `r` (owning an object in `ns`) points at, if it is in the store
/// with that uid (a recreated namesake is not the owner).
fn owner_of(
    store: &Store,
    cluster: &ClusterId,
    ns: Option<&str>,
    r: &crate::object::OwnerRef,
) -> Option<Arc<Object>> {
    let kind = owner_kind(r)?;
    let ns = if kind.meta().namespaced { ns } else { None };
    store
        .get(&ObjectKey::new(cluster.clone(), kind, ns, &r.name))
        .filter(|o| o.uid == r.uid)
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
        let mut at = root.clone();
        for _ in 0..MAX_OWNER_DEPTH {
            let Some(r) = owner_ref(&at) else { break };
            kinds.extend(owner_kind(r));
            match owner_of(store, &root.key.cluster, root.key.namespace.as_deref(), r) {
                Some(o) => at = o,
                None => break,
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

/// One child before layout.
struct Pending {
    /// Boxed: sorting and grouping move `Pending`s around a lot.
    node: Box<Node>,
    children: Vec<Pending>,
    /// Children already sorted and grouped.
    arranged: bool,
    /// Ids of objects that need attention below this node but are not among
    /// its `children` (inside a closed nested object or a group).
    hidden: HashSet<String>,
}

impl Pending {
    fn leaf(node: Node) -> Pending {
        Pending {
            node: Box::new(node),
            children: Vec::new(),
            arranged: false,
            hidden: HashSet::new(),
        }
    }
}

/// What building a graph looks up across a whole cluster: who owns what and
/// the pods per namespace. Graphs of one cluster built from the same store
/// state can share it (the Flux overview builds one per object).
pub struct Index {
    cluster: ClusterId,
    /// Owner uid -> owned objects.
    owned: HashMap<String, Vec<Arc<Object>>>,
    /// Pods per namespace (for Service selectors).
    pods: HashMap<Arc<str>, Vec<Arc<Object>>>,
    pods_loaded: bool,
}

impl Index {
    pub fn new(store: &Store, cluster: &ClusterId) -> Index {
        let clusters = std::slice::from_ref(cluster);
        let mut owned: HashMap<String, Vec<Arc<Object>>> = HashMap::new();
        let mut pods: HashMap<Arc<str>, Vec<Arc<Object>>> = HashMap::new();
        for kind in OWNED_KINDS {
            store.for_each(clusters, kind, |o| {
                for r in &o.owners {
                    owned.entry(r.uid.clone()).or_default().push(o.clone());
                }
                if kind == Kind::Pod {
                    let ns = o.key.namespace.clone().unwrap_or_else(|| Arc::from(""));
                    pods.entry(ns).or_default().push(o.clone());
                }
            });
        }
        let pods_loaded = store
            .status(cluster, Kind::Pod)
            .is_some_and(|s| s.synced && s.error.is_none());
        Index {
            cluster: cluster.clone(),
            owned,
            pods,
            pods_loaded,
        }
    }
}

struct Builder<'a> {
    store: &'a Store,
    cluster: ClusterId,
    opts: &'a Options<'a>,
    index: &'a Index,
    /// Flux objects on the current path (cycle guard: `flux-system` lists itself).
    flux_path: RefCell<Vec<ObjectKey>>,
}

/// The id of the "N more" group of `kind` (in API `group`) under `parent_id`;
/// the parent's id comes first, before the last `#`.
pub fn group_id(parent_id: &str, kind: &str, group: &str) -> String {
    if group.is_empty() {
        format!("{parent_id}#{kind}")
    } else {
        format!("{parent_id}#{kind}.{group}")
    }
}

fn id_of(group: &str, kind: &str, ns: Option<&str>, name: &str) -> String {
    if group.is_empty() {
        format!("{kind}/{}/{name}", ns.unwrap_or(""))
    } else {
        format!("{kind}.{group}/{}/{name}", ns.unwrap_or(""))
    }
}

fn rank(class: Option<StatusClass>, state: &NodeState) -> u8 {
    match (state, class) {
        (_, Some(StatusClass::Problem)) => 0,
        (NodeState::Missing, _) => 1,
        (_, Some(StatusClass::Pending)) => 2,
        (NodeState::Loading, _) => 3,
        (_, Some(_)) => 4,
        _ => 5,
    }
}

/// Ids of the distinct objects that need attention in `p` and below, shown or
/// not (a pod under both its ReplicaSet and a Service is one object).
fn problem_ids(p: &[Pending], out: &mut HashSet<String>) {
    for c in p {
        if c.node.problem && !matches!(c.node.state, NodeState::Group { .. }) {
            out.insert(c.node.id.clone());
        }
        out.extend(c.hidden.iter().cloned());
        problem_ids(&c.children, out);
    }
}

impl Builder<'_> {
    fn object_node(&self, o: &Arc<Object>) -> Node {
        let (group, kind) = o.key.kind.group_kind();
        let problem = o.status_class() == StatusClass::Problem;
        let mut n = Node::new(
            id_of(group, kind, o.key.namespace.as_deref(), o.name()),
            kind.to_string(),
            group.to_string(),
            o.display_name().to_string(),
            NodeState::Found(o.clone()),
        );
        n.namespace = o.key.namespace.as_ref().map(|s| s.to_string());
        n.key = Some(o.key.clone());
        n.problem = problem;
        n.problem_below = problem;
        n
    }

    /// Objects created by `o` (owner references), recursively.
    fn owned_children(&self, o: &Object, level: usize, seen: &mut HashSet<String>) -> Vec<Pending> {
        if level >= MAX_OWNER_DEPTH {
            return Vec::new();
        }
        let Some(kids) = self.index.owned.get(&o.uid) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for kid in kids {
            if !seen.insert(kid.uid.clone()) {
                continue;
            }
            let children = self.owned_children(kid, level + 1, seen);
            // Old ReplicaSets of a Deployment: scaled to zero and empty.
            if kid.key.kind == Kind::ReplicaSet
                && children.is_empty()
                && kid.workload().is_some_and(|w| w.desired == 0)
            {
                continue;
            }
            out.push(Pending {
                node: Box::new(self.object_node(kid)),
                children,
                arranged: false,
                hidden: HashSet::new(),
            });
        }
        out
    }

    /// The pods a Service selects; notes a Service that selects none.
    fn selected_pods(&self, svc: &Object, node: &mut Node) -> Vec<Pending> {
        let ObjectData::Service(s) = &svc.data else {
            return Vec::new();
        };
        if s.selector.is_empty() || !self.index.pods_loaded {
            return Vec::new();
        }
        let ns = svc.key.namespace.clone().unwrap_or_else(|| Arc::from(""));
        let pods: Vec<Pending> = self
            .index
            .pods
            .get(&ns)
            .into_iter()
            .flatten()
            .filter(|p| {
                s.selector
                    .iter()
                    .all(|(k, v)| p.label(k) == Some(v.as_str()))
            })
            .map(|p| {
                let mut n = self.object_node(p);
                n.selected = true;
                Pending::leaf(n)
            })
            .collect();
        if pods.is_empty() {
            node.note = Some("No pods selected".into());
            node.warning = true;
        }
        pods
    }

    fn found(&self, o: &Arc<Object>, seen: &mut HashSet<String>) -> Pending {
        seen.insert(o.uid.clone());
        let mut node = self.object_node(o);
        let children = match o.key.kind {
            Kind::Service => self.selected_pods(o, &mut node),
            Kind::Kustomization | Kind::HelmRelease => return self.nested(o, node),
            _ => self.owned_children(o, 0, seen),
        };
        Pending {
            node: Box::new(node),
            children,
            arranged: false,
            hidden: HashSet::new(),
        }
    }

    /// A Kustomization or HelmRelease below the root: its own tree, shown when
    /// opened (its problems count either way).
    fn nested(&self, o: &Arc<Object>, mut node: Node) -> Pending {
        let path_len = self.flux_path.borrow().len();
        if path_len > MAX_NESTING || self.flux_path.borrow().contains(&o.key) {
            return Pending::leaf(node);
        }
        self.flux_path.borrow_mut().push(o.key.clone());
        let children = self.flux_children(o);
        // Counted before long runs fold into "N more" nodes.
        let objects = children.len();
        let children = self.arrange(&node.id, children);
        self.flux_path.borrow_mut().pop();
        let open = self.opts.expand_all
            || self
                .opts
                .expanded
                .contains(&format!("{OPEN_PREFIX}{}", node.id));
        let mut below = HashSet::new();
        problem_ids(&children, &mut below);
        node.nested = Some(Nested {
            open,
            objects,
            problems: below.len(),
        });
        node.problem_below |= !below.is_empty();
        if open {
            Pending {
                node: Box::new(node),
                children,
                arranged: true,
                hidden: HashSet::new(),
            }
        } else {
            Pending {
                node: Box::new(node),
                children: Vec::new(),
                arranged: true,
                hidden: below,
            }
        }
    }

    /// What a Kustomization applied or a HelmRelease installed.
    fn flux_children(&self, o: &Object) -> Vec<Pending> {
        match &o.data {
            ObjectData::Flux(f) if o.key.kind == Kind::Kustomization => {
                self.inventory_children(f.inventory.as_deref().unwrap_or_default())
            }
            ObjectData::Flux(_) if o.key.kind == Kind::HelmRelease => self.helm_children(o),
            _ => self.owned_children(o, 0, &mut HashSet::new()),
        }
    }

    /// What a Kustomization applied.
    fn inventory_children(&self, entries: &[crate::object::InventoryEntry]) -> Vec<Pending> {
        let mut seen = HashSet::new();
        inventory::rows(self.store, &self.cluster, entries, self.opts.served)
            .into_iter()
            .map(|r| match r.state {
                EntryState::Found(o) => self.found(&o, &mut seen),
                state => {
                    let e = r.entry;
                    let state = NodeState::absent(state);
                    let missing = matches!(state, NodeState::Missing);
                    let mut n = Node::new(
                        id_of(&e.group, &e.kind, e.namespace.as_deref(), &e.name),
                        e.kind,
                        e.group,
                        e.name,
                        state,
                    );
                    n.namespace = e.namespace;
                    n.problem = missing;
                    n.problem_below = missing;
                    Pending::leaf(n)
                }
            })
            .collect()
    }

    /// What a HelmRelease installed, found by helm-controller's labels.
    fn helm_children(&self, root: &Object) -> Vec<Pending> {
        let clusters = std::slice::from_ref(&self.cluster);
        let mut found: Vec<Arc<Object>> = Vec::new();
        for kind in HELM_KINDS {
            self.store.for_each(clusters, kind, |o| {
                if o.label("helm.toolkit.fluxcd.io/name") == Some(root.name())
                    && o.label("helm.toolkit.fluxcd.io/namespace") == Some(root.namespace())
                {
                    found.push(o.clone());
                }
            });
        }
        // Objects owned by another found object show up under it.
        let uids: HashSet<&str> = found.iter().map(|o| o.uid.as_str()).collect();
        let tops: Vec<Arc<Object>> = found
            .iter()
            .filter(|o| !o.owners.iter().any(|r| uids.contains(r.uid.as_str())))
            .cloned()
            .collect();
        let mut seen = HashSet::new();
        tops.iter().map(|o| self.found(o, &mut seen)).collect()
    }

    /// Right of a pod: what it uses, and the Services that select it with the
    /// Ingresses routing to them.
    fn pod_children(&self, o: &Arc<Object>) -> Vec<Pending> {
        let Some(p) = o.pod() else {
            return Vec::new();
        };
        // A finished pod no longer needs what it used.
        let finished = matches!(
            p.phase,
            crate::object::PodPhase::Succeeded | crate::object::PodPhase::Failed
        );
        let idle = finished.then_some("Missing, pod has finished");
        let mut out = self.used(o, &p.refs, idle);
        out.extend(self.services_in_front(o, &o.labels, &[]));
        out
    }

    /// Below a node: the pods running on it (finished ones no longer use it),
    /// each under the workload it belongs to; static pods, owned by the node,
    /// sit right below it.
    fn node_children(&self, node: &Arc<Object>) -> Vec<Pending> {
        use crate::object::PodPhase;
        if !self.index.pods_loaded {
            return Vec::new();
        }
        let mut out: Vec<Pending> = Vec::new();
        let mut owners: HashMap<String, usize> = HashMap::new();
        for pod in self.index.pods.values().flatten() {
            let Some(p) = pod.pod() else { continue };
            if p.node.as_deref() != Some(node.name())
                || matches!(p.phase, PodPhase::Succeeded | PodPhase::Failed)
            {
                continue;
            }
            let leaf = Pending::leaf(self.object_node(pod));
            // By the reference itself: a node that registered again has a
            // new uid its mirror pods' references do not have yet.
            let static_pod = owner_ref(pod)
                .is_some_and(|r| owner_kind(r) == Some(Kind::Node) && r.name == node.name());
            // The top of the pod's owner chain (a Deployment, not its
            // ReplicaSet), as far as it is loaded.
            let top = (!static_pod).then(|| self.owner_chain(pod).pop()).flatten();
            match top {
                Some(mut owner) => {
                    let at = *owners.entry(owner.id.clone()).or_insert_with(|| {
                        // Its status covers pods on other nodes too: only
                        // what runs here counts (set below).
                        owner.problem = false;
                        owner.problem_below = false;
                        out.push(Pending {
                            node: Box::new(owner),
                            children: Vec::new(),
                            arranged: false,
                            hidden: HashSet::new(),
                        });
                        out.len() - 1
                    });
                    out[at].children.push(leaf);
                }
                None => out.push(leaf),
            }
        }
        for o in out.iter_mut().filter(|o| !o.children.is_empty()) {
            let classes: Vec<StatusClass> =
                o.children.iter().filter_map(|c| c.node.class()).collect();
            let worst = [StatusClass::Problem, StatusClass::Pending, StatusClass::Ok]
                .into_iter()
                .find(|w| classes.contains(w))
                .unwrap_or(StatusClass::Completed);
            let bad = o.children.iter().filter(|c| c.node.problem).count();
            let pods = match o.children.len() {
                1 => "1 pod here".to_string(),
                n => format!("{n} pods here"),
            };
            let state = match o.node.state {
                NodeState::Found(_) => None,
                NodeState::Missing => Some("Missing"),
                NodeState::Loading => Some("Loading"),
                NodeState::NotWatched => Some("Not watched"),
                _ => None,
            };
            // Short: it has to fit the node's status corner.
            let here = if bad > 0 {
                format!("{bad} of {} unhealthy", o.children.len())
            } else {
                pods
            };
            let note = state.map(|s| format!("{s} · {here}")).unwrap_or(here);
            o.node.here = Some(worst);
            o.node.note = Some(note);
        }
        out
    }

    /// A pod's owners, nearest first, up to the first that is not loaded
    /// (shown as missing, loading or not watched).
    fn owner_chain(&self, pod: &Arc<Object>) -> Vec<Node> {
        let ns = pod.key.namespace.as_deref();
        let mut out = Vec::new();
        let mut at = pod.clone();
        for _ in 0..MAX_OWNER_DEPTH {
            let Some(r) = owner_ref(&at) else { break };
            match owner_of(self.store, &self.cluster, ns, r) {
                Some(o) => {
                    out.push(self.object_node(&o));
                    at = o;
                }
                None => {
                    let kind = owner_kind(r);
                    let state = match kind {
                        Some(k) => NodeState::absent(inventory::absent(
                            self.store,
                            &self.cluster,
                            k,
                            self.opts.served,
                        )),
                        None => NodeState::NotWatched,
                    };
                    let group = kind.map_or(r.group.as_str(), |k| k.group_kind().0);
                    let owner_ns = match kind {
                        Some(k) if !k.meta().namespaced => None,
                        _ => ns,
                    };
                    let mut n = Node::new(
                        id_of(group, &r.kind, owner_ns, &r.name),
                        r.kind.clone(),
                        group.to_string(),
                        r.name.clone(),
                        state,
                    );
                    n.namespace = owner_ns.map(str::to_string);
                    out.push(n);
                    break;
                }
            }
        }
        out
    }

    /// Below a workload: what it created, what its pods use, and the Services
    /// that select its pods with the Ingresses routing to them.
    fn workload_children(&self, o: &Arc<Object>) -> Vec<Pending> {
        let mut seen = HashSet::from([o.uid.clone()]);
        let mut out = self.owned_children(o, 0, &mut seen);
        let mut pods = Vec::new();
        pods_in(&out, &mut pods);
        if let Some(w) = o.workload() {
            let idle = pods.is_empty().then_some("Missing, no pods now");
            out.extend(self.used(o, &w.refs, idle));
            out.extend(self.services_in_front(o, &w.refs.labels, &pods));
        }
        out
    }

    /// The ConfigMaps, Secrets and claims a workload's pods use. A missing one
    /// is a problem only while there are pods to need it.
    /// `idle` says why a missing one is not needed now (no pods to use it).
    fn used(&self, o: &Object, refs: &PodRefs, idle: Option<&'static str>) -> Vec<Pending> {
        let ns = o.key.namespace.as_deref();
        let excuse = |optional: bool| {
            if optional {
                Some("Missing (optional)")
            } else {
                idle
            }
        };
        let mut out: Vec<Pending> = Vec::new();
        for r in &refs.config_maps {
            out.push(self.referenced(Kind::ConfigMap, ns, &r.name, excuse(r.optional)));
        }
        for r in &refs.secrets {
            out.push(self.referenced(Kind::Secret, ns, &r.name, excuse(r.optional)));
        }
        for c in &refs.claims {
            out.push(self.referenced(Kind::PersistentVolumeClaim, ns, c, excuse(false)));
        }
        // Claims a StatefulSet's templates made: `<template>-<set>-<ordinal>`.
        if !refs.claim_templates.is_empty() {
            let prefixes: Vec<String> = refs
                .claim_templates
                .iter()
                .map(|t| format!("{t}-{}-", o.name()))
                .collect();
            let clusters = std::slice::from_ref(&self.cluster);
            for pvc in self.store.list(clusters, Kind::PersistentVolumeClaim) {
                let made = pvc.key.namespace.as_deref() == ns
                    && prefixes.iter().any(|p| {
                        pvc.name().strip_prefix(p.as_str()).is_some_and(|rest| {
                            !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())
                        })
                    });
                if made && !out.iter().any(|p| p.node.key.as_ref() == Some(&pvc.key)) {
                    let mut n = self.object_node(&pvc);
                    n.selected = true;
                    out.push(Pending::leaf(n));
                }
            }
        }
        out
    }

    /// An object referred to by name: found, or why not. Missing is a problem
    /// unless `excuse` says why not (shown instead, as a warning).
    fn referenced(
        &self,
        kind: Kind,
        ns: Option<&str>,
        name: &str,
        excuse: Option<&str>,
    ) -> Pending {
        let key = ObjectKey::new(self.cluster.clone(), kind, ns, name);
        let mut n = match self.store.get(&key) {
            Some(o) => self.object_node(&o),
            None => {
                let state = NodeState::absent(inventory::absent(
                    self.store,
                    &self.cluster,
                    kind,
                    self.opts.served,
                ));
                let (group, kind_name) = kind.group_kind();
                let mut n = Node::new(
                    id_of(group, kind_name, ns, name),
                    kind_name.to_string(),
                    group.to_string(),
                    name.to_string(),
                    state,
                );
                n.namespace = ns.map(str::to_string);
                if matches!(n.state, NodeState::Missing) {
                    match excuse {
                        Some(why) => {
                            n.note = Some(why.to_string());
                            n.warning = true;
                        }
                        None => {
                            n.problem = true;
                            n.problem_below = true;
                        }
                    }
                }
                n
            }
        };
        n.selected = true;
        Pending::leaf(n)
    }

    /// Services in `o`'s namespace that select its pods (or, when they are not
    /// there, pods with its template's `labels`), each with the Ingresses
    /// routing to it.
    fn services_in_front(
        &self,
        o: &Object,
        labels: &[(String, String)],
        pods: &[Arc<Object>],
    ) -> Vec<Pending> {
        let selects = |selector: &[(String, String)]| {
            selector.iter().all(|sel| labels.contains(sel))
                || pods
                    .iter()
                    .any(|p| selector.iter().all(|(k, v)| p.label(k) == Some(v.as_str())))
        };
        let clusters = std::slice::from_ref(&self.cluster);
        let ns = o.key.namespace.as_deref();
        self.store
            .list(clusters, Kind::Service)
            .into_iter()
            .filter(|svc| {
                svc.key.namespace.as_deref() == ns
                    && matches!(&svc.data, ObjectData::Service(s)
                        if !s.selector.is_empty() && selects(&s.selector))
            })
            .map(|svc| {
                let mut node = self.object_node(&svc);
                node.selected = true;
                Pending {
                    node: Box::new(node),
                    children: self.ingresses_to(&svc),
                    arranged: false,
                    hidden: HashSet::new(),
                }
            })
            .collect()
    }

    /// Ingresses that route to `svc`.
    fn ingresses_to(&self, svc: &Object) -> Vec<Pending> {
        let clusters = std::slice::from_ref(&self.cluster);
        self.store
            .list(clusters, Kind::Ingress)
            .into_iter()
            .filter(|i| {
                i.key.namespace == svc.key.namespace
                    && matches!(&i.data, ObjectData::Ingress(info)
                        if info.backends.iter().any(|b| b == svc.name()))
            })
            .map(|i| {
                let mut n = self.object_node(&i);
                n.selected = true;
                Pending::leaf(n)
            })
            .collect()
    }

    /// Below an Ingress: the Services it routes to and the pods they select.
    fn ingress_children(&self, o: &Object) -> Vec<Pending> {
        let ObjectData::Ingress(info) = &o.data else {
            return Vec::new();
        };
        let ns = o.key.namespace.as_deref();
        info.backends
            .iter()
            .map(|name| {
                let mut p = self.referenced(Kind::Service, ns, name, None);
                if let NodeState::Found(svc) = &p.node.state {
                    let svc = svc.clone();
                    p.children = self.selected_pods(&svc, &mut p.node);
                }
                p
            })
            .collect()
    }

    /// Sorts children (problems first, then kind and name) and collapses long
    /// runs of one kind into a group node.
    fn arrange(&self, parent_id: &str, mut kids: Vec<Pending>) -> Vec<Pending> {
        for k in &mut kids {
            if !k.arranged {
                let c = std::mem::take(&mut k.children);
                k.children = self.arrange(&k.node.id, c);
                k.arranged = true;
            }
            k.node.problem_below |=
                k.node.problem || k.children.iter().any(|c| c.node.problem_below);
        }
        // Each node's rank once, not per comparison.
        let ranks: Vec<(u8, bool)> = kids
            .iter()
            .map(|k| (rank(k.node.class(), &k.node.state), !k.node.problem_below))
            .collect();
        let order = order_by(kids.len(), |a, b| {
            let (x, y) = (&kids[a].node, &kids[b].node);
            (x.kind.as_str(), x.group.as_str())
                .cmp(&(y.kind.as_str(), y.group.as_str()))
                .then_with(|| ranks[a].cmp(&ranks[b]))
                .then_with(|| x.namespace.cmp(&y.namespace))
                .then_with(|| x.name.cmp(&y.name))
        });
        let kids = permute(kids, &order);
        // Group runs of one kind.
        let mut out: Vec<Pending> = Vec::new();
        let mut iter = kids.into_iter().peekable();
        while let Some(first) = iter.next() {
            let mut run = vec![first];
            while let Some(next) = iter.peek()
                && next.node.kind == run[0].node.kind
                && next.node.group == run[0].node.group
            {
                run.push(iter.next().unwrap());
            }
            let group_id = group_id(parent_id, &run[0].node.kind, &run[0].node.group);
            if run.len() <= GROUP_AFTER
                || self.opts.expand_all
                || self.opts.expanded.contains(&group_id)
            {
                out.extend(run);
                continue;
            }
            let rest = run.split_off(SHOWN_WHEN_GROUPED);
            let mut hidden = HashSet::new();
            problem_ids(&rest, &mut hidden);
            let problems = hidden.len();
            let (kind, group) = (run[0].node.kind.clone(), run[0].node.group.clone());
            out.extend(run);
            let mut n = Node::new(
                group_id,
                kind,
                group,
                format!("{} more", rest.len()),
                NodeState::Group {
                    hidden: rest.len(),
                    problems,
                },
            );
            n.problem = problems > 0;
            n.problem_below = problems > 0;
            out.push(Pending {
                hidden,
                ..Pending::leaf(n)
            });
        }
        // Problems surface first across kinds too: kinds with a problem lead.
        let mut kinds: Vec<(String, String, bool)> = Vec::new();
        for p in &out {
            let k = (p.node.kind.clone(), p.node.group.clone());
            match kinds.iter_mut().find(|(a, b, _)| (a, b) == (&k.0, &k.1)) {
                Some(e) => e.2 |= p.node.problem_below,
                None => kinds.push((k.0, k.1, p.node.problem_below)),
            }
        }
        let lead: Vec<(bool, usize)> = out
            .iter()
            .map(|p| {
                let i = kinds
                    .iter()
                    .position(|(a, b, _)| *a == p.node.kind && *b == p.node.group)
                    .unwrap_or(0);
                (!kinds[i].2, i)
            })
            .collect();
        let order = order_by(out.len(), |a, b| lead[a].cmp(&lead[b]));
        permute(out, &order)
    }
}

/// Indices `0..len` stably sorted by `cmp`. Sorting indices and then
/// [`permute`]-ing moves each (large) [`Pending`] once instead of many times.
fn order_by(len: usize, mut cmp: impl FnMut(usize, usize) -> std::cmp::Ordering) -> Vec<usize> {
    let mut order: Vec<usize> = (0..len).collect();
    order.sort_by(|&a, &b| cmp(a, b));
    order
}

/// `items` in `order` (a permutation of their indices).
fn permute<T>(items: Vec<T>, order: &[usize]) -> Vec<T> {
    let mut slots: Vec<Option<T>> = items.into_iter().map(Some).collect();
    order
        .iter()
        .map(|&i| slots[i].take().expect("each index once"))
        .collect()
}

/// The pods in `p` and below.
fn pods_in(p: &[Pending], out: &mut Vec<Arc<Object>>) {
    for c in p {
        if let NodeState::Found(o) = &c.node.state
            && o.key.kind == Kind::Pod
        {
            out.push(o.clone());
        }
        pods_in(&c.children, out);
    }
}

/// Lays out `p` and its children in pre-order, returning its row.
fn place(
    p: Pending,
    parent: Option<usize>,
    depth: usize,
    next_row: &mut usize,
    g: &mut Graph,
) -> f32 {
    let idx = g.nodes.len();
    let mut node = p.node;
    node.parent = parent;
    node.depth = depth;
    g.nodes.push(*node);
    g.columns = g.columns.max(depth + 1);
    let row = if p.children.is_empty() {
        let r = *next_row as f32;
        *next_row += 1;
        r
    } else {
        let rows: Vec<f32> = p
            .children
            .into_iter()
            .map(|c| place(c, Some(idx), depth + 1, next_row, g))
            .collect();
        (rows[0] + rows[rows.len() - 1]) / 2.
    };
    g.nodes[idx].row = row;
    row
}

/// The graph of the object at `root` (see [`has_graph`]), or `None` when it is
/// not in the store.
pub fn build(store: &Store, root: &ObjectKey, opts: &Options) -> Option<Graph> {
    build_with(store, &Index::new(store, &root.cluster), root, opts)
}

/// [`build`] with an [`Index`] of `root`'s cluster built from the same store.
pub fn build_with(store: &Store, index: &Index, root: &ObjectKey, opts: &Options) -> Option<Graph> {
    debug_assert_eq!(index.cluster, root.cluster);
    let obj = store.get(root)?;
    let cluster = root.cluster.clone();
    let b = Builder {
        store,
        cluster: cluster.clone(),
        opts,
        index,
        flux_path: RefCell::new(vec![obj.key.clone()]),
    };
    let mut root_node = b.object_node(&obj);
    let children = match obj.key.kind {
        Kind::Service => {
            let mut kids = b.selected_pods(&obj, &mut root_node);
            kids.extend(b.ingresses_to(&obj));
            kids
        }
        Kind::Ingress => b.ingress_children(&obj),
        Kind::Pod => b.pod_children(&obj),
        Kind::Node => b.node_children(&obj),
        k if WORKLOAD_KINDS.contains(&k) => b.workload_children(&obj),
        _ => b.flux_children(&obj),
    };
    let children = b.arrange(&root_node.id, children);
    root_node.problem_below = root_node.problem || children.iter().any(|c| c.node.problem_below);
    let mut tree = Pending {
        node: Box::new(root_node),
        children,
        arranged: true,
        hidden: HashSet::new(),
    };
    let mut root_index = 0;
    // The source sits left of the root.
    if let ObjectData::Flux(f) = &obj.data
        && let Some(src) = &f.source
    {
        let ns = src
            .namespace
            .clone()
            .unwrap_or_else(|| obj.namespace().to_string());
        let key =
            flux_kind(&src.kind).map(|k| ObjectKey::new(cluster.clone(), k, Some(&ns), &src.name));
        let found = key.as_ref().and_then(|k| store.get(k));
        let mut node = match found {
            Some(o) => b.object_node(&o),
            None => {
                let state = match key {
                    Some(k) => {
                        NodeState::absent(inventory::absent(store, &cluster, k.kind, opts.served))
                    }
                    None => NodeState::NotWatched,
                };
                let mut n = Node::new(
                    id_of("source.toolkit.fluxcd.io", &src.kind, Some(&ns), &src.name),
                    src.kind.clone(),
                    "source.toolkit.fluxcd.io".into(),
                    src.name.clone(),
                    state,
                );
                n.namespace = Some(ns.clone());
                n.problem = matches!(n.state, NodeState::Missing);
                n
            }
        };
        node.problem_below = node.problem || tree.node.problem_below;
        tree = Pending {
            node: Box::new(node),
            children: vec![tree],
            arranged: true,
            hidden: HashSet::new(),
        };
        root_index = 1;
    }
    let mut problem_ids_all = HashSet::new();
    problem_ids(std::slice::from_ref(&tree), &mut problem_ids_all);
    // A pod's owners sit left of it, nearest first. Not counted as problems:
    // a ReplicaSet short of ready pods is usually so because of this one.
    if obj.key.kind == Kind::Pod {
        for mut node in b.owner_chain(&obj) {
            node.problem_below = node.problem || tree.node.problem_below;
            tree = Pending {
                node: Box::new(node),
                children: vec![tree],
                arranged: true,
                hidden: HashSet::new(),
            };
            root_index += 1;
        }
    }
    let listing = needed_kinds(store, obj.clone())
        .into_iter()
        .filter(|&k| inventory::listing(store, &cluster, k, opts.served) == Listing::Listing)
        .collect();
    let mut g = Graph {
        root: root_index,
        problem_ids: problem_ids_all,
        listing,
        ..Graph::default()
    };
    let mut next_row = 0;
    place(tree, None, 0, &mut next_row, &mut g);
    g.rows = next_row;
    Some(g)
}

/// Something broken under a Flux object, and how it is reached.
#[derive(Clone, Debug)]
pub struct Cause {
    /// Node indices from just below the root to the culprit (empty when the
    /// root itself failed; just the source when the source is the problem).
    pub path: Vec<usize>,
    /// The culprit.
    pub node: usize,
    /// What is wrong, in one line.
    pub detail: String,
}

/// What is actually broken in `g` (built with `expand_all`): Flux objects that
/// failed, and otherwise the deepest unhealthy object on each red path. The root
/// comes first, then in graph order; each object once.
pub fn causes(g: &Graph) -> Vec<Cause> {
    let mut has_problem_child = vec![false; g.nodes.len()];
    for n in &g.nodes {
        if let Some(p) = n.parent
            && n.problem_below
        {
            has_problem_child[p] = true;
        }
    }
    // Left of the root sits a Flux object's source (a cause whatever happens
    // below it) or a pod's owners (never its causes).
    let flux_root = matches!(&g.nodes[g.root].state,
        NodeState::Found(o) if matches!(o.data, ObjectData::Flux(_)));
    let mut seen: HashSet<&str> = HashSet::new();
    let mut out = Vec::new();
    for (i, n) in g.nodes.iter().enumerate() {
        if !n.problem || (i < g.root && !flux_root) {
            continue;
        }
        let flux = matches!(&n.state, NodeState::Found(o) if matches!(o.data, ObjectData::Flux(_)));
        // The source is a cause whatever happens below it.
        if !flux && has_problem_child[i] && i >= g.root {
            continue;
        }
        if !seen.insert(n.id.as_str()) {
            continue;
        }
        let mut path = Vec::new();
        let mut at = Some(i);
        while let Some(j) = at {
            if j == g.root {
                break;
            }
            path.push(j);
            at = g.nodes[j].parent;
            // The source is not on the way down from the root.
            if at.is_none() {
                break;
            }
        }
        path.reverse();
        out.push(Cause {
            path,
            node: i,
            detail: detail(n),
        });
    }
    // The root's own failure leads.
    out.sort_by_key(|c| c.node != g.root);
    out
}

/// One line on what is wrong with a node.
fn detail(n: &Node) -> String {
    let NodeState::Found(o) = &n.state else {
        return match n.state {
            NodeState::Missing if n.selected => "Referenced, but not found in the cluster".into(),
            NodeState::Missing => "Applied, but not found in the cluster".into(),
            _ => "Needs attention".into(),
        };
    };
    match &o.data {
        ObjectData::Flux(f) => {
            let reason = f.reason.clone().unwrap_or_else(|| o.status_text());
            match &f.message {
                Some(m) => format!("{reason}: {m}"),
                None => reason,
            }
        }
        ObjectData::Pod(p) => {
            let mut parts = vec![p.status.to_string()];
            // An init container that has not finished blocks the rest: name it
            // first (a completed one is terminated with exit 0).
            let unfinished_init = |c: &&crate::object::ContainerInfo| {
                c.init
                    && !c.ready
                    && !matches!(c.state, ContainerState::Terminated { exit_code: 0, .. })
            };
            if let Some(c) = p
                .containers
                .iter()
                .find(unfinished_init)
                .or_else(|| p.containers.iter().find(|c| !c.ready && !c.init))
                .or_else(|| p.containers.iter().find(|c| !c.ready))
            {
                let mut s = format!("container {}", c.name);
                match (&c.state, &c.last_terminated) {
                    // A crash loop's waiting message only repeats the back-off;
                    // how the last run ended is what explains it.
                    (ContainerState::Waiting { reason, .. }, Some((code, why)))
                        if reason == "CrashLoopBackOff" =>
                    {
                        s.push_str(&format!(": last exit {code} ({why})"))
                    }
                    (
                        ContainerState::Waiting {
                            message: Some(m), ..
                        },
                        _,
                    ) => s.push_str(&format!(": {m}")),
                    (_, Some((code, why))) => s.push_str(&format!(": last exit {code} ({why})")),
                    _ => {}
                }
                parts.push(s);
            }
            if p.restarts > 0 {
                parts.push(format!("{} restarts", p.restarts));
            }
            parts.join(" · ")
        }
        ObjectData::Workload(w) if !matches!(o.key.kind, Kind::Job | Kind::CronJob) => {
            format!("{} · {}/{} ready", o.status_text(), w.ready, w.desired)
        }
        _ => o.status_text(),
    }
}

/// The most recent Warning event about each of `keys`, in one pass over the
/// cluster's events.
pub fn latest_warnings(store: &Store, keys: &[ObjectKey]) -> Vec<Option<Arc<Object>>> {
    let mut best: Vec<Option<Arc<Object>>> = vec![None; keys.len()];
    if keys.is_empty() {
        return best;
    }
    let mut clusters: Vec<ClusterId> = Vec::new();
    let mut wanted: HashMap<(&ClusterId, &str, &str, Option<&str>), Vec<usize>> = HashMap::new();
    for (i, k) in keys.iter().enumerate() {
        if !clusters.contains(&k.cluster) {
            clusters.push(k.cluster.clone());
        }
        wanted
            .entry((
                &k.cluster,
                k.kind.kind_name(),
                &*k.name,
                k.namespace.as_deref(),
            ))
            .or_default()
            .push(i);
    }
    store.for_each(&clusters, Kind::Event, |o| {
        let Some(e) = o.event() else { return };
        if !e.warning {
            return;
        }
        let at = (
            &o.key.cluster,
            e.involved_kind.as_str(),
            e.involved_name.as_str(),
            e.involved_namespace.as_deref(),
        );
        if let Some(indices) = wanted.get(&at) {
            for &i in indices {
                if best[i]
                    .as_ref()
                    .and_then(|b| b.event())
                    .is_none_or(|b| e.last_seen > b.last_seen)
                {
                    best[i] = Some(o.clone());
                }
            }
        }
    });
    best
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::object::testutil::pod;
    use crate::object::{FluxInfo, FluxRef, InventoryEntry, OwnerRef, WorkloadInfo};

    fn opts<'a>(expanded: &'a HashSet<String>, served: &'a dyn Fn(Kind) -> bool) -> Options<'a> {
        Options {
            expanded,
            expand_all: false,
            served,
        }
    }

    pub(crate) fn obj(c: &ClusterId, kind: Kind, ns: &str, name: &str, data: ObjectData) -> Object {
        Object {
            key: ObjectKey::new(c.clone(), kind, Some(ns), name),
            uid: format!("uid-{name}"),
            resource_version: "1".into(),
            created: None,
            labels: vec![],
            owners: vec![],
            data,
        }
    }

    pub(crate) fn owned_by(mut o: Object, kind: &str, name: &str) -> Object {
        // The group of the built-in kind of that name.
        let group = ["", "apps", "batch"]
            .into_iter()
            .find(|g| Kind::from_group_kind(g, kind).is_some())
            .unwrap_or("");
        o.owners.push(OwnerRef {
            group: group.into(),
            kind: kind.into(),
            name: name.into(),
            uid: format!("uid-{name}"),
            controller: true,
        });
        o
    }

    pub(crate) fn workload(desired: u32, ready: u32) -> ObjectData {
        ObjectData::Workload(WorkloadInfo {
            desired,
            ready,
            current: ready,
            up_to_date: ready,
            available: ready,
            ..Default::default()
        })
    }

    pub(crate) fn kustomization(c: &ClusterId, ids: &[&str]) -> Object {
        ks(c, "apps", Some(true), ids)
    }

    pub(crate) fn ks(c: &ClusterId, name: &str, ready: Option<bool>, ids: &[&str]) -> Object {
        obj(
            c,
            Kind::Kustomization,
            "flux-system",
            name,
            ObjectData::Flux(FluxInfo {
                ready,
                reason: (ready == Some(false)).then(|| "BuildFailed".into()),
                message: (ready == Some(false)).then(|| "kustomize build failed".into()),
                source: Some(FluxRef {
                    kind: "GitRepository".into(),
                    namespace: None,
                    name: "fleet".into(),
                }),
                inventory: Some(
                    ids.iter()
                        .map(|id| InventoryEntry::parse(id, "v1").unwrap())
                        .collect(),
                ),
                ..Default::default()
            }),
        )
    }

    pub(crate) fn pod_of(c: &ClusterId, name: &str, status: &str, rs: &str) -> Object {
        let mut p = pod(c.as_str(), "ns", name, status);
        p.uid = format!("uid-{name}");
        owned_by(p, "ReplicaSet", rs)
    }

    #[test]
    fn kustomization_tree_follows_owner_references() {
        let store = Store::new();
        let c = ClusterId::new("a");
        let k = kustomization(
            &c,
            &[
                "ns_web_apps_Deployment",
                "ns_web__Service",
                "ns_gone__ConfigMap",
            ],
        );
        store.replace_all(&c, Kind::Kustomization, vec![k.clone()]);
        store.replace_all(&c, Kind::GitRepository, vec![]);
        store.replace_all(
            &c,
            Kind::Deployment,
            vec![obj(&c, Kind::Deployment, "ns", "web", workload(2, 1))],
        );
        store.replace_all(&c, Kind::Service, vec![]);
        store.replace_all(&c, Kind::ConfigMap, vec![]);
        store.replace_all(
            &c,
            Kind::ReplicaSet,
            vec![
                owned_by(
                    obj(&c, Kind::ReplicaSet, "ns", "web-new", workload(2, 1)),
                    "Deployment",
                    "web",
                ),
                // An old revision: scaled down and empty, so hidden.
                owned_by(
                    obj(&c, Kind::ReplicaSet, "ns", "web-old", workload(0, 0)),
                    "Deployment",
                    "web",
                ),
            ],
        );
        store.replace_all(
            &c,
            Kind::Pod,
            vec![
                pod_of(&c, "web-new-a", "Running", "web-new"),
                pod_of(&c, "web-new-b", "CrashLoopBackOff", "web-new"),
            ],
        );

        let g = build(&store, &k.key, &opts(&HashSet::new(), &|_| true)).unwrap();
        let shape: Vec<(usize, &str, &str)> = g
            .nodes
            .iter()
            .map(|n| (n.depth, n.kind.as_str(), n.name.as_str()))
            .collect();
        assert_eq!(
            shape,
            [
                (0, "GitRepository", "fleet"),
                (1, "Kustomization", "apps"),
                // Kinds with problems lead: the missing ConfigMap and the
                // Deployment whose pod crashes.
                (2, "ConfigMap", "gone"),
                (2, "Deployment", "web"),
                (3, "ReplicaSet", "web-new"),
                (4, "Pod", "web-new-b"),
                (4, "Pod", "web-new-a"),
                (2, "Service", "web"),
            ]
        );
        // The source is missing from a loaded (empty) bucket.
        assert!(matches!(g.nodes[0].state, NodeState::Missing));
        assert!(matches!(g.nodes[2].state, NodeState::Missing));
        assert!(matches!(g.nodes[7].state, NodeState::Missing));
        assert_eq!((g.columns, g.rows), (5, 4));
        // Leaves take consecutive rows; parents sit between their children.
        let rows: Vec<f32> = g.nodes.iter().map(|n| n.row).collect();
        assert_eq!(rows, [1.5, 1.5, 0., 1.5, 1.5, 1., 2., 3.]);
        assert_eq!(g.nodes[5].parent, Some(4));
        // The path to the crashing pod is marked.
        let below: Vec<bool> = g.nodes.iter().map(|n| n.problem_below).collect();
        assert_eq!(below, [true, true, true, true, true, true, false, true]);
        assert_eq!(g.problems(), 4);
    }

    #[test]
    fn long_runs_collapse_until_expanded() {
        let store = Store::new();
        let c = ClusterId::new("a");
        let ids: Vec<String> = (0..8).map(|i| format!("ns_cm{i}__ConfigMap")).collect();
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        let k = kustomization(&c, &ids);
        store.replace_all(&c, Kind::Kustomization, vec![k.clone()]);
        // cm6 and cm7 are missing.
        store.replace_all(
            &c,
            Kind::ConfigMap,
            (0..6)
                .map(|i| {
                    obj(
                        &c,
                        Kind::ConfigMap,
                        "ns",
                        &format!("cm{i}"),
                        ObjectData::Meta,
                    )
                })
                .collect(),
        );
        let g = build(&store, &k.key, &opts(&HashSet::new(), &|_| true)).unwrap();
        let names: Vec<&str> = g.nodes.iter().skip(2).map(|n| n.name.as_str()).collect();
        // Missing ones first, then the group of the rest.
        assert_eq!(names, ["cm6", "cm7", "cm0", "cm1", "4 more"]);
        let group = &g.nodes[6];
        assert!(matches!(
            group.state,
            NodeState::Group {
                hidden: 4,
                problems: 0
            }
        ));
        assert!(!group.problem);

        // A cluster without GitRepositories: the source is not "loading" forever.
        assert!(matches!(g.nodes[0].state, NodeState::Loading));
        let g2 = build(
            &store,
            &k.key,
            &opts(&HashSet::new(), &|k| k != Kind::GitRepository),
        )
        .unwrap();
        assert!(matches!(g2.nodes[0].state, NodeState::NotWatched));

        let expanded = HashSet::from([group.id.clone()]);
        let g = build(&store, &k.key, &opts(&expanded, &|_| true)).unwrap();
        assert_eq!(g.nodes.len(), 2 + 8);
    }

    #[test]
    fn kinds_that_failed_to_load_show_the_error() {
        let store = Store::new();
        let c = ClusterId::new("a");
        let k = kustomization(&c, &["ns_creds__Secret"]);
        store.replace_all(&c, Kind::Kustomization, vec![k.clone()]);
        // Neither the source's kind nor the Secrets ever listed.
        store.set_error(
            &c,
            Kind::GitRepository,
            Some("gitrepositories is forbidden".into()),
        );
        store.set_error(&c, Kind::Secret, Some("secrets is forbidden".into()));
        let g = build(&store, &k.key, &opts(&HashSet::new(), &|_| true)).unwrap();
        assert!(matches!(&g.nodes[0].state, NodeState::Failed(e) if e.contains("gitrepositories")));
        assert_eq!(g.nodes[2].name, "creds");
        assert!(matches!(&g.nodes[2].state, NodeState::Failed(e) if e.contains("secrets")));
    }

    #[test]
    fn helm_release_finds_labelled_objects() {
        let store = Store::new();
        let c = ClusterId::new("a");
        let hr = obj(
            &c,
            Kind::HelmRelease,
            "data",
            "redis",
            ObjectData::Flux(FluxInfo {
                ready: Some(true),
                ..Default::default()
            }),
        );
        store.replace_all(&c, Kind::HelmRelease, vec![hr.clone()]);
        let labelled = |mut o: Object, release: &str| {
            o.labels = vec![
                ("helm.toolkit.fluxcd.io/name".into(), release.into()),
                ("helm.toolkit.fluxcd.io/namespace".into(), "data".into()),
            ];
            o
        };
        store.replace_all(
            &c,
            Kind::StatefulSet,
            vec![
                labelled(
                    obj(&c, Kind::StatefulSet, "data", "redis", workload(1, 1)),
                    "redis",
                ),
                labelled(
                    obj(&c, Kind::StatefulSet, "data", "other", workload(1, 1)),
                    "other",
                ),
            ],
        );
        store.replace_all(
            &c,
            Kind::Pod,
            vec![owned_by(
                pod(c.as_str(), "data", "redis-0", "Running"),
                "StatefulSet",
                "redis",
            )],
        );
        let g = build(&store, &hr.key, &opts(&HashSet::new(), &|_| true)).unwrap();
        let names: Vec<(&str, &str)> = g
            .nodes
            .iter()
            .map(|n| (n.kind.as_str(), n.name.as_str()))
            .collect();
        assert_eq!(
            names,
            [
                ("HelmRelease", "redis"),
                ("StatefulSet", "redis"),
                ("Pod", "redis-0")
            ]
        );
        assert_eq!(g.problems(), 0);
        assert!(watch_kinds(&store, &hr).contains(&Kind::StatefulSet));
    }

    fn service(c: &ClusterId, name: &str, selector: &[(&str, &str)]) -> Object {
        obj(
            c,
            Kind::Service,
            "ns",
            name,
            ObjectData::Service(crate::object::ServiceInfo {
                type_: "ClusterIP".into(),
                selector: selector
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
                ..Default::default()
            }),
        )
    }

    /// A Deployment `web` with one ReplicaSet and pods `web-new-a` (running) and
    /// `web-new-b` (crashing); both carry `app=web`.
    pub(crate) fn web(store: &Store, c: &ClusterId) {
        store.replace_all(
            c,
            Kind::Deployment,
            vec![obj(c, Kind::Deployment, "ns", "web", workload(2, 1))],
        );
        store.replace_all(
            c,
            Kind::ReplicaSet,
            vec![owned_by(
                obj(c, Kind::ReplicaSet, "ns", "web-new", workload(2, 1)),
                "Deployment",
                "web",
            )],
        );
        store.replace_all(
            c,
            Kind::Pod,
            vec![
                pod_of(c, "web-new-a", "Running", "web-new"),
                pod_of(c, "web-new-b", "CrashLoopBackOff", "web-new"),
            ],
        );
    }

    #[test]
    fn services_link_the_pods_they_select() {
        let store = Store::new();
        let c = ClusterId::new("a");
        let k = kustomization(
            &c,
            &["ns_web__Service", "ns_typo__Service", "ns_ext__Service"],
        );
        store.replace_all(&c, Kind::Kustomization, vec![k.clone()]);
        web(&store, &c);
        store.replace_all(
            &c,
            Kind::Service,
            vec![
                service(&c, "web", &[("app", "web")]),
                service(&c, "typo", &[("app", "wbe")]),
                // No selector (ExternalName, manual endpoints): nothing to check.
                service(&c, "ext", &[]),
            ],
        );
        let g = build(&store, &k.key, &opts(&HashSet::new(), &|_| true)).unwrap();
        let shape: Vec<(usize, &str, bool)> = g
            .nodes
            .iter()
            .skip(2)
            .map(|n| (n.depth, n.name.as_str(), n.selected))
            .collect();
        assert_eq!(
            shape,
            [
                (2, "web", false),
                (3, "web-new-b", true),
                (3, "web-new-a", true),
                (2, "ext", false),
                (2, "typo", false),
            ]
        );
        let typo = g.nodes.iter().find(|n| n.name == "typo").unwrap();
        assert_eq!(typo.note.as_deref(), Some("No pods selected"));
        assert!(typo.warning && !typo.problem);
        let ext = g.nodes.iter().find(|n| n.name == "ext").unwrap();
        assert!(ext.note.is_none() && !ext.warning);
        // The Service leads to the crashing pod.
        assert!(g.nodes[2].problem_below);
        assert_eq!(g.problems(), 1);
    }

    fn shape(g: &Graph) -> Vec<(usize, String, bool)> {
        g.nodes
            .iter()
            .map(|n| (n.depth, format!("{} {}", n.kind, n.name), n.selected))
            .collect()
    }

    fn ingress(c: &ClusterId, name: &str, backends: &[&str]) -> Object {
        obj(
            c,
            Kind::Ingress,
            "ns",
            name,
            ObjectData::Ingress(crate::object::IngressInfo {
                backends: backends.iter().map(|b| b.to_string()).collect(),
                ..Default::default()
            }),
        )
    }

    #[test]
    fn pod_graph_shows_its_owners_what_it_uses_and_what_routes_to_it() {
        let store = Store::new();
        let c = ClusterId::new("a");
        web(&store, &c);
        // The Deployment has no ready pod: red, but not the pod's cause.
        store.replace_all(
            &c,
            Kind::Deployment,
            vec![obj(&c, Kind::Deployment, "ns", "web", workload(2, 0))],
        );
        let mut p = pod_of(&c, "web-new-b", "CrashLoopBackOff", "web-new");
        if let ObjectData::Pod(info) = &mut p.data {
            info.refs.add_config_map("app-config", false);
            info.refs.add_secret("db-creds", false);
        }
        store.upsert(p.clone());
        store.replace_all(
            &c,
            Kind::ConfigMap,
            vec![obj(
                &c,
                Kind::ConfigMap,
                "ns",
                "app-config",
                ObjectData::Meta,
            )],
        );
        store.replace_all(&c, Kind::Secret, vec![]);
        store.replace_all(
            &c,
            Kind::Service,
            vec![service(&c, "web", &[("app", "web")])],
        );
        store.replace_all(&c, Kind::Ingress, vec![ingress(&c, "site", &["web"])]);
        let g = build(&store, &p.key, &opts(&HashSet::new(), &|_| true)).unwrap();
        let s = |d: usize, n: &str, sel: bool| (d, n.to_string(), sel);
        assert_eq!(
            shape(&g),
            [
                s(0, "Deployment web", false),
                s(1, "ReplicaSet web-new", false),
                s(2, "Pod web-new-b", false),
                s(3, "Secret db-creds", true),
                s(3, "ConfigMap app-config", true),
                s(3, "Service web", true),
                s(4, "Ingress site", true),
            ]
        );
        assert_eq!(g.root, 2);
        // The edges down to the pod are red; the owners do not count.
        assert!(g.nodes[0].problem && g.nodes[0].problem_below);
        assert_eq!(g.problems(), 2);
        let culprits: Vec<&str> = causes(&g)
            .iter()
            .map(|c| g.nodes[c.node].name.as_str())
            .collect();
        assert_eq!(culprits, ["db-creds"]);
        let kinds = watch_kinds(&store, &p);
        for k in [
            Kind::ReplicaSet,
            Kind::Deployment,
            Kind::Secret,
            Kind::Ingress,
        ] {
            assert!(kinds.contains(&k), "{k:?}");
        }
        assert!(!kinds.contains(&Kind::StatefulSet));

        // A finished pod no longer needs the Secret; an owner that is gone
        // shows as missing without being a problem.
        let mut done = pod_of(&c, "batch-x", "Completed", "gone");
        if let ObjectData::Pod(info) = &mut done.data {
            info.refs.add_secret("db-creds", false);
        }
        store.upsert(done.clone());
        let g = build(&store, &done.key, &opts(&HashSet::new(), &|_| true)).unwrap();
        assert_eq!(g.root, 1);
        let owner = &g.nodes[0];
        assert_eq!(
            (owner.kind.as_str(), owner.name.as_str()),
            ("ReplicaSet", "gone")
        );
        assert!(matches!(owner.state, NodeState::Missing) && !owner.problem);
        let secret = g.nodes.iter().find(|n| n.name == "db-creds").unwrap();
        assert!(!secret.problem && secret.warning);
        assert_eq!(secret.note.as_deref(), Some("Missing, pod has finished"));
        assert_eq!(g.problems(), 0);

        // A custom resource named like a built-in kind is not that kind.
        let mut trained = pod_of(&c, "train-0", "Running", "x");
        trained.owners = vec![crate::object::OwnerRef {
            group: "batch.volcano.sh".into(),
            kind: "Job".into(),
            name: "train".into(),
            uid: "uid-train".into(),
            controller: true,
        }];
        store.upsert(trained.clone());
        let g = build(&store, &trained.key, &opts(&HashSet::new(), &|_| true)).unwrap();
        assert!(matches!(g.nodes[0].state, NodeState::NotWatched));
        assert_eq!(g.nodes[0].group, "batch.volcano.sh");
    }

    #[test]
    fn node_graph_shows_its_pods_under_their_workloads() {
        use crate::object::NodeInfo;
        let store = Store::new();
        let c = ClusterId::new("a");
        web(&store, &c);
        let node = |name: &str| Object {
            key: ObjectKey::new(c.clone(), Kind::Node, None, name),
            uid: format!("uid-{name}"),
            resource_version: "1".into(),
            created: None,
            labels: vec![],
            owners: vec![],
            data: ObjectData::Node(NodeInfo {
                ready: true,
                ..Default::default()
            }),
        };
        store.replace_all(&c, Kind::Node, vec![node("n1"), node("n2")]);
        store.replace_all(
            &c,
            Kind::DaemonSet,
            vec![obj(&c, Kind::DaemonSet, "ns", "proxy", workload(2, 2))],
        );
        // Unavailable for want of pods elsewhere; its pod here is fine.
        store.replace_all(
            &c,
            Kind::Deployment,
            vec![
                obj(&c, Kind::Deployment, "ns", "web", workload(2, 1)),
                obj(&c, Kind::Deployment, "ns", "api", workload(3, 0)),
            ],
        );
        let mut rs = store.list(std::slice::from_ref(&c), Kind::ReplicaSet);
        rs.push(Arc::new(owned_by(
            obj(&c, Kind::ReplicaSet, "ns", "api-1", workload(3, 0)),
            "Deployment",
            "api",
        )));
        store.replace_all(
            &c,
            Kind::ReplicaSet,
            rs.iter().map(|o| (**o).clone()).collect(),
        );
        let on = |mut p: Object, n: &str| {
            if let ObjectData::Pod(info) = &mut p.data {
                info.node = Some(n.into());
            }
            p
        };
        let mut pods = vec![
            on(pod_of(&c, "web-new-a", "Running", "web-new"), "n1"),
            on(pod_of(&c, "web-new-b", "CrashLoopBackOff", "web-new"), "n1"),
            // Elsewhere: not on this node's graph.
            on(pod_of(&c, "web-new-c", "Running", "web-new"), "n2"),
            on(
                owned_by(pod("a", "ns", "proxy-x", "Running"), "DaemonSet", "proxy"),
                "n1",
            ),
            // A static pod (owned by its node) and one without owners.
            on(
                owned_by(pod("a", "ns", "etcd-n1", "Running"), "Node", "n1"),
                "n1",
            ),
            on(pod("a", "ns", "debug", "Running"), "n1"),
            // Its ReplicaSet is gone.
            on(pod_of(&c, "old-x", "Running", "old"), "n1"),
            on(pod_of(&c, "api-1-a", "Running", "api-1"), "n1"),
            // Finished: no longer uses the node.
            on(pod_of(&c, "web-new-done", "Completed", "web-new"), "n1"),
        ];
        // A static pod's reference names the node, here by an older uid
        // (the node registered again).
        if let Some(r) = pods[4].owners.first_mut() {
            r.group = String::new();
            r.uid = "uid-n1-before".into();
        }
        store.replace_all(&c, Kind::Pod, pods);
        for k in [Kind::Job, Kind::StatefulSet, Kind::CronJob] {
            store.replace_all(&c, k, vec![]);
        }
        let key = ObjectKey::new(c.clone(), Kind::Node, None, "n1");
        let g = build(&store, &key, &opts(&HashSet::new(), &|_| true)).unwrap();
        let s = |d: usize, n: &str| (d, n.to_string(), false);
        assert_eq!(
            shape(&g),
            [
                s(0, "Node n1"),
                // The workload with a crashing pod here leads; its crashing
                // pod comes first.
                s(1, "Deployment web"),
                s(2, "Pod web-new-b"),
                s(2, "Pod web-new-a"),
                // Unavailable, but fine here: after the one broken here.
                s(1, "Deployment api"),
                s(2, "Pod api-1-a"),
                s(1, "DaemonSet proxy"),
                s(2, "Pod proxy-x"),
                s(1, "Pod debug"),
                s(1, "Pod etcd-n1"),
                s(1, "ReplicaSet old"),
                s(2, "Pod old-x"),
            ]
        );
        // Only the crashing pod counts, not its Deployment (short of ready
        // pods on any node) nor the missing ReplicaSet.
        assert_eq!(g.problems(), 1);
        let culprits: Vec<&str> = causes(&g)
            .iter()
            .map(|c| g.nodes[c.node].name.as_str())
            .collect();
        assert_eq!(culprits, ["web-new-b"]);
        assert!(!g.nodes[1].problem && g.nodes[1].problem_below);
        // Owners take their colour from their pods here, and say so.
        let named = |name: &str| g.nodes.iter().find(|n| n.name == name).unwrap();
        assert_eq!(named("web").class(), Some(StatusClass::Problem));
        assert_eq!(named("web").note.as_deref(), Some("1 of 2 unhealthy"));
        assert_eq!(named("api").class(), Some(StatusClass::Ok));
        assert_eq!(named("api").note.as_deref(), Some("1 pod here"));
        assert_eq!(named("old").class(), Some(StatusClass::Ok));
        assert_eq!(named("old").note.as_deref(), Some("Missing · 1 pod here"));
        let kinds = watch_kinds(&store, &store.get(&key).unwrap());
        for k in [
            Kind::Pod,
            Kind::ReplicaSet,
            Kind::Deployment,
            Kind::DaemonSet,
            Kind::CronJob,
        ] {
            assert!(kinds.contains(&k), "{k:?}");
        }
        assert!(!kinds.contains(&Kind::Service));
    }

    #[test]
    fn workload_graph_shows_what_it_made_uses_and_sits_behind() {
        let store = Store::new();
        let c = ClusterId::new("a");
        web(&store, &c);
        // The Deployment's pods read a ConfigMap and a Secret, maybe a second ConfigMap.
        let mut refs = PodRefs {
            labels: vec![("app".into(), "web".into())],
            ..Default::default()
        };
        refs.add_config_map("app-config", false);
        refs.add_config_map("flags", true);
        refs.add_secret("db-creds", false);
        let mut d = obj(&c, Kind::Deployment, "ns", "web", workload(2, 1));
        if let ObjectData::Workload(w) = &mut d.data {
            w.refs = refs;
        }
        store.replace_all(&c, Kind::Deployment, vec![d.clone()]);
        store.replace_all(
            &c,
            Kind::ConfigMap,
            vec![obj(
                &c,
                Kind::ConfigMap,
                "ns",
                "app-config",
                ObjectData::Meta,
            )],
        );
        store.replace_all(&c, Kind::Secret, vec![]);
        store.replace_all(
            &c,
            Kind::Service,
            vec![
                service(&c, "web", &[("app", "web")]),
                service(&c, "api", &[("app", "api")]),
            ],
        );
        store.replace_all(
            &c,
            Kind::Ingress,
            vec![
                ingress(&c, "site", &["web"]),
                ingress(&c, "other", &["api"]),
            ],
        );
        let g = build(&store, &d.key, &opts(&HashSet::new(), &|_| true)).unwrap();
        assert_eq!(g.root, 0);
        let s = |d: usize, n: &str, sel: bool| (d, n.to_string(), sel);
        assert_eq!(
            shape(&g),
            [
                s(0, "Deployment web", false),
                s(1, "ReplicaSet web-new", false),
                s(2, "Pod web-new-b", false),
                s(2, "Pod web-new-a", false),
                s(1, "Secret db-creds", true),
                // Missing first, even when optional.
                s(1, "ConfigMap flags", true),
                s(1, "ConfigMap app-config", true),
                s(1, "Service web", true),
                s(2, "Ingress site", true),
            ]
        );
        let flags = g.nodes.iter().find(|n| n.name == "flags").unwrap();
        assert!(matches!(flags.state, NodeState::Missing));
        assert!(flags.warning && !flags.problem);
        assert_eq!(flags.note.as_deref(), Some("Missing (optional)"));
        // The crashing pod and the missing Secret; not the Deployment itself.
        let causes: Vec<(String, String)> = causes(&g)
            .iter()
            .map(|c| (g.nodes[c.node].name.clone(), c.detail.clone()))
            .collect();
        assert_eq!(causes.len(), 2);
        assert_eq!(causes[0].0, "web-new-b");
        assert_eq!(
            causes[1],
            (
                "db-creds".into(),
                "Referenced, but not found in the cluster".into()
            )
        );
        // Claims were never listed; Secrets were (and are empty).
        assert!(g.listing.contains(&Kind::PersistentVolumeClaim));
        assert!(!g.listing.contains(&Kind::Secret));
        let kinds = watch_kinds(&store, &d);
        for k in [Kind::Pod, Kind::ConfigMap, Kind::Secret, Kind::Ingress] {
            assert!(kinds.contains(&k), "{k:?}");
        }
    }

    #[test]
    fn statefulset_claims_come_from_its_templates() {
        let store = Store::new();
        let c = ClusterId::new("a");
        let mut set = obj(&c, Kind::StatefulSet, "ns", "db", workload(2, 2));
        if let ObjectData::Workload(w) = &mut set.data {
            w.refs.claim_templates = vec!["data".into()];
        }
        store.replace_all(&c, Kind::StatefulSet, vec![set.clone()]);
        let pvc =
            |ns: &str, name: &str| obj(&c, Kind::PersistentVolumeClaim, ns, name, ObjectData::Meta);
        store.replace_all(
            &c,
            Kind::PersistentVolumeClaim,
            vec![
                pvc("ns", "data-db-0"),
                pvc("ns", "data-db-1"),
                // Another set's, a non-ordinal suffix, another namespace.
                pvc("ns", "data-db-cache-0"),
                pvc("ns", "data-db-x"),
                pvc("other", "data-db-0"),
            ],
        );
        let g = build(&store, &set.key, &opts(&HashSet::new(), &|_| true)).unwrap();
        let names: Vec<&str> = g.nodes.iter().skip(1).map(|n| n.name.as_str()).collect();
        assert_eq!(names, ["data-db-0", "data-db-1"]);
        assert!(g.nodes[1].namespace.as_deref() == Some("ns"));
    }

    #[test]
    fn ingress_graph_follows_its_services_to_their_pods() {
        let store = Store::new();
        let c = ClusterId::new("a");
        web(&store, &c);
        store.replace_all(
            &c,
            Kind::Service,
            vec![service(&c, "web", &[("app", "web")])],
        );
        let ing = ingress(&c, "site", &["web", "gone"]);
        store.replace_all(&c, Kind::Ingress, vec![ing.clone()]);
        let g = build(&store, &ing.key, &opts(&HashSet::new(), &|_| true)).unwrap();
        let s = |d: usize, n: &str, sel: bool| (d, n.to_string(), sel);
        assert_eq!(
            shape(&g),
            [
                s(0, "Ingress site", false),
                s(1, "Service gone", true),
                s(1, "Service web", true),
                s(2, "Pod web-new-b", true),
                s(2, "Pod web-new-a", true),
            ]
        );
        let gone = g.nodes.iter().find(|n| n.name == "gone").unwrap();
        assert!(gone.problem && matches!(gone.state, NodeState::Missing));
        assert_eq!(g.problems(), 2);

        // A Service's graph: its pods and the Ingresses routing to it.
        let svc = ObjectKey::new(c.clone(), Kind::Service, Some("ns"), "web");
        let g = build(&store, &svc, &opts(&HashSet::new(), &|_| true)).unwrap();
        assert_eq!(
            shape(&g),
            [
                s(0, "Service web", false),
                s(1, "Pod web-new-b", true),
                s(1, "Pod web-new-a", true),
                s(1, "Ingress site", true),
            ]
        );
    }

    #[test]
    fn without_pods_a_missing_reference_is_only_a_warning() {
        let store = Store::new();
        let c = ClusterId::new("a");
        // A CronJob between runs needs its Secret only when it next runs.
        let mut cron = obj(&c, Kind::CronJob, "ns", "nightly", workload(0, 0));
        if let ObjectData::Workload(w) = &mut cron.data {
            w.refs.add_secret("token", false);
        }
        store.replace_all(&c, Kind::CronJob, vec![cron.clone()]);
        store.replace_all(&c, Kind::Job, vec![]);
        store.replace_all(&c, Kind::Pod, vec![]);
        store.replace_all(&c, Kind::Secret, vec![]);
        let g = build(&store, &cron.key, &opts(&HashSet::new(), &|_| true)).unwrap();
        let token = g.nodes.iter().find(|n| n.name == "token").unwrap();
        assert!(matches!(token.state, NodeState::Missing));
        assert!(token.warning && !token.problem);
        assert_eq!(token.note.as_deref(), Some("Missing, no pods now"));
        assert!(causes(&g).is_empty());
    }

    #[test]
    fn services_selecting_pod_only_labels_front_the_workload() {
        let store = Store::new();
        let c = ClusterId::new("a");
        web(&store, &c);
        // The template has no labels; a controller labelled the pods.
        let mut pods = store.list(std::slice::from_ref(&c), Kind::Pod);
        let pods: Vec<Object> = pods
            .drain(..)
            .map(|p| {
                let mut p = (*p).clone();
                p.labels.push(("pod-template-hash".into(), "new".into()));
                p
            })
            .collect();
        store.replace_all(&c, Kind::Pod, pods);
        store.replace_all(
            &c,
            Kind::Service,
            vec![service(&c, "by-hash", &[("pod-template-hash", "new")])],
        );
        let d = ObjectKey::new(c.clone(), Kind::Deployment, Some("ns"), "web");
        let g = build(&store, &d, &opts(&HashSet::new(), &|_| true)).unwrap();
        assert!(g.nodes.iter().any(|n| n.name == "by-hash" && n.depth == 1));

        // A Service's graph watches no owner kinds.
        let svc = store
            .get(&ObjectKey::new(
                c.clone(),
                Kind::Service,
                Some("ns"),
                "by-hash",
            ))
            .unwrap();
        let kinds = watch_kinds(&store, &svc);
        assert_eq!(kinds, [Kind::Pod, Kind::Service, Kind::Ingress]);
    }

    #[test]
    fn only_flux_objects_workloads_pods_nodes_services_and_ingresses_have_graphs() {
        for k in [
            Kind::Kustomization,
            Kind::HelmRelease,
            Kind::Deployment,
            Kind::StatefulSet,
            Kind::DaemonSet,
            Kind::Job,
            Kind::CronJob,
            Kind::Service,
            Kind::Ingress,
            Kind::Pod,
            Kind::Node,
        ] {
            assert!(has_graph(k), "{k:?}");
        }
        for k in [Kind::ReplicaSet, Kind::ConfigMap, Kind::Namespace] {
            assert!(!has_graph(k), "{k:?}");
        }
    }

    #[test]
    fn a_pod_under_its_replicaset_and_a_service_counts_once() {
        let store = Store::new();
        let c = ClusterId::new("a");
        let k = kustomization(&c, &["ns_web_apps_Deployment", "ns_web__Service"]);
        store.replace_all(&c, Kind::Kustomization, vec![k.clone()]);
        web(&store, &c);
        store.replace_all(
            &c,
            Kind::Service,
            vec![service(&c, "web", &[("app", "web")])],
        );
        let g = build(&store, &k.key, &opts(&HashSet::new(), &|_| true)).unwrap();
        let crashing = g.nodes.iter().filter(|n| n.name == "web-new-b").count();
        assert_eq!((crashing, g.problems()), (2, 1));
        // Either copy finds both, and says where they are.
        let first = g.nodes.iter().position(|n| n.name == "web-new-b").unwrap();
        let copies = g.copies(first);
        assert_eq!(copies.len(), 2);
        assert!(copies.contains(&first));
        assert_eq!(g.copies(copies[1]), copies);
        let caption = g.copies_caption(copies[1]).unwrap();
        assert!(
            caption.starts_with("Pod web-new-b is drawn 2×: under ReplicaSet "),
            "{caption}"
        );
        assert!(caption.ends_with(" and Service web"), "{caption}");
        // Objects drawn once, and the root, have none.
        let rs = g.nodes.iter().position(|n| n.kind == "ReplicaSet").unwrap();
        assert!(g.copies(rs).is_empty() && g.copies_caption(rs).is_none());
        assert!(g.copies(g.root).is_empty());
        let copied = g.copied();
        assert_eq!(copied.len(), g.nodes.len());
        for (i, &is_copied) in copied.iter().enumerate() {
            assert_eq!(is_copied, !g.copies(i).is_empty(), "node {i}");
        }
        let all = Options {
            expanded: &HashSet::new(),
            expand_all: true,
            served: &|_| true,
        };
        let causes = causes(&build(&store, &k.key, &all).unwrap());
        assert_eq!(causes.len(), 1);
    }

    #[test]
    fn missing_objects_have_copies_and_groups_do_not() {
        let node = |id: &str, kind: &str, state: NodeState, parent: Option<usize>| {
            let mut n = Node::new(id.into(), kind.into(), String::new(), id.into(), state);
            n.parent = parent;
            n
        };
        let group = || NodeState::Group {
            hidden: 3,
            problems: 0,
        };
        let g = Graph {
            nodes: vec![
                node("Pod/ns/a", "Pod", NodeState::Missing, None),
                node("Pod/ns/b", "Pod", NodeState::Missing, None),
                node("ConfigMap/ns/cm", "ConfigMap", NodeState::Missing, Some(0)),
                node("ConfigMap/ns/cm", "ConfigMap", NodeState::Missing, Some(1)),
                node("Pod/ns/a#Secret", "Secret", group(), Some(0)),
                node("Pod/ns/a#Secret", "Secret", group(), Some(1)),
            ],
            ..Graph::default()
        };
        assert_eq!(g.copies(2), [2, 3]);
        assert_eq!(g.copied(), [false, false, true, true, false, false]);
        assert!(g.copies(4).is_empty());
        assert_eq!(
            g.copies_caption(3).as_deref(),
            Some("ConfigMap ConfigMap/ns/cm is drawn 2×: under Pod Pod/ns/a and Pod Pod/ns/b")
        );
    }

    #[test]
    fn lists_the_kinds_it_still_waits_for() {
        let store = Store::new();
        let c = ClusterId::new("a");
        let k = kustomization(&c, &["ns_web_apps_Deployment"]);
        store.replace_all(&c, Kind::Kustomization, vec![k.clone()]);
        let g = || build(&store, &k.key, &opts(&HashSet::new(), &|_| true)).unwrap();
        assert!(g().listing.contains(&Kind::Pod));
        web(&store, &c);
        for kind in [Kind::Service, Kind::Job, Kind::GitRepository] {
            store.replace_all(&c, kind, vec![]);
        }
        assert_eq!(g().listing, []);
        // A kind that failed, or that listed and is reconnecting, brings
        // nothing more.
        store.set_error(&c, Kind::Service, Some("connection reset".into()));
        assert_eq!(g().listing, []);
        // Kinds the cluster does not serve are not waited for.
        let k2 = kustomization(&c, &["ns_x_source.toolkit.fluxcd.io_HelmRepository"]);
        let g2 = |served: &dyn Fn(Kind) -> bool| {
            store.replace_all(&c, Kind::Kustomization, vec![k2.clone()]);
            build(&store, &k2.key, &opts(&HashSet::new(), served)).unwrap()
        };
        assert_eq!(g2(&|_| true).listing, [Kind::HelmRepository]);
        assert_eq!(g2(&|k| k != Kind::HelmRepository).listing, []);
    }

    #[test]
    fn group_members_are_what_the_group_hid() {
        let store = Store::new();
        let c = ClusterId::new("a");
        let ids: Vec<String> = (0..8).map(|i| format!("ns_cm{i}__ConfigMap")).collect();
        let mut ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        ids.push("ns_web_apps_Deployment");
        let k = kustomization(&c, &ids);
        store.replace_all(&c, Kind::Kustomization, vec![k.clone()]);
        store.replace_all(&c, Kind::ConfigMap, vec![]);
        web(&store, &c);
        let root_id = id_of(
            "kustomize.toolkit.fluxcd.io",
            "Kustomization",
            Some("flux-system"),
            "apps",
        );
        let closed = build(&store, &k.key, &opts(&HashSet::new(), &|_| true)).unwrap();
        let group = closed.nodes.iter().find(|n| n.name == "4 more").unwrap();
        assert_eq!(group.id, group_id(&root_id, "ConfigMap", ""));
        let expanded = HashSet::from([group.id.clone()]);
        let g = build(&store, &k.key, &opts(&expanded, &|_| true)).unwrap();
        let members = g.group_members(g.root, &root_id, "ConfigMap", "");
        // The 4 it hid, not the 4 shown before, nor the Deployment's subtree.
        let names: Vec<&str> = members.iter().map(|&i| g.nodes[i].name.as_str()).collect();
        assert_eq!(names, ["cm4", "cm5", "cm6", "cm7"]);
        // The API group is part of what a group is.
        assert!(
            g.group_members(g.root, &root_id, "ConfigMap", "x.io")
                .is_empty()
        );
        assert!(g.group_members(g.root, "nope", "ConfigMap", "").is_empty());
        assert_ne!(
            group_id("p", "Kustomization", "a.io"),
            group_id("p", "Kustomization", "b.io")
        );
    }

    #[test]
    fn subtree_follows_the_occurrence_asked_for() {
        let store = Store::new();
        let c = ClusterId::new("a");
        let root = ks(
            &c,
            "flux-system",
            Some(true),
            &["flux-system_flux-system_kustomize.toolkit.fluxcd.io_Kustomization"],
        );
        store.replace_all(&c, Kind::Kustomization, vec![root.clone()]);
        let g = build(&store, &root.key, &opts(&HashSet::new(), &|_| true)).unwrap();
        let id = &g.nodes[g.root].id;
        let copy = (0..g.nodes.len())
            .find(|&i| i != g.root && g.nodes[i].id == *id)
            .expect("listed in its own inventory");
        // The copy alone, not the whole graph under the root it shares an id with.
        assert_eq!(g.subtree(copy, id), Some(vec![copy]));
        assert_eq!(g.subtree(g.root, id).unwrap().len(), g.nodes.len() - g.root);
        // A stale index falls back to the first node with the id.
        assert_eq!(g.subtree(999, id).unwrap()[0], g.root);
        assert_eq!(g.subtree(0, "nope"), None);
    }

    #[test]
    fn nested_flux_objects_open_in_place() {
        let store = Store::new();
        let c = ClusterId::new("a");
        // Like a Flux bootstrap: flux-system lists itself and the apps Kustomization.
        let root = ks(
            &c,
            "flux-system",
            Some(true),
            &[
                "flux-system_flux-system_kustomize.toolkit.fluxcd.io_Kustomization",
                "flux-system_apps_kustomize.toolkit.fluxcd.io_Kustomization",
            ],
        );
        let apps = ks(
            &c,
            "apps",
            Some(false),
            &["ns_web_apps_Deployment", "ns_gone__ConfigMap"],
        );
        store.replace_all(&c, Kind::Kustomization, vec![root.clone(), apps]);
        store.replace_all(&c, Kind::ConfigMap, vec![]);
        web(&store, &c);

        let g = build(&store, &root.key, &opts(&HashSet::new(), &|_| true)).unwrap();
        let names: Vec<&str> = g.nodes.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names, ["fleet", "flux-system", "apps", "flux-system"]);
        // apps is closed but says what is below it.
        let apps = &g.nodes[2];
        assert_eq!(
            apps.nested,
            Some(Nested {
                open: false,
                objects: 2,
                // The missing ConfigMap and the crashing pod.
                problems: 2
            })
        );
        assert!(apps.problem_below);
        // flux-system listing itself does not recurse.
        assert!(g.nodes[3].nested.is_none());

        let open = HashSet::from([format!("{OPEN_PREFIX}{}", apps.id)]);
        let g = build(&store, &root.key, &opts(&open, &|_| true)).unwrap();
        let names: Vec<(usize, &str)> =
            g.nodes.iter().map(|n| (n.depth, n.name.as_str())).collect();
        assert_eq!(
            names,
            [
                (0, "fleet"),
                (1, "flux-system"),
                (2, "apps"),
                (3, "gone"),
                (3, "web"),
                (4, "web-new"),
                (5, "web-new-b"),
                (5, "web-new-a"),
                (2, "flux-system"),
            ]
        );
        assert!(g.nodes[2].nested.unwrap().open);
        // Watches follow the nesting.
        let kinds = watch_kinds(&store, store.get(&root.key).as_deref().unwrap());
        assert!(kinds.contains(&Kind::Deployment) && kinds.contains(&Kind::ConfigMap));
        // The overview's kinds are those of every Flux object together.
        let mut all: Vec<Kind> = Vec::new();
        for kind in [Kind::Kustomization, Kind::HelmRelease] {
            for o in store.list(std::slice::from_ref(&c), kind) {
                all.extend(watch_kinds(&store, &o));
            }
        }
        let overview = flux_watch_kinds(&store, std::slice::from_ref(&c));
        // No Flux objects (or none loaded yet): nothing beyond the Flux kinds.
        assert!(flux_watch_kinds(&store, &[ClusterId::new("empty")]).is_empty());
        assert!(overview.contains(&Kind::GitRepository));
        assert!(all.iter().all(|k| overview.contains(k)));
        assert!(overview.iter().all(|k| all.contains(k)));
    }

    #[test]
    fn causes_follow_red_paths_to_the_culprits() {
        let store = Store::new();
        let c = ClusterId::new("a");
        let root = ks(
            &c,
            "flux-system",
            Some(false),
            &["flux-system_apps_kustomize.toolkit.fluxcd.io_Kustomization"],
        );
        let apps = ks(
            &c,
            "apps",
            Some(false),
            &["ns_web_apps_Deployment", "ns_gone__ConfigMap"],
        );
        store.replace_all(&c, Kind::Kustomization, vec![root.clone(), apps]);
        store.replace_all(&c, Kind::ConfigMap, vec![]);
        store.replace_all(&c, Kind::GitRepository, vec![]);
        web(&store, &c);
        let all = Options {
            expanded: &HashSet::new(),
            expand_all: true,
            served: &|_| true,
        };
        let g = build(&store, &root.key, &all).unwrap();
        let cs = causes(&g);
        let found: Vec<(Vec<&str>, &str, &str)> = cs
            .iter()
            .map(|c| {
                (
                    c.path.iter().map(|&i| g.nodes[i].name.as_str()).collect(),
                    g.nodes[c.node].name.as_str(),
                    c.detail.as_str(),
                )
            })
            .collect();
        assert_eq!(
            found,
            [
                // The root's own failure first.
                (vec![], "flux-system", "BuildFailed: kustomize build failed"),
                // The missing source.
                (
                    vec!["fleet"],
                    "fleet",
                    "Applied, but not found in the cluster"
                ),
                // A failed nested Flux object, even with broken things below it.
                (vec!["apps"], "apps", "BuildFailed: kustomize build failed"),
                (
                    vec!["apps", "gone"],
                    "gone",
                    "Applied, but not found in the cluster"
                ),
                // Not the Deployment or ReplicaSet: the pod that breaks them.
                (
                    vec!["apps", "web", "web-new", "web-new-b"],
                    "web-new-b",
                    "CrashLoopBackOff"
                ),
            ]
        );
    }

    #[test]
    fn crash_loops_explain_themselves_by_the_last_exit() {
        use crate::object::{ContainerInfo, Resources};
        let c = ClusterId::new("a");
        let container = |state: ContainerState| ContainerInfo {
            name: "api".into(),
            image: "api:1".into(),
            init: false,
            ready: false,
            restarts: 4,
            state,
            last_terminated: Some((1, "Error".into())),
            requests: Resources::default(),
            limits: Resources::default(),
            ports: Vec::new(),
        };
        let mut p = pod(c.as_str(), "ns", "api-x", "CrashLoopBackOff");
        let node = |p: &Object| {
            let mut n = Node::new(
                String::new(),
                "Pod".into(),
                String::new(),
                "api-x".into(),
                NodeState::Found(Arc::new(p.clone())),
            );
            n.problem = true;
            n
        };
        if let ObjectData::Pod(info) = &mut p.data {
            info.restarts = 4;
            info.containers = vec![container(ContainerState::Waiting {
                reason: "CrashLoopBackOff".into(),
                message: Some("back-off 2m40s restarting failed container".into()),
            })];
        }
        assert_eq!(
            detail(&node(&p)),
            "CrashLoopBackOff · container api: last exit 1 (Error) · 4 restarts"
        );
        // Other waiting reasons carry the useful message.
        if let ObjectData::Pod(info) = &mut p.data {
            info.status = Arc::from("ImagePullBackOff");
            info.containers = vec![container(ContainerState::Waiting {
                reason: "ImagePullBackOff".into(),
                message: Some("pull access denied for api:1".into()),
            })];
        }
        assert_eq!(
            detail(&node(&p)),
            "ImagePullBackOff · container api: pull access denied for api:1 · 4 restarts"
        );
    }

    #[test]
    fn problems_two_levels_down_show_through_closed_nested_objects() {
        let store = Store::new();
        let c = ClusterId::new("a");
        let root = ks(
            &c,
            "flux-system",
            Some(true),
            &["flux-system_infra_kustomize.toolkit.fluxcd.io_Kustomization"],
        );
        let infra = ks(
            &c,
            "infra",
            Some(true),
            &["flux-system_apps_kustomize.toolkit.fluxcd.io_Kustomization"],
        );
        // apps applies a Deployment and the Service in front of it; one pod crashes.
        let apps = ks(
            &c,
            "apps",
            Some(true),
            &["ns_web_apps_Deployment", "ns_web__Service"],
        );
        store.replace_all(&c, Kind::Kustomization, vec![root.clone(), infra, apps]);
        store.replace_all(
            &c,
            Kind::Service,
            vec![service(&c, "web", &[("app", "web")])],
        );
        web(&store, &c);

        let g = build(&store, &root.key, &opts(&HashSet::new(), &|_| true)).unwrap();
        let infra = g.nodes.iter().find(|n| n.name == "infra").unwrap();
        assert_eq!(
            infra.nested,
            Some(Nested {
                open: false,
                objects: 1,
                problems: 1
            })
        );
        assert!(infra.problem_below);
        // The count does not depend on what is open: same as fully expanded.
        assert_eq!(g.problems(), 1);
        let all = Options {
            expanded: &HashSet::new(),
            expand_all: true,
            served: &|_| true,
        };
        let full = build(&store, &root.key, &all).unwrap();
        assert_eq!(full.problems(), 1);
        // The crashing pod shows under its ReplicaSet and the Service: one object.
        let open = HashSet::from([format!("{OPEN_PREFIX}{}", infra.id)]);
        let g = build(&store, &root.key, &opts(&open, &|_| true)).unwrap();
        let apps = g.nodes.iter().find(|n| n.name == "apps").unwrap();
        assert_eq!(apps.nested.unwrap().problems, 1);
        assert!(apps.problem_below);
    }

    #[test]
    fn nested_object_count_is_taken_before_grouping() {
        let store = Store::new();
        let c = ClusterId::new("a");
        let root = ks(
            &c,
            "flux-system",
            Some(true),
            &["flux-system_config_kustomize.toolkit.fluxcd.io_Kustomization"],
        );
        let ids: Vec<String> = (0..9).map(|i| format!("ns_cm{i}__ConfigMap")).collect();
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        let config = ks(&c, "config", Some(true), &ids);
        store.replace_all(&c, Kind::Kustomization, vec![root.clone(), config]);
        // Two of the nine are missing; the group hides one of them.
        store.replace_all(
            &c,
            Kind::ConfigMap,
            (0..7)
                .map(|i| {
                    obj(
                        &c,
                        Kind::ConfigMap,
                        "ns",
                        &format!("cm{i}"),
                        ObjectData::Meta,
                    )
                })
                .collect(),
        );
        let g = build(&store, &root.key, &opts(&HashSet::new(), &|_| true)).unwrap();
        let config = g.nodes.iter().find(|n| n.name == "config").unwrap();
        let nested = config.nested.unwrap();
        assert_eq!((nested.objects, nested.problems), (9, 2));
        assert_eq!(g.problems(), 2);
    }

    #[test]
    fn a_crashing_init_container_is_named() {
        use crate::object::{ContainerInfo, Resources};
        let c = ClusterId::new("a");
        let ctr = |name: &str, init: bool, state: ContainerState, last: Option<(i32, String)>| {
            ContainerInfo {
                name: name.into(),
                image: "img".into(),
                init,
                ready: false,
                restarts: 0,
                state,
                last_terminated: last,
                requests: Resources::default(),
                limits: Resources::default(),
                ports: Vec::new(),
            }
        };
        let mut p = pod(c.as_str(), "ns", "api-x", "Init:CrashLoopBackOff");
        if let ObjectData::Pod(info) = &mut p.data {
            info.containers = vec![
                // A finished init container comes first and is skipped.
                ctr(
                    "wait-db",
                    true,
                    ContainerState::Terminated {
                        exit_code: 0,
                        reason: "Completed".into(),
                        finished_at: None,
                    },
                    None,
                ),
                ctr(
                    "migrate",
                    true,
                    ContainerState::Waiting {
                        reason: "CrashLoopBackOff".into(),
                        message: Some("back-off 40s".into()),
                    },
                    Some((1, "Error".into())),
                ),
                ctr(
                    "api",
                    false,
                    ContainerState::Waiting {
                        reason: "PodInitializing".into(),
                        message: None,
                    },
                    None,
                ),
            ];
        }
        let mut n = Node::new(
            String::new(),
            "Pod".into(),
            String::new(),
            "api-x".into(),
            NodeState::Found(Arc::new(p)),
        );
        n.problem = true;
        assert_eq!(
            detail(&n),
            "Init:CrashLoopBackOff · container migrate: last exit 1 (Error)"
        );
    }

    #[test]
    fn latest_warnings_finds_each_objects_newest_warning() {
        use crate::object::EventInfo;
        let store = Store::new();
        let c = ClusterId::new("a");
        let ev = |name: &str, about: &str, warning: bool, at: i64| {
            obj(
                &c,
                Kind::Event,
                "ns",
                name,
                ObjectData::Event(EventInfo {
                    warning,
                    reason: name.into(),
                    involved_kind: "Pod".into(),
                    involved_name: about.into(),
                    involved_namespace: Some("ns".into()),
                    last_seen: Some(at),
                    ..Default::default()
                }),
            )
        };
        store.replace_all(
            &c,
            Kind::Event,
            vec![
                ev("old", "a", true, 1),
                ev("new", "a", true, 5),
                ev("normal", "a", false, 9),
                ev("b-warn", "b", true, 2),
            ],
        );
        let key = |n: &str| ObjectKey::new(c.clone(), Kind::Pod, Some("ns"), n);
        let got: Vec<Option<String>> = latest_warnings(&store, &[key("a"), key("b"), key("z")])
            .into_iter()
            .map(|o| o.and_then(|o| o.event().map(|e| e.reason.clone())))
            .collect();
        assert_eq!(got, [Some("new".into()), Some("b-warn".into()), None]);
        assert!(latest_warnings(&store, &[]).is_empty());

        // Duplicate keys and keys from a second cluster both resolve accurately.
        let c2 = ClusterId::new("b");
        store.replace_all(
            &c2,
            Kind::Event,
            vec![obj(
                &c2,
                Kind::Event,
                "ns",
                "c2-warn",
                ObjectData::Event(EventInfo {
                    warning: true,
                    reason: "c2-warn".into(),
                    involved_kind: "Pod".into(),
                    involved_name: "a".into(),
                    involved_namespace: Some("ns".into()),
                    last_seen: Some(7),
                    ..Default::default()
                }),
            )],
        );
        let key2 = ObjectKey::new(c2, Kind::Pod, Some("ns"), "a");
        let got: Vec<Option<String>> = latest_warnings(&store, &[key("a"), key("a"), key2])
            .into_iter()
            .map(|o| o.and_then(|o| o.event().map(|e| e.reason.clone())))
            .collect();
        assert_eq!(
            got,
            [
                Some("new".into()),
                Some("new".into()),
                Some("c2-warn".into())
            ]
        );
        assert_ne!(
            id_of("batch", "Job", Some("ns"), "run"),
            id_of("batch.volcano.sh", "Job", Some("ns"), "run")
        );
    }
}
