use super::watch::{prune_helm_cache, publish_helm_row, resolve_helm_chart, take_due_helm_retries};
use super::*;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use kube::runtime::watcher::Event;
use orrery_core::ObjectKey;
use std::sync::atomic::AtomicUsize;

fn session() -> Arc<ClusterSession> {
    let shared = Arc::new(Shared {
        store: Arc::new(Store::new()),
        info_tx: sync_watch::channel(0).0,
    });
    let entry = ContextEntry {
        name: "test".into(),
        cluster: "test".into(),
        server: "https://127.0.0.1:1".into(),
        user: "test".into(),
        namespace: None,
        exec: None,
        source: "test".into(),
    };
    ClusterSession::new(
        entry,
        Kubeconfig::default(),
        Arc::new(orrery_connect::Direct::new()),
        shared,
        Handle::current(),
    )
}

fn pod(name: &str) -> Pod {
    serde_json::from_value(serde_json::json!({
        "metadata": {"name": name, "namespace": "ns", "uid": name},
        "spec": {"containers": [{"name": "c"}]},
        "status": {"phase": "Running"}
    }))
    .unwrap()
}

fn names(s: &ClusterSession) -> Vec<String> {
    let mut v: Vec<String> = s
        .shared
        .store
        .list(std::slice::from_ref(&s.id), Kind::Pod)
        .iter()
        .map(|o| o.name().to_string())
        .collect();
    v.sort();
    v
}

async fn drive_events(s: &Arc<ClusterSession>, events: Vec<Result<Event<Pod>, watcher::Error>>) {
    let id = s.id.clone();
    s.clone()
        .drive(Kind::Pod, futures::stream::iter(events), move |p: &Pod| {
            convert::pod(&id, p)
        })
        .await;
}

async fn notified(n: &Notify) -> bool {
    tokio::time::timeout(Duration::from_millis(50), n.notified())
        .await
        .is_ok()
}

#[tokio::test]
async fn delete_and_recreate_in_one_chunk_keeps_the_object() {
    let s = session();
    // All events are ready at once, so they arrive as one chunk.
    drive_events(
        &s,
        vec![
            Ok(Event::Init),
            Ok(Event::InitApply(pod("db-0"))),
            Ok(Event::InitApply(pod("db-1"))),
            Ok(Event::InitDone),
            // db-0 recreated, db-1 created again then deleted.
            Ok(Event::Delete(pod("db-0"))),
            Ok(Event::Apply(pod("db-0"))),
            Ok(Event::Apply(pod("db-1"))),
            Ok(Event::Delete(pod("db-1"))),
            Ok(Event::Apply(pod("db-2"))),
        ],
    )
    .await;
    assert_eq!(names(&s), ["db-0", "db-2"]);
}

#[tokio::test]
async fn connection_errors_ask_for_a_health_check_not_a_reconnect() {
    let s = session();
    drive_events(
        &s,
        vec![Err(watcher::Error::WatchFailed(
            kube::Error::LinesCodecMaxLineLengthExceeded,
        ))],
    )
    .await;
    assert!(notified(&s.check).await, "health check requested");
    assert!(!notified(&s.wake).await, "no forced reconnect");
    let status = s.shared.store.status(&s.id, Kind::Pod).unwrap();
    assert!(status.error.is_some());

    // Recovering from a transient connection error clears the bucket error
    // even though it was not recorded in `watch_errors`.
    drive_events(&s, vec![Ok(Event::Apply(pod("p0")))]).await;
    assert!(
        s.shared
            .store
            .status(&s.id, Kind::Pod)
            .unwrap()
            .error
            .is_none()
    );

    // An API error on one kind only degrades that kind, and recovery clears it.
    let status = kube::core::Status::failure("gone", "Expired").with_code(410);
    drive_events(&s, vec![Err(watcher::Error::WatchError(Box::new(status)))]).await;
    assert!(!notified(&s.check).await);
    assert!(!notified(&s.wake).await);
    assert!(s.watch_errors.lock().unwrap().contains_key(&Kind::Pod));
    drive_events(&s, vec![Ok(Event::Apply(pod("p")))]).await;
    assert!(!s.watch_errors.lock().unwrap().contains_key(&Kind::Pod));
    assert!(
        s.shared
            .store
            .status(&s.id, Kind::Pod)
            .unwrap()
            .error
            .is_none()
    );
}

fn helm_meta() -> ObjectMeta {
    serde_json::from_value(serde_json::json!({
        "name": "sh.helm.release.v1.web.v2", "namespace": "payments",
        "labels": {"name": "web", "owner": "helm", "status": "deployed", "version": "2"}
    }))
    .unwrap()
}

fn chart_of(store: &Store, key: &ObjectKey) -> Option<String> {
    let o = store.get(key)?;
    match o.generic()?.fields.get(1)? {
        orrery_core::generic::FieldValue::Mono(c) => Some(c.clone()),
        _ => None,
    }
}

#[tokio::test]
async fn helm_chart_survives_a_late_watch_row() {
    let store = Arc::new(Store::new());
    let c = ClusterId::new("test");
    let meta = helm_meta();
    let chart = crate::helm::ChartMeta {
        name: "web".into(),
        version: "1.4.0".into(),
        app_version: Some("2.0".into()),
    };
    let with_chart = crate::generic::helm_release(&c, &meta, Some(&chart));
    let without = crate::generic::helm_release(&c, &meta, None);
    let key = with_chart.key.clone();

    // The fetch finishes before the watch has applied the row ...
    let task = tokio::spawn({
        let (store, key, row) = (store.clone(), key.clone(), with_chart.clone());
        async move { publish_helm_row(&store, &key, row, Duration::from_millis(10)).await }
    });
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert!(
        store.get(&key).is_none(),
        "rows are never created by the fetcher"
    );
    // ... then the watch applies its chart-less row.
    store.apply_batch(vec![without.clone()], vec![]);
    task.await.unwrap();
    assert_eq!(chart_of(&store, &key).as_deref(), Some("web-1.4.0"));

    // A stale chart-less row applied right after the fetcher's update is
    // overwritten again.
    store.apply_batch(vec![without.clone()], vec![]);
    let task = tokio::spawn({
        let (store, key, row) = (store.clone(), key.clone(), with_chart.clone());
        async move { publish_helm_row(&store, &key, row, Duration::from_millis(10)).await }
    });
    tokio::time::sleep(Duration::from_millis(5)).await;
    store.apply_batch(vec![without], vec![]);
    task.await.unwrap();
    assert_eq!(chart_of(&store, &key).as_deref(), Some("web-1.4.0"));

    // A release deleted before its row appeared is not resurrected.
    let gone = ObjectKey::new(c.clone(), Kind::HelmChartRelease, Some("payments"), "x");
    let mut row = with_chart.clone();
    row.key = gone.clone();
    publish_helm_row(&store, &gone, row, Duration::from_millis(1)).await;
    assert!(store.get(&gone).is_none());
}

#[test]
fn helm_chart_cache_retries_transient_failures_and_evicts_stale() {
    let now = Instant::now();
    let mut cache = HashMap::new();
    let key = ("ns".to_string(), "rel-v1".to_string());

    // First lookup schedules fetch and marks Fetching.
    assert_eq!(
        resolve_helm_chart(&mut cache, &key, false, now),
        (None, true)
    );
    assert_eq!(
        resolve_helm_chart(&mut cache, &key, false, now),
        (None, false)
    );

    // Transient failure suppresses retries until retry_after passes, and
    // timer-driven retries pick up due entries (capped by attempts).
    let retry_after = now + Duration::from_secs(30);
    cache.insert(
        key.clone(),
        HelmChartEntry::Failed {
            retry_after,
            attempts: 1,
        },
    );
    assert_eq!(
        resolve_helm_chart(&mut cache, &key, false, now + Duration::from_secs(10)),
        (None, false)
    );
    assert!(take_due_helm_retries(&mut cache, now + Duration::from_secs(10)).is_empty());
    assert_eq!(
        take_due_helm_retries(&mut cache, retry_after),
        vec![key.clone()]
    );
    assert_eq!(cache.get(&key), Some(&HelmChartEntry::Fetching(1)));

    // Exhausted retries are not re-queued by the timer.
    cache.insert(
        key.clone(),
        HelmChartEntry::Failed {
            retry_after,
            attempts: 3,
        },
    );
    assert!(take_due_helm_retries(&mut cache, retry_after).is_empty());

    // Loaded metadata is served without refetching.
    let meta = crate::helm::ChartMeta {
        name: "web".into(),
        version: "1.0.0".into(),
        app_version: None,
    };
    cache.insert(key.clone(), HelmChartEntry::Loaded(meta.clone()));
    assert_eq!(
        resolve_helm_chart(&mut cache, &key, false, now),
        (Some(meta.clone()), false)
    );

    // Superseded revisions are evicted instead of kept forever.
    assert_eq!(
        resolve_helm_chart(&mut cache, &key, true, now),
        (None, false)
    );
    assert!(!cache.contains_key(&key));

    // Cache pruning waits until synced, preserves Fetching and live entries,
    // drops deleted entries, and raises the high-water threshold.
    let store = Store::new();
    let c = ClusterId::new("test");
    let row = crate::generic::helm_release(&c, &helm_meta(), Some(&meta));
    let live_key = (row.namespace().to_string(), row.name().to_string());
    let dead_key = (
        "payments".to_string(),
        "sh.helm.release.v1.old.v1".to_string(),
    );
    let fetching_key = (
        "payments".to_string(),
        "sh.helm.release.v1.new.v1".to_string(),
    );
    store.upsert(row.clone()); // unsynced bucket -> prune is a no-op
    let charts: HelmCharts = Arc::new(Mutex::new(HashMap::from([
        (live_key.clone(), HelmChartEntry::Loaded(meta.clone())),
        (dead_key.clone(), HelmChartEntry::Loaded(meta)),
        (fetching_key.clone(), HelmChartEntry::Fetching(0)),
    ])));
    let threshold = AtomicUsize::new(1);
    prune_helm_cache(&charts, &store, &c, &live_key, &threshold, 1);
    assert!(charts.lock().unwrap().contains_key(&dead_key));

    // Once synced, stale entry is removed while live and Fetching stay.
    store.replace_all(&c, Kind::HelmChartRelease, vec![row]);
    prune_helm_cache(&charts, &store, &c, &live_key, &threshold, 1);
    let guard = charts.lock().unwrap();
    assert!(guard.contains_key(&live_key));
    assert!(guard.contains_key(&fetching_key));
    assert!(!guard.contains_key(&dead_key));
    assert_eq!(threshold.load(Ordering::Relaxed), 4);
}
