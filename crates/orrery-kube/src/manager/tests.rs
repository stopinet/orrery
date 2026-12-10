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
