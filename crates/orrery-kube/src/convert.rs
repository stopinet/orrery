//! Converts Kubernetes API objects into compact `orrery_core::Object` summaries.

use std::collections::BTreeMap;
use std::sync::Arc;

use k8s_openapi::api::core::v1::{Container, ContainerStatus, Pod, ResourceRequirements};
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{ObjectMeta, Time};
use orrery_core::object::{
    ContainerInfo, ContainerPort, ContainerRole, ContainerState, OwnerRef, PodInfo, PodPhase,
    PodRefs, Resources,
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

pub(super) fn q_cpu(m: Option<&BTreeMap<String, Quantity>>) -> Option<u64> {
    m.and_then(|m| m.get("cpu"))
        .and_then(|q| parse_cpu_milli(&q.0))
}

pub(super) fn q_mem(m: Option<&BTreeMap<String, Quantity>>) -> Option<u64> {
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
    let role = if !init {
        ContainerRole::App
    } else if c.restart_policy.as_deref() == Some("Always") {
        ContainerRole::Sidecar
    } else {
        ContainerRole::Init
    };
    ContainerInfo {
        name: c.name.clone(),
        image: c.image.clone().unwrap_or_default(),
        role,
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
            if is_sidecar(&cs.name)
                && cs.started == Some(true)
                && st.and_then(|s| s.running.as_ref()).is_some()
            {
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
    // App containers and native sidecars (`restartPolicy: Always` init
    // containers) run for the lifetime of the pod and count toward readiness,
    // restarts, and steady-state resource totals.
    let serving: Vec<&ContainerInfo> = containers.iter().filter(|c| c.serves()).collect();
    let ready = serving.iter().filter(|c| c.ready).count() as u16;
    let total = serving.len() as u16;
    let restarts = serving.iter().map(|c| c.restarts).sum();
    let requests = Resources::sum_partial(serving.iter().map(|c| &c.requests));
    let limits = Resources::sum(serving.iter().map(|c| &c.limits));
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

pub(super) fn images(spec: Option<&k8s_openapi::api::core::v1::PodTemplateSpec>) -> Vec<String> {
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

mod resources;
#[cfg(test)]
mod tests;

pub use resources::{
    cronjob, daemonset, deployment, event, flux, ingress, job, meta_only, namespace, node,
    replicaset, service, statefulset,
};
