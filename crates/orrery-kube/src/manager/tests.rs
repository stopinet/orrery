use std::time::{Duration, Instant};

use super::access::{ACCESS_TIMEOUT, ACCESS_TTL, AccessCache, AccessQuestion, Answer};
use super::mutate::validate_update_body;
use super::*;

fn question(ns: &str) -> AccessQuestion {
    AccessQuestion {
        cluster: ClusterId::new("dev"),
        generation: 1,
        group: "apps".into(),
        resource: "deployments".into(),
        subresource: None,
        namespace: Some(ns.into()),
        verb: "patch",
    }
}

#[test]
fn access_is_asked_once_kept_a_while_and_asked_again_when_old() {
    let mut cache = AccessCache::default();
    let t0 = Instant::now();
    let q = question("payments");
    // First look: nothing to show, ask.
    assert_eq!(cache.lookup(&q, t0), (None, true));
    // While asking: do not ask again.
    assert_eq!(cache.lookup(&q, t0 + Duration::from_secs(1)), (None, false));
    // An answer that never came is asked again.
    assert_eq!(cache.lookup(&q, t0 + ACCESS_TIMEOUT), (None, true));
    let denied = Answer::Denied("no".into());
    cache.answer(q.clone(), denied.clone(), t0);
    assert_eq!(
        cache.lookup(&q, t0 + Duration::from_secs(60)),
        (Some(denied.clone()), false)
    );
    // Old: still shown while it is asked again, and not asked twice.
    assert_eq!(
        cache.lookup(&q, t0 + ACCESS_TTL),
        (Some(denied.clone()), true)
    );
    assert_eq!(
        cache.lookup(&q, t0 + ACCESS_TTL),
        (Some(denied.clone()), false)
    );
    // Other namespaces are separate questions, and so are subresources.
    assert_eq!(cache.lookup(&question("web"), t0), (None, true));
    let exec = AccessQuestion {
        subresource: Some("exec"),
        ..q.clone()
    };
    assert_eq!(cache.lookup(&exec, t0), (None, true));
    // A failed question is asked again soon, not after the full TTL.
    let other = question("other");
    assert_eq!(cache.lookup(&other, t0), (None, true));
    cache.answer(other.clone(), Answer::Unknown, t0);
    assert_eq!(
        cache.lookup(&other, t0 + Duration::from_secs(1)),
        (Some(Answer::Unknown), false)
    );
    assert_eq!(
        cache.lookup(&other, t0 + ACCESS_TIMEOUT),
        (Some(Answer::Unknown), true)
    );
    // A new connection asks anew, and its first answer drops those of
    // older connections.
    let reconnected = AccessQuestion {
        generation: 2,
        ..q.clone()
    };
    assert_eq!(cache.lookup(&reconnected, t0), (None, true));
    cache.answer(reconnected.clone(), Answer::Allowed, t0);
    assert!(cache.entries.keys().all(|k| k.generation == 2));
    assert_eq!(
        cache.lookup(&reconnected, t0),
        (Some(Answer::Allowed), false)
    );
}

#[test]
fn refusals_read_as_sentences() {
    assert_eq!(
        capitalized("pods \"web\" is forbidden"),
        "Pods \"web\" is forbidden"
    );
    assert_eq!(capitalized("éclair"), "Éclair");
    assert_eq!(capitalized(""), "");
}

#[test]
fn update_body_requires_uid_rv_and_matching_target() {
    let key = ObjectKey::new(ClusterId::new("a"), Kind::ConfigMap, Some("default"), "cfg");
    let ok = serde_json::json!({
        "metadata": {
            "name": "cfg",
            "namespace": "default",
            "uid": "u-1",
            "resourceVersion": "42"
        }
    });
    assert!(validate_update_body(&key, &ok).is_ok());

    let missing_uid = serde_json::json!({
        "metadata": {"name": "cfg", "namespace": "default", "resourceVersion": "42"}
    });
    assert!(validate_update_body(&key, &missing_uid).is_err());

    let wrong_name = serde_json::json!({
        "metadata": {
            "name": "other",
            "namespace": "default",
            "uid": "u-1",
            "resourceVersion": "42"
        }
    });
    assert!(validate_update_body(&key, &wrong_name).is_err());

    let wrong_ns = serde_json::json!({
        "metadata": {
            "name": "cfg",
            "namespace": "other",
            "uid": "u-1",
            "resourceVersion": "42"
        }
    });
    assert!(validate_update_body(&key, &wrong_ns).is_err());
}

#[test]
fn provider_stop_runs_on_disconnect_and_manager_drop() {
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use orrery_connect::{BoxFuture, ProviderError, ProviderStatus, ProxyUrl};

    struct CountingProvider {
        starts: AtomicUsize,
        stops: AtomicUsize,
        fail_auth: bool,
    }

    impl ConnectionProvider for CountingProvider {
        fn name(&self) -> &str {
            "Counting"
        }
        fn start(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
            Box::pin(async move {
                self.starts.fetch_add(1, Ordering::SeqCst);
                if self.fail_auth {
                    Err(ProviderError::SignInRequired("token expired".into()))
                } else {
                    Ok(())
                }
            })
        }
        fn stop(&self) -> BoxFuture<'_, ()> {
            Box::pin(async move {
                self.stops.fetch_add(1, Ordering::SeqCst);
            })
        }
        fn status(&self) -> ProviderStatus {
            ProviderStatus::Ready
        }
        fn login(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
            Box::pin(async { Ok(()) })
        }
        fn proxy_url(&self) -> Option<ProxyUrl> {
            None
        }
    }

    let yaml = r#"
apiVersion: v1
kind: Config
clusters:
- name: c
  cluster: {server: "https://127.0.0.1:1"}
contexts:
- name: dev
  context: {cluster: c, user: u}
users:
- name: u
  user: {token: t}
"#;
    let provider = Arc::new(CountingProvider {
        starts: AtomicUsize::new(0),
        stops: AtomicUsize::new(0),
        fail_auth: true,
    });
    let set = kubeconfig::from_yaml(yaml, Path::new("inline")).unwrap();
    let manager = {
        let p = provider.clone();
        ClusterManager::start_with_providers(set, move |_| p.clone())
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && provider.stops.load(Ordering::SeqCst) == 0 {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        provider.starts.load(Ordering::SeqCst) >= 1,
        "provider.start() should be called on connect"
    );
    let stops_after_auth_fail = provider.stops.load(Ordering::SeqCst);
    assert!(
        stops_after_auth_fail >= 1,
        "provider.stop() should be called on AuthExpired"
    );
    drop(manager);
    assert!(
        provider.stops.load(Ordering::SeqCst) > stops_after_auth_fail,
        "provider.stop() should be called when ClusterManager drops"
    );
}

#[tokio::test]
async fn shutdown_is_non_blocking_and_async_drop_does_not_panic() {
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use orrery_connect::{BoxFuture, ProviderError, ProviderStatus, ProxyUrl};

    struct SlowProvider {
        stops: AtomicUsize,
    }

    impl ConnectionProvider for SlowProvider {
        fn name(&self) -> &str {
            "Slow"
        }
        fn start(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
            Box::pin(async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok(())
            })
        }
        fn stop(&self) -> BoxFuture<'_, ()> {
            Box::pin(async move {
                self.stops.fetch_add(1, Ordering::SeqCst);
            })
        }
        fn status(&self) -> ProviderStatus {
            ProviderStatus::Starting
        }
        fn login(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
            Box::pin(async { Ok(()) })
        }
        fn proxy_url(&self) -> Option<ProxyUrl> {
            None
        }
    }

    let yaml = r#"
apiVersion: v1
kind: Config
clusters:
- name: c
  cluster: {server: "https://127.0.0.1:1"}
contexts:
- name: dev
  context: {cluster: c, user: u}
users:
- name: u
  user: {token: t}
"#;
    let provider = Arc::new(SlowProvider {
        stops: AtomicUsize::new(0),
    });
    let set = kubeconfig::from_yaml(yaml, Path::new("inline")).unwrap();
    let manager = {
        let p = provider.clone();
        ClusterManager::start_with_providers(set, move |_| p.clone())
    };
    let rx = manager.shutdown();
    tokio::time::timeout(Duration::from_secs(2), rx)
        .await
        .expect("shutdown should finish promptly")
        .expect("shutdown channel should resolve");
    let after_shutdown = provider.stops.load(Ordering::SeqCst);
    assert!(
        after_shutdown >= 1,
        "shutdown() should invoke provider.stop()"
    );
    // Dropping inside an async Tokio runtime must not panic and must still run teardown.
    drop(manager);
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && provider.stops.load(Ordering::SeqCst) <= after_shutdown {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        provider.stops.load(Ordering::SeqCst) > after_shutdown,
        "async Drop should invoke provider.stop() without panicking"
    );
}

#[tokio::test]
async fn apply_kubeconfig_adds_updates_removes_and_keeps_unchanged_sessions() {
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use orrery_connect::{BoxFuture, ConnectionProvider, ProviderError, ProviderStatus, ProxyUrl};
    use orrery_core::{Object, ObjectData};

    struct CountingProvider {
        stops: AtomicUsize,
    }

    impl ConnectionProvider for CountingProvider {
        fn name(&self) -> &str {
            "Test"
        }
        fn start(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
            Box::pin(async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok(())
            })
        }
        fn stop(&self) -> BoxFuture<'_, ()> {
            Box::pin(async move {
                self.stops.fetch_add(1, Ordering::SeqCst);
            })
        }
        fn status(&self) -> ProviderStatus {
            ProviderStatus::Starting
        }
        fn login(&self) -> BoxFuture<'_, Result<(), ProviderError>> {
            Box::pin(async { Ok(()) })
        }
        fn proxy_url(&self) -> Option<ProxyUrl> {
            None
        }
    }

    let initial = r#"
apiVersion: v1
kind: Config
clusters:
- name: c-keep
  cluster: {server: "https://127.0.0.1:1"}
- name: c-edit
  cluster: {server: "https://127.0.0.1:2"}
- name: c-drop
  cluster: {server: "https://127.0.0.1:3"}
contexts:
- name: keep
  context: {cluster: c-keep, user: u1}
- name: edit
  context: {cluster: c-edit, user: u1}
- name: drop
  context: {cluster: c-drop, user: u1}
users:
- name: u1
  user: {token: t1}
"#;
    let updated = r#"
apiVersion: v1
kind: Config
clusters:
- name: c-keep
  cluster: {server: "https://127.0.0.1:1"}
- name: c-edit
  cluster: {server: "https://127.0.0.1:22"}
- name: c-new
  cluster: {server: "https://127.0.0.1:4"}
contexts:
- name: keep
  context: {cluster: c-keep, user: u1}
- name: edit
  context: {cluster: c-edit, user: u1}
- name: added
  context: {cluster: c-new, user: u1}
users:
- name: u1
  user: {token: t1}
"#;

    let provider = Arc::new(CountingProvider {
        stops: AtomicUsize::new(0),
    });
    let set1 = kubeconfig::from_yaml(initial, Path::new("a.yaml")).unwrap();
    let manager = {
        let p = provider.clone();
        ClusterManager::start_with_providers(set1, move |_| p.clone())
    };
    let keep_before = manager.session(&ClusterId::new("keep")).unwrap();
    let edit_before = manager.session(&ClusterId::new("edit")).unwrap();
    // Seed store objects, production unlock, and RBAC cache for both replaced and removed clusters.
    let drop_id = ClusterId::new("drop");
    let edit_id = ClusterId::new("edit");
    let keep_id = ClusterId::new("keep");
    let drop_key = ObjectKey::new(drop_id.clone(), Kind::ConfigMap, Some("ns"), "cm");
    let edit_key = ObjectKey::new(edit_id.clone(), Kind::ConfigMap, Some("ns"), "cm");
    for key in [&drop_key, &edit_key] {
        manager.store().upsert(Object {
            key: key.clone(),
            uid: "u".into(),
            resource_version: "1".into(),
            created: None,
            labels: vec![],
            owners: vec![],
            data: ObjectData::Meta,
        });
    }
    manager.allow_changes(&drop_id);
    manager.allow_changes(&edit_id);
    manager.allow_changes(&keep_id);
    {
        let mut cache = manager.access.lock().unwrap();
        let now = Instant::now();
        for cluster in [&drop_id, &edit_id, &keep_id] {
            let mut q = question("ns");
            q.cluster = cluster.clone();
            cache.answer(q, Answer::Allowed, now);
        }
    }
    assert!(manager.store().get(&drop_key).is_some());
    assert!(manager.store().get(&edit_key).is_some());

    let rx = manager.subscribe_clusters();
    let set2 = kubeconfig::from_yaml(updated, Path::new("a.yaml")).unwrap();
    let summary = manager.apply_kubeconfig(set2).await;

    assert_eq!(summary.added, 1);
    assert_eq!(summary.removed, 1);
    assert_eq!(summary.updated, 1);
    assert_eq!(summary.total, 3);
    assert!(summary.errors.is_empty());
    assert!(rx.has_changed().unwrap());

    // Unchanged session was kept intact; edited session was replaced.
    let keep_after = manager.session(&keep_id).unwrap();
    let edit_after = manager.session(&edit_id).unwrap();
    assert!(Arc::ptr_eq(&keep_before, &keep_after));
    assert!(!Arc::ptr_eq(&edit_before, &edit_after));
    assert!(manager.session(&ClusterId::new("added")).is_some());
    assert!(manager.session(&drop_id).is_none());
    // Both replaced and removed clusters purged store objects, unlock state, and RBAC cache.
    assert!(manager.store().get(&drop_key).is_none());
    assert!(manager.store().get(&edit_key).is_none());
    assert!(!manager.changes_allowed(&drop_id));
    assert!(!manager.changes_allowed(&edit_id));
    assert!(manager.changes_allowed(&keep_id));
    {
        let cache = manager.access.lock().unwrap();
        assert!(cache.entries.keys().all(|k| k.cluster == keep_id));
        assert_eq!(cache.entries.len(), 1);
    }
    // Both the replaced and removed sessions stopped their providers.
    assert_eq!(provider.stops.load(Ordering::SeqCst), 2);

    // A transient parse error with zero contexts does not wipe active sessions.
    let broken = kubeconfig::KubeconfigSet {
        errors: vec![(Path::new("a.yaml").to_path_buf(), "unexpected EOF".into())],
        ..Default::default()
    };
    let broken_summary = manager.apply_kubeconfig(broken).await;
    assert_eq!(broken_summary.removed, 0);
    assert_eq!(broken_summary.total, 3);
    assert_eq!(broken_summary.errors.len(), 1);
    assert!(manager.session(&keep_id).is_some());
    assert_eq!(manager.kubeconfig_errors().len(), 1);
}
