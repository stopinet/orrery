use super::*;
use k8s_openapi::api::apps::v1::{DaemonSet, Deployment, StatefulSet};
use k8s_openapi::api::core::v1::{Event, Node, Service};
use k8s_openapi::api::networking::v1::Ingress;
use kube::core::DynamicObject;
use orrery_core::object::FluxRef;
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
fn native_sidecar_pod_is_running_and_counted_in_stats() {
    let mk = |sidecar_started: bool| -> Pod {
        serde_json::from_value(json!({
            "metadata": {"name": "app", "namespace": "x"},
            "spec": {
                "initContainers": [
                    {
                        "name": "migrate",
                        "resources": {
                            "requests": {"cpu": "500m", "memory": "512Mi"},
                            "limits": {"cpu": "1", "memory": "1Gi"}
                        }
                    },
                    {
                        "name": "proxy",
                        "restartPolicy": "Always",
                        "resources": {
                            "requests": {"cpu": "100m", "memory": "128Mi"},
                            "limits": {"cpu": "200m", "memory": "256Mi"}
                        }
                    }
                ],
                "containers": [{
                    "name": "app",
                    "resources": {
                        "requests": {"cpu": "250m", "memory": "256Mi"},
                        "limits": {"cpu": "500m", "memory": "512Mi"}
                    }
                }]
            },
            "status": {"phase": if sidecar_started { "Running" } else { "Pending" },
                "initContainerStatuses": [
                    {"name": "migrate", "ready": false, "restartCount": 1, "image": "", "imageID": "",
                     "state": {"terminated": {"exitCode": 0, "reason": "Completed"}}},
                    {"name": "proxy", "ready": sidecar_started,
                     "started": sidecar_started, "restartCount": 2, "image": "", "imageID": "",
                     "state": {"running": {"startedAt": "2026-11-26T10:00:05Z"}}}
                ],
                "containerStatuses": [{"name": "app", "ready": sidecar_started, "restartCount": 1,
                    "image": "", "imageID": "",
                    "state": if sidecar_started {
                        json!({"running": {"startedAt": "2026-11-26T10:00:06Z"}})
                    } else {
                        json!({"waiting": {"reason": "PodInitializing"}})
                    }}]}
        }))
        .unwrap()
    };
    let running = pod(&cid(), &mk(true));
    let pi = running.pod().unwrap();
    assert_eq!(&*pi.status, "Running");
    // Native sidecar counts alongside app container; finished init container does not.
    assert_eq!((pi.ready, pi.total, pi.restarts), (2, 2, 3));
    assert_eq!(pi.requests.cpu_milli, Some(350));
    assert_eq!(pi.requests.mem_bytes, Some((128 + 256) * 1024 * 1024));
    assert_eq!(pi.limits.cpu_milli, Some(700));
    assert_eq!(pi.limits.mem_bytes, Some((256 + 512) * 1024 * 1024));
    assert_eq!(pi.containers[0].role, ContainerRole::Init);
    assert_eq!(pi.containers[1].role, ContainerRole::Sidecar);
    assert_eq!(pi.containers[2].role, ContainerRole::App);

    let pending = pod(&cid(), &mk(false));
    let ppi = pending.pod().unwrap();
    assert_eq!(&*ppi.status, "Init:1/2");
    assert_eq!((ppi.ready, ppi.total), (0, 2));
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
