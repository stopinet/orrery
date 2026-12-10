//! Converters for workloads, nodes, namespaces, events, networking, metadata-only,
//! and Flux custom resources.

use k8s_openapi::api::apps::v1::{DaemonSet, Deployment, ReplicaSet, StatefulSet};
use k8s_openapi::api::batch::v1::{CronJob, Job};
use k8s_openapi::api::core::v1::{Event, Namespace, Node, Service};
use k8s_openapi::api::networking::v1::Ingress;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use kube::core::DynamicObject;
use orrery_core::object::{
    Condition, ContainerPort, EventInfo, FluxInfo, FluxRef, IngressInfo, NodeInfo, PodRefs,
    Resources, ServiceInfo, WorkloadInfo,
};
use orrery_core::{ClusterId, Kind, Object, ObjectData};

use super::{base, images, pod_refs, q_cpu, q_mem, ts};

fn u(v: Option<i32>) -> u32 {
    v.unwrap_or(0).max(0) as u32
}

pub fn deployment(cluster: &ClusterId, d: &Deployment) -> Object {
    let s = d.status.as_ref();
    let w = WorkloadInfo {
        desired: d
            .spec
            .as_ref()
            .and_then(|s| s.replicas)
            .map(|r| r.max(0) as u32)
            .unwrap_or(1),
        ready: u(s.and_then(|s| s.ready_replicas)),
        current: u(s.and_then(|s| s.replicas)),
        up_to_date: u(s.and_then(|s| s.updated_replicas)),
        available: u(s.and_then(|s| s.available_replicas)),
        images: images(d.spec.as_ref().map(|s| &s.template)),
        refs: pod_refs(d.spec.as_ref().map(|s| &s.template)),
        paused: d.spec.as_ref().and_then(|s| s.paused).unwrap_or(false),
        ..Default::default()
    };
    base(
        cluster,
        Kind::Deployment,
        &d.metadata,
        ObjectData::Workload(w),
    )
}

pub fn replicaset(cluster: &ClusterId, r: &ReplicaSet) -> Object {
    let s = r.status.as_ref();
    let w = WorkloadInfo {
        desired: r
            .spec
            .as_ref()
            .and_then(|s| s.replicas)
            .map(|r| r.max(0) as u32)
            .unwrap_or(1),
        ready: u(s.and_then(|s| s.ready_replicas)),
        current: s.map(|s| s.replicas.max(0) as u32).unwrap_or(0),
        up_to_date: s.map(|s| s.replicas.max(0) as u32).unwrap_or(0),
        available: u(s.and_then(|s| s.available_replicas)),
        images: images(r.spec.as_ref().and_then(|s| s.template.as_ref())),
        ..Default::default()
    };
    base(
        cluster,
        Kind::ReplicaSet,
        &r.metadata,
        ObjectData::Workload(w),
    )
}

pub fn daemonset(cluster: &ClusterId, d: &DaemonSet) -> Object {
    let s = d.status.as_ref();
    let w = WorkloadInfo {
        desired: s
            .map(|s| s.desired_number_scheduled.max(0) as u32)
            .unwrap_or(0),
        current: s
            .map(|s| s.current_number_scheduled.max(0) as u32)
            .unwrap_or(0),
        ready: s.map(|s| s.number_ready.max(0) as u32).unwrap_or(0),
        up_to_date: u(s.and_then(|s| s.updated_number_scheduled)),
        available: u(s.and_then(|s| s.number_available)),
        images: images(d.spec.as_ref().map(|s| &s.template)),
        refs: pod_refs(d.spec.as_ref().map(|s| &s.template)),
        on_delete: d
            .spec
            .as_ref()
            .and_then(|s| s.update_strategy.as_ref())
            .and_then(|u| u.type_.as_deref())
            == Some("OnDelete"),
        ..Default::default()
    };
    base(
        cluster,
        Kind::DaemonSet,
        &d.metadata,
        ObjectData::Workload(w),
    )
}

pub fn statefulset(cluster: &ClusterId, d: &StatefulSet) -> Object {
    let s = d.status.as_ref();
    let w = WorkloadInfo {
        desired: d
            .spec
            .as_ref()
            .and_then(|s| s.replicas)
            .map(|r| r.max(0) as u32)
            .unwrap_or(1),
        ready: u(s.and_then(|s| s.ready_replicas)),
        current: s.map(|s| s.replicas.max(0) as u32).unwrap_or(0),
        up_to_date: u(s.and_then(|s| s.updated_replicas)),
        available: u(s.and_then(|s| s.available_replicas)),
        images: images(d.spec.as_ref().map(|s| &s.template)),
        refs: PodRefs {
            claim_templates: d
                .spec
                .as_ref()
                .and_then(|s| s.volume_claim_templates.as_ref())
                .map(|t| t.iter().filter_map(|c| c.metadata.name.clone()).collect())
                .unwrap_or_default(),
            ..pod_refs(d.spec.as_ref().map(|s| &s.template))
        },
        on_delete: d
            .spec
            .as_ref()
            .and_then(|s| s.update_strategy.as_ref())
            .and_then(|u| u.type_.as_deref())
            == Some("OnDelete"),
        ..Default::default()
    };
    base(
        cluster,
        Kind::StatefulSet,
        &d.metadata,
        ObjectData::Workload(w),
    )
}

pub fn job(cluster: &ClusterId, j: &Job) -> Object {
    let s = j.status.as_ref();
    let cond = |t: &str| {
        s.and_then(|s| s.conditions.as_ref())
            .is_some_and(|c| c.iter().any(|c| c.type_ == t && c.status == "True"))
    };
    let w = WorkloadInfo {
        desired: j
            .spec
            .as_ref()
            .and_then(|s| s.completions)
            .map(|c| c.max(0) as u32)
            .unwrap_or(1),
        succeeded: u(s.and_then(|s| s.succeeded)),
        failed: u(s.and_then(|s| s.failed)),
        active: u(s.and_then(|s| s.active)),
        completions: j
            .spec
            .as_ref()
            .and_then(|s| s.completions)
            .map(|c| c.max(0) as u32),
        started: s.and_then(|s| ts(&s.start_time)),
        finished: s.and_then(|s| ts(&s.completion_time)),
        complete: cond("Complete"),
        job_failed: cond("Failed"),
        images: images(j.spec.as_ref().map(|s| &s.template)),
        refs: pod_refs(j.spec.as_ref().map(|s| &s.template)),
        ..Default::default()
    };
    base(cluster, Kind::Job, &j.metadata, ObjectData::Workload(w))
}

pub fn cronjob(cluster: &ClusterId, c: &CronJob) -> Object {
    let s = c.status.as_ref();
    let w = WorkloadInfo {
        schedule: c.spec.as_ref().map(|s| s.schedule.clone()),
        suspend: c.spec.as_ref().and_then(|s| s.suspend).unwrap_or(false),
        active: s
            .and_then(|s| s.active.as_ref())
            .map(|a| a.len() as u32)
            .unwrap_or(0),
        last_schedule: s.and_then(|s| ts(&s.last_schedule_time)),
        refs: pod_refs(
            c.spec
                .as_ref()
                .and_then(|s| s.job_template.spec.as_ref())
                .map(|s| &s.template),
        ),
        ..Default::default()
    };
    base(cluster, Kind::CronJob, &c.metadata, ObjectData::Workload(w))
}

pub fn node(cluster: &ClusterId, n: &Node) -> Object {
    let s = n.status.as_ref();
    let ready_cond = s
        .and_then(|s| s.conditions.as_ref())
        .and_then(|c| c.iter().find(|c| c.type_ == "Ready"));
    let ready = ready_cond.is_some_and(|c| c.status == "True");
    let roles: Vec<String> = n
        .metadata
        .labels
        .as_ref()
        .map(|l| {
            l.keys()
                .filter_map(|k| k.strip_prefix("node-role.kubernetes.io/"))
                .filter(|r| !r.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let info = NodeInfo {
        ready,
        unschedulable: n
            .spec
            .as_ref()
            .and_then(|s| s.unschedulable)
            .unwrap_or(false),
        roles,
        version: s
            .and_then(|s| s.node_info.as_ref())
            .map(|i| i.kubelet_version.clone())
            .unwrap_or_default(),
        internal_ip: s
            .and_then(|s| s.addresses.as_ref())
            .and_then(|a| a.iter().find(|a| a.type_ == "InternalIP"))
            .map(|a| a.address.clone()),
        allocatable: Resources {
            cpu_milli: q_cpu(s.and_then(|s| s.allocatable.as_ref())),
            mem_bytes: q_mem(s.and_then(|s| s.allocatable.as_ref())),
        },
        capacity: Resources {
            cpu_milli: q_cpu(s.and_then(|s| s.capacity.as_ref())),
            mem_bytes: q_mem(s.and_then(|s| s.capacity.as_ref())),
        },
        os_image: s
            .and_then(|s| s.node_info.as_ref())
            .map(|i| i.os_image.clone())
            .unwrap_or_default(),
        not_ready_reason: (!ready).then(|| {
            ready_cond
                .and_then(|c| c.message.clone().or(c.reason.clone()))
                .unwrap_or_else(|| "no Ready condition".into())
        }),
        ready_transition: ready_cond.and_then(|c| ts(&c.last_transition_time)),
    };
    base(cluster, Kind::Node, &n.metadata, ObjectData::Node(info))
}

pub fn namespace(cluster: &ClusterId, n: &Namespace) -> Object {
    let phase = n
        .status
        .as_ref()
        .and_then(|s| s.phase.clone())
        .unwrap_or_else(|| "Active".into());
    base(
        cluster,
        Kind::Namespace,
        &n.metadata,
        ObjectData::Namespace { phase },
    )
}

pub fn event(cluster: &ClusterId, e: &Event) -> Object {
    let last_seen = ts(&e.last_timestamp)
        .or_else(|| {
            e.series
                .as_ref()
                .and_then(|s| s.last_observed_time.as_ref())
                .map(|t| t.0.as_second())
        })
        .or_else(|| e.event_time.as_ref().map(|t| t.0.as_second()))
        .or_else(|| ts(&e.first_timestamp))
        .or_else(|| ts(&e.metadata.creation_timestamp));
    let info = EventInfo {
        warning: e.type_.as_deref() == Some("Warning"),
        reason: e.reason.clone().unwrap_or_default(),
        message: e.message.clone().unwrap_or_default().trim().to_string(),
        involved_kind: e.involved_object.kind.clone().unwrap_or_default(),
        involved_name: e.involved_object.name.clone().unwrap_or_default(),
        involved_namespace: e.involved_object.namespace.clone(),
        count: e
            .count
            .map(|c| c.max(1) as u32)
            .or_else(|| {
                e.series
                    .as_ref()
                    .and_then(|s| s.count)
                    .map(|c| c.max(1) as u32)
            })
            .unwrap_or(1),
        last_seen,
        source: e
            .source
            .as_ref()
            .and_then(|s| s.component.clone())
            .or_else(|| e.reporting_component.clone())
            .unwrap_or_default(),
    };
    base(cluster, Kind::Event, &e.metadata, ObjectData::Event(info))
}

pub fn service(cluster: &ClusterId, s: &Service) -> Object {
    let spec = s.spec.as_ref();
    let ports = spec
        .and_then(|s| s.ports.as_ref())
        .map(|ports| {
            ports
                .iter()
                .map(|p| {
                    let proto = p.protocol.clone().unwrap_or_else(|| "TCP".into());
                    match p.node_port {
                        Some(np) => format!("{}:{}/{}", p.port, np, proto),
                        None => format!("{}/{}", p.port, proto),
                    }
                })
                .collect::<Vec<_>>()
                .join(",")
        })
        .unwrap_or_default();
    let external = s
        .status
        .as_ref()
        .and_then(|st| st.load_balancer.as_ref())
        .and_then(|lb| lb.ingress.as_ref())
        .map(|ing| {
            ing.iter()
                .filter_map(|i| i.ip.clone().or(i.hostname.clone()))
                .collect::<Vec<_>>()
                .join(",")
        })
        .filter(|s| !s.is_empty())
        .or_else(|| {
            spec.and_then(|s| s.external_ips.as_ref())
                .map(|e| e.join(","))
        })
        .or_else(|| spec.and_then(|s| s.external_name.clone()));
    let info = ServiceInfo {
        type_: spec
            .and_then(|s| s.type_.clone())
            .unwrap_or_else(|| "ClusterIP".into()),
        cluster_ip: spec.and_then(|s| s.cluster_ip.clone()),
        external,
        ports,
        tcp_ports: spec
            .and_then(|s| s.ports.as_ref())
            .map(|ports| {
                ports
                    .iter()
                    .filter(|p| p.protocol.as_deref().unwrap_or("TCP") == "TCP")
                    .filter_map(|p| {
                        Some(ContainerPort {
                            port: u16::try_from(p.port).ok().filter(|n| *n > 0)?,
                            name: p.name.clone().filter(|n| !n.is_empty()),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default(),
        selector: spec
            .and_then(|s| s.selector.as_ref())
            .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default(),
    };
    base(
        cluster,
        Kind::Service,
        &s.metadata,
        ObjectData::Service(info),
    )
}

pub fn ingress(cluster: &ClusterId, i: &Ingress) -> Object {
    let spec = i.spec.as_ref();
    let info = IngressInfo {
        class: spec.and_then(|s| s.ingress_class_name.clone()),
        hosts: spec
            .and_then(|s| s.rules.as_ref())
            .map(|r| r.iter().filter_map(|r| r.host.clone()).collect())
            .unwrap_or_default(),
        address: i
            .status
            .as_ref()
            .and_then(|s| s.load_balancer.as_ref())
            .and_then(|lb| lb.ingress.as_ref())
            .map(|ing| {
                ing.iter()
                    .filter_map(|x| x.ip.clone().or(x.hostname.clone()))
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .filter(|s| !s.is_empty()),
        backends: ingress_backends(spec),
    };
    base(
        cluster,
        Kind::Ingress,
        &i.metadata,
        ObjectData::Ingress(info),
    )
}

fn ingress_backends(spec: Option<&k8s_openapi::api::networking::v1::IngressSpec>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let Some(spec) = spec else {
        return out;
    };
    let paths = spec
        .rules
        .iter()
        .flatten()
        .filter_map(|r| r.http.as_ref())
        .flat_map(|h| h.paths.iter().map(|p| &p.backend));
    for b in spec.default_backend.iter().chain(paths) {
        if let Some(svc) = &b.service
            && !out.contains(&svc.name)
        {
            out.push(svc.name.clone());
        }
    }
    out
}

pub fn meta_only(cluster: &ClusterId, kind: Kind, meta: &ObjectMeta) -> Object {
    base(cluster, kind, meta, ObjectData::Meta)
}

/// Flux objects: Ready condition, suspend flag, source, revisions and the
/// fields the detail page shows.
pub fn flux(cluster: &ClusterId, kind: Kind, o: &DynamicObject) -> Object {
    let d = &o.data;
    let at = |path: &[&str]| path.iter().try_fold(d, |v, p| v.get(p));
    let str_at = |path: &[&str]| at(path).and_then(|v| v.as_str()).map(str::to_string);
    let conditions: Vec<Condition> = at(&["status", "conditions"])
        .and_then(|c| c.as_array())
        .into_iter()
        .flatten()
        .map(|c| {
            let s = |k: &str| c.get(k).and_then(|v| v.as_str()).map(str::to_string);
            Condition {
                type_: s("type").unwrap_or_default(),
                status: s("status").unwrap_or_else(|| "Unknown".into()),
                reason: s("reason"),
                message: s("message"),
                since: s("lastTransitionTime").and_then(|t| crate::generic::parse_time(&t)),
            }
        })
        .collect();
    let ready = conditions.iter().find(|c| c.type_ == "Ready");
    let flux_ref = |v: &serde_json::Value| FluxRef {
        kind: v
            .get("kind")
            .and_then(|k| k.as_str())
            .unwrap_or(match kind {
                Kind::Kustomization => "Kustomization",
                _ => "HelmRelease",
            })
            .to_string(),
        namespace: v
            .get("namespace")
            .and_then(|n| n.as_str())
            .map(str::to_string),
        name: v
            .get("name")
            .and_then(|n| n.as_str())
            .unwrap_or("")
            .to_string(),
    };
    let source = match kind {
        Kind::Kustomization => at(&["spec", "sourceRef"]).map(flux_ref),
        Kind::HelmRelease => at(&["spec", "chart", "spec", "sourceRef"])
            .or(at(&["spec", "chartRef"]))
            .map(flux_ref),
        _ => None,
    };
    let reference = at(&["spec", "ref"]).and_then(|r| {
        ["branch", "tag", "semver", "commit", "name", "digest"]
            .iter()
            .find_map(|k| {
                r.get(k)
                    .and_then(|v| v.as_str())
                    .map(|v| format!("{k}: {v}"))
            })
    });
    let chart = str_at(&["spec", "chart", "spec", "chart"]).map(|c| {
        match str_at(&["spec", "chart", "spec", "version"]) {
            Some(v) => format!("{c} {v}"),
            None => c,
        }
    });
    let info = FluxInfo {
        ready: ready.and_then(|c| match c.status.as_str() {
            "True" => Some(true),
            "False" => Some(false),
            _ => None,
        }),
        reason: ready.and_then(|c| c.reason.clone()),
        message: ready.and_then(|c| c.message.clone()),
        suspended: at(&["spec", "suspend"])
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        revision: str_at(&["status", "lastAppliedRevision"])
            .or(str_at(&["status", "artifact", "revision"])),
        attempted_revision: str_at(&["status", "lastAttemptedRevision"]),
        source,
        depends_on: at(&["spec", "dependsOn"])
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .map(flux_ref)
            .collect(),
        interval: str_at(&["spec", "interval"]),
        path: str_at(&["spec", "path"]),
        chart,
        url: str_at(&["spec", "url"]),
        reference,
        inventory: at(&["status", "inventory", "entries"])
            .and_then(|e| e.as_array())
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(|e| {
                        let id = e.get("id")?.as_str()?;
                        let v = e.get("v").and_then(|v| v.as_str()).unwrap_or("");
                        orrery_core::object::InventoryEntry::parse(id, v)
                    })
                    .collect()
            }),
        chart_version: at(&["status", "history"])
            .and_then(|h| h.as_array())
            .and_then(|h| h.first())
            .and_then(|h| h.get("chartVersion"))
            .and_then(|v| v.as_str())
            .map(str::to_string),
        static_source: kind == Kind::HelmRepository
            && str_at(&["spec", "type"]).as_deref() == Some("oci"),
        conditions,
    };
    base(cluster, kind, &o.metadata, ObjectData::Flux(info))
}
