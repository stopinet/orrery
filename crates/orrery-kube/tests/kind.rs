//! Integration tests against the kind clusters from `scripts/dev-cluster.sh`.
//!
//! They are ignored by default; run them with
//!
//! ```sh
//! scripts/dev-cluster.sh up
//! cargo test -p orrery-kube --test kind -- --ignored --test-threads=1
//! ```
//!
//! Context names can be overridden with `ORRERY_DEV_CONTEXT` / `ORRERY_PROD_CONTEXT`.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use k8s_openapi::api::core::v1::ConfigMap;
use kube::api::{Api, DeleteParams, ObjectMeta, PostParams};
use orrery_core::{ClusterId, Kind, ObjectKey, SessionState};
use orrery_kube::{ClusterManager, LogRequest, LogSource};

fn load_kubeconfig() -> kube::config::Kubeconfig {
    let paths: Vec<std::path::PathBuf> = match std::env::var("KUBECONFIG") {
        Ok(v) if !v.trim().is_empty() => {
            let sep = if cfg!(windows) { ';' } else { ':' };
            v.split(sep)
                .filter(|p| !p.is_empty())
                .map(std::path::PathBuf::from)
                .collect()
        }
        _ => std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(|h| vec![std::path::PathBuf::from(h).join(".kube").join("config")])
            .unwrap_or_default(),
    };
    let mut merged: Option<kube::config::Kubeconfig> = None;
    for path in paths {
        if !path.exists() {
            continue;
        }
        let cfg = kube::config::Kubeconfig::read_from(&path).expect("read kubeconfig file");
        merged = Some(match merged {
            None => cfg,
            Some(m) => m.merge(cfg).expect("merge kubeconfig"),
        });
    }
    merged.expect("no kubeconfig file found")
}

fn dev() -> ClusterId {
    ClusterId::new(std::env::var("ORRERY_DEV_CONTEXT").unwrap_or_else(|_| "kind-orrery-dev".into()))
}

fn prod() -> ClusterId {
    ClusterId::new(
        std::env::var("ORRERY_PROD_CONTEXT").unwrap_or_else(|_| "kind-orrery-prod".into()),
    )
}

fn wait_for(what: &str, timeout: Duration, mut f: impl FnMut() -> bool) {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if f() {
            return;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    panic!("timed out after {timeout:?} waiting for {what}");
}

fn manager() -> Arc<ClusterManager> {
    let m = ClusterManager::start();
    for id in [dev(), prod()] {
        wait_for(&format!("{id} to be live"), Duration::from_secs(30), || {
            m.clusters()
                .iter()
                .any(|c| c.id == id && c.state.is_usable())
        });
    }
    m
}

#[test]
#[ignore]
fn sessions_become_live_with_discovery() {
    let m = manager();
    let clusters = m.clusters();
    let d = clusters.iter().find(|c| c.id == dev()).unwrap();
    let p = clusters.iter().find(|c| c.id == prod()).unwrap();
    assert_eq!(d.state, SessionState::Live);
    assert!(d.version.as_deref().unwrap_or("").starts_with('v'));
    assert!(d.flux, "Flux CRDs from the dev manifests are discovered");
    assert!(!p.flux, "the prod cluster has no Flux CRDs");
    assert!(p.production, "contexts containing 'prod' are production");
    assert!(!d.production);
    // Hub counts arrive from the health loop.
    wait_for("pod counts", Duration::from_secs(10), || {
        m.clusters()
            .iter()
            .find(|c| c.id == dev())
            .is_some_and(|c| c.pods.unwrap_or(0) > 5)
    });
}

#[test]
#[ignore]
fn combined_pod_watch_shows_problem_pods() {
    let m = manager();
    let store = m.store();
    m.watch(&[dev(), prod()], &[Kind::Pod]);
    wait_for("pod buckets to sync", Duration::from_secs(20), || {
        [dev(), prod()]
            .iter()
            .all(|c| store.status(c, Kind::Pod).is_some_and(|s| s.synced))
    });
    let pods = store.list(&[dev(), prod()], Kind::Pod);
    let in_dev = pods.iter().filter(|p| p.key.cluster == dev()).count();
    let in_prod = pods.iter().filter(|p| p.key.cluster == prod()).count();
    assert!(in_dev > 0 && in_prod > 0, "both clusters contribute rows");

    // The crash-looping pods run for a few seconds between crashes; right after
    // the clusters are created they may not have crashed yet. Wait for it.
    let crash_key = pods
        .iter()
        .find(|p| p.key.cluster == dev() && p.label("app") == Some("payment-api"))
        .expect("crash-looping payment-api pod")
        .key
        .clone();
    wait_for("payment-api to crash", Duration::from_secs(120), || {
        store
            .get(&crash_key)
            .is_some_and(|p| p.status_class() == orrery_core::object::StatusClass::Problem)
    });

    let pending = pods
        .iter()
        .find(|p| p.label("app") == Some("checkout-web"))
        .expect("pending pod");
    assert_eq!(pending.status_text(), "Pending");

    // Filtering and tabs through the core view model: a crash-looping pod in
    // each cluster (again allowing for pods that are between crashes).
    let mut q = orrery_core::view::TableQuery::new(Kind::Pod, vec![dev(), prod()]);
    q.namespace = Some("payments".into());
    q.tab = orrery_core::view::StatusTab::Problems;
    wait_for(
        "a problem pod in each cluster",
        Duration::from_secs(120),
        || {
            let view = orrery_core::view::query_store(&store, &q, orrery_core::time::now_unix());
            assert!(view.rows.iter().all(|r| r.namespace() == "payments"));
            [dev(), prod()]
                .iter()
                .all(|c| view.rows.iter().any(|r| r.key.cluster == *c))
        },
    );
}

#[test]
#[ignore]
fn watch_event_reaches_store_quickly() {
    let m = manager();
    let store = m.store();
    m.watch(&[dev()], &[Kind::ConfigMap]);
    wait_for("configmap bucket", Duration::from_secs(20), || {
        store
            .status(&dev(), Kind::ConfigMap)
            .is_some_and(|s| s.synced)
    });

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let client = rt.block_on(async {
        let kc = load_kubeconfig();
        let opts = kube::config::KubeConfigOptions {
            context: Some(dev().to_string()),
            ..Default::default()
        };
        let cfg = kube::Config::from_custom_kubeconfig(kc, &opts)
            .await
            .unwrap();
        kube::Client::try_from(cfg).unwrap()
    });
    let api: Api<ConfigMap> = Api::namespaced(client, "default");
    let mut samples = Vec::new();
    for i in 0..5 {
        let name = format!("orrery-latency-{}-{i}", std::process::id());
        let cm = ConfigMap {
            metadata: ObjectMeta {
                name: Some(name.clone()),
                ..Default::default()
            },
            ..Default::default()
        };
        let key = ObjectKey::new(dev(), Kind::ConfigMap, Some("default"), &name);
        // Measured from the start of the write request: the watch event often
        // arrives before the create response does.
        let t0 = Instant::now();
        rt.block_on(api.create(&PostParams::default(), &cm))
            .unwrap();
        wait_for("configmap in store", Duration::from_secs(5), || {
            store.get(&key).is_some()
        });
        samples.push(t0.elapsed());
        rt.block_on(api.delete(&name, &DeleteParams::default()))
            .unwrap();
        wait_for("configmap removed", Duration::from_secs(5), || {
            store.get(&key).is_none()
        });
    }
    samples.sort();
    let median = samples[samples.len() / 2];
    eprintln!("watch event -> store latency: {samples:?} (median {median:?})");
    // The UI coalesces store changes to one frame (16 ms) on top of this.
    assert!(
        median < Duration::from_millis(84),
        "median {median:?} exceeds the 100 ms budget"
    );
}

#[test]
#[ignore]
fn logs_stream_from_running_pod() {
    let m = manager();
    let store = m.store();
    m.watch(&[dev()], &[Kind::Pod]);
    wait_for("pods", Duration::from_secs(20), || {
        store.status(&dev(), Kind::Pod).is_some_and(|s| s.synced)
    });
    let web: Vec<_> = store
        .list(&[dev()], Kind::Pod)
        .into_iter()
        .filter(|p| p.label("app") == Some("web") && p.status_text() == "Running")
        .collect();
    assert!(!web.is_empty(), "web pods running");
    let session = m.open_logs(
        &dev(),
        LogRequest {
            namespace: "payments".into(),
            sources: web
                .iter()
                .map(|p| LogSource {
                    pod: p.name().to_string(),
                    container: "web".into(),
                })
                .collect(),
            follow: true,
            previous: false,
            tail_lines: 20,
        },
    );
    wait_for("log lines", Duration::from_secs(15), || {
        session.buffer.pushed() >= 10
    });
    let lines = session.buffer.range(0..10);
    assert!(
        lines.iter().all(|l| l.timestamp.is_some()),
        "timestamps are parsed"
    );
    assert!(lines.iter().any(|l| l.text.contains("/v1/charges")));
    if web.len() > 1 {
        wait_for(
            "lines from several replicas",
            Duration::from_secs(15),
            || {
                let all = session.buffer.range(0..u64::MAX);
                all.iter()
                    .map(|l| l.source)
                    .collect::<std::collections::HashSet<_>>()
                    .len()
                    > 1
            },
        );
    }
}

#[test]
#[ignore]
fn yaml_fetch_redacts_secrets() {
    let m = manager();
    let key = ObjectKey::new(dev(), Kind::Secret, Some("payments"), "payment-api-db");
    let rx = m.fetch_object(&key);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let value = rt.block_on(rx).unwrap().expect("secret fetched");
    assert_eq!(value["kind"], "Secret");
    assert_eq!(value["data"]["password"], "••••••••");
    let yaml = orrery_core::yaml::to_yaml(&value);
    assert!(!yaml.contains("not-a-real-password"));
    assert!(
        !yaml.contains("bm90LWEtcmVhbC1wYXNzd29yZA"),
        "base64 value must not leak"
    );
}

#[test]
#[ignore]
fn compare_fetch_fingerprints_secret_values() {
    let m = manager();
    let key = ObjectKey::new(dev(), Kind::Secret, Some("payments"), "payment-api-db");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let a = rt
        .block_on(m.fetch_for_compare(&key))
        .unwrap()
        .expect("secret fetched");
    let b = rt
        .block_on(m.fetch_for_compare(&key))
        .unwrap()
        .expect("secret fetched");
    let text = a.to_string();
    assert!(!text.contains("not-a-real-password"));
    assert!(
        !text.contains("bm90LWEtcmVhbC1wYXNzd29yZA"),
        "base64 value must not leak"
    );
    let c = orrery_core::compare::Comparison::new(Kind::Secret, &a, &b);
    assert!(
        c.identical(),
        "the same Secret compares equal: {:?}",
        c.secret_keys
    );
    assert!(c.diff.left.iter().all(|l| !l.contains("fingerprint")));
}

#[test]
#[ignore]
fn deployment_revisions_come_from_its_replica_sets() {
    let m = manager();
    let key = ObjectKey::new(dev(), Kind::Deployment, Some("payments"), "web");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (owner, items) = rt
        .block_on(m.fetch_revisions(&key))
        .unwrap()
        .expect("revisions fetched");
    let revs = orrery_core::rollout::revisions(&owner, &items);
    assert!(!revs.is_empty());
    assert!(revs.iter().all(|r| r.replica_set && r.number > 0));
    assert_eq!(revs.iter().filter(|r| r.current).count(), 1);
    assert!(revs[0].current, "the newest revision is current");
    assert!(revs.windows(2).all(|w| w[0].number > w[1].number));
}

#[test]
#[ignore]
fn broken_contexts_report_offline_and_auth_expired() {
    // Reuse the dev cluster's server with a bad token, plus an unroutable server.
    let kc = load_kubeconfig();
    let cluster_name = kc
        .contexts
        .iter()
        .find(|c| c.name == dev().as_str())
        .and_then(|c| c.context.as_ref())
        .map(|c| c.cluster.as_str())
        .expect("dev context");
    let server = kc
        .clusters
        .iter()
        .find(|c| c.name == cluster_name)
        .and_then(|c| c.cluster.as_ref())
        .and_then(|c| c.server.as_deref())
        .expect("dev cluster server")
        .to_string();
    let yaml = format!(
        r#"
apiVersion: v1
kind: Config
clusters:
- name: offline
  cluster: {{server: "https://10.255.255.1:6443", insecure-skip-tls-verify: true}}
- name: expired
  cluster: {{server: "{server}", insecure-skip-tls-verify: true}}
contexts:
- name: offline-ctx
  context: {{cluster: offline, user: u}}
- name: expired-ctx
  context: {{cluster: expired, user: u}}
users:
- name: u
  user: {{token: definitely-not-valid}}
"#
    );
    let m = ClusterManager::start_from_yaml(&yaml, Path::new("inline")).unwrap();
    let state = |name: &str| {
        m.clusters()
            .into_iter()
            .find(|c| c.id.as_str() == name)
            .map(|c| c.state)
    };
    wait_for("auth expired", Duration::from_secs(20), || {
        state("expired-ctx") == Some(SessionState::AuthExpired)
    });
    wait_for("offline", Duration::from_secs(30), || {
        state("offline-ctx") == Some(SessionState::Offline)
    });
    let unavailable =
        m.unavailable(&[ClusterId::new("offline-ctx"), ClusterId::new("expired-ctx")]);
    assert_eq!(unavailable.len(), 2);
}

#[test]
#[ignore]
fn generic_kinds_helm_and_custom_resources() {
    use orrery_core::generic::FieldValue;
    use orrery_core::object::StatusClass;
    let m = manager();
    let store = m.store();

    // Discovery registers the sample CRDs as custom kinds of the dev cluster only.
    // It runs after the clusters are live.
    wait_for("custom discovery", Duration::from_secs(10), || {
        m.clusters()
            .iter()
            .filter(|c| c.id == dev() || c.id == prod())
            .all(|c| c.custom_discovered)
    });
    let cert = orrery_core::custom::lookup("cert-manager.io", "Certificate")
        .expect("Certificate discovered");
    let clusters = m.clusters();
    let d = clusters.iter().find(|c| c.id == dev()).unwrap();
    let p = clusters.iter().find(|c| c.id == prod()).unwrap();
    assert_eq!(d.serves(cert), Some(true));
    assert_eq!(p.serves(cert), Some(false));
    assert_eq!(
        d.serves(Kind::HelmRelease),
        Some(true),
        "Flux kinds stay Flux kinds"
    );

    let kinds = [
        Kind::PersistentVolumeClaim,
        Kind::Role,
        Kind::ClusterRole,
        Kind::HelmChartRelease,
        Kind::EndpointSlice,
        cert,
    ];
    m.watch(&[dev()], &kinds);
    wait_for("generic buckets", Duration::from_secs(20), || {
        kinds
            .iter()
            .all(|k| store.status(&dev(), *k).is_some_and(|s| s.synced))
    });

    let pvc = store
        .get(&ObjectKey::new(
            dev(),
            Kind::PersistentVolumeClaim,
            Some("payments"),
            "ledger-archive",
        ))
        .expect("pending claim");
    assert_eq!(pvc.status_text(), "Pending");

    let role = store
        .get(&ObjectKey::new(
            dev(),
            Kind::Role,
            Some("payments"),
            "pod-reader",
        ))
        .expect("role");
    assert_eq!(role.generic().unwrap().fields[1], FieldValue::Num(2));
    assert!(store.count(&dev(), Kind::ClusterRole) > 10);

    // Helm releases come from Secret metadata; the table keeps the newest revision.
    let q = orrery_core::view::TableQuery::new(Kind::HelmChartRelease, vec![dev()]);
    let view = orrery_core::view::query_store(&store, &q, orrery_core::time::now_unix());
    let web = view
        .rows
        .iter()
        .find(|r| r.display_name() == "web")
        .expect("web release");
    assert_eq!(web.label("version"), Some("2"));
    assert_eq!(web.status_text(), "deployed");
    // The current revision's chart is decoded from its payload shortly after.
    let web_key = web.key.clone();
    wait_for("web chart", Duration::from_secs(10), || {
        store
            .get(&web_key)
            .and_then(|o| o.generic().map(|g| g.fields.clone()))
            .is_some_and(|f| f[1] == FieldValue::Mono("web-1.4.0".into()))
    });
    let web = store.get(&web_key).unwrap();
    assert_eq!(
        web.generic().unwrap().fields[2],
        FieldValue::Text("2.3.1".into())
    );
    // Superseded revisions are not fetched.
    let v1 = ObjectKey::new(
        dev(),
        Kind::HelmChartRelease,
        Some("payments"),
        "sh.helm.release.v1.web.v1",
    );
    assert_eq!(
        store.get(&v1).unwrap().generic().unwrap().fields[1],
        FieldValue::Empty
    );

    // Printer columns were read from the CRD before the watch started.
    let titles: Vec<_> = orrery_core::generic::spec(cert)
        .unwrap()
        .fields
        .iter()
        .map(|f| f.title)
        .collect();
    assert_eq!(titles, ["Ready", "Secret", "Expires"]);
    let api = store
        .get(&ObjectKey::new(
            dev(),
            cert,
            Some("payments"),
            "api-orrery-local",
        ))
        .expect("certificate");
    assert_eq!(api.status_class(), StatusClass::Problem);
    assert_eq!(
        api.generic().unwrap().fields[1],
        FieldValue::Text("api-tls".into())
    );
}

/// Prints time to first rows and to a complete initial load for 3,000 ConfigMaps
/// (created once in namespace `orrery-bulk`). Compare strategies with
/// `ORRERY_INITIAL_LIST=paged` / `=streaming`.
#[test]
#[ignore]
fn initial_load_timing() {
    let ns = "orrery-bulk";
    let existing = std::process::Command::new("kubectl")
        .args([
            "--context",
            dev().as_str(),
            "-n",
            ns,
            "get",
            "configmaps",
            "--no-headers",
        ])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).lines().count())
        .unwrap_or(0);
    if existing < 3000 {
        let mut yaml = format!("apiVersion: v1\nkind: Namespace\nmetadata: {{name: {ns}}}\n");
        for i in 0..3000 {
            yaml.push_str(&format!(
                "---\napiVersion: v1\nkind: ConfigMap\nmetadata: {{name: bulk-{i:04}, namespace: {ns}, labels: {{app: bulk, shard: s{}}}}}\ndata: {{value: \"{}\"}}\n",
                i % 20,
                "x".repeat(200)
            ));
        }
        let mut child = std::process::Command::new("kubectl")
            .args([
                "--context",
                dev().as_str(),
                "apply",
                "--server-side",
                "-f",
                "-",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("kubectl");
        use std::io::Write;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(yaml.as_bytes())
            .unwrap();
        assert!(child.wait().unwrap().success());
    }
    let m = manager();
    // Let the background probe settle so the configured strategy is used.
    std::thread::sleep(Duration::from_secs(1));
    let store = m.store();
    let t0 = Instant::now();
    m.watch(&[dev()], &[Kind::ConfigMap]);
    let mut first = None;
    wait_for("configmaps loaded", Duration::from_secs(60), || {
        if first.is_none() && store.count(&dev(), Kind::ConfigMap) > 0 {
            first = Some(t0.elapsed());
        }
        store
            .status(&dev(), Kind::ConfigMap)
            .is_some_and(|s| s.synced)
    });
    let done = t0.elapsed();
    let n = store.count(&dev(), Kind::ConfigMap);
    eprintln!(
        "strategy={} objects={n} first rows after {:?}, complete after {:?}",
        std::env::var("ORRERY_INITIAL_LIST").unwrap_or_else(|_| "auto".into()),
        first.unwrap(),
        done
    );
    assert!(n >= 3000);
    assert!(first.unwrap() <= done);
}

fn dev_client(rt: &tokio::runtime::Runtime) -> kube::Client {
    rt.block_on(async {
        let kc = load_kubeconfig();
        let opts = kube::config::KubeConfigOptions {
            context: Some(dev().to_string()),
            ..Default::default()
        };
        let cfg = kube::Config::from_custom_kubeconfig(kc, &opts)
            .await
            .unwrap();
        kube::Client::try_from(cfg).unwrap()
    })
}

#[test]
#[ignore]
fn actions_restart_delete_and_flux_with_a_uid_guard() {
    use k8s_openapi::api::apps::v1::Deployment;
    use orrery_core::actions::{Action, RECONCILE_ANNOTATION, RESTART_ANNOTATION};

    let m = manager();
    let store = m.store();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let client = dev_client(&rt);
    let act = |obj: &orrery_core::Object, a: Action| rt.block_on(m.act(obj, a, None)).unwrap();
    let fetch = |key: &ObjectKey| rt.block_on(m.fetch_object(key)).unwrap().unwrap();

    // A throwaway Deployment, running the image the sample workloads use.
    let deployments: Api<Deployment> = Api::namespaced(client.clone(), "default");
    let image = rt
        .block_on(Api::<Deployment>::namespaced(client.clone(), "payments").get("cache"))
        .unwrap()
        .spec
        .and_then(|s| s.template.spec)
        .map(|p| p.containers[0].image.clone().unwrap())
        .unwrap();
    let name = format!("orrery-actions-{}", std::process::id());
    let d: Deployment = serde_json::from_value(serde_json::json!({
        "metadata": {"name": name},
        "spec": {
            "replicas": 1,
            "selector": {"matchLabels": {"app": name}},
            "template": {
                "metadata": {"labels": {"app": name}},
                "spec": {"containers": [{
                    "name": "main", "image": image,
                    "command": ["sh", "-c", "sleep 3600"]
                }]}
            }
        }
    }))
    .unwrap();
    rt.block_on(deployments.create(&PostParams::default(), &d))
        .unwrap();
    let cleanup = || {
        let _ = rt.block_on(deployments.delete(&name, &DeleteParams::default()));
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        m.watch(
            &[dev()],
            &[Kind::Deployment, Kind::Pod, Kind::Kustomization],
        );
        let key = ObjectKey::new(dev(), Kind::Deployment, Some("default"), &name);
        wait_for("deployment in store", Duration::from_secs(20), || {
            store.get(&key).is_some()
        });
        let deploy = store.get(&key).unwrap();

        // Restart stamps the pod template.
        act(&deploy, Action::Restart).unwrap();
        let v = fetch(&key);
        let ann = &v["spec"]["template"]["metadata"]["annotations"][RESTART_ANNOTATION];
        assert!(ann.as_str().is_some_and(|t| t.ends_with('Z')), "{v}");

        // Paused after the page (and its dialog) took its copy: the manager
        // checks the store's current object and refuses.
        let snapshot = store.get(&key).unwrap();
        let pause = |paused: bool| {
            let body = serde_json::json!({"spec": {"paused": paused}});
            rt.block_on(deployments.patch(
                &name,
                &kube::api::PatchParams::default(),
                &kube::api::Patch::Merge(&body),
            ))
            .unwrap();
        };
        pause(true);
        wait_for("paused in store", Duration::from_secs(10), || {
            store.get(&key).and_then(|o| o.workload().map(|w| w.paused)) == Some(true)
        });
        let err = act(&snapshot, Action::Restart).unwrap_err();
        assert!(err.contains("paused"), "{err}");
        pause(false);
        wait_for("resumed in store", Duration::from_secs(10), || {
            store.get(&key).and_then(|o| o.workload().map(|w| w.paused)) == Some(false)
        });

        // A stale page (the object was recreated under the same name) changes nothing.
        let mut stale = (*deploy).clone();
        stale.uid = "00000000-0000-0000-0000-000000000000".into();
        let err = act(&stale, Action::Restart).unwrap_err();
        assert!(err.contains("created again"), "{err}");
        eprintln!("stale patch: {err}");

        // Deleting a pod: its ReplicaSet makes a new one; a stale uid deletes nothing.
        let pod_of = || {
            store.list(&[dev()], Kind::Pod).into_iter().find(|p| {
                p.key.namespace() == "default"
                    && p.labels.iter().any(|(k, v)| k == "app" && *v == name)
                    && !p.pod().is_some_and(|i| i.deleting)
            })
        };
        wait_for("a pod", Duration::from_secs(60), || pod_of().is_some());
        let pod = pod_of().unwrap();
        let mut stale = (*pod).clone();
        stale.uid = "00000000-0000-0000-0000-000000000000".into();
        let err = act(&stale, Action::DeletePod).unwrap_err();
        assert!(err.contains("created again"), "{err}");
        assert!(
            rt.block_on(m.fetch_object(&pod.key)).unwrap().is_ok(),
            "stale delete removed the pod"
        );
        act(&pod, Action::DeletePod).unwrap();
        wait_for(
            "the pod gone or terminating",
            Duration::from_secs(20),
            || {
                store
                    .get(&pod.key)
                    .is_none_or(|p| p.pod().is_some_and(|i| i.deleting))
            },
        );

        // Flux: reconcile, suspend and resume the dev cluster's `apps` Kustomization.
        let kkey = ObjectKey::new(dev(), Kind::Kustomization, Some("flux-system"), "apps");
        wait_for("kustomization in store", Duration::from_secs(20), || {
            store.get(&kkey).is_some()
        });
        let k = store.get(&kkey).unwrap();
        act(&k, Action::Reconcile).unwrap();
        let v = fetch(&kkey);
        assert!(
            v["metadata"]["annotations"][RECONCILE_ANNOTATION].is_string(),
            "{v}"
        );
        act(&k, Action::Suspend).unwrap();
        assert_eq!(fetch(&kkey)["spec"]["suspend"], true);
        act(&k, Action::Resume).unwrap();
        assert_eq!(fetch(&kkey)["spec"]["suspend"], false);
        let mut stale = (*k).clone();
        stale.uid = "00000000-0000-0000-0000-000000000000".into();
        let err = act(&stale, Action::Suspend).unwrap_err();
        assert!(err.contains("created again"), "{err}");
        assert_eq!(fetch(&kkey)["spec"]["suspend"], false);

        // Production is refused until changes are allowed, and again once locked.
        m.watch(&[prod()], &[Kind::Deployment]);
        let pkey = ObjectKey::new(prod(), Kind::Deployment, Some("payments"), "payment-api");
        wait_for("prod deployment in store", Duration::from_secs(20), || {
            store.get(&pkey).is_some()
        });
        let pd = store.get(&pkey).unwrap();
        // A stale uid, so that an allowed request changes nothing either.
        let mut pd = (*pd).clone();
        pd.uid = "00000000-0000-0000-0000-000000000000".into();
        let err = act(&pd, Action::Restart).unwrap_err();
        assert!(err.contains("read-only"), "{err}");
        m.allow_changes(&prod());
        let err = act(&pd, Action::Restart).unwrap_err();
        assert!(err.contains("created again"), "{err}");
        m.lock(&prod());
        let err = act(&pd, Action::Restart).unwrap_err();
        assert!(err.contains("read-only"), "{err}");
    }));
    cleanup();
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}

#[test]
#[ignore]
fn permissions_are_asked_of_the_cluster_before_a_change() {
    use k8s_openapi::api::core::v1::ServiceAccount;
    use k8s_openapi::api::rbac::v1::{ClusterRoleBinding, RoleRef, Subject};
    use orrery_core::actions::Action;

    const SA: &str = "orrery-test-viewer";
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let client = dev_client(&rt);
    // A service account that may read everything `view` covers and change
    // nothing.
    rt.block_on(async {
        let sas: Api<ServiceAccount> = Api::namespaced(client.clone(), "default");
        let bindings: Api<ClusterRoleBinding> = Api::all(client.clone());
        let _ = sas.delete(SA, &DeleteParams::default()).await;
        let _ = bindings.delete(SA, &DeleteParams::default()).await;
        let sa = ServiceAccount {
            metadata: ObjectMeta {
                name: Some(SA.into()),
                ..Default::default()
            },
            ..Default::default()
        };
        sas.create(&PostParams::default(), &sa).await.unwrap();
        let binding = ClusterRoleBinding {
            metadata: ObjectMeta {
                name: Some(SA.into()),
                ..Default::default()
            },
            role_ref: RoleRef {
                api_group: "rbac.authorization.k8s.io".into(),
                kind: "ClusterRole".into(),
                name: "view".into(),
            },
            subjects: Some(vec![Subject {
                kind: "ServiceAccount".into(),
                name: SA.into(),
                namespace: Some("default".into()),
                ..Default::default()
            }]),
        };
        bindings
            .create(&PostParams::default(), &binding)
            .await
            .unwrap();
    });
    let cleanup = || {
        rt.block_on(async {
            let sas: Api<ServiceAccount> = Api::namespaced(client.clone(), "default");
            let bindings: Api<ClusterRoleBinding> = Api::all(client.clone());
            let _ = sas.delete(SA, &DeleteParams::default()).await;
            let _ = bindings.delete(SA, &DeleteParams::default()).await;
        })
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // The dev context as is, and as that account (impersonated).
        let mut kc = load_kubeconfig();
        let ctx = kc
            .contexts
            .iter()
            .find(|c| c.name == dev().as_str())
            .expect("dev context")
            .clone();
        let user = ctx.context.as_ref().unwrap().user.clone().unwrap();
        let mut viewer_user = kc
            .auth_infos
            .iter()
            .find(|a| a.name == user)
            .expect("dev user")
            .clone();
        viewer_user.name = "viewer".into();
        viewer_user.auth_info.as_mut().unwrap().impersonate =
            Some(format!("system:serviceaccount:default:{SA}"));
        let mut viewer_ctx = ctx.clone();
        viewer_ctx.name = "viewer".into();
        viewer_ctx.context.as_mut().unwrap().user = Some("viewer".into());
        kc.auth_infos = vec![
            kc.auth_infos
                .iter()
                .find(|a| a.name == user)
                .unwrap()
                .clone(),
            viewer_user,
        ];
        kc.contexts = vec![ctx, viewer_ctx];
        kc.current_context = None;
        // JSON is YAML.
        let m = ClusterManager::start_from_yaml(
            &serde_json::to_string(&kc).unwrap(),
            Path::new("inline"),
        )
        .unwrap();
        let viewer = ClusterId::new("viewer");
        for id in [dev(), viewer.clone()] {
            wait_for(&format!("{id} to be live"), Duration::from_secs(30), || {
                m.clusters()
                    .iter()
                    .any(|c| c.id == id && c.state.is_usable())
            });
        }
        let key = |cluster: &ClusterId, kind, name: &str| {
            ObjectKey::new(cluster.clone(), kind, Some("payments"), name)
        };

        // Unknown until the cluster answers, then the answer.
        let restart = key(&viewer, Kind::Deployment, "payment-api");
        assert_eq!(m.denied(&restart, Action::Restart), None);
        wait_for(
            "the viewer's restart denied",
            Duration::from_secs(10),
            || m.denied(&restart, Action::Restart).is_some(),
        );
        assert_eq!(
            m.denied(&restart, Action::Restart).unwrap(),
            "Your account may not change deployments in payments"
        );
        let delete = key(&viewer, Kind::Pod, "anything");
        wait_for(
            "the viewer's delete denied",
            Duration::from_secs(10),
            || {
                m.denied(&delete, Action::DeletePod).as_deref()
                    == Some("Your account may not delete pods in payments")
            },
        );

        // Shells and port-forwards are asked about as the pod subresources
        // they are (`view` has neither).
        let pod = key(&viewer, Kind::Pod, "anything");
        wait_for("the viewer's shell denied", Duration::from_secs(10), || {
            m.shell_blocked(&pod).as_deref()
                == Some("Your account may not open shells in pods in payments")
        });
        wait_for(
            "the viewer's forward denied",
            Duration::from_secs(10),
            || {
                m.forward_blocked(&pod).as_deref()
                    == Some("Your account may not forward ports of pods in payments")
            },
        );

        // Run now is asked as creating Jobs (`view` may read the CronJob);
        // a cordon as changing nodes, which have no namespace.
        let cron = key(&viewer, Kind::CronJob, "anything");
        wait_for(
            "the viewer's run now denied",
            Duration::from_secs(10),
            || {
                m.denied(&cron, Action::RunNow).as_deref()
                    == Some("Your account may not create jobs in payments")
            },
        );
        let node = ObjectKey::new(viewer.clone(), Kind::Node, None, "anything");
        wait_for(
            "the viewer's cordon denied",
            Duration::from_secs(10),
            || {
                m.denied(&node, Action::Cordon).as_deref()
                    == Some("Your account may not change nodes")
            },
        );

        // The admin may; the answer stays "not denied" once it came.
        let admin = key(&dev(), Kind::Deployment, "payment-api");
        assert_eq!(m.denied(&admin, Action::Restart), None);
        let admin_pod = key(&dev(), Kind::Pod, "anything");
        assert_eq!(m.shell_blocked(&admin_pod), None);
        assert_eq!(m.forward_blocked(&admin_pod), None);
        std::thread::sleep(Duration::from_secs(2));
        assert_eq!(m.denied(&admin, Action::Restart), None);
        assert_eq!(m.shell_blocked(&admin_pod), None);
        assert_eq!(m.forward_blocked(&admin_pod), None);
    }));
    cleanup();
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}

/// Reads shell events until `done` holds for everything written so far.
fn shell_until(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<orrery_kube::ShellEvent>,
    output: &mut String,
    what: &str,
    done: impl Fn(&str, Option<&Option<String>>) -> bool,
) -> Option<Option<String>> {
    let mut ended = None;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(20) {
        while let Ok(event) = events.try_recv() {
            match event {
                orrery_kube::ShellEvent::Output(bytes) => {
                    output.push_str(&String::from_utf8_lossy(&bytes))
                }
                orrery_kube::ShellEvent::Ended(why) => ended = Some(why),
            }
        }
        if done(output, ended.as_ref()) {
            return ended;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("timed out waiting for {what}; output {output:?}, ended {ended:?}");
}

#[test]
#[ignore]
fn shells_and_port_forwards_reach_the_pod() {
    use std::io::{Read, Write};

    let m = manager();
    let store = m.store();
    m.watch(&[dev()], &[Kind::Pod]);
    // A ready web pod that is not going away: an earlier test restarts the
    // web Deployment, whose old pod still reads Running while it stops.
    let settled = |p: &orrery_core::Object| {
        p.label("app") == Some("web")
            && p.pod().is_some_and(|i| {
                !i.deleting && &*i.status == "Running" && i.containers.iter().all(|c| c.ready)
            })
    };
    wait_for("a ready web pod", Duration::from_secs(60), || {
        store.list(&[dev()], Kind::Pod).iter().any(|p| settled(p))
    });
    let web = store
        .list(&[dev()], Kind::Pod)
        .into_iter()
        .find(|p| settled(p))
        .expect("a ready web pod");
    let key = web.key.clone();

    // Production needs allowing first; forwarding reads, so it does not.
    let prod_pod = ObjectKey::new(prod(), Kind::Pod, Some("payments"), "anything");
    assert_eq!(
        m.shell_blocked(&prod_pod).as_deref(),
        Some("Production is read-only until you allow changes")
    );
    let (_refused, mut refused) = m.open_shell(&prod_pod, "web", 80, 24);
    let mut out = String::new();
    let end = shell_until(&mut refused, &mut out, "the refusal", |_, e| e.is_some());
    assert_eq!(
        end,
        Some(Some(
            "Production is read-only until you allow changes".into()
        ))
    );

    // A shell: what is typed runs, at the size asked for (the dev images
    // have bash, which keeps $LINES and $COLUMNS to the terminal's size).
    let (shell, mut events) = m.open_shell(&key, "web", 100, 30);
    let mut out = String::new();
    // The size reaches the terminal a moment after the stream opens (as with
    // kubectl), so the command waits for the prompt, as a person would.
    shell_until(&mut events, &mut out, "the prompt", |o, _| o.contains("# "));
    std::thread::sleep(Duration::from_millis(300));
    shell.write(b"echo orrery-$((6*7)) size=$LINES,$COLUMNS\n".to_vec());
    shell_until(&mut events, &mut out, "the echo", |o, _| {
        o.contains("orrery-42 size=30,100")
    });
    shell.resize(120, 40);
    // Bash reads the new size on SIGWINCH, before the next prompt.
    std::thread::sleep(Duration::from_millis(500));
    shell.write(b"echo size=$LINES,$COLUMNS\n".to_vec());
    shell_until(&mut events, &mut out, "the new size", |o, _| {
        o.contains("size=40,120")
    });

    // A forward to CoreDNS's health endpoint, which every kind cluster has.
    m.watch(&[dev()], &[Kind::Pod]);
    let dns = store
        .list(&[dev()], Kind::Pod)
        .into_iter()
        .find(|p| p.label("k8s-app") == Some("kube-dns") && p.status_text() == "Running")
        .expect("a running CoreDNS pod");
    let forward = m.start_forward(&dns.key, 8080, Some(0)).expect("forward");
    assert_eq!(forward.local.ip().to_string(), "127.0.0.1");
    let mut body = String::new();
    wait_for(
        "an answer through the forward",
        Duration::from_secs(20),
        || {
            body.clear();
            let Ok(mut c) = std::net::TcpStream::connect(forward.local) else {
                return false;
            };
            let _ = c.write_all(b"GET /health HTTP/1.0\r\n\r\n");
            let _ = c.read_to_string(&mut body);
            body.starts_with("HTTP/1.") && body.contains("200")
        },
    );
    assert!(body.trim_end().ends_with("OK"), "CoreDNS's health: {body}");
    wait_for("the connection to close", Duration::from_secs(5), || {
        m.forwards().iter().all(|f| f.connections == 0)
    });
    assert_eq!(m.forwards()[0].error, None);

    // A taken local port is refused at once.
    let taken = m.start_forward(&dns.key, 8080, Some(forward.local.port()));
    assert_eq!(
        taken.err().as_deref(),
        Some(format!("Local port {} is already in use", forward.local.port()).as_str())
    );

    // A port nothing listens on: the connection closes and says why.
    let closed = m.start_forward(&key, 18099, None).expect("forward");
    // Without a local port: the pod's port number while free, else any.
    assert_eq!(closed.local.port(), 18099);
    let again = m.start_forward(&key, 18099, None).expect("forward");
    assert_ne!(again.local.port(), 18099);
    m.stop_forward(again.id);
    let mut c = std::net::TcpStream::connect(closed.local).unwrap();
    let _ = c.write_all(b"hello");
    // Done sending, as a client that half-closes after its request: the copy
    // can then end with the cluster's refusal still on its way.
    let _ = c.shutdown(std::net::Shutdown::Write);
    let mut rest = Vec::new();
    let _ = c.read_to_end(&mut rest);
    wait_for(
        "the refusal through the forward",
        Duration::from_secs(20),
        || {
            m.forwards()
                .iter()
                .find(|f| f.id == closed.id)
                .is_some_and(|f| f.error.is_some())
        },
    );
    let error = m
        .forwards()
        .into_iter()
        .find(|f| f.id == closed.id)
        .unwrap()
        .error;
    assert!(error.unwrap().contains("18099"), "names the port");

    // Stopping closes the listener.
    m.stop_forward(forward.id);
    m.stop_forward(closed.id);
    assert!(m.forwards().is_empty());
    wait_for("the listener to close", Duration::from_secs(5), || {
        std::net::TcpStream::connect(forward.local).is_err()
    });

    // The exit code of the shell is reported.
    shell.write(b"exit 3\n".to_vec());
    let end = shell_until(&mut events, &mut out, "the exit", |_, e| e.is_some());
    assert_eq!(end, Some(Some("The shell exited with code 3".into())));
}

#[test]
#[ignore]
fn debug_containers_give_a_shell_to_a_pod_without_one() {
    let m = manager();
    let store = m.store();
    m.watch(&[dev()], &[Kind::Pod]);
    wait_for("a running CoreDNS pod", Duration::from_secs(60), || {
        store
            .list(&[dev()], Kind::Pod)
            .iter()
            .any(|p| p.label("k8s-app") == Some("kube-dns") && p.status_text() == "Running")
    });
    let dns = store
        .list(&[dev()], Kind::Pod)
        .into_iter()
        .find(|p| p.label("k8s-app") == Some("kube-dns") && p.status_text() == "Running")
        .unwrap();
    // CoreDNS's image has no shell.
    let (_none, mut events) = m.open_shell(&dns.key, "coredns", 80, 24);
    let mut out = String::new();
    let end = shell_until(&mut events, &mut out, "the refusal", |_, e| e.is_some());
    assert_eq!(end, Some(Some(orrery_kube::NO_SHELL.into())));

    // Production needs allowing first.
    let prod_pod = ObjectKey::new(prod(), Kind::Pod, Some("payments"), "anything");
    assert_eq!(
        m.start_debug(&prod_pod, "web", "busybox")
            .blocking_recv()
            .unwrap(),
        Err("Production is read-only until you allow changes".into())
    );

    // An image that cannot be pulled says so (the ephemeral container stays
    // in the pod, as every one does).
    let bad = m
        .start_debug(&dns.key, "coredns", "nope.invalid/debug:1")
        .blocking_recv()
        .unwrap();
    let why = bad.expect_err("an image that cannot be pulled");
    assert!(
        why.starts_with("The debug container could not start: ") && why.contains("nope.invalid"),
        "{why}"
    );

    // The image the sample workloads run: it has a shell and is already on
    // the node (scripts/dev-cluster.sh picks one kind preloads), so nothing
    // is pulled from Docker Hub.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let image = rt
        .block_on(
            Api::<k8s_openapi::api::apps::v1::Deployment>::namespaced(dev_client(&rt), "payments")
                .get("cache"),
        )
        .unwrap()
        .spec
        .and_then(|s| s.template.spec)
        .map(|p| p.containers[0].image.clone().unwrap())
        .unwrap();
    let name = m
        .start_debug(&dns.key, "coredns", &image)
        .blocking_recv()
        .unwrap()
        .expect("a running debug container");
    assert!(name.starts_with("debugger-"), "{name}");
    let (shell, mut events) = m.attach_debug(&dns.key, &name, 100, 30);
    let mut out = String::new();
    // The prompt shows on attaching, though the shell printed it before.
    shell_until(&mut events, &mut out, "the prompt", |o, _| o.contains("# "));
    // It sees the target's processes: CoreDNS is process 1.
    shell.write(b"read -r -d '' c < /proc/1/cmdline; echo pid1=$c\n".to_vec());
    shell_until(&mut events, &mut out, "CoreDNS's process", |o, _| {
        o.contains("pid1=/coredns")
    });
    shell.write(b"exit\n".to_vec());
    let end = shell_until(&mut events, &mut out, "the exit", |_, e| e.is_some());
    assert_eq!(end, Some(None));

    // Closing the terminal leaves the shell running: the pod lists the
    // container as one to attach to again, and attaching redraws the prompt.
    let name = m
        .start_debug(&dns.key, "coredns", &image)
        .blocking_recv()
        .unwrap()
        .expect("another debug container");
    let (shell, mut events) = m.attach_debug(&dns.key, &name, 100, 30);
    let mut out = String::new();
    shell_until(&mut events, &mut out, "the prompt", |o, _| o.contains("# "));
    shell.write(b"echo first=$((40+2))\n".to_vec());
    shell_until(&mut events, &mut out, "the first command", |o, _| {
        o.contains("first=42")
    });
    drop(shell);
    drop(events);
    let attachable = |name: &str| {
        store.get(&dns.key).is_some_and(|o| {
            o.pod()
                .is_some_and(|p| p.attachable.iter().any(|n| n == name))
        })
    };
    wait_for(
        "the container to be attachable",
        Duration::from_secs(30),
        || attachable(&name),
    );
    std::thread::sleep(Duration::from_secs(3));
    assert!(attachable(&name), "closing the view ended the shell");
    let (shell, mut events) = m.attach_debug(&dns.key, &name, 100, 30);
    let mut out = String::new();
    shell_until(&mut events, &mut out, "the prompt again", |o, _| {
        o.contains("# ")
    });
    shell.write(b"echo again=$((40+3))\n".to_vec());
    shell_until(
        &mut events,
        &mut out,
        "a command after reattaching",
        |o, _| o.contains("again=43"),
    );
    shell.write(b"exit\n".to_vec());
    let end = shell_until(&mut events, &mut out, "the exit", |_, e| e.is_some());
    assert_eq!(end, Some(None));
    wait_for(
        "the exited shell to leave the list",
        Duration::from_secs(30),
        || !attachable(&name),
    );
}

#[test]
#[ignore]
fn services_forward_to_a_ready_pod() {
    use std::io::{Read, Write};

    let m = manager();
    wait_for("the dev cluster", Duration::from_secs(60), || {
        m.clusters()
            .iter()
            .any(|c| c.id == dev() && c.state.is_usable())
    });
    // kube-dns's metrics port, served by CoreDNS.
    let dns = ObjectKey::new(dev(), Kind::Service, Some("kube-system"), "kube-dns");
    let forward = m.start_forward(&dns, 9153, Some(0)).expect("forward");
    let mut body = String::new();
    wait_for(
        "metrics through the Service",
        Duration::from_secs(20),
        || {
            body.clear();
            let Ok(mut c) = std::net::TcpStream::connect(forward.local) else {
                return false;
            };
            let _ = c.write_all(b"GET /metrics HTTP/1.0\r\n\r\n");
            let _ = c.read_to_string(&mut body);
            body.starts_with("HTTP/1.") && body.contains("coredns_")
        },
    );
    wait_for("the connection to close", Duration::from_secs(5), || {
        m.forwards().iter().all(|f| f.connections == 0)
    });
    let info = m
        .forwards()
        .into_iter()
        .find(|f| f.id == forward.id)
        .unwrap();
    assert!(
        info.via
            .as_deref()
            .is_some_and(|p| p.starts_with("coredns-")),
        "{info:?}"
    );
    assert_eq!(info.error, None);

    // payments/web sends port 80 to its pods' port named http (8080): the
    // pod is asked for 8080, which nothing listens on there.
    let web = ObjectKey::new(dev(), Kind::Service, Some("payments"), "web");
    let to_web = m.start_forward(&web, 80, Some(0)).expect("forward");
    let mut c = std::net::TcpStream::connect(to_web.local).unwrap();
    let _ = c.write_all(b"hello");
    let _ = c.shutdown(std::net::Shutdown::Write);
    let mut rest = Vec::new();
    let _ = c.read_to_end(&mut rest);
    wait_for("the refusal", Duration::from_secs(20), || {
        m.forwards()
            .iter()
            .find(|f| f.id == to_web.id)
            .is_some_and(|f| f.error.is_some())
    });
    let info = m
        .forwards()
        .into_iter()
        .find(|f| f.id == to_web.id)
        .unwrap();
    assert!(info.error.as_deref().unwrap().contains("8080"), "{info:?}");
    assert!(info.via.as_deref().is_some_and(|p| p.starts_with("web-")));

    // A port the Service does not have.
    let wrong = m.start_forward(&web, 81, Some(0)).expect("forward");
    let mut c = std::net::TcpStream::connect(wrong.local).unwrap();
    let mut rest = Vec::new();
    let _ = c.read_to_end(&mut rest);
    wait_for("the error", Duration::from_secs(20), || {
        m.forwards()
            .iter()
            .find(|f| f.id == wrong.id)
            .is_some_and(|f| f.error.is_some())
    });
    let info = m.forwards().into_iter().find(|f| f.id == wrong.id).unwrap();
    assert_eq!(
        info.error.as_deref(),
        Some("Service web has no TCP port 81")
    );
    for f in m.forwards() {
        m.stop_forward(f.id);
    }
}

#[test]
#[ignore]
fn yaml_edits_are_checked_saved_and_refused_when_stale() {
    use orrery_core::edit;

    let m = manager();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let client = dev_client(&rt);
    let maps: Api<ConfigMap> = Api::namespaced(client.clone(), "default");
    let name = format!("orrery-edit-{}", std::process::id());
    let create = || {
        let cm: ConfigMap = serde_json::from_value(serde_json::json!({
            "metadata": {"name": name, "labels": {"app": "edit"}},
            "data": {"greeting": "hello", "multi": "a\nb\n"}
        }))
        .unwrap();
        rt.block_on(maps.create(&PostParams::default(), &cm))
            .unwrap();
    };
    create();
    let cleanup = || {
        let _ = rt.block_on(maps.delete(&name, &DeleteParams::default()));
    };
    let key = ObjectKey::new(dev(), Kind::ConfigMap, Some("default"), &name);
    let fetch = || rt.block_on(m.fetch_object(&key)).unwrap().unwrap();
    let send = |body, dry| rt.block_on(m.update_object(&key, body, dry)).unwrap();
    let live = |k: &str| {
        rt.block_on(maps.get(&name))
            .unwrap()
            .data
            .unwrap_or_default()
            .get(k)
            .cloned()
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        wait_for("edit permission", Duration::from_secs(10), || {
            m.edit_blocked(&key).is_none()
        });
        let base = fetch();
        let text = edit::start(&base).unwrap();
        let typed = text.replace("greeting: hello", "greeting: bonjour");
        let p = edit::prepare(&key, &base, &typed).unwrap();
        assert_eq!(p.diff.changes(), 1);

        // A dry run is checked by the cluster and stores nothing.
        send(p.body.clone(), true).unwrap();
        assert_eq!(live("greeting").as_deref(), Some("hello"));
        // What the cluster refuses is refused by the dry run already.
        let bad = edit::prepare(&key, &base, &typed.replace("app: edit", "app: \"a b\""));
        let err = send(bad.unwrap().body, true).unwrap_err();
        assert!(
            err.contains("Invalid value") || err.contains("invalid"),
            "{err}"
        );

        send(p.body.clone(), false).unwrap();
        assert_eq!(live("greeting").as_deref(), Some("bonjour"));
        assert_eq!(live("multi").as_deref(), Some("a\nb\n"));

        // The same edit again is stale: the object changed since its base.
        let err = send(p.body.clone(), false).unwrap_err();
        assert_eq!(err, orrery_kube::CHANGED_MEANWHILE);

        // Deleted and created again under the same name: refused too.
        let base = fetch();
        let p = edit::prepare(
            &key,
            &base,
            &edit::start(&base).unwrap().replace("bonjour", "hi"),
        )
        .unwrap();
        cleanup();
        create();
        let err = send(p.body, false).unwrap_err();
        assert!(
            err.contains("created again") || err == orrery_kube::CHANGED_MEANWHILE,
            "{err}"
        );
        assert_eq!(live("greeting").as_deref(), Some("hello"));

        // Production stays read-only, dry run included.
        let pkey = ObjectKey::new(prod(), Kind::ConfigMap, Some("default"), "kube-root-ca.crt");
        let err = rt
            .block_on(m.update_object(&pkey, serde_json::json!({}), true))
            .unwrap()
            .unwrap_err();
        assert!(err.contains("read-only"), "{err}");
        assert!(m.edit_blocked(&pkey).unwrap().contains("read-only"));
        // Secrets are never edited.
        let skey = ObjectKey::new(dev(), Kind::Secret, Some("default"), "x");
        assert!(m.edit_blocked(&skey).unwrap().contains("Secrets"));
    }));
    cleanup();
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}

#[test]
#[ignore]
fn scale_roll_back_and_cron_jobs_suspend() {
    use k8s_openapi::api::apps::v1::Deployment;
    use k8s_openapi::api::batch::v1::CronJob;
    use orrery_core::actions::{Action, Arg, RollbackTo};

    let m = manager();
    let store = m.store();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let client = dev_client(&rt);
    let act = |obj: &orrery_core::Object, a: Action, arg: Option<Arg>| {
        rt.block_on(m.act(obj, a, arg)).unwrap()
    };
    let fetch = |key: &ObjectKey| rt.block_on(m.fetch_object(key)).unwrap().unwrap();

    let deployments: Api<Deployment> = Api::namespaced(client.clone(), "default");
    let cronjobs: Api<CronJob> = Api::namespaced(client.clone(), "default");
    let image = rt
        .block_on(Api::<Deployment>::namespaced(client.clone(), "payments").get("cache"))
        .unwrap()
        .spec
        .and_then(|s| s.template.spec)
        .map(|p| p.containers[0].image.clone().unwrap())
        .unwrap();
    let name = format!("orrery-scale-{}", std::process::id());
    let d: Deployment = serde_json::from_value(serde_json::json!({
        "metadata": {"name": name},
        "spec": {
            "replicas": 1,
            "selector": {"matchLabels": {"app": name}},
            "template": {
                "metadata": {"labels": {"app": name}},
                "spec": {"containers": [{
                    "name": "main", "image": image,
                    "command": ["sh", "-c", "sleep 3600"]
                }]}
            }
        }
    }))
    .unwrap();
    let cj: CronJob = serde_json::from_value(serde_json::json!({
        "metadata": {"name": name},
        "spec": {
            "schedule": "0 0 1 1 *",
            "jobTemplate": {"spec": {"template": {"spec": {
                "restartPolicy": "Never",
                "containers": [{"name": "main", "image": image, "command": ["true"]}]
            }}}}
        }
    }))
    .unwrap();
    rt.block_on(deployments.create(&PostParams::default(), &d))
        .unwrap();
    rt.block_on(cronjobs.create(&PostParams::default(), &cj))
        .unwrap();
    let cleanup = || {
        let _ = rt.block_on(deployments.delete(&name, &DeleteParams::default()));
        let _ = rt.block_on(cronjobs.delete(&name, &DeleteParams::default()));
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        m.watch(&[dev()], &[Kind::Deployment, Kind::CronJob]);
        let key = ObjectKey::new(dev(), Kind::Deployment, Some("default"), &name);
        wait_for("deployment in store", Duration::from_secs(20), || {
            store.get(&key).is_some()
        });
        let deploy = store.get(&key).unwrap();

        // Scale: the count is set; without a count nothing is sent.
        act(&deploy, Action::Scale, Some(Arg::Replicas(3))).unwrap();
        assert_eq!(fetch(&key)["spec"]["replicas"], 3);
        let err = act(&deploy, Action::Scale, None).unwrap_err();
        assert!(err.contains("needs a value"), "{err}");
        act(&deploy, Action::Scale, Some(Arg::Replicas(0))).unwrap();
        assert_eq!(fetch(&key)["spec"]["replicas"], 0);
        let mut stale = (*deploy).clone();
        stale.uid = "00000000-0000-0000-0000-000000000000".into();
        let err = act(&stale, Action::Scale, Some(Arg::Replicas(5))).unwrap_err();
        assert!(err.contains("created again"), "{err}");
        assert_eq!(fetch(&key)["spec"]["replicas"], 0);

        // Roll back: change the pod template, then put revision 1 back.
        let body = serde_json::json!({"spec": {"template": {"metadata": {
            "annotations": {"orrery.test/changed": "yes"}}}}});
        rt.block_on(deployments.patch(
            &name,
            &kube::api::PatchParams::default(),
            &kube::api::Patch::Merge(&body),
        ))
        .unwrap();
        let revisions = || {
            let (owner, items) = rt
                .block_on(m.fetch_revisions(&key))
                .unwrap()
                .expect("revisions fetched");
            orrery_core::rollout::revisions(&owner, &items)
        };
        wait_for("two revisions", Duration::from_secs(30), || {
            revisions().len() == 2
        });
        let first = revisions().into_iter().find(|r| r.number == 1).unwrap();
        assert!(!first.current);
        assert!(
            first.restore["metadata"]["labels"]
                .get("pod-template-hash")
                .is_none(),
            "{}",
            first.restore
        );
        let deploy = store.get(&key).unwrap();
        let to = Arg::Revision(RollbackTo {
            number: 1,
            template: first.restore.clone(),
        });
        act(&deploy, Action::Rollback, Some(to.clone())).unwrap();
        let v = fetch(&key);
        assert!(
            v["spec"]["template"]["metadata"]
                .get("annotations")
                .and_then(|a| a.get("orrery.test/changed"))
                .is_none(),
            "the changed annotation is gone after a roll back: {v}"
        );
        assert_eq!(v["spec"]["template"]["metadata"]["labels"]["app"], name);
        // The roll back reuses revision 1's ReplicaSet, which becomes current.
        wait_for(
            "revision 1's template current",
            Duration::from_secs(30),
            || {
                revisions()
                    .iter()
                    .any(|r| r.current && r.template == first.template)
            },
        );
        let mut stale = (*deploy).clone();
        stale.uid = "00000000-0000-0000-0000-000000000000".into();
        let err = act(&stale, Action::Rollback, Some(to)).unwrap_err();
        assert!(err.contains("created again"), "{err}");

        // CronJob: suspend, then resume.
        let ckey = ObjectKey::new(dev(), Kind::CronJob, Some("default"), &name);
        wait_for("cronjob in store", Duration::from_secs(20), || {
            store.get(&ckey).is_some()
        });
        let c = store.get(&ckey).unwrap();
        assert_eq!(
            orrery_core::actions::available(&c),
            vec![Action::Suspend, Action::RunNow]
        );
        act(&c, Action::Suspend, None).unwrap();
        assert_eq!(fetch(&ckey)["spec"]["suspend"], true);
        wait_for("suspended in store", Duration::from_secs(10), || {
            store
                .get(&ckey)
                .is_some_and(|o| orrery_core::actions::available(&o)[0] == Action::Resume)
        });
        act(&c, Action::Resume, None).unwrap();
        assert_eq!(fetch(&ckey)["spec"]["suspend"], false);
        let v = fetch(&ckey);
        assert!(
            v["metadata"]
                .get("annotations")
                .is_none_or(|a| a.get(orrery_core::actions::RECONCILE_ANNOTATION).is_none()),
            "no Flux annotation on a CronJob: {v}"
        );

        // Production refuses a scale until changes are allowed.
        m.watch(&[prod()], &[Kind::Deployment]);
        let pkey = ObjectKey::new(prod(), Kind::Deployment, Some("payments"), "payment-api");
        wait_for("prod deployment in store", Duration::from_secs(20), || {
            store.get(&pkey).is_some()
        });
        let mut pd = (*store.get(&pkey).unwrap()).clone();
        pd.uid = "00000000-0000-0000-0000-000000000000".into();
        let err = act(&pd, Action::Scale, Some(Arg::Replicas(0))).unwrap_err();
        assert!(err.contains("read-only"), "{err}");
    }));
    cleanup();
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}

#[test]
#[ignore]
fn pause_run_now_and_cordon() {
    use k8s_openapi::api::apps::v1::Deployment;
    use k8s_openapi::api::batch::v1::{CronJob, Job};
    use k8s_openapi::api::core::v1::Node;
    use orrery_core::actions::{Action, INSTANTIATE_ANNOTATION};

    let m = manager();
    let store = m.store();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let client = dev_client(&rt);
    let act = |obj: &orrery_core::Object, a: Action| rt.block_on(m.act(obj, a, None)).unwrap();
    let fetch = |key: &ObjectKey| rt.block_on(m.fetch_object(key)).unwrap().unwrap();

    let deployments: Api<Deployment> = Api::namespaced(client.clone(), "default");
    let cronjobs: Api<CronJob> = Api::namespaced(client.clone(), "default");
    let jobs: Api<Job> = Api::namespaced(client.clone(), "default");
    let nodes: Api<Node> = Api::all(client.clone());
    let image = rt
        .block_on(Api::<Deployment>::namespaced(client.clone(), "payments").get("cache"))
        .unwrap()
        .spec
        .and_then(|s| s.template.spec)
        .map(|p| p.containers[0].image.clone().unwrap())
        .unwrap();
    let name = format!("orrery-pause-{}", std::process::id());
    let d: Deployment = serde_json::from_value(serde_json::json!({
        "metadata": {"name": name},
        "spec": {
            "replicas": 1,
            "selector": {"matchLabels": {"app": name}},
            "template": {
                "metadata": {"labels": {"app": name}},
                "spec": {"containers": [{
                    "name": "main", "image": image,
                    "command": ["sh", "-c", "sleep 3600"]
                }]}
            }
        }
    }))
    .unwrap();
    let cj: CronJob = serde_json::from_value(serde_json::json!({
        "metadata": {"name": name},
        "spec": {
            "schedule": "0 0 1 1 *",
            "suspend": true,
            "jobTemplate": {
                "metadata": {"labels": {"orrery-test": name}},
                "spec": {"template": {"spec": {
                    "restartPolicy": "Never",
                    "containers": [{"name": "main", "image": image, "command": ["true"]}]
                }}}
            }
        }
    }))
    .unwrap();
    rt.block_on(deployments.create(&PostParams::default(), &d))
        .unwrap();
    rt.block_on(cronjobs.create(&PostParams::default(), &cj))
        .unwrap();
    let node_name = rt.block_on(nodes.list(&Default::default())).unwrap().items[0]
        .metadata
        .name
        .clone()
        .unwrap();
    let selector = format!("orrery-test={name}");
    let manual_jobs = || {
        rt.block_on(jobs.list(&kube::api::ListParams::default().labels(&selector)))
            .unwrap()
            .items
    };
    let cleanup = || {
        let _ = rt.block_on(deployments.delete(&name, &DeleteParams::default()));
        let _ = rt.block_on(cronjobs.delete(&name, &DeleteParams::background()));
        let _ = rt.block_on(jobs.delete_collection(
            &DeleteParams::background(),
            &kube::api::ListParams::default().labels(&selector),
        ));
        // Never leave the dev cluster's node cordoned.
        let body = serde_json::json!({"spec": {"unschedulable": false}});
        let _ = rt.block_on(nodes.patch(
            &node_name,
            &kube::api::PatchParams::default(),
            &kube::api::Patch::Merge(&body),
        ));
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        m.watch(&[dev()], &[Kind::Deployment, Kind::CronJob, Kind::Node]);

        // Pause and resume a Deployment's rollout.
        let key = ObjectKey::new(dev(), Kind::Deployment, Some("default"), &name);
        wait_for("deployment in store", Duration::from_secs(20), || {
            store.get(&key).is_some()
        });
        let deploy = store.get(&key).unwrap();
        act(&deploy, Action::Pause).unwrap();
        assert_eq!(fetch(&key)["spec"]["paused"], true);
        wait_for("paused in store", Duration::from_secs(10), || {
            store
                .get(&key)
                .is_some_and(|o| orrery_core::actions::available(&o).contains(&Action::Resume))
        });
        let err = act(&deploy, Action::Restart).unwrap_err();
        assert!(err.contains("paused"), "{err}");
        act(&deploy, Action::Resume).unwrap();
        let v = fetch(&key);
        // false is left out by the API server.
        assert!(v["spec"].get("paused").is_none_or(|p| p == false), "{v}");
        assert!(
            v["metadata"]
                .get("annotations")
                .is_none_or(|a| a.get(orrery_core::actions::RECONCILE_ANNOTATION).is_none()),
            "no Flux annotation on a Deployment: {v}"
        );

        // Run a suspended CronJob now: a Job owned by it, with kubectl's annotation.
        let ckey = ObjectKey::new(dev(), Kind::CronJob, Some("default"), &name);
        wait_for("cronjob in store", Duration::from_secs(20), || {
            store.get(&ckey).is_some()
        });
        let c = store.get(&ckey).unwrap();
        let mut stale = (*c).clone();
        stale.uid = "00000000-0000-0000-0000-000000000000".into();
        let err = act(&stale, Action::RunNow).unwrap_err();
        assert!(err.contains("created again"), "{err}");
        assert!(manual_jobs().is_empty(), "a stale run created a Job");
        act(&c, Action::RunNow).unwrap();
        let made = manual_jobs();
        assert_eq!(made.len(), 1);
        let job = &made[0];
        assert!(
            job.metadata
                .name
                .as_deref()
                .is_some_and(|n| n.starts_with(&format!("{name}-manual-"))),
            "{:?}",
            job.metadata.name
        );
        assert_eq!(
            job.metadata
                .annotations
                .as_ref()
                .and_then(|a| a.get(INSTANTIATE_ANNOTATION))
                .map(String::as_str),
            Some("manual")
        );
        let owner = &job.metadata.owner_references.as_ref().unwrap()[0];
        assert_eq!(
            (owner.kind.as_str(), owner.name.as_str(), owner.uid.as_str()),
            ("CronJob", name.as_str(), c.uid.as_str())
        );
        assert_eq!(owner.controller, Some(true));
        assert_eq!(fetch(&ckey)["spec"]["suspend"], true, "still suspended");

        // Cordon and uncordon the node.
        let nkey = ObjectKey::new(dev(), Kind::Node, None, &node_name);
        wait_for("node in store", Duration::from_secs(20), || {
            store.get(&nkey).is_some()
        });
        let node = store.get(&nkey).unwrap();
        assert_eq!(orrery_core::actions::available(&node), vec![Action::Cordon]);
        act(&node, Action::Cordon).unwrap();
        assert_eq!(fetch(&nkey)["spec"]["unschedulable"], true);
        wait_for("cordoned in store", Duration::from_secs(10), || {
            store
                .get(&nkey)
                .is_some_and(|o| orrery_core::actions::available(&o) == vec![Action::Uncordon])
        });
        act(&node, Action::Uncordon).unwrap();
        assert!(
            fetch(&nkey)["spec"]
                .get("unschedulable")
                .is_none_or(|v| v == false),
            "uncordoned"
        );

        // Production refuses a cordon until changes are allowed.
        m.watch(&[prod()], &[Kind::Node]);
        wait_for("prod node in store", Duration::from_secs(20), || {
            !store.list(&[prod()], Kind::Node).is_empty()
        });
        let mut pn = (*store.list(&[prod()], Kind::Node)[0]).clone();
        pn.uid = "00000000-0000-0000-0000-000000000000".into();
        let err = act(&pn, Action::Cordon).unwrap_err();
        assert!(err.contains("read-only"), "{err}");
    }));
    cleanup();
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}

#[test]
#[ignore]
fn yaml_files_are_checked_then_applied() {
    use k8s_openapi::api::core::v1::{Namespace, Secret};
    use k8s_openapi::api::rbac::v1::ClusterRole;
    use k8s_openapi::apiextensions_apiserver::pkg::apis::apiextensions::v1::CustomResourceDefinition;
    use kube::api::{Patch, PatchParams};
    use orrery_core::apply::{self, Outcome};

    let m = manager();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let client = dev_client(&rt);
    let id = std::process::id();
    let ns = format!("orrery-apply-{id}");
    let group = format!("apply{id}.orrery.test");
    let role = format!("orrery-apply-{id}");
    let file = format!(
        "\
apiVersion: v1
kind: ConfigMap
metadata:
  name: settings
data:
  mode: fast
---
apiVersion: {group}/v1
kind: Widget
metadata:
  name: w
  namespace: {ns}
spec:
  size: 3
---
apiVersion: v1
kind: Secret
metadata:
  name: creds
  namespace: {ns}
stringData:
  password: hunter2-{id}
---
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRole
metadata:
  name: {role}
  namespace: ignored
rules: []
---
apiVersion: apiextensions.k8s.io/v1
kind: CustomResourceDefinition
metadata:
  name: widgets.{group}
spec:
  group: {group}
  scope: Namespaced
  names: {{kind: Widget, plural: widgets, singular: widget}}
  versions:
  - name: v1
    served: true
    storage: true
    schema:
      openAPIV3Schema:
        type: object
        x-kubernetes-preserve-unknown-fields: true
---
apiVersion: v1
kind: Namespace
metadata:
  name: {ns}
"
    );
    let maps: Api<ConfigMap> = Api::namespaced(client.clone(), &ns);
    let cleanup = || {
        let crds: Api<CustomResourceDefinition> = Api::all(client.clone());
        let _ = rt.block_on(crds.delete(&format!("widgets.{group}"), &DeleteParams::default()));
        let roles: Api<ClusterRole> = Api::all(client.clone());
        let _ = rt.block_on(roles.delete(&role, &DeleteParams::default()));
        let nss: Api<Namespace> = Api::all(client.clone());
        let _ = rt.block_on(nss.delete(&ns, &DeleteParams::default()));
    };
    let check = |text: &str, force: bool| {
        let objects = apply::parse(text).unwrap();
        rt.block_on(m.check_apply(&dev(), objects, ns.clone(), force))
            .unwrap()
            .unwrap()
    };
    let outcomes = |checked: &[apply::Checked]| -> Vec<(String, &'static str)> {
        checked
            .iter()
            .map(|c| (c.label.clone(), c.outcome.label()))
            .collect()
    };
    let send = |checked: Vec<apply::Checked>| {
        rt.block_on(m.apply_checked(&dev(), checked, ns.clone(), false))
            .unwrap()
            .unwrap()
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // Before anything exists: the Namespace and the definition come
        // first, what needs them waits for them.
        let checked = check(&file, false);
        assert_eq!(
            outcomes(&checked),
            [
                (format!("Namespace {ns}"), "Create"),
                (
                    format!("CustomResourceDefinition widgets.{group}"),
                    "Create"
                ),
                (format!("ConfigMap {ns}/settings"), "After the file's own"),
                (format!("Widget {ns}/w"), "After the file's own"),
                (format!("Secret {ns}/creds"), "After the file's own"),
                (format!("ClusterRole {role}"), "Create"),
            ]
        );
        // The check stored nothing.
        let nss: Api<Namespace> = Api::all(client.clone());
        assert!(rt.block_on(nss.get_opt(&ns)).unwrap().is_none());

        let sent = send(checked);
        assert_eq!(sent.len(), 6);
        for (label, result) in &sent {
            assert!(result.is_ok(), "{label}: {result:?}");
        }
        let cm = rt.block_on(maps.get("settings")).unwrap();
        assert_eq!(cm.data.unwrap()["mode"], "fast");
        let secrets: Api<Secret> = Api::namespaced(client.clone(), &ns);
        assert!(rt.block_on(secrets.get_opt("creds")).unwrap().is_some());

        // Applied again: nothing changes.
        let checked = check(&file, false);
        assert!(
            checked
                .iter()
                .all(|c| matches!(c.outcome, Outcome::Unchanged)),
            "{:?}",
            outcomes(&checked)
        );

        // A change shows as a diff; a Secret's values never do.
        let changed = file
            .replace("mode: fast", "mode: slow")
            .replace(&format!("hunter2-{id}"), &format!("swordfish-{id}"));
        let checked = check(&changed, false);
        let cm = checked
            .iter()
            .find(|c| c.label.ends_with("/settings"))
            .unwrap();
        let Outcome::Change(d) = &cm.outcome else {
            panic!("{:?}", cm.outcome)
        };
        assert_eq!(d.changes(), 1);
        let secret = checked
            .iter()
            .find(|c| c.label.ends_with("/creds"))
            .unwrap();
        let Outcome::Change(d) = &secret.outcome else {
            panic!("{:?}", secret.outcome)
        };
        let text = format!("{:?}{:?}", d.left, d.right);
        assert!(
            !text.contains("hunter2") && !text.contains("swordfish"),
            "{text}"
        );
        assert_eq!(
            rt.block_on(maps.get("settings")).unwrap().data.unwrap()["mode"],
            "fast"
        );

        // Changed by someone else after the check: refused, not overwritten.
        rt.block_on(maps.patch(
            "settings",
            &PatchParams::default(),
            &Patch::Merge(serde_json::json!({"metadata": {"labels": {"touched": "yes"}}})),
        ))
        .unwrap();
        let sent = send(checked.clone());
        let (_, r) = sent.iter().find(|(l, _)| l.ends_with("/settings")).unwrap();
        assert_eq!(r.as_ref().unwrap_err(), orrery_kube::CHANGED_SINCE_CHECK);
        // The first refusal stops the rest.
        let (_, r) = sent.iter().find(|(l, _)| l.ends_with("/creds")).unwrap();
        assert!(r.as_ref().unwrap_err().starts_with("Not sent:"), "{r:?}");
        assert_eq!(
            rt.block_on(maps.get("settings")).unwrap().data.unwrap()["mode"],
            "fast"
        );

        // A field another manager owns is a conflict, taken over only when
        // asked.
        rt.block_on(maps.patch(
            "settings",
            &PatchParams::apply("someone-else").force(),
            &Patch::Apply(serde_json::json!({
                "apiVersion": "v1", "kind": "ConfigMap",
                "metadata": {"name": "settings"}, "data": {"mode": "theirs"},
            })),
        ))
        .unwrap();
        let checked = check(&changed, false);
        let cm = checked
            .iter()
            .find(|c| c.label.ends_with("/settings"))
            .unwrap();
        let Outcome::Conflict(why) = &cm.outcome else {
            panic!("{:?}", cm.outcome)
        };
        assert!(why.contains("someone-else"), "{why}");
        let checked = check(&changed, true);
        let cm = checked
            .iter()
            .find(|c| c.label.ends_with("/settings"))
            .unwrap();
        assert!(matches!(cm.outcome, Outcome::Change(_)), "{:?}", cm.outcome);

        // Deleted after the check: refused, not created again unseen.
        rt.block_on(maps.delete("settings", &DeleteParams::default()))
            .unwrap();
        let only = checked
            .into_iter()
            .filter(|c| c.label.ends_with("/settings"))
            .collect();
        let sent = rt
            .block_on(m.apply_checked(&dev(), only, ns.clone(), true))
            .unwrap()
            .unwrap();
        assert_eq!(
            sent[0].1.as_ref().unwrap_err(),
            orrery_kube::CHANGED_SINCE_CHECK
        );
        assert!(rt.block_on(maps.get_opt("settings")).unwrap().is_none());

        // The same object twice once the namespace is filled in.
        let twice = format!(
            "apiVersion: v1\nkind: ConfigMap\nmetadata: {{name: twice}}\n---\n\
             apiVersion: v1\nkind: ConfigMap\nmetadata: {{name: twice, namespace: {ns}}}\n"
        );
        let checked = check(&twice, false);
        assert!(matches!(checked[0].outcome, Outcome::Create(_)));
        assert_eq!(
            checked[1].outcome.reason(),
            Some(format!("ConfigMap {ns}/twice appears twice in the file").as_str())
        );

        // What the cluster does not serve or refuses is refused by the check.
        let unknown = "apiVersion: nowhere.test/v1\nkind: Ghost\nmetadata: {name: g}\n";
        let checked = check(unknown, false);
        assert_eq!(
            checked[0].outcome.reason(),
            Some("The cluster does not serve Ghost in nowhere.test/v1")
        );
        let invalid = "apiVersion: v1\nkind: ConfigMap\nmetadata: {name: Bad_Name}\n";
        let checked = check(invalid, false);
        assert!(
            matches!(checked[0].outcome, Outcome::Failed(_)),
            "{:?}",
            checked[0].outcome
        );

        // Production: checked, but not applied while read-only.
        let objects = apply::parse(unknown).unwrap();
        let checked = rt
            .block_on(m.check_apply(&prod(), objects, "default".into(), false))
            .unwrap()
            .unwrap();
        let err = rt
            .block_on(m.apply_checked(&prod(), checked, "default".into(), false))
            .unwrap()
            .unwrap_err();
        assert!(err.contains("read-only"), "{err}");
    }));
    cleanup();
    if let Err(e) = result {
        std::panic::resume_unwind(e);
    }
}
