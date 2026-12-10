//! Graph tree construction, grouping, ordering, and layered layout.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::{
    GROUP_AFTER, Graph, HELM_KINDS, MAX_NESTING, Nested, Node, NodeState, OPEN_PREFIX, OWNED_KINDS,
    Options, SHOWN_WHEN_GROUPED, WORKLOAD_KINDS, flux_kind, needed_kinds,
};
use crate::cluster::ClusterId;
use crate::inventory::{self, EntryState, Listing};
use crate::kind::Kind;
use crate::object::{Object, ObjectData, ObjectKey, PodRefs, StatusClass};
use crate::owners::{self, MAX_OWNER_DEPTH, OwnerStep};
use crate::store::Store;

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

pub(super) fn id_of(group: &str, kind: &str, ns: Option<&str>, name: &str) -> String {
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
            let static_pod = pod.controller().is_some_and(|r| {
                owners::owner_kind(r) == Some(Kind::Node) && r.name == node.name()
            });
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
        owners::owner_chain(self.store, pod)
            .into_iter()
            .map(|step| match step {
                OwnerStep::Found(o) => self.object_node(&o),
                OwnerStep::Unresolved {
                    owner,
                    kind,
                    namespace,
                } => {
                    let state = match kind {
                        Some(k) => NodeState::absent(inventory::absent(
                            self.store,
                            &self.cluster,
                            k,
                            self.opts.served,
                        )),
                        None => NodeState::NotWatched,
                    };
                    let group = kind.map_or(owner.group.as_str(), |k| k.group_kind().0);
                    let mut n = Node::new(
                        id_of(group, &owner.kind, namespace.as_deref(), &owner.name),
                        owner.kind,
                        group.to_string(),
                        owner.name,
                        state,
                    );
                    n.namespace = namespace;
                    n
                }
            })
            .collect()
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
