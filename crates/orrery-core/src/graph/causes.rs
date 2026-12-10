//! Root-cause traversal and warning event lookup for resource graphs.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::{Graph, Node, NodeState};
use crate::cluster::ClusterId;
use crate::kind::Kind;
use crate::object::{ContainerState, Object, ObjectData, ObjectKey};
use crate::store::Store;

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
pub(super) fn detail(n: &Node) -> String {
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
            // A regular init container that has not finished blocks the rest:
            // name it first (a completed one is terminated with exit 0).
            let unfinished_init = |c: &&crate::object::ContainerInfo| {
                c.role == crate::object::ContainerRole::Init
                    && !c.ready
                    && !matches!(c.state, ContainerState::Terminated { exit_code: 0, .. })
            };
            if let Some(c) = p
                .containers
                .iter()
                .find(unfinished_init)
                .or_else(|| p.containers.iter().find(|c| !c.ready && c.serves()))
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
