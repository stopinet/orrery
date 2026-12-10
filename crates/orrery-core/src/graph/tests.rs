use super::builder::id_of;
use super::causes::detail;
use super::*;
use crate::object::testutil::pod;
use crate::object::{
    ContainerState, FluxInfo, FluxRef, InventoryEntry, OwnerRef, PodRefs, WorkloadInfo,
};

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
    let names: Vec<(usize, &str)> = g.nodes.iter().map(|n| (n.depth, n.name.as_str())).collect();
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
    use crate::object::{ContainerInfo, ContainerRole, Resources};
    let c = ClusterId::new("a");
    let container = |state: ContainerState| ContainerInfo {
        name: "api".into(),
        image: "api:1".into(),
        role: ContainerRole::App,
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
    use crate::object::{ContainerInfo, ContainerRole, Resources};
    let c = ClusterId::new("a");
    let ctr = |name: &str, init: bool, state: ContainerState, last: Option<(i32, String)>| {
        ContainerInfo {
            name: name.into(),
            image: "img".into(),
            role: if init {
                ContainerRole::Init
            } else {
                ContainerRole::App
            },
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
