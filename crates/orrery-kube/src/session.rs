//! One `ClusterSession` per kubeconfig context.
//!
//! Each session owns its own kube-rs `Client` (auth, TLS, proxy), connection
//! provider, discovery result, watches and pollers. All of it runs on the shared
//! tokio runtime; nothing here ever blocks the UI or another session.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use k8s_openapi::api::core::v1::{Event as KEvent, Node, Pod};
use kube::api::{Api, ListParams};
use kube::config::{KubeConfigOptions, Kubeconfig};
use kube::core::{ApiResource, GroupVersionKind};
use kube::runtime::watcher;
use kube::{Client, Config};
use orrery_connect::{ConnectionProvider, ProviderError};
use orrery_core::{ClusterId, ClusterInfo, Kind, SessionState, Store};
use tokio::runtime::Handle;
use tokio::sync::{Notify, watch as sync_watch};
use tokio::task::JoinHandle;

use self::watch::{discover, discover_custom, supports_streaming_lists};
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
    pub info_tx: sync_watch::Sender<u64>,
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
    supervisor: Mutex<Option<JoinHandle<()>>>,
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
    /// Decoded chart metadata per Helm release Secret `(namespace, name)`.
    helm_charts: HelmCharts,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum HelmChartEntry {
    /// Fetch in progress; stores how many prior attempts already failed.
    Fetching(u8),
    Loaded(crate::helm::ChartMeta),
    /// Transient fetch failure: retry after `retry_after` (up to `MAX_HELM_RETRIES`).
    Failed {
        retry_after: Instant,
        attempts: u8,
    },
    /// Permanent non-retryable state (RBAC 403 or unreadable payload).
    Unavailable,
}

type HelmCharts = Arc<Mutex<HashMap<(String, String), HelmChartEntry>>>;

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
            supervisor: Mutex::new(None),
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

    pub(crate) fn kubeconfig(&self) -> &Kubeconfig {
        &self.kubeconfig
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
        let task = self.handle.spawn(async move { this.supervise().await });
        if let Some(prev) = self.supervisor.lock().unwrap().replace(task) {
            prev.abort();
        }
    }

    /// Stops the supervisor, aborts all watches, bumps the connection generation,
    /// drops the client, and tears down the connection provider.
    pub(crate) async fn stop(&self) {
        let task = self.supervisor.lock().unwrap().take();
        self.halt_watches();
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
        self.provider.stop().await;
    }

    /// Tears down watches, client, and connection provider on disconnect or auth expiry.
    async fn disconnect(&self) {
        self.halt_watches();
        self.provider.stop().await;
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
                                self.disconnect().await;
                                self.set_state(state, Some(msg));
                                break;
                            }
                            Err(_) => {
                                self.disconnect().await;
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
                        self.disconnect().await;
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

    /// Aborts active watch tasks, bumps the generation so in-flight discovery and
    /// metrics pollers exit, and drops the stale client while preserving the wanted
    /// watch set so the next successful `connect()` resumes them.
    fn halt_watches(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        *self.client.write().unwrap() = None;
        let mut watches = self.watches.lock().unwrap();
        for w in watches.values_mut() {
            if let Some(t) = w.task.take() {
                t.abort();
            }
        }
        drop(watches);
        self.helm_charts.lock().unwrap().clear();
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
            if kind == Kind::HelmChartRelease {
                self.helm_charts.lock().unwrap().clear();
            }
            self.shared.store.clear_bucket(&self.id, kind);
        }
    }
}

#[cfg(test)]
mod tests;
mod watch;
