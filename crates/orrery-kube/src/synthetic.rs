//! Synthetic cluster for performance testing (`ORRERY_SYNTHETIC_PODS=10000`).
//!
//! Adds a read-only "synthetic" cluster whose pods (with CPU/memory usage) are
//! written straight into the store, so table and palette performance can be
//! measured without a cluster that size. It has no session and no watches.

use std::collections::HashMap;
use std::sync::Arc;

use orrery_core::object::{ContainerInfo, ContainerState, PodInfo, PodPhase, Resources};
use orrery_core::store::Usage;
use orrery_core::{
    ClusterId, ClusterInfo, Kind, Object, ObjectData, ObjectKey, SessionState, Store,
};

pub const NAME: &str = "synthetic";

fn lcg(seed: &mut u64) -> u64 {
    *seed = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    *seed >> 33
}

/// Fills the store with `n` pods spread over 40 namespaces and returns the
/// cluster's info.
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
        let ns = format!("team-{:02}", i % 40);
        let app = format!("svc-{}", (i / 7) % 300);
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
            owners: vec![],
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
                    init: false,
                    ready: ready == 1,
                    restarts: 0,
                    state: ContainerState::Running { started_at: None },
                    last_terminated: None,
                    requests: req,
                    limits: lim,
                }],
                requests: req,
                limits: lim,
                deleting: false,
                oom_killed: false,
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
    info.provider = "None".into();
    info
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
        q.sort = Some((ColumnId::Cpu, true));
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

    #[test]
    fn populates_store() {
        let store = Store::new();
        let info = populate(&store, 1000);
        assert_eq!(store.count(&info.id, Kind::Pod), 1000);
        assert!(store.has_metrics(&info.id));
    }
}
