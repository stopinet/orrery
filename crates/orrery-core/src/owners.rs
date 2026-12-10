//! Ownership-chain traversal across Kubernetes `metadata.ownerReferences`.
//!
//! Shared by the resource graph, pod log grouping, and detail-page owner links so
//! every view follows controller references and validates owner UIDs consistently.

use std::collections::HashSet;
use std::sync::Arc;

use crate::cluster::ClusterId;
use crate::kind::Kind;
use crate::object::{Object, ObjectKey, OwnerRef};
use crate::store::Store;

/// Maximum number of `ownerReferences` hops followed (e.g. Pod -> ReplicaSet -> Deployment).
pub const MAX_OWNER_DEPTH: usize = 3;

/// Kinds a pod's owner chain can go through (static pods are owned by their Node).
pub const OWNER_KINDS: [Kind; 7] = [
    Kind::ReplicaSet,
    Kind::Job,
    Kind::Deployment,
    Kind::StatefulSet,
    Kind::DaemonSet,
    Kind::CronJob,
    Kind::Node,
];

/// The Orrery kind an owner reference points at when it is one an owner chain
/// follows through.
pub fn owner_kind(r: &OwnerRef) -> Option<Kind> {
    OWNER_KINDS
        .into_iter()
        .find(|k| k.kind_name() == r.kind && k.group_kind().0 == r.group)
}

/// The object `r` (owning an object in `ns`) points at, if it is in the store
/// with that UID (a recreated namesake is not the owner).
pub fn resolve_owner(
    store: &Store,
    cluster: &ClusterId,
    ns: Option<&str>,
    r: &OwnerRef,
) -> Option<Arc<Object>> {
    let kind = owner_kind(r)?;
    let owner_ns = if kind.meta().namespaced { ns } else { None };
    store
        .get(&ObjectKey::new(cluster.clone(), kind, owner_ns, &r.name))
        .filter(|o| o.uid == r.uid)
}

/// One step while walking up an object's controller owner chain.
#[derive(Clone, Debug)]
pub enum OwnerStep {
    /// The owner object was found in the store with a matching UID.
    Found(Arc<Object>),
    /// The chain stopped at an owner that is missing, not loaded yet, or not a
    /// watched built-in owner kind.
    Unresolved {
        owner: OwnerRef,
        kind: Option<Kind>,
        namespace: Option<String>,
    },
}

/// Walks up `start`'s controller owner chain, nearest owner first, up to
/// [`MAX_OWNER_DEPTH`] hops or the first owner that is not in `store`.
pub fn owner_chain(store: &Store, start: &Object) -> Vec<OwnerStep> {
    let cluster = &start.key.cluster;
    let ns = start.key.namespace.as_deref();
    let mut out = Vec::new();
    let mut visited: HashSet<String> = HashSet::from([start.uid.clone()]);
    let mut current: Option<Arc<Object>> = None;
    for _ in 0..MAX_OWNER_DEPTH {
        let obj = current.as_deref().unwrap_or(start);
        let Some(r) = obj.controller() else { break };
        if !r.uid.is_empty() && !visited.insert(r.uid.clone()) {
            break;
        }
        match resolve_owner(store, cluster, ns, r) {
            Some(o) => {
                out.push(OwnerStep::Found(o.clone()));
                current = Some(o);
            }
            None => {
                let kind = owner_kind(r);
                let owner_ns = match kind {
                    Some(k) if !k.meta().namespaced => None,
                    _ => ns.map(str::to_string),
                };
                out.push(OwnerStep::Unresolved {
                    owner: r.clone(),
                    kind,
                    namespace: owner_ns,
                });
                break;
            }
        }
    }
    out
}

/// The topmost owner reached by walking `start`'s controller chain.
pub fn top_owner(store: &Store, start: &Object) -> Option<OwnerStep> {
    owner_chain(store, start).pop()
}

/// The UIDs a pod of workload `o` may be owned by: the workload's own UID plus
/// those of the ReplicaSets and Jobs it owns in the same namespace.
pub fn pod_owner_uids(store: &Store, o: &Object) -> HashSet<String> {
    let clusters = std::slice::from_ref(&o.key.cluster);
    let mut owners = HashSet::from([o.uid.clone()]);
    owners.extend(
        [Kind::ReplicaSet, Kind::Job]
            .into_iter()
            .flat_map(|k| store.list(clusters, k))
            .filter(|m| {
                m.key.namespace == o.key.namespace && m.owners.iter().any(|r| r.uid == o.uid)
            })
            .map(|m| m.uid.clone()),
    );
    owners
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::ObjectData;

    fn make_obj(
        kind: Kind,
        ns: Option<&str>,
        name: &str,
        uid: &str,
        owners: Vec<OwnerRef>,
    ) -> Object {
        Object {
            key: ObjectKey::new(ClusterId::new("dev"), kind, ns, name),
            uid: uid.into(),
            resource_version: "1".into(),
            created: Some(0),
            labels: vec![],
            owners,
            data: ObjectData::Meta,
        }
    }

    fn owner_ref(group: &str, kind: &str, name: &str, uid: &str) -> OwnerRef {
        OwnerRef {
            group: group.into(),
            kind: kind.into(),
            name: name.into(),
            uid: uid.into(),
            controller: true,
        }
    }

    #[test]
    fn owner_chain_walks_pod_to_deployment_and_stops_at_unloaded() {
        let store = Store::new();
        let cluster = ClusterId::new("dev");
        let deploy = make_obj(Kind::Deployment, Some("payments"), "web", "uid-dep", vec![]);
        let rs = make_obj(
            Kind::ReplicaSet,
            Some("payments"),
            "web-abc",
            "uid-rs",
            vec![owner_ref("apps", "Deployment", "web", "uid-dep")],
        );
        let pod = make_obj(
            Kind::Pod,
            Some("payments"),
            "web-abc-1",
            "uid-pod",
            vec![owner_ref("apps", "ReplicaSet", "web-abc", "uid-rs")],
        );
        store.replace_all(&cluster, Kind::Deployment, vec![deploy]);
        store.replace_all(&cluster, Kind::ReplicaSet, vec![rs]);

        let chain = owner_chain(&store, &pod);
        assert_eq!(chain.len(), 2);
        assert!(matches!(&chain[0], OwnerStep::Found(o) if o.key.kind == Kind::ReplicaSet));
        assert!(matches!(&chain[1], OwnerStep::Found(o) if o.key.kind == Kind::Deployment));
        assert!(matches!(top_owner(&store, &pod), Some(OwnerStep::Found(o)) if o.name() == "web"));

        // Recreated namesake with a different UID must not match.
        let wrong_rs = make_obj(
            Kind::ReplicaSet,
            Some("payments"),
            "web-abc",
            "uid-rs-other",
            vec![],
        );
        store.replace_all(&cluster, Kind::ReplicaSet, vec![wrong_rs]);
        let broken = owner_chain(&store, &pod);
        assert_eq!(broken.len(), 1);
        assert!(matches!(
            &broken[0],
            OwnerStep::Unresolved {
                kind: Some(Kind::ReplicaSet),
                ..
            }
        ));
    }

    #[test]
    fn owner_chain_ignores_cycles_and_preserves_custom_owners() {
        let store = Store::new();
        let cluster = ClusterId::new("dev");
        let a = make_obj(
            Kind::ReplicaSet,
            Some("ns"),
            "a",
            "uid-a",
            vec![owner_ref("apps", "ReplicaSet", "b", "uid-b")],
        );
        let b = make_obj(
            Kind::ReplicaSet,
            Some("ns"),
            "b",
            "uid-b",
            vec![owner_ref("apps", "ReplicaSet", "a", "uid-a")],
        );
        store.replace_all(&cluster, Kind::ReplicaSet, vec![a.clone(), b]);
        let chain = owner_chain(&store, &a);
        assert_eq!(chain.len(), 1);

        let custom = make_obj(
            Kind::Pod,
            Some("ns"),
            "worker-0",
            "uid-p",
            vec![owner_ref("argoproj.io", "Rollout", "worker", "uid-ro")],
        );
        let custom_chain = owner_chain(&store, &custom);
        assert_eq!(custom_chain.len(), 1);
        assert!(matches!(
            &custom_chain[0],
            OwnerStep::Unresolved {
                kind: None,
                owner,
                ..
            } if owner.group == "argoproj.io" && owner.kind == "Rollout"
        ));
    }
}
