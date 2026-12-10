//! Converts Kubernetes API objects into compact `orrery_core::Object` summaries.

use std::collections::BTreeMap;
use std::sync::Arc;

use k8s_openapi::api::apps::v1::{DaemonSet, Deployment, ReplicaSet, StatefulSet};
use k8s_openapi::api::batch::v1::{CronJob, Job};
use k8s_openapi::api::core::v1::{
    Container, ContainerStatus, Event, Namespace, Node, Pod, ResourceRequirements, Service,
};
use k8s_openapi::api::networking::v1::Ingress;
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{ObjectMeta, Time};
use kube::core::DynamicObject;
use orrery_core::object::{
    Condition, ContainerInfo, ContainerPort, ContainerState, EventInfo, FluxInfo, FluxRef,
    IngressInfo, NodeInfo, OwnerRef, PodInfo, PodPhase, PodRefs, Resources, ServiceInfo,
    WorkloadInfo,
};
use orrery_core::quantity::{parse_cpu_milli, parse_mem_bytes};
use orrery_core::{ClusterId, Kind, Object, ObjectData, ObjectKey};

pub fn ts(t: &Option<Time>) -> Option<i64> {
    t.as_ref().map(|t| t.0.as_second())
}

pub fn base(cluster: &ClusterId, kind: Kind, meta: &ObjectMeta, data: ObjectData) -> Object {
    Object {
        key: ObjectKey {
            cluster: cluster.clone(),
            kind,
            namespace: meta.namespace.as_deref().map(Arc::from),
            name: Arc::from(meta.name.as_deref().unwrap_or("")),
        },
        uid: meta.uid.clone().unwrap_or_default(),
        resource_version: meta.resource_version.clone().unwrap_or_default(),
        created: ts(&meta.creation_timestamp),
        labels: meta
            .labels
            .as_ref()
            .map(|l| l.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default(),
        owners: meta
            .owner_references
            .as_ref()
            .map(|refs| {
                refs.iter()
                    .map(|r| OwnerRef {
                        group: r
                            .api_version
                            .rsplit_once('/')
                            .map_or("", |(g, _)| g)
                            .to_string(),
                        kind: r.kind.clone(),
                        name: r.name.clone(),
                        uid: r.uid.clone(),
                        controller: r.controller.unwrap_or(false),
                    })
                    .collect()
            })
            .unwrap_or_default(),
        data,
    }
}

fn q_cpu(m: Option<&BTreeMap<String, Quantity>>) -> Option<u64> {
    m.and_then(|m| m.get("cpu"))
        .and_then(|q| parse_cpu_milli(&q.0))
}

fn q_mem(m: Option<&BTreeMap<String, Quantity>>) -> Option<u64> {
    m.and_then(|m| m.get("memory"))
        .and_then(|q| parse_mem_bytes(&q.0))
}

fn reqs(r: Option<&ResourceRequirements>) -> (Resources, Resources) {
    let requests = Resources {
        cpu_milli: q_cpu(r.and_then(|r| r.requests.as_ref())),
        mem_bytes: q_mem(r.and_then(|r| r.requests.as_ref())),
    };
    let limits = Resources {
        cpu_milli: q_cpu(r.and_then(|r| r.limits.as_ref())),
        mem_bytes: q_mem(r.and_then(|r| r.limits.as_ref())),
    };
    // Kubernetes defaults requests to limits when only limits are set.
    let requests = Resources {
        cpu_milli: requests.cpu_milli.or(limits.cpu_milli),
        mem_bytes: requests.mem_bytes.or(limits.mem_bytes),
    };
    (requests, limits)
}

fn container_info(c: &Container, status: Option<&ContainerStatus>, init: bool) -> ContainerInfo {
    let (requests, limits) = reqs(c.resources.as_ref());
    let state = match status.and_then(|s| s.state.as_ref()) {
        Some(s) => {
            if let Some(r) = &s.running {
                ContainerState::Running {
                    started_at: ts(&r.started_at),
                }
            } else if let Some(w) = &s.waiting {
                ContainerState::Waiting {
                    reason: w.reason.clone().unwrap_or_else(|| "Waiting".into()),
                    message: w.message.clone(),
                }
            } else if let Some(t) = &s.terminated {
                ContainerState::Terminated {
                    exit_code: t.exit_code,
                    reason: t.reason.clone().unwrap_or_else(|| "Terminated".into()),
                    finished_at: ts(&t.finished_at),
                }
            } else {
                ContainerState::Unknown
            }
        }
        None => ContainerState::Unknown,
    };
    let last_terminated = status
        .and_then(|s| s.last_state.as_ref())
        .and_then(|s| s.terminated.as_ref())
        .map(|t| (t.exit_code, t.reason.clone().unwrap_or_default()));
    ContainerInfo {
        name: c.name.clone(),
        image: c.image.clone().unwrap_or_default(),
        init,
        ready: status.map(|s| s.ready).unwrap_or(false),
        restarts: status.map(|s| s.restart_count.max(0) as u32).unwrap_or(0),
        state,
        last_terminated,
        requests,
        limits,
        ports: container_ports(c),
    }
}

/// The TCP ports a container declares; port-forwarding carries TCP only.
fn container_ports(c: &Container) -> Vec<ContainerPort> {
    c.ports
        .iter()
        .flatten()
        .filter(|p| p.protocol.as_deref().is_none_or(|p| p == "TCP"))
        .filter_map(|p| {
            Some(ContainerPort {
                port: u16::try_from(p.container_port).ok().filter(|p| *p > 0)?,
                name: p.name.clone().filter(|n| !n.is_empty()),
            })
        })
        .collect()
}

/// kubectl-style pod status (mirrors `kubectl get pods` STATUS column).
fn pod_status_text(pod: &Pod, phase: PodPhase) -> String {
    let status = pod.status.as_ref();
    let mut reason = status.and_then(|s| s.reason.clone()).unwrap_or_else(|| {
        match phase {
            PodPhase::Pending => "Pending",
            PodPhase::Running => "Running",
            PodPhase::Succeeded => "Completed",
            PodPhase::Failed => "Failed",
            PodPhase::Unknown => "Unknown",
        }
        .to_string()
    });

    // Init containers.
    let init_total = pod
        .spec
        .as_ref()
        .and_then(|s| s.init_containers.as_ref())
        .map(|v| v.len())
        .unwrap_or(0);
    // Native sidecars: init containers with `restartPolicy: Always` keep running
    // next to the main containers once started.
    let is_sidecar = |name: &str| {
        pod.spec
            .as_ref()
            .and_then(|s| s.init_containers.as_ref())
            .and_then(|v| v.iter().find(|c| c.name == name))
            .is_some_and(|c| c.restart_policy.as_deref() == Some("Always"))
    };
    let mut initializing = false;
    if let Some(statuses) = status.and_then(|s| s.init_container_statuses.as_ref()) {
        for (i, cs) in statuses.iter().enumerate() {
            let st = cs.state.as_ref();
            if cs.started == Some(true) && is_sidecar(&cs.name) {
                continue;
            }
            if let Some(t) = st.and_then(|s| s.terminated.as_ref()) {
                if t.exit_code == 0 {
                    continue;
                }
                reason = match &t.reason {
                    Some(r) if !r.is_empty() => format!("Init:{r}"),
                    _ => format!("Init:ExitCode:{}", t.exit_code),
                };
                initializing = true;
            } else if let Some(w) = st
                .and_then(|s| s.waiting.as_ref())
                .filter(|w| w.reason.as_deref().is_some_and(|r| r != "PodInitializing"))
            {
                reason = format!("Init:{}", w.reason.clone().unwrap_or_default());
                initializing = true;
            } else {
                reason = format!("Init:{i}/{init_total}");
                initializing = true;
            }
            break;
        }
    }
    if !initializing {
        let mut has_running = false;
        if let Some(statuses) = status.and_then(|s| s.container_statuses.as_ref()) {
            for cs in statuses.iter().rev() {
                let st = cs.state.as_ref();
                if let Some(w) = st.and_then(|s| s.waiting.as_ref()) {
                    if let Some(r) = w.reason.as_ref().filter(|r| !r.is_empty()) {
                        reason = r.clone();
                    }
                } else if let Some(t) = st.and_then(|s| s.terminated.as_ref()) {
                    reason = match &t.reason {
                        Some(r) if !r.is_empty() => r.clone(),
                        _ => {
                            if t.signal.unwrap_or(0) != 0 {
                                format!("Signal:{}", t.signal.unwrap_or(0))
                            } else {
                                format!("ExitCode:{}", t.exit_code)
                            }
                        }
                    };
                } else if cs.ready && st.and_then(|s| s.running.as_ref()).is_some() {
                    has_running = true;
                }
            }
        }
        if reason == "Completed" && has_running {
            reason = "Running".into();
        }
        // A running pod whose last restart was an OOM kill and is now backing off
        // already shows CrashLoopBackOff; surface OOMKilled when the container is
        // currently terminated by OOM.
    }
    reason
}

pub fn pod(cluster: &ClusterId, p: &Pod) -> Object {
    let phase = match p.status.as_ref().and_then(|s| s.phase.as_deref()) {
        Some("Pending") => PodPhase::Pending,
        Some("Running") => PodPhase::Running,
        Some("Succeeded") => PodPhase::Succeeded,
        Some("Failed") => PodPhase::Failed,
        _ => PodPhase::Unknown,
    };
    let spec = p.spec.as_ref();
    let status = p.status.as_ref();
    let find_status = |name: &str, init: bool| -> Option<&ContainerStatus> {
        let list = if init {
            status.and_then(|s| s.init_container_statuses.as_ref())
        } else {
            status.and_then(|s| s.container_statuses.as_ref())
        };
        list.and_then(|l| l.iter().find(|cs| cs.name == name))
    };
    let mut containers: Vec<ContainerInfo> = Vec::new();
    if let Some(spec) = spec {
        for c in spec.init_containers.iter().flatten() {
            containers.push(container_info(c, find_status(&c.name, true), true));
        }
        for c in &spec.containers {
            containers.push(container_info(c, find_status(&c.name, false), false));
        }
    }
    let main: Vec<&ContainerInfo> = containers.iter().filter(|c| !c.init).collect();
    let ready = main.iter().filter(|c| c.ready).count() as u16;
    let total = main.len() as u16;
    let restarts = main.iter().map(|c| c.restarts).sum();
    let requests = Resources::sum_partial(main.iter().map(|c| &c.requests));
    let limits = Resources::sum(main.iter().map(|c| &c.limits));
    let oom_killed = containers.iter().any(|c| {
        c.last_terminated.as_ref().is_some_and(|(_, r)| r == "OOMKilled")
            || matches!(&c.state, ContainerState::Terminated { reason, .. } if reason == "OOMKilled")
    });
    let attachable = attachable(spec, status);
    let text = pod_status_text(p, phase);
    let info = PodInfo {
        phase,
        status: Arc::from(text.as_str()),
        ready,
        total,
        restarts,
        node: spec.and_then(|s| s.node_name.clone()),
        pod_ip: status.and_then(|s| s.pod_ip.clone()),
        qos: status.and_then(|s| s.qos_class.clone()),
        containers,
        requests,
        limits,
        deleting: p.metadata.deletion_timestamp.is_some(),
        oom_killed,
        attachable,
        refs: spec_refs(spec),
    };
    base(cluster, Kind::Pod, &p.metadata, ObjectData::Pod(info))
}

/// Ephemeral containers running with a terminal to attach to.
fn attachable(
    spec: Option<&k8s_openapi::api::core::v1::PodSpec>,
    status: Option<&k8s_openapi::api::core::v1::PodStatus>,
) -> Vec<String> {
    let running = |name: &str| {
        status
            .and_then(|s| s.ephemeral_container_statuses.as_ref())
            .into_iter()
            .flatten()
            .any(|c| c.name == name && c.state.as_ref().is_some_and(|s| s.running.is_some()))
    };
    spec.and_then(|s| s.ephemeral_containers.as_ref())
        .into_iter()
        .flatten()
        .filter(|c| c.stdin == Some(true) && c.tty == Some(true) && running(&c.name))
        .map(|c| c.name.clone())
        .collect()
}

fn images(spec: Option<&k8s_openapi::api::core::v1::PodTemplateSpec>) -> Vec<String> {
    spec.and_then(|t| t.spec.as_ref())
        .map(|s| {
            s.containers
                .iter()
                .filter_map(|c| c.image.clone())
                .collect()
        })
        .unwrap_or_default()
}

/// The ConfigMaps, Secrets and claims a pod template refers to, and its labels:
/// volumes (projected ones too), env and envFrom of every container, and image
/// pull Secrets (optional: public images pull without them). CSI volume
/// Secrets and generic ephemeral volume claims are left out.
pub fn pod_refs(t: Option<&k8s_openapi::api::core::v1::PodTemplateSpec>) -> PodRefs {
    let Some(t) = t else {
        return PodRefs::default();
    };
    let mut r = spec_refs(t.spec.as_ref());
    r.labels = t
        .metadata
        .as_ref()
        .and_then(|m| m.labels.as_ref())
        .map(|l| l.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default();
    r
}

/// The service account volume Kubernetes adds to pods: since 1.22 a projected
/// token with the namespace's `kube-root-ca.crt`, before that a Secret volume
/// named after its `<account>-token-<suffix>` Secret (which newer clusters
/// clean up). Noise in every pod's graph, and the old Secret may be gone.
fn is_service_account_volume(v: &k8s_openapi::api::core::v1::Volume) -> bool {
    let projected_token = v.projected.as_ref().is_some_and(|p| {
        p.sources
            .iter()
            .flatten()
            .any(|s| s.service_account_token.is_some())
    });
    let legacy_token = v.secret.as_ref().is_some_and(|s| {
        s.secret_name.as_deref() == Some(v.name.as_str())
            && v.name
                .rsplit_once("-token-")
                .is_some_and(|(account, suffix)| {
                    !account.is_empty()
                        && suffix.len() == 5
                        && suffix
                            .bytes()
                            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
                })
    });
    projected_token || legacy_token
}

/// What a pod spec refers to (see [`pod_refs`]; no labels).
fn spec_refs(spec: Option<&k8s_openapi::api::core::v1::PodSpec>) -> PodRefs {
    let mut r = PodRefs::default();
    let Some(spec) = spec else {
        return r;
    };
    let opt = |o: Option<bool>| o.unwrap_or(false);
    for s in spec.image_pull_secrets.iter().flatten() {
        r.add_secret(&s.name, true);
    }
    for v in spec.volumes.iter().flatten() {
        if is_service_account_volume(v) {
            continue;
        }
        if let Some(c) = &v.config_map {
            r.add_config_map(&c.name, opt(c.optional));
        }
        if let Some(s) = &v.secret
            && let Some(name) = &s.secret_name
        {
            r.add_secret(name, opt(s.optional));
        }
        if let Some(c) = &v.persistent_volume_claim {
            r.add_claim(&c.claim_name);
        }
        for p in v.projected.iter().flat_map(|p| p.sources.iter().flatten()) {
            if let Some(c) = &p.config_map {
                r.add_config_map(&c.name, opt(c.optional));
            }
            if let Some(s) = &p.secret {
                r.add_secret(&s.name, opt(s.optional));
            }
        }
    }
    for c in spec
        .init_containers
        .iter()
        .flatten()
        .chain(&spec.containers)
    {
        for e in c.env_from.iter().flatten() {
            if let Some(c) = &e.config_map_ref {
                r.add_config_map(&c.name, opt(c.optional));
            }
            if let Some(s) = &e.secret_ref {
                r.add_secret(&s.name, opt(s.optional));
            }
        }
        for e in c.env.iter().flatten() {
            let Some(from) = &e.value_from else { continue };
            if let Some(c) = &from.config_map_key_ref {
                r.add_config_map(&c.name, opt(c.optional));
            }
            if let Some(s) = &from.secret_key_ref {
                r.add_secret(&s.name, opt(s.optional));
            }
        }
    }
    r
}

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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn cid() -> ClusterId {
        ClusterId::new("kind-test")
    }

    #[test]
    fn running_debug_containers_can_be_attached_to_again() {
        let p: Pod = serde_json::from_value(json!({
            "metadata": {"name": "web", "namespace": "n"},
            "spec": {
                "containers": [{"name": "app"}],
                "ephemeralContainers": [
                    {"name": "debugger-a", "stdin": true, "tty": true},
                    {"name": "debugger-b", "stdin": true, "tty": true},
                    {"name": "debugger-c", "stdin": true, "tty": true},
                    {"name": "no-terminal", "stdin": true}
                ]
            },
            "status": {"ephemeralContainerStatuses": [
                {"name": "debugger-a", "ready": false, "restartCount": 0, "image": "", "imageID": "",
                 "state": {"running": {}}},
                {"name": "debugger-b", "ready": false, "restartCount": 0, "image": "", "imageID": "",
                 "state": {"terminated": {"exitCode": 0}}},
                {"name": "no-terminal", "ready": false, "restartCount": 0, "image": "", "imageID": "",
                 "state": {"running": {}}}
            ]}
        }))
        .unwrap();
        let ObjectData::Pod(info) = pod(&cid(), &p).data else {
            panic!("a pod");
        };
        assert_eq!(info.attachable, ["debugger-a"]);
    }

    #[test]
    fn only_tcp_ports_can_be_forwarded() {
        let c: Container = serde_json::from_value(json!({
            "name": "app",
            "ports": [
                {"containerPort": 8080, "name": "http"},
                {"containerPort": 53, "protocol": "UDP", "name": "dns"},
                {"containerPort": 9090, "protocol": "TCP", "name": ""},
                {"containerPort": 0}
            ]
        }))
        .unwrap();
        assert_eq!(
            container_ports(&c),
            [
                ContainerPort {
                    port: 8080,
                    name: Some("http".into())
                },
                ContainerPort {
                    port: 9090,
                    name: None
                },
            ]
        );
    }

    #[test]
    fn crashloop_pod() {
        let p: Pod = serde_json::from_value(json!({
            "metadata": {"name": "api-1", "namespace": "payments", "uid": "u1",
                "creationTimestamp": "2026-11-26T10:00:00Z",
                "ownerReferences": [{"apiVersion": "apps/v1", "kind": "ReplicaSet", "name": "api-7d9f", "uid": "rs1", "controller": true}]},
            "spec": {"nodeName": "node-1", "containers": [
                {"name": "api", "image": "api:2.14", "resources": {"requests": {"cpu": "250m", "memory": "256Mi"}, "limits": {"cpu": "500m", "memory": "512Mi"}}},
                {"name": "proxy", "image": "envoy", "resources": {"limits": {"memory": "128Mi"}}}
            ]},
            "status": {"phase": "Running", "podIP": "10.0.3.181", "qosClass": "Burstable", "containerStatuses": [
                {"name": "api", "ready": false, "restartCount": 14, "image": "api:2.14", "imageID": "",
                 "state": {"waiting": {"reason": "CrashLoopBackOff", "message": "back-off"}},
                 "lastState": {"terminated": {"exitCode": 1, "reason": "Error"}}},
                {"name": "proxy", "ready": true, "restartCount": 0, "image": "envoy", "imageID": "",
                 "state": {"running": {"startedAt": "2026-11-26T10:00:05Z"}}}
            ]}
        }))
        .unwrap();
        let o = pod(&cid(), &p);
        let pi = o.pod().unwrap();
        assert_eq!(&*pi.status, "CrashLoopBackOff");
        assert_eq!((pi.ready, pi.total, pi.restarts), (1, 2, 14));
        assert_eq!(pi.requests.cpu_milli, Some(250));
        // proxy has only a memory limit -> request defaults to it
        assert_eq!(pi.requests.mem_bytes, Some((256 + 128) * 1024 * 1024));
        // cpu limit not set on proxy -> pod cpu limit unknown
        assert_eq!(pi.limits.cpu_milli, None);
        assert_eq!(pi.limits.mem_bytes, Some((512 + 128) * 1024 * 1024));
        assert_eq!(pi.containers[0].last_terminated, Some((1, "Error".into())));
        assert_eq!(o.controller().unwrap().name, "api-7d9f");
        assert_eq!(o.created, Some(1_795_687_200));
        assert_eq!(o.status_class(), orrery_core::object::StatusClass::Problem);
    }

    #[test]
    fn completed_and_oom() {
        let p: Pod = serde_json::from_value(json!({
            "metadata": {"name": "job-1", "namespace": "jobs"},
            "spec": {"containers": [{"name": "c"}]},
            "status": {"phase": "Succeeded", "containerStatuses": [{"name": "c", "ready": false, "restartCount": 0, "image": "", "imageID": "",
                "state": {"terminated": {"exitCode": 0, "reason": "Completed"}}}]}
        }))
        .unwrap();
        assert_eq!(&*pod(&cid(), &p).pod().unwrap().status, "Completed");

        let p: Pod = serde_json::from_value(json!({
            "metadata": {"name": "oom", "namespace": "x"},
            "spec": {"containers": [{"name": "c"}]},
            "status": {"phase": "Running", "containerStatuses": [{"name": "c", "ready": false, "restartCount": 3, "image": "", "imageID": "",
                "state": {"terminated": {"exitCode": 137, "reason": "OOMKilled"}}}]}
        }))
        .unwrap();
        let o = pod(&cid(), &p);
        assert_eq!(&*o.pod().unwrap().status, "OOMKilled");
        assert!(o.pod().unwrap().oom_killed);
    }

    #[test]
    fn native_sidecar_pod_is_running() {
        let mk = |sidecar_started: bool| -> Pod {
            serde_json::from_value(json!({
                "metadata": {"name": "app", "namespace": "x"},
                "spec": {
                    "initContainers": [{"name": "proxy", "restartPolicy": "Always"}],
                    "containers": [{"name": "app"}]
                },
                "status": {"phase": if sidecar_started { "Running" } else { "Pending" },
                    "initContainerStatuses": [{"name": "proxy", "ready": sidecar_started,
                        "started": sidecar_started, "restartCount": 0, "image": "", "imageID": "",
                        "state": {"running": {"startedAt": "2026-11-26T10:00:05Z"}}}],
                    "containerStatuses": [{"name": "app", "ready": sidecar_started, "restartCount": 0,
                        "image": "", "imageID": "",
                        "state": if sidecar_started {
                            json!({"running": {"startedAt": "2026-11-26T10:00:06Z"}})
                        } else {
                            json!({"waiting": {"reason": "PodInitializing"}})
                        }}]}
            }))
            .unwrap()
        };
        assert_eq!(&*pod(&cid(), &mk(true)).pod().unwrap().status, "Running");
        assert_eq!(&*pod(&cid(), &mk(false)).pod().unwrap().status, "Init:0/1");
    }

    #[test]
    fn service_selector() {
        let s: Service = serde_json::from_value(json!({
            "metadata": {"name": "web", "namespace": "default"},
            "spec": {"selector": {"tier": "front", "app": "web"}, "ports": [{"port": 80}]}
        }))
        .unwrap();
        let ObjectData::Service(info) = service(&cid(), &s).data else {
            panic!("not a service");
        };
        assert_eq!(
            info.selector,
            [
                ("app".into(), "web".into()),
                ("tier".into(), "front".into())
            ]
        );
        let s: Service = serde_json::from_value(json!({
            "metadata": {"name": "ext", "namespace": "default"},
            "spec": {"type": "ExternalName", "externalName": "example.com"}
        }))
        .unwrap();
        let ObjectData::Service(info) = service(&cid(), &s).data else {
            panic!("not a service");
        };
        assert!(info.selector.is_empty());
    }

    #[test]
    fn paused_deployments_and_on_delete_updates_are_recorded() {
        let tpl = json!({"spec": {"containers": [{"name": "w", "image": "nginx"}]}});
        let d = |extra: serde_json::Value| -> Deployment {
            let mut spec = json!({"selector": {}, "template": tpl});
            spec.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            serde_json::from_value(json!({"metadata": {"name": "web"}, "spec": spec})).unwrap()
        };
        assert!(
            deployment(&cid(), &d(json!({"paused": true})))
                .workload()
                .unwrap()
                .paused
        );
        assert!(!deployment(&cid(), &d(json!({}))).workload().unwrap().paused);

        let ds = |strategy: &str| -> DaemonSet {
            serde_json::from_value(json!({
                "metadata": {"name": "agent"},
                "spec": {"selector": {}, "template": tpl, "updateStrategy": {"type": strategy}}
            }))
            .unwrap()
        };
        assert!(
            daemonset(&cid(), &ds("OnDelete"))
                .workload()
                .unwrap()
                .on_delete
        );
        assert!(
            !daemonset(&cid(), &ds("RollingUpdate"))
                .workload()
                .unwrap()
                .on_delete
        );

        let sts = |strategy: Option<&str>| -> StatefulSet {
            let mut spec = json!({"selector": {}, "serviceName": "db", "template": tpl});
            if let Some(t) = strategy {
                spec["updateStrategy"] = json!({"type": t});
            }
            serde_json::from_value(json!({"metadata": {"name": "db"}, "spec": spec})).unwrap()
        };
        assert!(
            statefulset(&cid(), &sts(Some("OnDelete")))
                .workload()
                .unwrap()
                .on_delete
        );
        assert!(
            !statefulset(&cid(), &sts(None))
                .workload()
                .unwrap()
                .on_delete
        );
    }

    #[test]
    fn deployment_and_node() {
        let d: Deployment = serde_json::from_value(json!({
            "metadata": {"name": "web", "namespace": "default"},
            "spec": {"replicas": 3, "selector": {}, "template": {"spec": {"containers": [{"name": "w", "image": "nginx"}]}}},
            "status": {"replicas": 3, "readyReplicas": 2, "updatedReplicas": 3, "availableReplicas": 2}
        }))
        .unwrap();
        let o = deployment(&cid(), &d);
        assert_eq!(o.status_text(), "Degraded");
        let w = o.workload().unwrap();
        assert_eq!((w.desired, w.ready, w.images.len()), (3, 2, 1));

        let n: Node = serde_json::from_value(json!({
            "metadata": {"name": "n1", "labels": {"node-role.kubernetes.io/control-plane": ""}},
            "status": {"conditions": [{"type": "Ready", "status": "False", "reason": "KubeletNotReady", "message": "kubelet stopped posting node status"}],
                "allocatable": {"cpu": "4", "memory": "8Gi"},
                "addresses": [{"type": "InternalIP", "address": "172.18.0.2"}]}
        }))
        .unwrap();
        let o = node(&cid(), &n);
        let ni = o.node().unwrap();
        assert!(!ni.ready);
        assert_eq!(ni.roles, vec!["control-plane"]);
        assert_eq!(ni.allocatable.cpu_milli, Some(4000));
        assert_eq!(ni.internal_ip.as_deref(), Some("172.18.0.2"));
        assert_eq!(
            ni.not_ready_reason.as_deref(),
            Some("kubelet stopped posting node status")
        );
    }

    #[test]
    fn oci_helm_repositories_are_static_sources() {
        let repo = |kind: Kind, ty: Option<&str>| {
            let mut spec = json!({"url": "oci://ghcr.io/x", "interval": "5m"});
            if let Some(t) = ty {
                spec["type"] = json!(t);
            }
            let o: DynamicObject = serde_json::from_value(json!({
                "apiVersion": "source.toolkit.fluxcd.io/v1", "kind": "HelmRepository",
                "metadata": {"name": "charts", "namespace": "flux-system"},
                "spec": spec
            }))
            .unwrap();
            let x = flux(&cid(), kind, &o);
            matches!(&x.data, ObjectData::Flux(f) if f.static_source)
        };
        assert!(repo(Kind::HelmRepository, Some("oci")));
        assert!(!repo(Kind::HelmRepository, Some("default")));
        assert!(!repo(Kind::HelmRepository, None));
        // `type` means something else on other kinds.
        assert!(!repo(Kind::OciRepository, Some("oci")));
    }

    #[test]
    fn flux_ready_condition() {
        let o: DynamicObject = serde_json::from_value(json!({
            "apiVersion": "helm.toolkit.fluxcd.io/v2", "kind": "HelmRelease",
            "metadata": {"name": "ledger-db", "namespace": "data"},
            "status": {"conditions": [{"type": "Ready", "status": "False", "reason": "InstallFailed", "message": "boom"}]}
        }))
        .unwrap();
        let x = flux(&cid(), Kind::HelmRelease, &o);
        assert_eq!(x.status_text(), "InstallFailed");
        assert_eq!(x.status_class(), orrery_core::object::StatusClass::Problem);
    }

    #[test]
    fn flux_details() {
        let o: DynamicObject = serde_json::from_value(json!({
            "apiVersion": "kustomize.toolkit.fluxcd.io/v1", "kind": "Kustomization",
            "metadata": {"name": "apps", "namespace": "flux-system"},
            "spec": {"interval": "10m", "path": "./apps/prod", "prune": true,
                     "sourceRef": {"kind": "GitRepository", "name": "fleet"},
                     "dependsOn": [{"name": "infra"}]},
            "status": {"lastAppliedRevision": "main@sha1:abc", "lastAttemptedRevision": "main@sha1:def",
                       "inventory": {"entries": [{"id": "payments_web_apps_Deployment", "v": "v1"}, {"id": "_viewer_rbac.authorization.k8s.io_ClusterRole", "v": "v1"}, {"id": "bogus"}]},
                       "conditions": [{"type": "Ready", "status": "True", "reason": "ReconciliationSucceeded",
                                       "lastTransitionTime": "2026-01-01T00:00:00Z"}]}
        }))
        .unwrap();
        let x = flux(&cid(), Kind::Kustomization, &o);
        let ObjectData::Flux(f) = &x.data else {
            panic!()
        };
        assert_eq!(
            f.source,
            Some(FluxRef {
                kind: "GitRepository".into(),
                namespace: None,
                name: "fleet".into()
            })
        );
        assert_eq!(f.depends_on[0].kind, "Kustomization");
        assert_eq!(f.path.as_deref(), Some("./apps/prod"));
        let inv = f.inventory.as_ref().unwrap();
        assert_eq!(inv.len(), 2);
        assert_eq!(inv[0].orrery_kind(), Some(Kind::Deployment));
        assert_eq!(inv[1].namespace, None);
        assert_eq!(inv[1].orrery_kind(), Some(Kind::ClusterRole));
        assert_eq!(f.attempted_revision.as_deref(), Some("main@sha1:def"));
        assert_eq!(f.conditions[0].since, Some(1_767_225_600));

        let g: DynamicObject = serde_json::from_value(json!({
            "apiVersion": "source.toolkit.fluxcd.io/v1", "kind": "GitRepository",
            "metadata": {"name": "fleet", "namespace": "flux-system"},
            "spec": {"url": "https://example.com/fleet.git", "ref": {"branch": "main"}},
            "status": {"artifact": {"revision": "main@sha1:abc"}}
        }))
        .unwrap();
        let x = flux(&cid(), Kind::GitRepository, &g);
        let ObjectData::Flux(f) = &x.data else {
            panic!()
        };
        assert_eq!(f.reference.as_deref(), Some("branch: main"));
        assert_eq!(f.revision.as_deref(), Some("main@sha1:abc"));
    }

    #[test]
    fn pod_template_references() {
        let d: StatefulSet = serde_json::from_value(json!({
            "metadata": {"name": "db", "namespace": "default"},
            "spec": {
                "selector": {"matchLabels": {"app": "db"}},
                "serviceName": "db",
                "volumeClaimTemplates": [{"metadata": {"name": "data"}}],
                "template": {
                    "metadata": {"labels": {"app": "db"}},
                    "spec": {
                        "imagePullSecrets": [{"name": "regcred"}],
                        "volumes": [
                            {"name": "a", "configMap": {"name": "conf"}},
                            {"name": "b", "secret": {"secretName": "tls", "optional": true}},
                            {"name": "c", "persistentVolumeClaim": {"claimName": "shared"}},
                            {"name": "d", "projected": {"sources": [{"configMap": {"name": "extra", "optional": true}}]}}
                        ],
                        "initContainers": [{"name": "init", "envFrom": [{"secretRef": {"name": "creds"}}]}],
                        "containers": [{
                            "name": "db",
                            "env": [
                                {"name": "X", "valueFrom": {"secretKeyRef": {"name": "tls", "key": "k"}}},
                                {"name": "Y", "valueFrom": {"configMapKeyRef": {"name": "conf", "key": "k", "optional": true}}}
                            ]
                        }]
                    }
                }
            }
        }))
        .unwrap();
        let ObjectData::Workload(w) = statefulset(&cid(), &d).data else {
            panic!("not a workload");
        };
        let r = w.refs;
        let refs = |v: &[orrery_core::object::Ref]| {
            v.iter()
                .map(|r| (r.name.clone(), r.optional))
                .collect::<Vec<_>>()
        };
        // Required once is required: `conf` and `tls` are used both ways.
        assert_eq!(
            refs(&r.config_maps),
            [("conf".into(), false), ("extra".into(), true)]
        );
        assert_eq!(
            refs(&r.secrets),
            [
                ("regcred".into(), true),
                ("tls".into(), false),
                ("creds".into(), false)
            ]
        );
        assert_eq!(r.claims, ["shared"]);
        assert_eq!(r.claim_templates, ["data"]);
        assert_eq!(r.labels, [("app".into(), "db".into())]);

        // A pod's own spec is read the same way.
        let mut p: Pod = serde_json::from_value(json!({
            "metadata": {"name": "db-0", "namespace": "default", "labels": {"app": "db"}},
            "spec": d.spec.unwrap().template.spec
        }))
        .unwrap();
        // Without the service account volume Kubernetes injects.
        for injected in [
            json!({
                "name": "kube-api-access-x7k2p",
                "projected": {"sources": [
                    {"serviceAccountToken": {"path": "token"}},
                    {"configMap": {"name": "kube-root-ca.crt"}}
                ]}
            }),
            // Before Kubernetes 1.22.
            json!({"name": "default-token-x7k2p", "secret": {"secretName": "default-token-x7k2p"}}),
        ] {
            let v = serde_json::from_value(injected).unwrap();
            p.spec.as_mut().unwrap().volumes.as_mut().unwrap().push(v);
        }
        let ObjectData::Pod(info) = pod(&cid(), &p).data else {
            panic!("not a pod");
        };
        assert_eq!(refs(&info.refs.config_maps), refs(&r.config_maps));
        assert_eq!(refs(&info.refs.secrets), refs(&r.secrets));
        assert_eq!(info.refs.claims, ["shared"]);
        assert!(info.refs.labels.is_empty());
    }

    #[test]
    fn ingress_backends_are_listed_once() {
        let i: Ingress = serde_json::from_value(json!({
            "metadata": {"name": "web", "namespace": "default"},
            "spec": {
                "defaultBackend": {"service": {"name": "fallback", "port": {"number": 80}}},
                "rules": [
                    {"host": "a.example", "http": {"paths": [
                        {"path": "/", "pathType": "Prefix", "backend": {"service": {"name": "web", "port": {"number": 80}}}},
                        {"path": "/api", "pathType": "Prefix", "backend": {"service": {"name": "api", "port": {"number": 80}}}}
                    ]}},
                    {"host": "b.example", "http": {"paths": [
                        {"path": "/", "pathType": "Prefix", "backend": {"service": {"name": "web", "port": {"number": 80}}}}
                    ]}}
                ]
            }
        }))
        .unwrap();
        let ObjectData::Ingress(info) = ingress(&cid(), &i).data else {
            panic!("not an ingress");
        };
        assert_eq!(info.backends, ["fallback", "web", "api"]);
    }

    #[test]
    fn repeating_events_prefer_series_last_observed_time() {
        let e: Event = serde_json::from_value(json!({
            "metadata": {"name": "ev-1", "namespace": "default"},
            "involvedObject": {"kind": "Pod", "name": "web", "namespace": "default"},
            "type": "Warning",
            "reason": "BackOff",
            "eventTime": "2025-01-01T00:00:00.000000Z",
            "series": {
                "count": 12,
                "lastObservedTime": "2025-01-01T02:00:00.000000Z"
            }
        }))
        .unwrap();
        let ObjectData::Event(info) = event(&cid(), &e).data else {
            panic!("not an event");
        };
        assert_eq!(info.count, 12);
        assert_eq!(
            info.last_seen,
            orrery_core::time::parse_rfc3339("2025-01-01T02:00:00Z")
        );
    }
}
