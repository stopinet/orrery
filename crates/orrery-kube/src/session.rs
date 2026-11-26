//! One `ClusterSession` per kubeconfig context.
//!
//! Each session owns its own kube-rs `Client` (auth, TLS, proxy), connection
//! provider, discovery result, watches and pollers. All of it runs on the shared
//! tokio runtime; nothing here ever blocks the UI or another session.

use std::collections::HashMap;
use std::fmt::Debug;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use futures::{Stream, StreamExt};
use k8s_openapi::api::apps::v1::{DaemonSet, Deployment, ReplicaSet, StatefulSet};
use k8s_openapi::api::batch::v1::{CronJob, Job};
use k8s_openapi::api::core::v1::{
    ConfigMap, Event as KEvent, Namespace, Node, Pod, Secret, Service,
};
use k8s_openapi::api::networking::v1::Ingress;
use kube::api::{Api, ListParams};
use kube::config::{KubeConfigOptions, Kubeconfig};
use kube::core::{ApiResource, DynamicObject, GroupVersionKind, PartialObjectMeta};
use kube::runtime::WatchStreamExt as _;
use kube::runtime::watcher::{self, Event};
use kube::{Client, Config};
use orrery_connect::{ConnectionProvider, ProviderError};
use orrery_core::store::Usage;
use orrery_core::{ClusterId, ClusterInfo, Kind, Object, ObjectKey, SessionState, Store};
use serde::de::DeserializeOwned;
use tokio::runtime::Handle;
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;

use crate::convert;
use crate::kubeconfig::{ContextEntry, guess_distribution};

/// Watches stop after this long without being touched by a visible view.
pub const IDLE_WATCH_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// Metrics poll interval.
pub const METRICS_INTERVAL: Duration = Duration::from_secs(15);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HEALTH_INTERVAL: Duration = Duration::from_secs(30);

pub(crate) struct Shared {
    pub store: Arc<Store>,
    /// Bumped whenever any ClusterInfo changes.
    pub info_tx: watch::Sender<u64>,
}

impl Shared {
    pub fn notify_info(&self) {
        self.info_tx.send_modify(|v| *v += 1);
    }
}

struct WatchHandle {
    task: Option<JoinHandle<()>>,
    last_touch: Instant,
}

#[derive(Default, Clone)]
pub(crate) struct Discovered {
    pub flux: HashMap<Kind, ApiResource>,
    pub metrics: bool,
}

pub struct ClusterSession {
    pub id: ClusterId,
    pub entry: ContextEntry,
    provider: Arc<dyn ConnectionProvider>,
    kubeconfig: Kubeconfig,
    info: Mutex<ClusterInfo>,
    client: RwLock<Option<Client>>,
    discovered: RwLock<Discovered>,
    watches: Mutex<HashMap<Kind, WatchHandle>>,
    watch_errors: Mutex<HashMap<Kind, String>>,
    /// Bumped on every (re)connect; tasks of an older generation stop.
    generation: AtomicU64,
    wake: Notify,
    /// Wakes the metrics poller when pods or nodes become visible.
    metrics_wake: Notify,
    shared: Arc<Shared>,
    handle: Handle,
}

/// `error: cause: root cause`, without repeating identical messages.
pub fn error_chain(err: &dyn std::error::Error) -> String {
    let mut parts: Vec<String> = vec![err.to_string()];
    let mut source = err.source();
    while let Some(e) = source {
        let msg = e.to_string();
        if !parts.iter().any(|p| p.contains(&msg)) {
            parts.push(msg);
        }
        source = e.source();
    }
    parts.join(": ")
}

/// How a failure should be shown.
pub fn classify(err: &kube::Error) -> (SessionState, String) {
    match err {
        kube::Error::Api(s) if s.code == 401 => (
            SessionState::AuthExpired,
            "credentials rejected (401)".into(),
        ),
        kube::Error::Api(s) if s.code == 403 => {
            (SessionState::Degraded, format!("forbidden: {}", s.message))
        }
        kube::Error::Api(s) => (
            SessionState::Degraded,
            format!("API error {}: {}", s.code, s.message),
        ),
        kube::Error::Auth(e) => (
            SessionState::AuthExpired,
            format!("authentication failed: {e}"),
        ),
        kube::Error::InferKubeconfig(e) => (SessionState::AuthExpired, format!("kubeconfig: {e}")),
        kube::Error::HyperError(e) => (
            SessionState::Offline,
            format!("cannot reach API server: {e}"),
        ),
        kube::Error::Service(e) => (
            SessionState::Offline,
            format!("cannot reach API server: {e}"),
        ),
        other => (SessionState::Offline, other.to_string()),
    }
}

fn watcher_err(err: &watcher::Error) -> (SessionState, String) {
    match err {
        watcher::Error::InitialListFailed(e)
        | watcher::Error::WatchStartFailed(e)
        | watcher::Error::WatchFailed(e) => classify(e),
        watcher::Error::WatchError(s) => (
            SessionState::Degraded,
            format!("watch error {}: {}", s.code, s.message),
        ),
        other => (SessionState::Degraded, other.to_string()),
    }
}

/// Built-in kinds: (group, version, plural).
pub fn builtin_resource(kind: Kind) -> Option<ApiResource> {
    let (g, v, plural) = match kind {
        Kind::Pod => ("", "v1", "pods"),
        Kind::Deployment => ("apps", "v1", "deployments"),
        Kind::ReplicaSet => ("apps", "v1", "replicasets"),
        Kind::DaemonSet => ("apps", "v1", "daemonsets"),
        Kind::StatefulSet => ("apps", "v1", "statefulsets"),
        Kind::Job => ("batch", "v1", "jobs"),
        Kind::CronJob => ("batch", "v1", "cronjobs"),
        Kind::Node => ("", "v1", "nodes"),
        Kind::Namespace => ("", "v1", "namespaces"),
        Kind::Event => ("", "v1", "events"),
        Kind::Service => ("", "v1", "services"),
        Kind::Ingress => ("networking.k8s.io", "v1", "ingresses"),
        Kind::ConfigMap => ("", "v1", "configmaps"),
        Kind::Secret => ("", "v1", "secrets"),
        _ => return None,
    };
    Some(ApiResource::from_gvk_with_plural(
        &GroupVersionKind::gvk(g, v, kind.kind_name()),
        plural,
    ))
}

impl ClusterSession {
    pub(crate) fn new(
        entry: ContextEntry,
        kubeconfig: Kubeconfig,
        provider: Arc<dyn ConnectionProvider>,
        shared: Arc<Shared>,
        handle: Handle,
    ) -> Arc<Self> {
        let id = ClusterId::new(&entry.name);
        let mut info = ClusterInfo::new(id.clone());
        info.server = entry.server.clone();
        info.user = entry.user.clone();
        info.default_namespace = entry.namespace.clone();
        info.provider = provider.name().to_string();
        info.source = entry.source.display().to_string();
        info.distribution = guess_distribution(&entry.server, "");
        Arc::new(Self {
            id,
            entry,
            provider,
            kubeconfig,
            info: Mutex::new(info),
            client: RwLock::new(None),
            discovered: RwLock::new(Discovered::default()),
            watches: Mutex::new(HashMap::new()),
            watch_errors: Mutex::new(HashMap::new()),
            generation: AtomicU64::new(0),
            wake: Notify::new(),
            metrics_wake: Notify::new(),
            shared,
            handle,
        })
    }

    pub fn info(&self) -> ClusterInfo {
        self.info.lock().unwrap().clone()
    }

    pub fn client(&self) -> Option<Client> {
        self.client.read().unwrap().clone()
    }

    pub(crate) fn discovered(&self) -> Discovered {
        self.discovered.read().unwrap().clone()
    }

    fn update_info(&self, f: impl FnOnce(&mut ClusterInfo)) {
        {
            let mut info = self.info.lock().unwrap();
            f(&mut info);
        }
        self.shared.notify_info();
    }

    fn set_state(&self, state: SessionState, message: Option<String>) {
        let changed = {
            let info = self.info.lock().unwrap();
            info.state != state || info.message != message
        };
        if changed {
            if state != SessionState::Live {
                tracing::info!(cluster = %self.id, ?state, message = message.as_deref().unwrap_or(""), "session state");
            }
            self.update_info(|i| {
                i.state = state;
                i.message = message;
            });
        }
    }

    /// Recomputes Live/Degraded from watch errors while connected.
    fn refresh_connected_state(&self) {
        let errors = self.watch_errors.lock().unwrap();
        let state = self.info.lock().unwrap().state;
        if !state.is_usable() {
            return;
        }
        if errors.is_empty() {
            drop(errors);
            self.set_state(SessionState::Live, None);
        } else {
            let msg = errors
                .iter()
                .map(|(k, e)| format!("{}: {e}", k.title()))
                .collect::<Vec<_>>()
                .join("; ");
            drop(errors);
            self.set_state(SessionState::Degraded, Some(msg));
        }
    }

    /// Starts the supervisor loop (connect, health checks, reconnect with backoff).
    pub(crate) fn start(self: &Arc<Self>) {
        let this = self.clone();
        self.handle.spawn(async move { this.supervise().await });
    }

    /// Wake the supervisor to reconnect now.
    pub fn retry(&self) {
        self.set_state(SessionState::Connecting, None);
        self.wake.notify_one();
    }

    /// Runs the provider's sign-in, then reconnects. Exec plugins run again on connect.
    pub fn sign_in(self: &Arc<Self>) {
        let this = self.clone();
        self.handle.spawn(async move {
            if let Err(e) = this.provider.login().await {
                this.set_state(SessionState::AuthExpired, Some(e.to_string()));
                return;
            }
            this.retry();
        });
    }

    async fn supervise(self: Arc<Self>) {
        let mut backoff = Duration::from_secs(2);
        loop {
            match self.connect().await {
                Ok(()) => {
                    backoff = Duration::from_secs(2);
                    // Health loop until failure or forced retry.
                    loop {
                        self.refresh_counts().await;
                        let woke = tokio::select! {
                            _ = tokio::time::sleep(HEALTH_INTERVAL) => false,
                            _ = self.wake.notified() => true,
                        };
                        if woke {
                            break;
                        }
                        let Some(client) = self.client() else { break };
                        match tokio::time::timeout(CONNECT_TIMEOUT, client.apiserver_version())
                            .await
                        {
                            Ok(Ok(_)) => self.refresh_connected_state(),
                            Ok(Err(e)) => {
                                let (state, msg) = classify(&e);
                                if state == SessionState::Degraded {
                                    self.set_state(state, Some(msg));
                                    continue;
                                }
                                self.set_state(state, Some(msg));
                                break;
                            }
                            Err(_) => {
                                self.set_state(
                                    SessionState::Offline,
                                    Some("API server timed out".into()),
                                );
                                break;
                            }
                        }
                    }
                }
                Err((state, msg)) => {
                    self.set_state(state, Some(msg));
                    if state == SessionState::AuthExpired {
                        // Wait for the user to sign in again.
                        self.wake.notified().await;
                        continue;
                    }
                    tokio::select! {
                        _ = tokio::time::sleep(backoff) => {},
                        _ = self.wake.notified() => {},
                    }
                    backoff = (backoff * 2).min(Duration::from_secs(60));
                }
            }
        }
    }

    async fn connect(self: &Arc<Self>) -> Result<(), (SessionState, String)> {
        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        {
            let state = self.info.lock().unwrap().state;
            if state != SessionState::Connecting && !state.is_usable() {
                self.set_state(SessionState::Connecting, None);
            }
        }
        self.provider.start().await.map_err(|e| match e {
            ProviderError::SignInRequired(m) => (SessionState::AuthExpired, m),
            other => (SessionState::Offline, other.to_string()),
        })?;

        let opts = KubeConfigOptions {
            context: Some(self.entry.name.clone()),
            cluster: None,
            user: None,
        };
        let mut config = Config::from_custom_kubeconfig(self.kubeconfig.clone(), &opts)
            .await
            .map_err(|e| (SessionState::AuthExpired, format!("kubeconfig: {e}")))?;
        // kube-rs always receives its proxy from the connection provider.
        if let Some(proxy) = self.provider.proxy_url() {
            config.proxy_url = Some(
                proxy
                    .as_str()
                    .parse()
                    .map_err(|e| (SessionState::Offline, format!("proxy url: {e}")))?,
            );
        }
        config.connect_timeout = Some(CONNECT_TIMEOUT);
        let client = Client::try_from(config).map_err(|e| classify(&e))?;
        let version = match tokio::time::timeout(CONNECT_TIMEOUT, client.apiserver_version()).await
        {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => return Err(classify(&e)),
            Err(_) => {
                return Err((
                    SessionState::Offline,
                    "API server did not answer within 10 s".into(),
                ));
            }
        };

        let discovered = discover(&client).await;
        tracing::info!(cluster = %self.id, version = %version.git_version, flux = discovered.flux.len(), metrics = discovered.metrics, "connected");
        *self.client.write().unwrap() = Some(client);
        *self.discovered.write().unwrap() = discovered.clone();
        self.watch_errors.lock().unwrap().clear();
        let dist = guess_distribution(&self.entry.server, &version.git_version);
        self.update_info(|i| {
            i.version = Some(version.git_version.clone());
            i.distribution = dist.or(i.distribution.take());
            i.flux = !discovered.flux.is_empty();
            let mut kinds: Vec<Kind> = discovered.flux.keys().copied().collect();
            kinds.sort();
            i.flux_kinds = kinds;
            i.discovered = true;
            i.metrics = discovered.metrics;
            i.state = SessionState::Live;
            i.message = None;
        });

        // (Re)start wanted watches with the new client.
        let wanted: Vec<Kind> = {
            let mut watches = self.watches.lock().unwrap();
            for w in watches.values_mut() {
                if let Some(t) = w.task.take() {
                    t.abort();
                }
            }
            watches.keys().copied().collect()
        };
        for kind in wanted {
            self.spawn_watch(kind);
        }
        if discovered.metrics {
            let this = self.clone();
            self.handle
                .spawn(async move { this.poll_metrics(generation).await });
        }
        Ok(())
    }

    async fn refresh_counts(&self) {
        let Some(client) = self.client() else { return };
        let nodes: Api<Node> = Api::all(client.clone());
        let pods: Api<Pod> = Api::all(client.clone());
        let events: Api<KEvent> = Api::all(client);
        let node_count = nodes
            .list_metadata(&ListParams::default())
            .await
            .ok()
            .map(|l| l.items.len());
        let pod_count = match pods.list_metadata(&ListParams::default().limit(1)).await {
            Ok(l) => {
                Some(l.items.len() + l.metadata.remaining_item_count.unwrap_or(0).max(0) as usize)
            }
            Err(_) => None,
        };
        let now = orrery_core::time::now_unix();
        let warnings = events
            .list(&ListParams::default().fields("type=Warning").limit(500))
            .await
            .ok()
            .map(|l| {
                l.items
                    .iter()
                    .map(|e| convert::event(&self.id, e))
                    .filter(|o| {
                        o.event()
                            .and_then(|e| e.last_seen)
                            .is_some_and(|t| now - t <= 3600)
                    })
                    .count()
            });
        self.update_info(|i| {
            i.nodes = node_count.or(i.nodes);
            i.pods = pod_count.or(i.pods);
            i.warnings = warnings.or(i.warnings);
        });
    }

    // ---------------------------------------------------------------- watches

    /// Marks `kind` as visible; starts its watch if needed.
    pub fn touch(self: &Arc<Self>, kind: Kind) {
        let start = {
            let mut watches = self.watches.lock().unwrap();
            match watches.get_mut(&kind) {
                Some(w) => {
                    w.last_touch = Instant::now();
                    w.task.is_none() && self.client().is_some()
                }
                None => {
                    watches.insert(
                        kind,
                        WatchHandle {
                            task: None,
                            last_touch: Instant::now(),
                        },
                    );
                    self.client().is_some()
                }
            }
        };
        if start {
            self.spawn_watch(kind);
            if matches!(kind, Kind::Pod | Kind::Node) {
                self.metrics_wake.notify_one();
            }
        }
    }

    pub fn is_watching(&self, kind: Kind) -> bool {
        self.watches
            .lock()
            .unwrap()
            .get(&kind)
            .is_some_and(|w| w.task.is_some())
    }

    /// Stops watches that have not been touched for `timeout`.
    pub(crate) fn reap_idle(&self, timeout: Duration) {
        let mut stopped = Vec::new();
        {
            let mut watches = self.watches.lock().unwrap();
            watches.retain(|kind, w| {
                if w.last_touch.elapsed() > timeout {
                    if let Some(t) = w.task.take() {
                        t.abort();
                    }
                    stopped.push(*kind);
                    false
                } else {
                    true
                }
            });
        }
        for kind in stopped {
            tracing::debug!(cluster = %self.id, ?kind, "stopping idle watch");
            self.watch_errors.lock().unwrap().remove(&kind);
            self.shared.store.clear_bucket(&self.id, kind);
        }
    }

    fn spawn_watch(self: &Arc<Self>, kind: Kind) {
        let Some(client) = self.client() else { return };
        let this = self.clone();
        let cfg = watcher::Config::default().page_size(500);
        let cid = self.id.clone();
        let task: Option<JoinHandle<()>> = match kind {
            Kind::Pod => Some(self.handle.spawn(this.drive(
                kind,
                watcher(Api::<Pod>::all(client), cfg),
                move |o| convert::pod(&cid, o),
            ))),
            Kind::Deployment => Some(self.handle.spawn(this.drive(
                kind,
                watcher(Api::<Deployment>::all(client), cfg),
                move |o| convert::deployment(&cid, o),
            ))),
            Kind::ReplicaSet => Some(self.handle.spawn(this.drive(
                kind,
                watcher(Api::<ReplicaSet>::all(client), cfg),
                move |o| convert::replicaset(&cid, o),
            ))),
            Kind::DaemonSet => Some(self.handle.spawn(this.drive(
                kind,
                watcher(Api::<DaemonSet>::all(client), cfg),
                move |o| convert::daemonset(&cid, o),
            ))),
            Kind::StatefulSet => Some(self.handle.spawn(this.drive(
                kind,
                watcher(Api::<StatefulSet>::all(client), cfg),
                move |o| convert::statefulset(&cid, o),
            ))),
            Kind::Job => Some(self.handle.spawn(this.drive(
                kind,
                watcher(Api::<Job>::all(client), cfg),
                move |o| convert::job(&cid, o),
            ))),
            Kind::CronJob => Some(self.handle.spawn(this.drive(
                kind,
                watcher(Api::<CronJob>::all(client), cfg),
                move |o| convert::cronjob(&cid, o),
            ))),
            Kind::Node => Some(self.handle.spawn(this.drive(
                kind,
                watcher(Api::<Node>::all(client), cfg),
                move |o| convert::node(&cid, o),
            ))),
            Kind::Namespace => Some(self.handle.spawn(this.drive(
                kind,
                watcher(Api::<Namespace>::all(client), cfg),
                move |o| convert::namespace(&cid, o),
            ))),
            Kind::Event => Some(self.handle.spawn(this.drive(
                kind,
                watcher(Api::<KEvent>::all(client), cfg),
                move |o| convert::event(&cid, o),
            ))),
            Kind::Service => Some(self.handle.spawn(this.drive(
                kind,
                watcher(Api::<Service>::all(client), cfg),
                move |o| convert::service(&cid, o),
            ))),
            Kind::Ingress => Some(self.handle.spawn(this.drive(
                kind,
                watcher(Api::<Ingress>::all(client), cfg),
                move |o| convert::ingress(&cid, o),
            ))),
            // Metadata-only: values never leave the cluster.
            Kind::ConfigMap => Some(self.handle.spawn(this.drive(
                kind,
                watcher(Api::<PartialObjectMeta<ConfigMap>>::all(client), cfg),
                move |o| convert::meta_only(&cid, Kind::ConfigMap, &o.metadata),
            ))),
            Kind::Secret => Some(self.handle.spawn(this.drive(
                kind,
                watcher(Api::<PartialObjectMeta<Secret>>::all(client), cfg),
                move |o| convert::meta_only(&cid, Kind::Secret, &o.metadata),
            ))),
            flux => {
                let ar = self.discovered().flux.get(&flux).cloned();
                ar.map(|ar| {
                    let api: Api<DynamicObject> = Api::all_with(client, &ar);
                    self.handle.spawn(this.drive(
                        flux,
                        watcher::watcher(api, cfg).default_backoff(),
                        move |o| convert::flux(&cid, flux, o),
                    ))
                })
            }
        };
        if let Some(task) = task {
            let mut watches = self.watches.lock().unwrap();
            let w = watches.entry(kind).or_insert(WatchHandle {
                task: None,
                last_touch: Instant::now(),
            });
            if let Some(old) = w.task.replace(task) {
                old.abort();
            }
        }
    }

    /// Feeds a watcher stream into the store, batching bursts.
    async fn drive<T, S, F>(self: Arc<Self>, kind: Kind, stream: S, convert: F)
    where
        T: Send + 'static,
        S: Stream<Item = Result<Event<T>, watcher::Error>> + Send + 'static,
        F: Fn(&T) -> Object + Send + 'static,
    {
        let store = self.shared.store.clone();
        let mut initial: Vec<Object> = Vec::new();
        let mut chunks = std::pin::pin!(stream.ready_chunks(512));
        while let Some(chunk) = chunks.next().await {
            let mut upserts = Vec::new();
            let mut removals: Vec<ObjectKey> = Vec::new();
            let mut error: Option<(SessionState, String)> = None;
            let mut ok = false;
            for ev in chunk {
                match ev {
                    Ok(Event::Init) => initial.clear(),
                    Ok(Event::InitApply(o)) => initial.push(convert(&o)),
                    Ok(Event::InitDone) => {
                        store.replace_all(&self.id, kind, std::mem::take(&mut initial));
                        ok = true;
                    }
                    Ok(Event::Apply(o)) => {
                        upserts.push(convert(&o));
                        ok = true;
                    }
                    Ok(Event::Delete(o)) => {
                        removals.push(convert(&o).key);
                        ok = true;
                    }
                    Err(e) => error = Some(watcher_err(&e)),
                }
            }
            store.apply_batch(upserts, removals);
            if let Some((state, msg)) = error {
                tracing::warn!(cluster = %self.id, ?kind, "watch error: {msg}");
                store.set_error(&self.id, kind, Some(msg.clone()));
                if state == SessionState::Degraded {
                    self.watch_errors.lock().unwrap().insert(kind, msg);
                    self.refresh_connected_state();
                } else {
                    // Connection-level failure: let the supervisor confirm and reconnect.
                    self.wake.notify_one();
                }
            } else if ok {
                let had = self.watch_errors.lock().unwrap().remove(&kind).is_some();
                if had {
                    store.set_error(&self.id, kind, None);
                    self.refresh_connected_state();
                }
            }
        }
    }

    // ---------------------------------------------------------------- metrics

    async fn poll_metrics(self: Arc<Self>, generation: u64) {
        let pod_ar = ApiResource::from_gvk_with_plural(
            &GroupVersionKind::gvk("metrics.k8s.io", "v1beta1", "PodMetrics"),
            "pods",
        );
        let node_ar = ApiResource::from_gvk_with_plural(
            &GroupVersionKind::gvk("metrics.k8s.io", "v1beta1", "NodeMetrics"),
            "nodes",
        );
        loop {
            if self.generation.load(Ordering::Acquire) != generation {
                return;
            }
            let wanted = {
                let w = self.watches.lock().unwrap();
                w.contains_key(&Kind::Pod) || w.contains_key(&Kind::Node)
            };
            if let (true, Some(client)) = (wanted, self.client()) {
                let pods: Api<DynamicObject> = Api::all_with(client.clone(), &pod_ar);
                match pods.list(&ListParams::default()).await {
                    Ok(list) => {
                        let mut map: orrery_core::store::ContainerUsage = HashMap::new();
                        for pm in &list.items {
                            let ns = pm.metadata.namespace.clone().unwrap_or_default();
                            let name = pm.metadata.name.clone().unwrap_or_default();
                            let containers = pm
                                .data
                                .get("containers")
                                .and_then(|c| c.as_array())
                                .map(|cs| {
                                    cs.iter()
                                        .map(|c| (str_at(c, "name"), usage_of(c.get("usage"))))
                                        .collect()
                                })
                                .unwrap_or_default();
                            map.insert((Arc::from(ns), Arc::from(name)), containers);
                        }
                        self.shared.store.set_pod_metrics(&self.id, map);
                    }
                    Err(e) => tracing::debug!(cluster = %self.id, "pod metrics: {e}"),
                }
                let nodes: Api<DynamicObject> = Api::all_with(client, &node_ar);
                if let Ok(list) = nodes.list(&ListParams::default()).await {
                    let map = list
                        .items
                        .iter()
                        .map(|nm| {
                            (
                                Arc::from(nm.metadata.name.clone().unwrap_or_default()),
                                usage_of(nm.data.get("usage")),
                            )
                        })
                        .collect();
                    self.shared.store.set_node_metrics(&self.id, map);
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(METRICS_INTERVAL) => {}
                _ = self.metrics_wake.notified() => {}
            }
        }
    }
}

fn str_at(v: &serde_json::Value, key: &str) -> String {
    v.get(key)
        .and_then(|x| x.as_str())
        .unwrap_or_default()
        .to_string()
}

fn usage_of(v: Option<&serde_json::Value>) -> Usage {
    let get = |k: &str| {
        v.and_then(|u| u.get(k))
            .and_then(|x| x.as_str())
            .unwrap_or("0")
    };
    Usage {
        cpu_milli: orrery_core::quantity::parse_cpu_milli(get("cpu")).unwrap_or(0),
        mem_bytes: orrery_core::quantity::parse_mem_bytes(get("memory")).unwrap_or(0),
    }
}

fn watcher<K>(
    api: Api<K>,
    cfg: watcher::Config,
) -> impl Stream<Item = Result<Event<K>, watcher::Error>> + Send
where
    K: kube::Resource + Clone + DeserializeOwned + Debug + Send + 'static,
{
    watcher::watcher(api, cfg).default_backoff()
}

/// Per-cluster discovery of the optional APIs Orrery uses (Flux, metrics).
async fn discover(client: &Client) -> Discovered {
    let mut d = Discovered::default();
    let Ok(groups) = client.list_api_groups().await else {
        return d;
    };
    for g in &groups.groups {
        let Some(pref) = g.preferred_version.as_ref().or(g.versions.first()) else {
            continue;
        };
        let version = pref.version.clone();
        match g.name.as_str() {
            "metrics.k8s.io" => d.metrics = true,
            "helm.toolkit.fluxcd.io"
            | "kustomize.toolkit.fluxcd.io"
            | "source.toolkit.fluxcd.io" => {
                let Ok(resources) = client.list_api_group_resources(&pref.group_version).await
                else {
                    continue;
                };
                for kind in Kind::FLUX {
                    let (group, kname) = kind.group_kind();
                    if group != g.name {
                        continue;
                    }
                    if let Some(r) = resources
                        .resources
                        .iter()
                        .find(|r| r.kind == kname && !r.name.contains('/'))
                    {
                        let gvk = GroupVersionKind::gvk(group, &version, kname);
                        d.flux
                            .insert(kind, ApiResource::from_gvk_with_plural(&gvk, &r.name));
                    }
                }
            }
            _ => {}
        }
    }
    d
}
