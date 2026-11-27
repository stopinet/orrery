//! The resource tree of a Flux object (Argo CD style): its source, the objects it
//! applied and, through owner references, what those objects created.
//!
//! [`build`] produces nodes in pre-order with a layered left-to-right layout: a
//! node's column is its depth and its row is the middle of its children's rows.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::cluster::ClusterId;
use crate::inventory::{self, EntryState};
use crate::kind::Kind;
use crate::object::{Object, ObjectData, ObjectKey, StatusClass};
use crate::store::Store;

/// Children of one kind shown before the rest collapse into a group node.
pub const GROUP_AFTER: usize = 5;
/// Shown when a group collapses (the group node takes the last slot).
const SHOWN_WHEN_GROUPED: usize = GROUP_AFTER - 1;
/// Levels of owner references followed below an applied object.
const MAX_OWNER_DEPTH: usize = 3;

/// Kinds followed through owner references.
pub const OWNED_KINDS: [Kind; 3] = [Kind::ReplicaSet, Kind::Job, Kind::Pod];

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
    /// Collapsed siblings of one kind.
    Group {
        hidden: usize,
        problems: usize,
    },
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
}

impl Node {
    /// Status bucket for colouring; `None` when there is nothing to say.
    pub fn class(&self) -> Option<StatusClass> {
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
}

impl Graph {
    pub fn problems(&self) -> usize {
        self.nodes.iter().filter(|n| n.problem).count()
    }
}

/// Kinds the graph of `root` needs watched.
pub fn watch_kinds(root: &Object) -> Vec<Kind> {
    let mut kinds: Vec<Kind> = OWNED_KINDS.to_vec();
    if let ObjectData::Flux(f) = &root.data {
        if let Some(src) = &f.source
            && let Some(k) = flux_kind(&src.kind)
        {
            kinds.push(k);
        }
        match root.key.kind {
            Kind::Kustomization => kinds.extend(
                f.inventory
                    .as_deref()
                    .map(inventory::kinds)
                    .unwrap_or_default(),
            ),
            Kind::HelmRelease => kinds.extend(HELM_KINDS),
            _ => {}
        }
    }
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
    node: Node,
    children: Vec<Pending>,
}

struct Builder<'a> {
    store: &'a Store,
    cluster: ClusterId,
    expanded: &'a HashSet<String>,
    served: &'a dyn Fn(Kind) -> bool,
    /// Owner uid -> owned objects.
    owned: HashMap<String, Vec<Arc<Object>>>,
}

fn id_of(kind: &str, ns: Option<&str>, name: &str) -> String {
    format!("{kind}/{}/{name}", ns.unwrap_or(""))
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

impl Builder<'_> {
    fn object_node(&self, o: &Arc<Object>) -> Node {
        let (group, kind) = o.key.kind.group_kind();
        let problem = o.status_class() == StatusClass::Problem;
        Node {
            id: id_of(kind, o.key.namespace.as_deref(), o.name()),
            parent: None,
            depth: 0,
            row: 0.,
            kind: kind.to_string(),
            group: group.to_string(),
            name: o.display_name().to_string(),
            namespace: o.key.namespace.as_ref().map(|s| s.to_string()),
            key: Some(o.key.clone()),
            state: NodeState::Found(o.clone()),
            problem,
            problem_below: problem,
        }
    }

    /// Objects created by `o` (owner references), recursively.
    fn owned_children(&self, o: &Object, level: usize, seen: &mut HashSet<String>) -> Vec<Pending> {
        if level >= MAX_OWNER_DEPTH {
            return Vec::new();
        }
        let Some(kids) = self.owned.get(&o.uid) else {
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
                node: self.object_node(kid),
                children,
            });
        }
        out
    }

    fn found(&self, o: &Arc<Object>, seen: &mut HashSet<String>) -> Pending {
        seen.insert(o.uid.clone());
        Pending {
            node: self.object_node(o),
            children: self.owned_children(o, 0, seen),
        }
    }

    /// What a Kustomization applied.
    fn inventory_children(&self, entries: &[crate::object::InventoryEntry]) -> Vec<Pending> {
        let mut seen = HashSet::new();
        inventory::rows(self.store, &self.cluster, entries)
            .into_iter()
            .map(|r| match r.state {
                EntryState::Found(o) => self.found(&o, &mut seen),
                state => {
                    let e = r.entry;
                    let state = match state {
                        EntryState::Missing => NodeState::Missing,
                        EntryState::Loading
                            if r.key.as_ref().is_none_or(|k| (self.served)(k.kind)) =>
                        {
                            NodeState::Loading
                        }
                        _ => NodeState::NotWatched,
                    };
                    let missing = matches!(state, NodeState::Missing);
                    Pending {
                        node: Node {
                            id: id_of(&e.kind, e.namespace.as_deref(), &e.name),
                            parent: None,
                            depth: 0,
                            row: 0.,
                            kind: e.kind,
                            group: e.group,
                            name: e.name,
                            namespace: e.namespace,
                            key: None,
                            state,
                            problem: missing,
                            problem_below: missing,
                        },
                        children: Vec::new(),
                    }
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

    /// Sorts children (problems first, then kind and name) and collapses long
    /// runs of one kind into a group node.
    fn arrange(&self, parent_id: &str, mut kids: Vec<Pending>) -> Vec<Pending> {
        for k in &mut kids {
            let c = std::mem::take(&mut k.children);
            k.children = self.arrange(&k.node.id, c);
            k.node.problem_below =
                k.node.problem || k.children.iter().any(|c| c.node.problem_below);
        }
        kids.sort_by(|a, b| {
            (a.node.kind.as_str(), a.node.group.as_str())
                .cmp(&(b.node.kind.as_str(), b.node.group.as_str()))
                .then_with(|| {
                    rank(a.node.class(), &a.node.state).cmp(&rank(b.node.class(), &b.node.state))
                })
                .then_with(|| b.node.problem_below.cmp(&a.node.problem_below))
                .then_with(|| a.node.namespace.cmp(&b.node.namespace))
                .then_with(|| a.node.name.cmp(&b.node.name))
        });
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
            let group_id = format!("{parent_id}#{}", run[0].node.kind);
            if run.len() <= GROUP_AFTER || self.expanded.contains(&group_id) {
                out.extend(run);
                continue;
            }
            let rest = run.split_off(SHOWN_WHEN_GROUPED);
            let problems = rest.iter().filter(|p| p.node.problem_below).count();
            let (kind, group) = (run[0].node.kind.clone(), run[0].node.group.clone());
            out.extend(run);
            out.push(Pending {
                node: Node {
                    id: group_id,
                    parent: None,
                    depth: 0,
                    row: 0.,
                    name: format!("{} more", rest.len()),
                    kind,
                    group,
                    namespace: None,
                    key: None,
                    state: NodeState::Group {
                        hidden: rest.len(),
                        problems,
                    },
                    problem: problems > 0,
                    problem_below: problems > 0,
                },
                children: Vec::new(),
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
        out.sort_by_key(|p| {
            let i = kinds
                .iter()
                .position(|(a, b, _)| *a == p.node.kind && *b == p.node.group)
                .unwrap_or(0);
            (!kinds[i].2, i)
        });
        out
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
    g.nodes.push(node);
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

/// The graph of the Flux object at `root`, or `None` when it is not in the store.
/// `expanded` holds the ids of group nodes the user opened; `served` says whether
/// the cluster serves a kind (unserved kinds show as not watched, not loading).
pub fn build(
    store: &Store,
    root: &ObjectKey,
    expanded: &HashSet<String>,
    served: &dyn Fn(Kind) -> bool,
) -> Option<Graph> {
    let obj = store.get(root)?;
    let cluster = root.cluster.clone();
    let clusters = std::slice::from_ref(&cluster);
    let mut owned: HashMap<String, Vec<Arc<Object>>> = HashMap::new();
    for kind in OWNED_KINDS {
        store.for_each(clusters, kind, |o| {
            for r in &o.owners {
                owned.entry(r.uid.clone()).or_default().push(o.clone());
            }
        });
    }
    let b = Builder {
        store,
        cluster: cluster.clone(),
        expanded,
        served,
        owned,
    };
    let mut root_node = b.object_node(&obj);
    let children = match &obj.data {
        ObjectData::Flux(f) if root.kind == Kind::Kustomization => {
            b.inventory_children(f.inventory.as_deref().unwrap_or_default())
        }
        ObjectData::Flux(_) if root.kind == Kind::HelmRelease => b.helm_children(&obj),
        _ => b.owned_children(&obj, 0, &mut HashSet::new()),
    };
    let children = b.arrange(&root_node.id, children);
    root_node.problem_below = root_node.problem || children.iter().any(|c| c.node.problem_below);
    let mut tree = Pending {
        node: root_node,
        children,
    };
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
        let node = match found {
            Some(o) => b.object_node(&o),
            None => Node {
                id: id_of(&src.kind, Some(&ns), &src.name),
                parent: None,
                depth: 0,
                row: 0.,
                kind: src.kind.clone(),
                group: "source.toolkit.fluxcd.io".into(),
                name: src.name.clone(),
                namespace: Some(ns.clone()),
                key: None,
                state: match key {
                    Some(k) if !served(k.kind) => NodeState::NotWatched,
                    Some(k) => match store.status(&cluster, k.kind) {
                        Some(s) if s.synced && s.error.is_none() => NodeState::Missing,
                        _ => NodeState::Loading,
                    },
                    None => NodeState::NotWatched,
                },
                problem: false,
                problem_below: false,
            },
        };
        let mut node = node;
        node.problem |= matches!(node.state, NodeState::Missing);
        node.problem_below = node.problem || tree.node.problem_below;
        tree = Pending {
            node,
            children: vec![tree],
        };
    }
    let mut g = Graph::default();
    let mut next_row = 0;
    place(tree, None, 0, &mut next_row, &mut g);
    g.rows = next_row;
    Some(g)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::testutil::pod;
    use crate::object::{FluxInfo, FluxRef, InventoryEntry, OwnerRef, WorkloadInfo};

    fn obj(c: &ClusterId, kind: Kind, ns: &str, name: &str, data: ObjectData) -> Object {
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

    fn owned_by(mut o: Object, kind: &str, name: &str) -> Object {
        o.owners.push(OwnerRef {
            kind: kind.into(),
            name: name.into(),
            uid: format!("uid-{name}"),
            controller: true,
        });
        o
    }

    fn workload(desired: u32, ready: u32) -> ObjectData {
        ObjectData::Workload(WorkloadInfo {
            desired,
            ready,
            current: ready,
            up_to_date: ready,
            available: ready,
            ..Default::default()
        })
    }

    fn kustomization(c: &ClusterId, ids: &[&str]) -> Object {
        obj(
            c,
            Kind::Kustomization,
            "flux-system",
            "apps",
            ObjectData::Flux(FluxInfo {
                ready: Some(true),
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

    fn pod_of(c: &ClusterId, name: &str, status: &str, rs: &str) -> Object {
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

        let g = build(&store, &k.key, &HashSet::new(), &|_| true).unwrap();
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
        let g = build(&store, &k.key, &HashSet::new(), &|_| true).unwrap();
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
        let g2 = build(&store, &k.key, &HashSet::new(), &|k| {
            k != Kind::GitRepository
        })
        .unwrap();
        assert!(matches!(g2.nodes[0].state, NodeState::NotWatched));

        let expanded = HashSet::from([group.id.clone()]);
        let g = build(&store, &k.key, &expanded, &|_| true).unwrap();
        assert_eq!(g.nodes.len(), 2 + 8);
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
        let g = build(&store, &hr.key, &HashSet::new(), &|_| true).unwrap();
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
        assert!(watch_kinds(&hr).contains(&Kind::StatefulSet));
    }
}
