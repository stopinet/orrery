//! One `ClusterSession` per kubeconfig context.
//!
//! Each session owns its own kube-rs `Client` (auth, TLS, proxy), connection
//! provider, discovery result, watches and pollers. All of it runs on the shared
//! tokio runtime; nothing here ever blocks the UI or another session.

use std::collections::{HashMap, HashSet};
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
    /// Custom kinds (CRDs and aggregated APIs) with the version this cluster serves.
    pub custom: HashMap<Kind, ApiResource>,
    /// The API server sends initial loads as one watch stream (Kubernetes
    /// streaming lists); otherwise watches start with paged lists.
    pub streaming_lists: bool,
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
    /// Forces a reconnect (user retry, sign-in).
    wake: Notify,
    /// Asks the supervisor to check the API server now (a watch failed at the
    /// connection level). Reconnects only if the check fails; the watch itself
    /// retries with backoff.
    check: Notify,
    /// Wakes the metrics poller when pods or nodes become visible.
    metrics_wake: Notify,
    shared: Arc<Shared>,
    handle: Handle,
    /// Decoded chart metadata per Helm release Secret `(namespace, name)`;
    /// `None` while fetching or when the payload could not be read.
    helm_charts: HelmCharts,
}

type HelmCharts = Arc<Mutex<HashMap<(String, String), Option<crate::helm::ChartMeta>>>>;

/// Aborts a task when dropped (ties a helper task to the watch that started it).
struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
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

/// Built-in kinds have a fixed API version; Flux and custom kinds are resolved
/// per cluster by discovery.
pub fn builtin_resource(kind: Kind) -> Option<ApiResource> {
    let m = kind.meta();
    if m.version.is_empty() || kind.is_optional() {
        return None;
    }
    Some(ApiResource::from_gvk_with_plural(
        &GroupVersionKind::gvk(m.group, m.version, m.kind),
        m.plural,
    ))
}

/// API groups served by Kubernetes itself (their kinds are never "custom").
fn is_builtin_group(group: &str) -> bool {
    matches!(
        group,
        "" | "apps"
            | "batch"
            | "autoscaling"
            | "policy"
            | "extensions"
            | "networking.k8s.io"
            | "rbac.authorization.k8s.io"
            | "storage.k8s.io"
            | "apiextensions.k8s.io"
            | "admissionregistration.k8s.io"
            | "scheduling.k8s.io"
            | "coordination.k8s.io"
            | "discovery.k8s.io"
            | "certificates.k8s.io"
            | "authentication.k8s.io"
            | "authorization.k8s.io"
            | "events.k8s.io"
            | "node.k8s.io"
            | "flowcontrol.apiserver.k8s.io"
            | "apiregistration.k8s.io"
            | "resource.k8s.io"
            | "storagemigration.k8s.io"
            | "internal.apiserver.k8s.io"
            | "admission.k8s.io"
            | "metrics.k8s.io"
    )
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
            check: Notify::new(),
            metrics_wake: Notify::new(),
            shared,
            helm_charts: Default::default(),
            handle,
        })
    }

    pub fn info(&self) -> ClusterInfo {
        self.info.lock().unwrap().clone()
    }

    /// Bumped on every (re)connect, also an automatic one after an outage or
    /// a credential refresh.
    pub(crate) fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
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
                            _ = self.check.notified() => false,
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
                                self.halt_watches();
                                self.set_state(state, Some(msg));
                                break;
                            }
                            Err(_) => {
                                self.halt_watches();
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
                    if !state.is_usable() {
                        self.halt_watches();
                    }
                    self.set_state(state, Some(msg));
                    if state == SessionState::AuthExpired {
                        // Wait for the user to sign in again.
                        self.wake.notified().await;
                        backoff = Duration::from_secs(2);
                        continue;
                    }
                    let woke = tokio::select! {
                        _ = tokio::time::sleep(backoff) => false,
                        _ = self.wake.notified() => true,
                    };
                    if woke {
                        backoff = Duration::from_secs(2);
                    } else {
                        backoff = (backoff * 2).min(Duration::from_secs(60));
                    }
                }
            }
        }
    }

    /// Aborts active watch tasks and drops the stale client when the session
    /// goes offline or loses auth, while preserving the wanted watch set so
    /// the next successful `connect()` resumes them.
    fn halt_watches(&self) {
        *self.client.write().unwrap() = None;
        let mut watches = self.watches.lock().unwrap();
        for w in watches.values_mut() {
            if let Some(t) = w.task.take() {
                t.abort();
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

        // Flux and metrics are found before the cluster goes live; the other API
        // groups (custom resources, one request each) are discovered afterwards.
        let (mut discovered, custom_groups) = discover(&client).await;
        {
            let prev = self.discovered();
            discovered.custom.extend(prev.custom);
            discovered.streaming_lists = prev.streaming_lists;
        }
        tracing::info!(cluster = %self.id, version = %version.git_version, flux = discovered.flux.len(), custom = discovered.custom.len(), metrics = discovered.metrics, "connected");
        *self.client.write().unwrap() = Some(client);
        *self.discovered.write().unwrap() = discovered.clone();
        self.watch_errors.lock().unwrap().clear();
        let dist = guess_distribution(&self.entry.server, &version.git_version);
        self.update_info(|i| {
            i.version = Some(version.git_version.clone());
            i.distribution = dist.or(i.distribution.take());
            i.flux = !discovered.flux.is_empty();
            let mut kinds: Vec<Kind> = discovered
                .flux
                .keys()
                .chain(discovered.custom.keys())
                .copied()
                .collect();
            kinds.sort();
            kinds.dedup();
            i.optional_kinds = kinds;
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
        let this = self.clone();
        let client = self.client().expect("client was just set");
        self.handle.spawn(async move {
            let (custom, streaming) = tokio::join!(
                discover_custom(&client, custom_groups),
                supports_streaming_lists(&client)
            );
            if this.generation.load(Ordering::Acquire) == generation {
                tracing::info!(cluster = %this.id, streaming, "initial load strategy");
                this.discovered.write().unwrap().streaming_lists = streaming;
            }
            this.apply_custom_discovery(generation, custom);
        });
        Ok(())
    }

    /// Publishes background custom resource discovery and starts watches that
    /// were requested before it finished.
    fn apply_custom_discovery(
        self: &Arc<Self>,
        generation: u64,
        custom: HashMap<Kind, ApiResource>,
    ) {
        if self.generation.load(Ordering::Acquire) != generation {
            return; // reconnected meanwhile; that connect runs its own discovery
        }
        tracing::info!(cluster = %self.id, custom = custom.len(), "custom resources discovered");
        let flux: Vec<Kind> = {
            let mut d = self.discovered.write().unwrap();
            // Custom kinds found in Flux groups during connect stay.
            d.custom.retain(|k, _| {
                orrery_core::custom::group_of(*k).is_some_and(|g| {
                    orrery_core::custom::group_name(g).ends_with(".toolkit.fluxcd.io")
                })
            });
            d.custom.extend(custom);
            d.flux.keys().chain(d.custom.keys()).copied().collect()
        };
        self.update_info(|i| {
            let mut kinds = flux;
            kinds.sort();
            kinds.dedup();
            i.optional_kinds = kinds;
            i.custom_discovered = true;
        });
        let waiting: Vec<Kind> = self
            .watches
            .lock()
            .unwrap()
            .iter()
            .filter(|(k, w)| k.is_custom() && w.task.is_none())
            .map(|(k, _)| *k)
            .collect();
        for kind in waiting {
            self.spawn_watch(kind);
        }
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
            tracing::debug!(cluster = %self.id, ?kind, "starting watch");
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
        let cfg = if self.discovered().streaming_lists {
            watcher::Config::default().streaming_lists()
        } else {
            watcher::Config::default().page_size(500)
        };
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
            // Helm releases: the watch reads only the metadata of Helm's release
            // Secrets; the chart of each current revision is fetched once.
            Kind::HelmChartRelease => {
                let charts = self.helm_charts.clone();
                let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<(String, String)>();
                let fetcher = self.handle.spawn(fetch_helm_charts(
                    client.clone(),
                    self.id.clone(),
                    charts.clone(),
                    self.shared.store.clone(),
                    rx,
                ));
                let watch = watcher(
                    Api::<PartialObjectMeta<Secret>>::all(client),
                    cfg.labels("owner=helm"),
                );
                let convert = move |o: &PartialObjectMeta<Secret>| {
                    let m = &o.metadata;
                    let key = (
                        m.namespace.clone().unwrap_or_default(),
                        m.name.clone().unwrap_or_default(),
                    );
                    let mut cache = charts.lock().unwrap();
                    let chart = match cache.get(&key) {
                        Some(c) => c.clone(),
                        None => {
                            // Superseded revisions are history; only current ones
                            // are worth a request.
                            let superseded = m
                                .labels
                                .as_ref()
                                .and_then(|l| l.get("status"))
                                .is_some_and(|s| s == "superseded");
                            if !superseded {
                                cache.insert(key.clone(), None);
                                let _ = tx.send(key);
                            }
                            None
                        }
                    };
                    crate::generic::helm_release(&cid, m, chart.as_ref())
                };
                Some(self.handle.spawn(async move {
                    let _fetcher = AbortOnDrop(fetcher);
                    this.drive(kind, watch, convert).await
                }))
            }
            flux if flux.is_flux() => {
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
            custom @ Kind::Custom(_) => {
                let ar = self.discovered().custom.get(&custom).cloned();
                ar.map(|ar| {
                    let handle = self.handle.clone();
                    handle.spawn(async move {
                        // Printer columns come from the CRD (aggregated APIs have none).
                        load_printer_columns(&client, custom).await;
                        let api: Api<DynamicObject> = Api::all_with(client, &ar);
                        this.drive(
                            custom,
                            watcher::watcher(api, cfg).default_backoff(),
                            move |o| crate::generic::convert(&cid, custom, o),
                        )
                        .await
                    })
                })
            }
            // Every other built-in kind is a generic row.
            other => builtin_resource(other).map(|ar| {
                let api: Api<DynamicObject> = Api::all_with(client, &ar);
                self.handle.spawn(this.drive(
                    other,
                    watcher::watcher(api, cfg).default_backoff(),
                    move |o| crate::generic::convert(&cid, other, o),
                ))
            }),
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
        // Keys of the objects in the current initial load. Rows are shown as
        // they arrive; objects the load did not include are removed at the end.
        let mut seen: HashSet<(Option<Arc<str>>, Arc<str>)> = HashSet::new();
        let mut chunks = std::pin::pin!(stream.ready_chunks(512));
        while let Some(chunk) = chunks.next().await {
            let mut upserts = Vec::new();
            let mut removals: Vec<ObjectKey> = Vec::new();
            let mut error: Option<(SessionState, String)> = None;
            let mut ok = false;
            for ev in chunk {
                match ev {
                    Ok(Event::Init) => seen.clear(),
                    Ok(Event::InitApply(o)) => {
                        let obj = convert(&o);
                        seen.insert((obj.key.namespace.clone(), obj.key.name.clone()));
                        upserts.push(obj);
                    }
                    Ok(Event::InitDone) => {
                        store.apply_batch(
                            std::mem::take(&mut upserts),
                            std::mem::take(&mut removals),
                        );
                        store.finish_initial(&self.id, kind, &seen);
                        seen = HashSet::new();
                        ok = true;
                    }
                    // Upserts are applied before removals, so keep only the last
                    // event per object: a delete followed by a re-create in one
                    // chunk must leave the object in the store.
                    Ok(Event::Apply(o)) => {
                        let obj = convert(&o);
                        removals.retain(|k| k != &obj.key);
                        upserts.push(obj);
                        ok = true;
                    }
                    Ok(Event::Delete(o)) => {
                        let key = convert(&o).key;
                        upserts.retain(|u: &Object| u.key != key);
                        removals.push(key);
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
                    // Connection-level failure of this watch (it retries with
                    // backoff): have the supervisor check the API server, which
                    // reconnects only if the whole cluster is unreachable.
                    self.check.notify_one();
                }
            } else if ok {
                let had_degraded = self.watch_errors.lock().unwrap().remove(&kind).is_some();
                let had_bucket_err = store
                    .status(&self.id, kind)
                    .is_some_and(|s| s.error.is_some());
                if had_degraded || had_bucket_err {
                    store.set_error(&self.id, kind, None);
                    if had_degraded {
                        self.refresh_connected_state();
                    }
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
        // A wake (pods or nodes became visible) polls at once without moving
        // the schedule, so history readings stay 15 s apart.
        let mut schedule = tokio::time::interval(METRICS_INTERVAL);
        schedule.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = schedule.tick() => {}
                _ = self.metrics_wake.notified() => {}
            }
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

/// How often (every 250 ms) the Helm fetcher re-checks a row it updated.
const HELM_ROW_ATTEMPTS: usize = 20;

/// Reads the release payload of Helm Secrets as they are requested, keeps only the
/// chart metadata and re-publishes the row with it.
async fn fetch_helm_charts(
    client: Client,
    cluster: ClusterId,
    charts: HelmCharts,
    store: Arc<Store>,
    rx: tokio::sync::mpsc::UnboundedReceiver<(String, String)>,
) {
    let requests =
        futures::stream::unfold(rx, |mut rx| async { rx.recv().await.map(|key| (key, rx)) });
    requests
        .for_each_concurrent(4, |(ns, name)| {
            let client = client.clone();
            let cluster = cluster.clone();
            let charts = charts.clone();
            let store = store.clone();
            async move {
                let api: Api<Secret> = Api::namespaced(client, &ns);
                let secret = match api.get(&name).await {
                    Ok(s) => s,
                    Err(e) => {
                        // Usually RBAC (list allowed, get denied): the row stays
                        // without a chart.
                        tracing::debug!(%cluster, %ns, %name, "helm release not readable: {e}");
                        return;
                    }
                };
                let chart = secret
                    .data
                    .as_ref()
                    .and_then(|d| d.get("release"))
                    .and_then(|b| crate::helm::decode_release(&b.0));
                let Some(chart) = chart else { return };
                charts
                    .lock()
                    .unwrap()
                    .insert((ns.clone(), name.clone()), Some(chart.clone()));
                let key = ObjectKey::new(cluster.clone(), Kind::HelmChartRelease, Some(&ns), &name);
                let row = crate::generic::helm_release(&cluster, &secret.metadata, Some(&chart));
                publish_helm_row(&store, &key, row, Duration::from_millis(250)).await;
            }
        })
        .await;
}

/// Writes a Helm release row that now carries its chart. The watch may still be
/// applying a row it converted before the chart cache was filled (or not have
/// applied it yet), so the row is re-applied until the store shows the chart.
/// Rows that never appear (the release was deleted) are left alone.
async fn publish_helm_row(store: &Store, key: &ObjectKey, row: Object, every: Duration) {
    for _ in 0..HELM_ROW_ATTEMPTS {
        if let Some(cur) = store.get(key) {
            let has_chart = cur
                .generic()
                .and_then(|g| g.fields.get(1))
                .is_some_and(|f| *f != orrery_core::generic::FieldValue::Empty);
            if has_chart {
                return;
            }
            store.apply_batch(vec![row.clone()], vec![]);
        }
        tokio::time::sleep(every).await;
    }
}

/// Whether the API server supports streaming lists: a watch with
/// `sendInitialEvents` on namespaces (metadata only, small) must end its initial
/// events within a few seconds. Older servers reject the parameter or never send
/// the end marker; they keep paged lists.
///
/// `ORRERY_INITIAL_LIST=paged|streaming` overrides the probe (for comparisons
/// and for API servers that misbehave).
async fn supports_streaming_lists(client: &Client) -> bool {
    match std::env::var("ORRERY_INITIAL_LIST").as_deref() {
        Ok("paged") => return false,
        Ok("streaming") => return true,
        _ => {}
    }
    let api: Api<PartialObjectMeta<Namespace>> = Api::all(client.clone());
    let stream = watcher::watcher(api, watcher::Config::default().streaming_lists());
    let probe = async {
        let mut stream = std::pin::pin!(stream);
        while let Some(ev) = stream.next().await {
            match ev {
                Ok(Event::InitDone) => return true,
                Ok(_) => {}
                Err(_) => return false,
            }
        }
        false
    };
    tokio::time::timeout(Duration::from_secs(5), probe)
        .await
        .unwrap_or(false)
}

/// `(group, group/version, version)` of an API group to look up.
type GroupRef = (String, String, String);

/// Discovery before a cluster goes live: metrics and the Flux groups. Returns the
/// remaining non-built-in groups for [`discover_custom`].
async fn discover(client: &Client) -> (Discovered, Vec<GroupRef>) {
    let mut d = Discovered::default();
    let Ok(groups) = client.list_api_groups().await else {
        return (d, Vec::new());
    };
    let mut wanted = Vec::new();
    for g in &groups.groups {
        if g.name == "metrics.k8s.io" {
            d.metrics = true;
        }
        if is_builtin_group(&g.name) {
            continue;
        }
        if let Some(pref) = g.preferred_version.as_ref().or(g.versions.first()) {
            wanted.push((
                g.name.clone(),
                pref.group_version.clone(),
                pref.version.clone(),
            ));
        }
    }
    let (flux, rest): (Vec<GroupRef>, Vec<GroupRef>) = wanted
        .into_iter()
        .partition(|(g, _, _)| g.ends_with(".toolkit.fluxcd.io"));
    let found = resolve_groups(client, flux).await;
    for (kind, ar) in found {
        if kind.is_flux() {
            d.flux.insert(kind, ar);
        } else {
            d.custom.insert(kind, ar);
        }
    }
    (d, rest)
}

/// Custom resource discovery, after the cluster is live.
async fn discover_custom(client: &Client, groups: Vec<GroupRef>) -> HashMap<Kind, ApiResource> {
    resolve_groups(client, groups)
        .await
        .into_iter()
        .filter(|(k, _)| !k.is_flux())
        .collect()
}

/// Lists the resources of each group (8 requests at a time) and maps them to
/// Flux or registered custom kinds.
async fn resolve_groups(client: &Client, groups: Vec<GroupRef>) -> Vec<(Kind, ApiResource)> {
    let mut out = Vec::new();
    let results: Vec<_> = futures::stream::iter(groups)
        .map(|(group, gv, version)| async move {
            let res = client.list_api_group_resources(&gv).await;
            (group, version, res)
        })
        .buffer_unordered(8)
        .collect()
        .await;
    for (group, version, res) in results {
        let Ok(resources) = res else { continue };
        for r in &resources.resources {
            // Subresources (`x/status`) and kinds that cannot be listed are skipped.
            if r.name.contains('/') || !r.verbs.iter().any(|v| v == "watch") {
                continue;
            }
            let gvk = GroupVersionKind::gvk(&group, &version, &r.kind);
            let ar = ApiResource::from_gvk_with_plural(&gvk, &r.name);
            let kind = match Kind::FLUX
                .iter()
                .find(|k| k.group_kind() == (group.as_str(), r.kind.as_str()))
            {
                Some(flux) => *flux,
                None => orrery_core::custom::register(&group, &r.kind, &r.name, r.namespaced),
            };
            out.push((kind, ar));
        }
    }
    out
}

/// Reads a CRD's printer columns (priority 0, served storage version first)
/// into the custom kind registry. Missing CRDs (aggregated APIs) and RBAC
/// denials leave the kind with Name / Namespace / Age only.
async fn load_printer_columns(client: &Client, kind: Kind) {
    let m = kind.meta();
    let crds: Api<DynamicObject> = Api::all_with(
        client.clone(),
        &builtin_resource(Kind::CustomResourceDefinition).expect("crd resource"),
    );
    let Ok(crd) = crds.get(&format!("{}.{}", m.plural, m.group)).await else {
        return;
    };
    let versions = crd
        .data
        .get("spec")
        .and_then(|s| s.get("versions"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let served = |v: &&serde_json::Value| v.get("served").and_then(|s| s.as_bool()) == Some(true);
    let version = versions
        .iter()
        .filter(served)
        .find(|v| v.get("storage").and_then(|s| s.as_bool()) == Some(true))
        .or_else(|| versions.iter().find(served));
    let columns = version
        .and_then(|v| v.get("additionalPrinterColumns"))
        .and_then(|c| c.as_array())
        .into_iter()
        .flatten()
        .filter(|c| c.get("priority").and_then(|p| p.as_i64()).unwrap_or(0) == 0)
        .filter_map(|c| {
            let name = c.get("name")?.as_str()?.to_string();
            let json_path = c.get("jsonPath")?.as_str()?.to_string();
            let type_ = c.get("type").and_then(|t| t.as_str()).unwrap_or("string");
            // kubectl adds Age itself; so do we.
            (json_path != ".metadata.creationTimestamp").then(|| {
                orrery_core::custom::PrinterColumn {
                    name,
                    json_path,
                    type_: type_.to_string(),
                }
            })
        })
        .collect();
    orrery_core::custom::set_columns(kind, columns);
}

#[cfg(test)]
mod tests {
    use super::*;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;

    fn session() -> Arc<ClusterSession> {
        let shared = Arc::new(Shared {
            store: Arc::new(Store::new()),
            info_tx: watch::channel(0).0,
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

    async fn drive_events(
        s: &Arc<ClusterSession>,
        events: Vec<Result<Event<Pod>, watcher::Error>>,
    ) {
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
}
