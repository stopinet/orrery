//! Synthetic cluster for performance testing (`ORRERY_SYNTHETIC_PODS=10000`).
//!
//! Adds a read-only "synthetic" cluster whose pods (with CPU/memory usage) are
//! written straight into the store, so table and palette performance can be
//! measured without a cluster that size. It has no session and no watches.

use std::collections::HashMap;
use std::sync::Arc;

use orrery_core::object::{
    ContainerInfo, ContainerRole, ContainerState, FluxInfo, FluxRef, IngressInfo, InventoryEntry,
    OwnerRef, PodInfo, PodPhase, PodRefs, Resources, ServiceInfo, WorkloadInfo,
};
use orrery_core::store::{ContainerUsage, Usage};
use orrery_core::{
    ClusterId, ClusterInfo, Kind, Object, ObjectData, ObjectKey, SessionState, Store,
};

pub const NAME: &str = "synthetic";

/// Apps (a Deployment each, with its ReplicaSet, Service, ConfigMap and
/// Secret); their pods are spread over them.
const APPS: usize = 300;
const NAMESPACES: usize = 40;

fn owner(kind: &str, name: &str, uid: &str) -> OwnerRef {
    OwnerRef {
        group: "apps".into(),
        kind: kind.into(),
        name: name.into(),
        uid: uid.into(),
        controller: true,
    }
}

fn lcg(seed: &mut u64) -> u64 {
    *seed = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    *seed >> 33
}

/// Fills the store with `n` pods spread over 40 namespaces, the apps that own
/// them and Flux objects that apply the apps, and returns the cluster's info.
pub fn populate(store: &Store, n: usize) -> ClusterInfo {
    let id = ClusterId::new(NAME);
    let now = orrery_core::time::now_unix();
    let mut seed = 42u64;
    let mut pods = Vec::with_capacity(n);
    let mut usage: orrery_core::store::ContainerUsage = HashMap::new();
    let statuses = ["Running"; 17]
        .iter()
        .chain(&["CrashLoopBackOff", "Pending", "Completed"])
        .copied()
        .collect::<Vec<_>>();
    for i in 0..n {
        let app_ix = (i / 7) % APPS;
        let ns = format!("team-{:02}", app_ix % NAMESPACES);
        let app = format!("svc-{app_ix}");
        let name = format!("{app}-{:08x}-{:05x}", lcg(&mut seed) as u32, i);
        let status = statuses[(lcg(&mut seed) % statuses.len() as u64) as usize];
        let phase = match status {
            "Pending" => PodPhase::Pending,
            "Completed" => PodPhase::Succeeded,
            _ => PodPhase::Running,
        };
        let req = Resources {
            cpu_milli: Some(100 + lcg(&mut seed) % 400),
            mem_bytes: Some((64 + lcg(&mut seed) % 448) << 20),
        };
        let lim = Resources {
            cpu_milli: Some(req.cpu_milli.unwrap() * 2),
            mem_bytes: Some(req.mem_bytes.unwrap() * 2),
        };
        let ready = u16::from(status == "Running");
        let pod = Object {
            key: ObjectKey::new(id.clone(), Kind::Pod, Some(&ns), &name),
            uid: format!("syn-{i}"),
            resource_version: "1".into(),
            created: Some(now - (lcg(&mut seed) % 2_000_000) as i64),
            labels: vec![("app".into(), app.clone())],
            owners: vec![owner(
                "ReplicaSet",
                &format!("{app}-7d4b9"),
                &format!("rs-{app}"),
            )],
            data: ObjectData::Pod(PodInfo {
                phase,
                status: Arc::from(status),
                ready,
                total: 1,
                restarts: if status == "CrashLoopBackOff" {
                    3 + (lcg(&mut seed) % 40) as u32
                } else {
                    0
                },
                node: Some(format!("node-{}", i % 50)),
                pod_ip: Some(format!(
                    "10.{}.{}.{}",
                    (i >> 16) & 255,
                    (i >> 8) & 255,
                    i & 255
                )),
                qos: Some("Burstable".into()),
                containers: vec![ContainerInfo {
                    name: "app".into(),
                    image: format!("registry.example.com/{app}:1.{}", i % 9),
                    role: ContainerRole::App,
                    ready: ready == 1,
                    restarts: 0,
                    state: ContainerState::Running { started_at: None },
                    last_terminated: None,
                    requests: req,
                    limits: lim,
                    ports: Vec::new(),
                }],
                requests: req,
                limits: lim,
                deleting: false,
                oom_killed: false,
                attachable: Vec::new(),
                refs: {
                    let mut r = PodRefs::default();
                    r.add_config_map(&format!("{app}-config"), false);
                    r.add_secret(&format!("{app}-secret"), false);
                    r
                },
            }),
        };
        if phase == PodPhase::Running {
            let cpu = req.cpu_milli.unwrap() * (20 + lcg(&mut seed) % 160) / 100;
            let mem = req.mem_bytes.unwrap() / 100 * (30 + lcg(&mut seed) % 160);
            usage.insert(
                (Arc::from(ns.as_str()), Arc::from(name.as_str())),
                vec![(
                    "app".into(),
                    Usage {
                        cpu_milli: cpu,
                        mem_bytes: mem,
                    },
                )],
            );
        }
        pods.push(pod);
    }
    store.replace_all(&id, Kind::Pod, pods);
    store.set_pod_metrics(&id, usage);
    populate_apps(store, &id, now);
    let mut info = ClusterInfo::new(id);
    info.state = SessionState::Live;
    info.server = "synthetic://local".into();
    info.version = Some("v1.34.0".into());
    info.distribution = Some("synthetic".into());
    info.nodes = Some(50);
    info.pods = Some(n);
    info.warnings = Some(0);
    info.metrics = true;
    info.discovered = true;
    info.custom_discovered = true;
    info.optional_kinds = Kind::FLUX.to_vec();
    info.flux = true;
    info.provider = "None".into();
    info
}

/// The apps behind the pods: per app a Deployment, its ReplicaSet, a Service,
/// a ConfigMap and a Secret; per namespace an Ingress to its Services and a
/// Kustomization that applies the namespace; a root Kustomization applying
/// those; one Kustomization applying every app (a large inventory); and a
/// HelmRelease per namespace.
fn populate_apps(store: &Store, id: &ClusterId, now: i64) {
    let obj = |kind: Kind, ns: Option<&str>, name: &str, data: ObjectData| Object {
        key: ObjectKey::new(id.clone(), kind, ns, name),
        uid: format!("{}-{name}", kind.kind_name().to_lowercase()),
        resource_version: "1".into(),
        created: Some(now - 86_400),
        labels: vec![],
        owners: vec![],
        data,
    };
    let entry = |ns: &str, name: &str, group: &str, kind: &str| InventoryEntry {
        namespace: (!ns.is_empty()).then(|| ns.to_string()),
        name: name.into(),
        group: group.into(),
        kind: kind.into(),
        version: "v1".into(),
    };
    let flux = |ready: bool, inventory: Option<Vec<InventoryEntry>>| FluxInfo {
        ready: Some(ready),
        reason: Some(
            if ready {
                "ReconciliationSucceeded"
            } else {
                "HealthCheckFailed"
            }
            .into(),
        ),
        source: Some(FluxRef {
            kind: "GitRepository".into(),
            namespace: Some("flux-system".into()),
            name: "flux-system".into(),
        }),
        inventory,
        ..FluxInfo::default()
    };
    let (mut deps, mut rss, mut svcs, mut cms, mut secrets) =
        (vec![], vec![], vec![], vec![], vec![]);
    let mut per_ns: Vec<Vec<InventoryEntry>> = vec![Vec::new(); NAMESPACES];
    let mut everything = Vec::new();
    for a in 0..APPS {
        let ns = format!("team-{:02}", a % NAMESPACES);
        let app = format!("svc-{a}");
        let label = vec![("app".to_string(), app.clone())];
        let mut refs = PodRefs {
            labels: label.clone(),
            ..PodRefs::default()
        };
        refs.add_config_map(&format!("{app}-config"), false);
        refs.add_secret(&format!("{app}-secret"), false);
        let workload = WorkloadInfo {
            desired: 3,
            ready: 3,
            current: 3,
            up_to_date: 3,
            available: 3,
            images: vec![format!("registry.example.com/{app}:1.0")],
            selector: label.clone(),
            refs,
            ..WorkloadInfo::default()
        };
        let mut dep = obj(
            Kind::Deployment,
            Some(&ns),
            &app,
            ObjectData::Workload(workload.clone()),
        );
        dep.uid = format!("dep-{app}");
        let mut rs = obj(
            Kind::ReplicaSet,
            Some(&ns),
            &format!("{app}-7d4b9"),
            ObjectData::Workload(workload),
        );
        rs.uid = format!("rs-{app}");
        rs.owners = vec![owner("Deployment", &app, &dep.uid)];
        // Every tenth app has rolled out twice before: its earlier
        // ReplicaSets are scaled to zero (see `revisions_json`).
        if a % 10 == 0 {
            for (rev, suffix) in OLD_REVISIONS {
                let mut old = obj(
                    Kind::ReplicaSet,
                    Some(&ns),
                    &format!("{app}-{suffix}"),
                    ObjectData::Workload(WorkloadInfo {
                        images: vec![format!("registry.example.com/{app}:0.{rev}")],
                        selector: workload_selector(&app),
                        ..WorkloadInfo::default()
                    }),
                );
                old.uid = format!("rs-{app}-{suffix}");
                old.created = Some(now - 86_400 * (4 - rev));
                old.owners = vec![owner("Deployment", &app, &dep.uid)];
                rss.push(old);
            }
        }
        deps.push(dep);
        rss.push(rs);
        svcs.push(obj(
            Kind::Service,
            Some(&ns),
            &app,
            ObjectData::Service(ServiceInfo {
                type_: "ClusterIP".into(),
                ports: "80/TCP".into(),
                selector: label,
                ..ServiceInfo::default()
            }),
        ));
        cms.push(obj(
            Kind::ConfigMap,
            Some(&ns),
            &format!("{app}-config"),
            ObjectData::Meta,
        ));
        secrets.push(obj(
            Kind::Secret,
            Some(&ns),
            &format!("{app}-secret"),
            ObjectData::Meta,
        ));
        let entries = [
            entry(&ns, &app, "apps", "Deployment"),
            entry(&ns, &app, "", "Service"),
            entry(&ns, &format!("{app}-config"), "", "ConfigMap"),
            entry(&ns, &format!("{app}-secret"), "", "Secret"),
        ];
        everything.extend(entries.iter().cloned());
        per_ns[a % NAMESPACES].extend(entries);
    }
    let mut ingresses = Vec::new();
    let mut namespaces = Vec::new();
    let mut kustomizations = Vec::new();
    let mut releases = Vec::new();
    let mut root = Vec::new();
    for (n, mut entries) in per_ns.into_iter().enumerate() {
        let ns = format!("team-{n:02}");
        let backends: Vec<String> = (0..APPS)
            .filter(|a| a % NAMESPACES == n)
            .map(|a| format!("svc-{a}"))
            .collect();
        ingresses.push(obj(
            Kind::Ingress,
            Some(&ns),
            &ns,
            ObjectData::Ingress(IngressInfo {
                hosts: vec![format!("{ns}.example.com")],
                backends,
                ..IngressInfo::default()
            }),
        ));
        entries.push(entry(&ns, &ns, "networking.k8s.io", "Ingress"));
        entries.push(entry("", &ns, "", "Namespace"));
        namespaces.push(obj(
            Kind::Namespace,
            None,
            &ns,
            ObjectData::Namespace {
                phase: "Active".into(),
            },
        ));
        kustomizations.push(obj(
            Kind::Kustomization,
            Some("flux-system"),
            &ns,
            // One in ten is failing, so the overview and graphs have causes.
            ObjectData::Flux(flux(n % 10 != 3, Some(entries))),
        ));
        root.push(entry(
            "flux-system",
            &ns,
            "kustomize.toolkit.fluxcd.io",
            "Kustomization",
        ));
        releases.push(obj(
            Kind::HelmRelease,
            Some(&ns),
            "redis",
            ObjectData::Flux(FluxInfo {
                chart: Some("redis".into()),
                source: Some(FluxRef {
                    kind: "HelmRepository".into(),
                    namespace: Some("flux-system".into()),
                    name: "bitnami".into(),
                }),
                ..flux(true, None)
            }),
        ));
    }
    kustomizations.push(obj(
        Kind::Kustomization,
        Some("flux-system"),
        "apps",
        ObjectData::Flux(flux(false, Some(root))),
    ));
    kustomizations.push(obj(
        Kind::Kustomization,
        Some("flux-system"),
        "monolith",
        ObjectData::Flux(flux(true, Some(everything))),
    ));
    let source = |kind, name: &str| {
        obj(
            kind,
            Some("flux-system"),
            name,
            ObjectData::Flux(FluxInfo {
                ready: Some(true),
                ..FluxInfo::default()
            }),
        )
    };
    store.replace_all(id, Kind::Deployment, deps);
    store.replace_all(id, Kind::ReplicaSet, rss);
    store.replace_all(id, Kind::Service, svcs);
    store.replace_all(id, Kind::ConfigMap, cms);
    store.replace_all(id, Kind::Secret, secrets);
    store.replace_all(id, Kind::Ingress, ingresses);
    store.replace_all(id, Kind::Namespace, namespaces);
    store.replace_all(id, Kind::Kustomization, kustomizations);
    store.replace_all(id, Kind::HelmRelease, releases);
    store.replace_all(
        id,
        Kind::GitRepository,
        vec![source(Kind::GitRepository, "flux-system")],
    );
    store.replace_all(
        id,
        Kind::HelmRepository,
        vec![source(Kind::HelmRepository, "bitnami")],
    );
    // The rest of what graphs look at: listed, and empty.
    for kind in [
        Kind::StatefulSet,
        Kind::DaemonSet,
        Kind::Job,
        Kind::CronJob,
        Kind::PersistentVolumeClaim,
    ] {
        store.replace_all(id, kind, vec![]);
    }
}

/// Revision number and name suffix of the earlier ReplicaSets of every tenth
/// app; the current one (`-7d4b9`) is revision 3.
const OLD_REVISIONS: [(i64, &str); 2] = [(1, "5c8f2"), (2, "6a1e3")];

fn workload_selector(app: &str) -> Vec<(String, String)> {
    vec![("app".to_string(), app.to_string())]
}

fn rfc3339(t: i64) -> String {
    k8s_openapi::jiff::Timestamp::from_second(t)
        .map(|t| t.to_string())
        .unwrap_or_default()
}

/// The full object behind a synthetic row, made up from its summary: enough
/// for the YAML view and for comparing it with another cluster's.
pub fn object_json(store: &Store, key: &ObjectKey) -> Result<serde_json::Value, String> {
    use serde_json::json;
    let o = store
        .get(key)
        .ok_or("the synthetic cluster has no such object")?;
    let labels: serde_json::Map<String, serde_json::Value> = o
        .labels
        .iter()
        .map(|(k, v)| (k.clone(), json!(v)))
        .collect();
    let m = key.kind.meta();
    // Flux kinds have their version picked by discovery; say v1 here.
    let version = if m.version.is_empty() {
        "v1"
    } else {
        m.version
    };
    let api_version = if m.group.is_empty() {
        version.to_string()
    } else {
        format!("{}/{version}", m.group)
    };
    let mut v = json!({
        "apiVersion": api_version,
        "kind": m.kind,
        "metadata": {
            "name": o.name(),
            "uid": o.uid,
            "resourceVersion": o.resource_version,
            "creationTimestamp": o.created.map(rfc3339),
            "labels": labels,
        },
    });
    if let Some(ns) = &key.namespace {
        v["metadata"]["namespace"] = json!(ns.as_ref());
    }
    if !o.owners.is_empty() {
        v["metadata"]["ownerReferences"] = o
            .owners
            .iter()
            .map(|r| {
                let api_version = if r.group.is_empty() {
                    "v1".to_string()
                } else {
                    format!("{}/v1", r.group)
                };
                json!({"apiVersion": api_version, "kind": r.kind, "name": r.name, "uid": r.uid, "controller": r.controller})
            })
            .collect();
    }
    match &o.data {
        ObjectData::Workload(w) => {
            let rev = synthetic_revision(o.name());
            if key.kind == Kind::ReplicaSet {
                v["metadata"]["annotations"] =
                    json!({orrery_core::rollout::REVISION_ANNOTATION: rev.to_string()});
            }
            let selector: serde_json::Map<String, serde_json::Value> = w
                .selector
                .iter()
                .map(|(k, v)| (k.clone(), json!(v)))
                .collect();
            let containers: Vec<serde_json::Value> = w
                .images
                .iter()
                .map(|image| {
                    json!({
                        "name": "app",
                        "image": image,
                        "env": [{"name": "LOG_LEVEL", "value": if rev < 3 { "debug" } else { "info" }}],
                        "resources": {
                            "requests": {"cpu": "100m", "memory": "128Mi"},
                            "limits": {"memory": if rev < 2 { "128Mi" } else { "256Mi" }}
                        }
                    })
                })
                .collect();
            v["spec"] = json!({
                "replicas": w.desired,
                "selector": {"matchLabels": selector.clone()},
                "template": {
                    "metadata": {"labels": selector},
                    "spec": {"containers": containers}
                }
            });
            v["status"] = json!({"replicas": w.current, "readyReplicas": w.ready});
        }
        ObjectData::Service(svc) => {
            v["spec"] = json!({"type": svc.type_, "ports": [{"port": 80, "protocol": "TCP"}]});
        }
        _ if m.kind == "Secret" => {
            v["type"] = json!("Opaque");
            v["data"] = json!({"password": "c3ludGhldGlj", "username": "YXBw"});
        }
        _ if m.kind == "ConfigMap" => {
            v["data"] = json!({"LOG_LEVEL": "info"});
        }
        _ => {}
    }
    Ok(v)
}

/// Revision of a synthetic ReplicaSet, from its name suffix.
fn synthetic_revision(name: &str) -> i64 {
    OLD_REVISIONS
        .iter()
        .find(|(_, suffix)| name.ends_with(suffix))
        .map_or(3, |(rev, _)| *rev)
}

/// A synthetic Deployment and its ReplicaSets, for the rollout history.
pub fn revisions_json(store: &Store, key: &ObjectKey) -> crate::manager::Revisions {
    if key.kind != Kind::Deployment {
        return Ok((object_json(store, key)?, Vec::new()));
    }
    let owner = object_json(store, key)?;
    let uid = store.get(key).map(|o| o.uid.clone()).unwrap_or_default();
    let items = store
        .list(std::slice::from_ref(&key.cluster), Kind::ReplicaSet)
        .into_iter()
        .filter(|rs| rs.namespace() == key.namespace() && rs.owners.iter().any(|o| o.uid == uid))
        .map(|rs| object_json(store, &rs.key))
        .collect::<Result<Vec<_>, _>>()?;
    Ok((owner, items))
}

/// A metrics poll on the synthetic cluster: each running pod's usage drifts
/// around its request with `tick`, so usage history has something to show.
pub fn poll_metrics(store: &Store, tick: u64) {
    let id = ClusterId::new(NAME);
    let mut usage: ContainerUsage = HashMap::new();
    for o in store.list(std::slice::from_ref(&id), Kind::Pod) {
        let Some(p) = o.pod() else { continue };
        // Each pod's own phase, the same from poll to poll.
        let i = o
            .name()
            .bytes()
            .fold(0u64, |h, b| h.wrapping_mul(31).wrapping_add(b as u64))
            % 10_007;
        if p.phase != PodPhase::Running {
            continue;
        }
        let wave = |offset: f64| {
            let t = tick as f64 * 0.35 + i as f64 * 0.7 + offset;
            0.55 + 0.45 * t.sin()
                + if (tick + i).is_multiple_of(23) {
                    0.9
                } else {
                    0.0
                }
        };
        let cpu = (p.requests.cpu_milli.unwrap_or(100) as f64 * wave(0.0) * 1.2) as u64;
        let mem = (p.requests.mem_bytes.unwrap_or(1 << 26) as f64 * (0.8 + 0.3 * wave(1.3))) as u64;
        usage.insert(
            (o.namespace().into(), o.name().into()),
            vec![(
                "app".into(),
                Usage {
                    cpu_milli: cpu,
                    mem_bytes: mem,
                },
            )],
        );
    }
    store.set_pod_metrics(&id, usage);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `cargo test --release -p orrery-kube synthetic::tests::query_10k -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn query_10k() {
        use orrery_core::view::{ColumnId, StatusTab, TableQuery, query_store};
        let store = Store::new();
        let info = populate(&store, 10_000);
        let now = orrery_core::time::now_unix();
        let mut q = TableQuery::new(Kind::Pod, vec![info.id.clone()]);
        let time = |label: &str, q: &TableQuery| {
            let t = std::time::Instant::now();
            let mut rows = 0;
            for _ in 0..10 {
                rows = query_store(&store, q, now).rows.len();
            }
            eprintln!(
                "{label}: {:.2} ms ({rows} rows)",
                t.elapsed().as_secs_f64() * 100.0
            );
        };
        time("10k pods, default order", &q);
        q.sort = vec![(ColumnId::Cpu, true)];
        time("10k pods, sort by CPU", &q);
        q.text = "svc-12 status!=Running".into();
        time("10k pods, text filter", &q);
        q.text.clear();
        q.tab = StatusTab::Problems;
        time("10k pods, Problems tab", &q);
        let t = std::time::Instant::now();
        let hits = orrery_core::search::search_store(
            &store,
            std::slice::from_ref(&info.id),
            &[Kind::Pod],
            "svc12",
            40,
        );
        eprintln!(
            "palette fuzzy search over 10k: {:.2} ms ({} hits)",
            t.elapsed().as_secs_f64() * 1000.0,
            hits.len()
        );
    }

    /// What detail pages and the Flux overview compute from the store, on a
    /// 10k-pod cluster:
    /// `cargo test --release -p orrery-kube --lib synthetic::tests::graphs_10k -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn graphs_10k() {
        use orrery_core::graph::{self, Index, Options};
        use std::collections::HashSet;
        let store = Store::new();
        let info = populate(&store, 10_000);
        let id = info.id.clone();
        let none = HashSet::new();
        let served = |_: Kind| true;
        let opts = |expand_all| Options {
            expanded: &none,
            expand_all,
            served: &served,
        };
        let ms =
            |t: std::time::Instant, runs: u32| t.elapsed().as_secs_f64() * 1000.0 / runs as f64;
        let t = std::time::Instant::now();
        for _ in 0..10 {
            Index::new(&store, &id);
        }
        eprintln!("index of the cluster: {:.2} ms", ms(t, 10));
        // Usage history: a metrics poll, and a full window of readings.
        let t = std::time::Instant::now();
        poll_metrics(&store, 1);
        eprintln!("metrics poll into the store: {:.2} ms", ms(t, 1));
        let mut history = orrery_core::history::History::default();
        let pods = store.list(std::slice::from_ref(&id), Kind::Pod);
        let readings = |tick: u32| {
            pods.iter().map(move |p| {
                let owners = p.owners.iter().map(|r| Arc::from(r.uid.as_str())).collect();
                let u = Usage {
                    cpu_milli: 100 + tick as u64,
                    mem_bytes: 1 << 26,
                };
                ((Arc::from(p.namespace()), p.key.name.clone()), owners, u)
            })
        };
        let t = std::time::Instant::now();
        let polls = orrery_core::history::WINDOW_SECS / 15;
        for tick in 0..polls {
            history.record_pods(tick * 15, readings(tick));
        }
        eprintln!(
            "history: one poll of {} pods: {:.2} ms",
            pods.len(),
            ms(t, polls)
        );
        let deploy = store
            .get(&ObjectKey::new(
                id.clone(),
                Kind::Deployment,
                Some("team-03"),
                "svc-3",
            ))
            .unwrap();
        let owners = orrery_core::owners::pod_owner_uids(&store, &deploy);
        let owners = owners.iter().map(String::as_str).collect();
        let t = std::time::Instant::now();
        let summed = history.owned((polls - 1) * 15, "team-03", &owners);
        eprintln!(
            "history: a workload's {} readings: {:.2} ms",
            summed.len(),
            ms(t, 1)
        );
        assert_eq!(summed.len(), polls as usize);
        let key = |kind, ns: &str, name: &str| ObjectKey::new(id.clone(), kind, Some(ns), name);
        for k in [
            key(Kind::Kustomization, "flux-system", "apps"),
            key(Kind::Kustomization, "flux-system", "monolith"),
            key(Kind::Kustomization, "flux-system", "team-03"),
            key(Kind::HelmRelease, "team-03", "redis"),
            key(Kind::Deployment, "team-03", "svc-3"),
            key(Kind::Service, "team-03", "svc-3"),
            key(Kind::Ingress, "team-03", "team-03"),
        ] {
            let t = std::time::Instant::now();
            let mut nodes = 0;
            for _ in 0..10 {
                nodes = graph::build(&store, &k, &opts(false)).unwrap().nodes.len();
            }
            let shown = ms(t, 10);
            let t = std::time::Instant::now();
            let (mut all, mut causes) = (0, 0);
            for _ in 0..10 {
                let g = graph::build(&store, &k, &opts(true)).unwrap();
                all = g.nodes.len();
                causes = graph::causes(&g).len();
            }
            let full = ms(t, 10);
            let o = store.get(&k).unwrap();
            let t = std::time::Instant::now();
            for _ in 0..10 {
                graph::watch_kinds(&store, &o);
            }
            let kinds = ms(t, 10);
            let t = std::time::Instant::now();
            let mut pods = 0;
            for _ in 0..10 {
                pods = orrery_core::logs::pods_of(&store, &o).len();
            }
            eprintln!(
                "{} {}: graph {shown:.2} ms ({nodes} nodes), causes {full:.2} ms ({all} nodes, {causes} causes), watch kinds {kinds:.3} ms, pods_of {:.2} ms ({pods})",
                k.kind.title(),
                k.name,
                ms(t, 10),
            );
        }
        let mono = store
            .get(&key(Kind::Kustomization, "flux-system", "monolith"))
            .unwrap();
        let ObjectData::Flux(f) = &mono.data else {
            unreachable!()
        };
        let inv = f.inventory.as_deref().unwrap();
        let t = std::time::Instant::now();
        for _ in 0..10 {
            orrery_core::inventory::rows(&store, &id, inv, &served);
        }
        eprintln!(
            "inventory rows of {} entries: {:.2} ms",
            inv.len(),
            ms(t, 10)
        );
        let t = std::time::Instant::now();
        let rows = orrery_core::fluxview::rows(&store, std::slice::from_ref(&id), &|_, _| true);
        eprintln!("flux overview: {:.2} ms ({} rows)", ms(t, 1), rows.len());
        let t = std::time::Instant::now();
        for _ in 0..10 {
            graph::flux_watch_kinds(&store, std::slice::from_ref(&id));
        }
        eprintln!("flux overview watch kinds: {:.2} ms", ms(t, 10));
    }

    #[test]
    fn every_tenth_synthetic_deployment_has_three_revisions() {
        let store = Store::new();
        let info = populate(&store, 100);
        let key = ObjectKey::new(info.id.clone(), Kind::Deployment, Some("team-00"), "svc-0");
        let (owner, items) = revisions_json(&store, &key).unwrap();
        let revs = orrery_core::rollout::revisions(&owner, &items);
        let numbers: Vec<(i64, bool)> = revs.iter().map(|r| (r.number, r.current)).collect();
        assert_eq!(numbers, vec![(3, true), (2, false), (1, false)]);
        let changes = orrery_core::rollout::changes(&revs[1].template, &revs[0].template);
        assert!(!changes.is_empty());
        let key = ObjectKey::new(info.id, Kind::Deployment, Some("team-01"), "svc-1");
        let (owner, items) = revisions_json(&store, &key).unwrap();
        assert_eq!(orrery_core::rollout::revisions(&owner, &items).len(), 1);
    }

    #[test]
    fn populates_store() {
        let store = Store::new();
        let info = populate(&store, 1000);
        assert_eq!(store.count(&info.id, Kind::Pod), 1000);
        assert!(store.has_metrics(&info.id));
    }
}
