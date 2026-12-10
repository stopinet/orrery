use super::*;
use crate::ClusterId;
use crate::object::{FluxInfo, OwnerRef};

fn obj(kind: Kind, data: ObjectData) -> Object {
    Object {
        key: ObjectKey::new(ClusterId::new("dev"), kind, Some("apps"), "web"),
        uid: "u-1".into(),
        resource_version: "1".into(),
        created: None,
        labels: vec![],
        owners: vec![],
        data,
    }
}

fn flux(suspended: bool) -> ObjectData {
    ObjectData::Flux(FluxInfo {
        suspended,
        ..Default::default()
    })
}

#[test]
fn flux_objects_offer_reconcile_and_suspend_or_resume() {
    for kind in Kind::FLUX {
        assert_eq!(
            available(&obj(kind, flux(false))),
            [Action::Reconcile, Action::Suspend],
            "{kind:?}"
        );
        assert_eq!(
            available(&obj(kind, flux(true))),
            [Action::Resume],
            "{kind:?}"
        );
    }
}

#[test]
fn workloads_restart_and_pods_delete_unless_already_deleting() {
    assert_eq!(
        available(&obj(Kind::Deployment, ObjectData::Meta)),
        [Action::Scale, Action::Restart, Action::Pause]
    );
    assert_eq!(
        available(&obj(Kind::StatefulSet, ObjectData::Meta)),
        [Action::Scale, Action::Restart]
    );
    assert_eq!(
        available(&obj(Kind::DaemonSet, ObjectData::Meta)),
        [Action::Restart]
    );
    let pod = |deleting| {
        let mut p = crate::object::testutil::pod("dev", "apps", "web", "Running");
        if let ObjectData::Pod(info) = &mut p.data {
            info.deleting = deleting;
        }
        p
    };
    assert_eq!(available(&pod(false)), [Action::DeletePod]);
    assert!(available(&pod(true)).is_empty());
    for kind in [Kind::ReplicaSet, Kind::Job, Kind::Service, Kind::Secret] {
        assert!(
            available(&obj(kind, ObjectData::Meta)).is_empty(),
            "{kind:?}"
        );
    }
}

#[test]
fn patches_carry_the_uid_guard_and_the_time() {
    let now = "2026-12-04T18:00:00Z";
    let k = obj(Kind::Kustomization, flux(false));
    assert_eq!(
        Action::Reconcile.request(&k, now, None).unwrap(),
        Request::MergePatch(json!({
            "metadata": {"uid": "u-1", "annotations": {RECONCILE_ANNOTATION: now}}
        }))
    );
    assert_eq!(
        Action::Suspend.request(&k, now, None).unwrap(),
        Request::MergePatch(json!({"metadata": {"uid": "u-1"}, "spec": {"suspend": true}}))
    );
    assert_eq!(
        Action::Resume.request(&k, now, None).unwrap(),
        Request::MergePatch(json!({
            "metadata": {"uid": "u-1", "annotations": {RECONCILE_ANNOTATION: now}},
            "spec": {"suspend": false}
        }))
    );
    let d = obj(Kind::Deployment, ObjectData::Meta);
    assert_eq!(
        Action::Restart.request(&d, now, None).unwrap(),
        Request::MergePatch(json!({
            "metadata": {"uid": "u-1"},
            "spec": {"template": {"metadata": {"annotations": {RESTART_ANNOTATION: now}}}}
        }))
    );
    assert_eq!(
        Action::DeletePod
            .request(&obj(Kind::Pod, ObjectData::Meta), now, None)
            .unwrap(),
        Request::Delete { uid: "u-1".into() }
    );
}

#[test]
fn the_shown_change_leaves_out_the_uid_guard() {
    let k = obj(Kind::Kustomization, flux(false));
    let shown = Action::Suspend
        .request(&k, "t", None)
        .unwrap()
        .describe(&k.key);
    assert!(
        !shown.contains("u-1") && !shown.contains("metadata"),
        "{shown}"
    );
    assert!(shown.contains("\"suspend\": true"), "{shown}");
    let shown = Action::Reconcile
        .request(&k, "t", None)
        .unwrap()
        .describe(&k.key);
    assert!(
        shown.contains(RECONCILE_ANNOTATION) && !shown.contains("uid"),
        "{shown}"
    );
    let p = obj(Kind::Pod, ObjectData::Meta);
    assert_eq!(
        Action::DeletePod
            .request(&p, "t", None)
            .unwrap()
            .describe(&p.key),
        "DELETE Pod web"
    );
}

#[test]
fn dialog_titles_name_the_kind_once() {
    let d = obj(Kind::Deployment, ObjectData::Meta);
    assert_eq!(Action::Restart.title(&d, None), "Restart Deployment web?");
    let k = obj(Kind::Kustomization, flux(false));
    assert_eq!(
        Action::Suspend.title(&k, None),
        "Suspend Kustomization web?"
    );
    let p = obj(Kind::Pod, ObjectData::Meta);
    assert_eq!(Action::DeletePod.title(&p, None), "Delete pod web?");
}

#[test]
fn restart_is_blocked_where_it_would_replace_no_pods() {
    let w = |paused, on_delete| {
        obj(
            Kind::Deployment,
            ObjectData::Workload(crate::object::WorkloadInfo {
                paused,
                on_delete,
                ..Default::default()
            }),
        )
    };
    assert_eq!(Action::Restart.blocked(&w(false, false)), None);
    assert!(
        Action::Restart
            .blocked(&w(true, false))
            .unwrap()
            .contains("paused")
    );
    assert!(
        Action::Restart
            .blocked(&w(false, true))
            .unwrap()
            .contains("OnDelete")
    );
    // Still offered, so the button can say why it is greyed out.
    assert!(available(&w(true, false)).contains(&Action::Restart));
    assert_eq!(
        Action::Reconcile.blocked(&obj(Kind::Kustomization, flux(false))),
        None
    );
}

#[test]
fn deleting_a_pod_says_whether_anything_recreates_it() {
    let mut p = obj(Kind::Pod, ObjectData::Meta);
    assert!(
        Action::DeletePod
            .explain(&p, None, None)
            .contains("gone for good")
    );
    p.owners.push(OwnerRef {
        group: "apps".into(),
        kind: "ReplicaSet".into(),
        name: "web-1".into(),
        uid: "r".into(),
        controller: true,
    });
    let owner = |desired, complete| {
        obj(
            Kind::ReplicaSet,
            ObjectData::Workload(crate::object::WorkloadInfo {
                desired,
                complete,
                ..Default::default()
            }),
        )
    };
    let explain = |p: &Object, o: Option<Object>| Action::DeletePod.explain(p, o.as_ref(), None);
    assert!(explain(&p, Some(owner(3, false))).ends_with("ReplicaSet web-1 creates a new one."));
    assert!(explain(&p, Some(owner(0, false))).contains("scaled to zero"));
    assert!(explain(&p, None).contains("if it still wants one"));
    for kind in ["StatefulSet", "DaemonSet"] {
        p.owners[0].kind = kind.into();
        assert!(explain(&p, Some(owner(1, false))).ends_with("creates a new one."));
    }
    p.owners[0].kind = "Job".into();
    assert!(explain(&p, Some(owner(1, true))).contains("has finished"));
    assert!(explain(&p, Some(owner(1, false))).contains("still running and creates"));
    assert!(explain(&p, None).contains("a finished Job does not"));
    p.owners[0].kind = "Workflow".into();
    assert!(explain(&p, None).contains("up to its Workflow web-1"));
}

#[test]
fn a_pods_owner_is_looked_up_only_for_kinds_whose_state_matters() {
    let mut p = obj(Kind::Pod, ObjectData::Meta);
    assert_eq!(Action::DeletePod.owner_key(&p), None);
    let owner = |group: &str, kind: &str| OwnerRef {
        group: group.into(),
        kind: kind.into(),
        name: "o".into(),
        uid: "r".into(),
        controller: true,
    };
    p.owners = vec![owner("apps", "ReplicaSet")];
    let key = Action::DeletePod.owner_key(&p).unwrap();
    assert_eq!(
        (key.kind, key.namespace(), &*key.name),
        (Kind::ReplicaSet, "apps", "o")
    );
    p.owners = vec![owner("batch", "Job")];
    assert_eq!(Action::DeletePod.owner_key(&p).unwrap().kind, Kind::Job);
    // A custom `Job` is not a batch Job.
    p.owners = vec![owner("example.com", "Job")];
    assert_eq!(Action::DeletePod.owner_key(&p), None);
    assert_eq!(Action::Restart.owner_key(&p), None);
}

#[test]
fn oci_helm_repositories_take_no_flux_actions() {
    let repo = obj(
        Kind::HelmRepository,
        ObjectData::Flux(FluxInfo {
            static_source: true,
            ..Default::default()
        }),
    );
    for a in [Action::Reconcile, Action::Suspend, Action::Resume] {
        assert!(a.blocked(&repo).unwrap().contains("OCI"), "{a:?}");
    }
    assert_eq!(
        Action::Reconcile.blocked(&obj(Kind::HelmRepository, flux(false))),
        None
    );
}

#[test]
fn only_production_clusters_need_unlocking_by_typing_their_name() {
    let prod = ClusterId::new("kind-orrery-prod");
    assert!(needs_unlock(&prod));
    assert!(!needs_unlock(&ClusterId::new("kind-orrery-dev")));
    assert!(unlock_matches(&prod, " kind-orrery-prod "));
    assert!(!unlock_matches(&prod, "kind-orrery-PROD"));
    assert!(!unlock_matches(&prod, "kind-orrery"));
    assert!(!unlock_matches(&prod, ""));
}

#[test]
fn palette_queries_starting_with_an_action_search_for_its_objects() {
    assert_eq!(parse_command("restart web"), Some((Action::Restart, "web")));
    assert_eq!(
        parse_command("  Reconcile  apps/podinfo "),
        Some((Action::Reconcile, "apps/podinfo"))
    );
    assert_eq!(parse_command("suspend"), Some((Action::Suspend, "")));
    assert_eq!(parse_command("resume x"), Some((Action::Resume, "x")));
    assert_eq!(
        parse_command("delete pod web-1"),
        Some((Action::DeletePod, "web-1"))
    );
    assert_eq!(
        parse_command("delete web-1"),
        Some((Action::DeletePod, "web-1"))
    );
    assert_eq!(parse_command("delete pod"), Some((Action::DeletePod, "")));
    // "podinfo" is a name, not the word "pod".
    assert_eq!(
        parse_command("delete podinfo-1"),
        Some((Action::DeletePod, "podinfo-1"))
    );
    assert_eq!(parse_command("res"), None);
    assert_eq!(parse_command("restarts"), None);
    assert_eq!(parse_command("web restart"), None);
    assert_eq!(parse_command(""), None);
}

fn workload(kind: Kind, info: crate::object::WorkloadInfo) -> Object {
    obj(kind, ObjectData::Workload(info))
}

#[test]
fn cron_jobs_suspend_and_resume_without_flux() {
    let cron = |suspend| {
        workload(
            Kind::CronJob,
            crate::object::WorkloadInfo {
                suspend,
                ..Default::default()
            },
        )
    };
    assert_eq!(available(&cron(false)), [Action::Suspend, Action::RunNow]);
    assert_eq!(available(&cron(true)), [Action::Resume, Action::RunNow]);
    // No Flux annotation on a CronJob.
    assert_eq!(
        Action::Resume.request(&cron(true), "t", None),
        Some(Request::MergePatch(
            json!({"metadata": {"uid": "u-1"}, "spec": {"suspend": false}})
        ))
    );
    assert_eq!(
        Action::Suspend.request(&cron(false), "t", None),
        Some(Request::MergePatch(
            json!({"metadata": {"uid": "u-1"}, "spec": {"suspend": true}})
        ))
    );
    assert!(
        Action::Suspend
            .explain(&cron(false), None, None)
            .contains("no new Jobs")
    );
    assert!(
        !Action::Resume
            .explain(&cron(true), None, None)
            .contains("Flux")
    );
}

#[test]
fn scale_sets_replicas_and_warns_at_zero() {
    let d = workload(
        Kind::Deployment,
        crate::object::WorkloadInfo {
            desired: 2,
            ..Default::default()
        },
    );
    assert_eq!(Action::Scale.request(&d, "t", None), None);
    assert_eq!(
        Action::Scale.request(&d, "t", Some(&Arg::Replicas(5))),
        Some(Request::MergePatch(
            json!({"metadata": {"uid": "u-1"}, "spec": {"replicas": 5}})
        ))
    );
    assert!(Action::Scale.destructive(Some(&Arg::Replicas(0))));
    assert!(!Action::Scale.destructive(Some(&Arg::Replicas(1))));
    let explain = Action::Scale.explain(&d, None, Some(&Arg::Replicas(5)));
    assert!(
        explain.contains("5 pods") && explain.contains("wants 2"),
        "{explain}"
    );
    assert!(
        Action::Scale
            .explain(&d, None, Some(&Arg::Replicas(0)))
            .contains("no pods")
    );
    // A revision is not a replica count.
    let r = Arg::Revision(RollbackTo {
        number: 1,
        template: json!({}),
    });
    assert_eq!(Action::Scale.request(&d, "t", Some(&r)), None);
}

#[test]
fn rollback_replaces_the_template_whole() {
    let mut info = crate::object::WorkloadInfo::default();
    let d = workload(Kind::Deployment, info.clone());
    let to = Arg::Revision(RollbackTo {
        number: 3,
        template: json!({"metadata": {"labels": {"app": "web"}}, "spec": {"containers": []}}),
    });
    assert_eq!(
        Action::Rollback.request(&d, "t", Some(&to)),
        Some(Request::StrategicPatch(json!({
            "metadata": {"uid": "u-1"},
            "spec": {"template": {
                "metadata": {"labels": {"app": "web"}},
                "spec": {"containers": []},
                "$patch": "replace"
            }}
        })))
    );
    assert_eq!(Action::Rollback.request(&d, "t", None), None);
    assert_eq!(
        Action::Rollback.title(&d, Some(&to)),
        "Roll back Deployment web to revision 3?"
    );
    assert!(
        Action::Rollback
            .explain(&d, None, Some(&to))
            .contains("revision 3")
    );
    // The uid guard is not shown as a change.
    let shown = Action::Rollback
        .request(&d, "t", Some(&to))
        .unwrap()
        .describe(&d.key);
    assert!(
        !shown.contains("u-1") && shown.contains("$patch"),
        "{shown}"
    );
    assert_eq!(Action::Rollback.blocked(&d), None);
    info.paused = true;
    let paused = workload(Kind::Deployment, info.clone());
    assert!(
        Action::Rollback
            .blocked(&paused)
            .unwrap()
            .contains("paused")
    );
    info.paused = false;
    info.on_delete = true;
    let on_delete = workload(Kind::StatefulSet, info);
    assert!(
        Action::Rollback
            .blocked(&on_delete)
            .unwrap()
            .contains("OnDelete")
    );
    // Offered on a revision, not as a button or palette command.
    assert!(!Action::ALL.contains(&Action::Rollback));
}

#[test]
fn each_action_is_offered_only_for_its_kinds() {
    for action in Action::ALL {
        for kind in Kind::ALL {
            let data = match kind {
                k if Kind::FLUX.contains(&k) => flux(action == Action::Resume),
                Kind::CronJob => ObjectData::Workload(crate::object::WorkloadInfo {
                    suspend: action == Action::Resume,
                    ..Default::default()
                }),
                Kind::Deployment => ObjectData::Workload(crate::object::WorkloadInfo {
                    paused: action == Action::Resume,
                    ..Default::default()
                }),
                Kind::Node => ObjectData::Node(crate::object::NodeInfo {
                    unschedulable: action == Action::Uncordon,
                    ..Default::default()
                }),
                _ => ObjectData::Meta,
            };
            let offered = available(&obj(kind, data)).contains(&action);
            assert_eq!(
                offered,
                action.kinds().contains(&kind),
                "{action:?} on {kind:?}"
            );
        }
    }
}

#[test]
fn denials_name_the_change_and_the_namespace() {
    assert_eq!(Action::DeletePod.verb(), "delete");
    assert_eq!(Action::Restart.verb(), "patch");
    assert_eq!(Action::Reconcile.verb(), "patch");
    assert_eq!(
        denial("patch", "deployments", None, Some("payments")),
        "Your account may not change deployments in payments"
    );
    assert_eq!(
        denial("delete", "pods", None, None),
        "Your account may not delete pods"
    );
    assert_eq!(
        denial("create", "pods", Some("exec"), Some("web")),
        "Your account may not open shells in pods in web"
    );
    assert_eq!(
        denial("create", "pods", Some("portforward"), None),
        "Your account may not forward ports of pods"
    );
}

#[test]
fn replica_counts_are_digits_within_the_limit() {
    assert_eq!(parse_replicas("3"), Some(3));
    assert_eq!(parse_replicas(" 0 "), Some(0));
    assert_eq!(parse_replicas("10000"), Some(MAX_REPLICAS));
    for bad in [
        "",
        "10001",
        "-1",
        "+2",
        "1.5",
        "2e3",
        "99999999999999999999",
        "٣",
    ] {
        assert_eq!(parse_replicas(bad), None, "{bad:?}");
    }
}

#[test]
fn deployments_pause_and_resume_their_rollout() {
    let d = |paused| {
        workload(
            Kind::Deployment,
            crate::object::WorkloadInfo {
                paused,
                ..Default::default()
            },
        )
    };
    assert_eq!(
        available(&d(false)),
        [Action::Scale, Action::Restart, Action::Pause]
    );
    assert_eq!(
        available(&d(true)),
        [Action::Scale, Action::Restart, Action::Resume]
    );
    assert_eq!(
        Action::Pause.request(&d(false), "t", None),
        Some(Request::MergePatch(
            json!({"metadata": {"uid": "u-1"}, "spec": {"paused": true}})
        ))
    );
    // No Flux annotation, and paused, not suspend.
    assert_eq!(
        Action::Resume.request(&d(true), "t", None),
        Some(Request::MergePatch(
            json!({"metadata": {"uid": "u-1"}, "spec": {"paused": false}})
        ))
    );
    assert_eq!(
        Action::Resume.title(&d(true), None),
        "Resume the rollout of Deployment web?"
    );
    assert!(
        Action::Resume
            .explain(&d(true), None, None)
            .contains("rolls out now")
    );
    assert!(!Action::Pause.destructive(None));
    assert_eq!(parse_command("pause web"), Some((Action::Pause, "web")));
}

#[test]
fn nodes_cordon_and_uncordon() {
    let node = |unschedulable| {
        obj(
            Kind::Node,
            ObjectData::Node(crate::object::NodeInfo {
                unschedulable,
                ..Default::default()
            }),
        )
    };
    assert_eq!(available(&node(false)), [Action::Cordon]);
    assert_eq!(available(&node(true)), [Action::Uncordon]);
    assert_eq!(
        Action::Cordon.request(&node(false), "t", None),
        Some(Request::MergePatch(
            json!({"metadata": {"uid": "u-1"}, "spec": {"unschedulable": true}})
        ))
    );
    assert_eq!(
        Action::Uncordon.request(&node(true), "t", None),
        Some(Request::MergePatch(
            json!({"metadata": {"uid": "u-1"}, "spec": {"unschedulable": false}})
        ))
    );
    assert!(
        Action::Cordon
            .explain(&node(false), None, None)
            .contains("nothing is drained")
    );
    assert_eq!(
        parse_command("uncordon worker-1"),
        Some((Action::Uncordon, "worker-1"))
    );
}

#[test]
fn run_now_creates_a_job_owned_by_the_cron_job() {
    let c = workload(Kind::CronJob, crate::object::WorkloadInfo::default());
    assert_eq!(
        Action::RunNow.request(&c, "t", None),
        Some(Request::CreateJobFrom { uid: "u-1".into() })
    );
    assert_eq!(Action::RunNow.verb(), "create");
    assert_eq!(Action::RunNow.target_kind(Kind::CronJob), Kind::Job);
    assert_eq!(
        Action::Scale.target_kind(Kind::Deployment),
        Kind::Deployment
    );
    assert_eq!(
        denial("create", "jobs", None, Some("apps")),
        "Your account may not create jobs in apps"
    );
    assert_eq!(
        denial("get", "cronjobs", None, Some("apps")),
        "Your account may not read cronjobs in apps"
    );
    let shown = Action::RunNow
        .request(&c, "t", None)
        .unwrap()
        .describe(&c.key);
    assert!(shown.starts_with("CREATE Job web-manual-"), "{shown}");
    let suspended = workload(
        Kind::CronJob,
        crate::object::WorkloadInfo {
            suspend: true,
            ..Default::default()
        },
    );
    assert!(
        Action::RunNow
            .explain(&suspended, None, None)
            .contains("stays suspended")
    );
    for q in ["run now backup", "run backup", "RUN NOW  backup "] {
        assert_eq!(parse_command(q), Some((Action::RunNow, "backup")), "{q}");
    }
    assert_eq!(parse_command("run now"), Some((Action::RunNow, "")));
    // "running" is a search, not the action.
    assert_eq!(parse_command("running"), None);

    let cron = json!({
        "metadata": {"name": "backup", "namespace": "ops", "uid": "c-1",
                     "labels": {"team": "x"}},
        "spec": {"schedule": "0 1 * * *", "jobTemplate": {
            "metadata": {"labels": {"app": "backup"}, "annotations": {"a": "b"}},
            "spec": {"backoffLimit": 2, "template": {"spec": {"containers": []}}}
        }}
    });
    let job = job_from_cron(&cron).unwrap();
    assert_eq!(
        job,
        json!({
            "apiVersion": "batch/v1",
            "kind": "Job",
            "metadata": {
                "generateName": "backup-manual-",
                "namespace": "ops",
                "labels": {"app": "backup"},
                "annotations": {"a": "b", INSTANTIATE_ANNOTATION: "manual"},
                "ownerReferences": [{
                    "apiVersion": "batch/v1", "kind": "CronJob", "name": "backup",
                    "uid": "c-1", "controller": true, "blockOwnerDeletion": true
                }]
            },
            "spec": {"backoffLimit": 2, "template": {"spec": {"containers": []}}}
        })
    );
    // Without a job template there is nothing to run.
    assert_eq!(
        job_from_cron(&json!({"metadata": {"name": "b", "uid": "u"}})),
        None
    );
}

#[test]
fn scale_enforces_max_replicas_and_denial_messages() {
    let mut dep = crate::object::testutil::pod("c", "ns", "web", "Running");
    dep.key.kind = Kind::Deployment;
    assert!(
        Action::Scale
            .request(
                &dep,
                "2026-01-01T00:00:00Z",
                Some(&Arg::Replicas(MAX_REPLICAS))
            )
            .is_some()
    );
    assert!(
        Action::Scale
            .request(
                &dep,
                "2026-01-01T00:00:00Z",
                Some(&Arg::Replicas(MAX_REPLICAS + 1))
            )
            .is_none()
    );
    assert_eq!(
        denial("patch", "pods", Some("ephemeralcontainers"), Some("web")),
        "Your account may not add debug containers to pods in web"
    );
    assert_eq!(
        denial("create", "pods", Some("attach"), Some("web")),
        "Your account may not attach to containers in pods in web"
    );
    assert_eq!(
        denial("list", "endpointslices", None, Some("web")),
        "Your account may not list endpointslices in web"
    );
}
