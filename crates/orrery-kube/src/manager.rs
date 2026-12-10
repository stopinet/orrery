//! `ClusterManager`: owns the tokio runtime and one `ClusterSession` per context.
//!
//! Every method is non-blocking and safe to call from the UI thread; results come
//! back through the shared `Store`, the cluster-info watch channel or oneshot
//! receivers (all runtime-agnostic, so the GPUI executor can await them).

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use kube::api::Api;
use kube::core::DynamicObject;
use orrery_connect::{ConnectionProvider, Direct};
use orrery_core::{ClusterId, ClusterInfo, Kind, ObjectKey, SessionState, Store};
use tokio::runtime::Runtime;
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;

use crate::forward::PortForward;
use crate::kubeconfig::{self, KubeconfigSet, PathFingerprint};
use crate::logs::{LogRequest, LogSession};
use crate::session::{ClusterSession, IDLE_WATCH_TIMEOUT, Shared, builtin_resource};

/// How often the background task checks kubeconfig files for changes.
const KUBECONFIG_POLL_INTERVAL: Duration = Duration::from_secs(3);

/// Summary returned after reloading kubeconfig contexts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReloadSummary {
    pub added: usize,
    pub removed: usize,
    pub updated: usize,
    pub total: usize,
    pub errors: Vec<String>,
}

type ProviderFactory =
    Arc<dyn Fn(&kubeconfig::ContextEntry) -> Arc<dyn ConnectionProvider> + Send + Sync>;

pub struct ClusterManager {
    runtime: Option<Runtime>,
    shared: Arc<Shared>,
    sessions: Arc<RwLock<Vec<Arc<ClusterSession>>>>,
    kubeconfig: RwLock<KubeconfigSet>,
    extra_paths: RwLock<Vec<PathBuf>>,
    last_fingerprint: Mutex<Option<PathFingerprint>>,
    reload_lock: tokio::sync::Mutex<()>,
    make_provider: ProviderFactory,
    /// Performance harness cluster (`ORRERY_SYNTHETIC_PODS`).
    synthetic: Option<ClusterInfo>,
    /// Production clusters the user allowed changes to, until Orrery quits
    /// (see [`orrery_core::actions::needs_unlock`]). Never saved.
    writable: Mutex<BTreeSet<ClusterId>>,
    /// What the cluster said the user may do (see [`Self::denied`]).
    access: Arc<Mutex<access::AccessCache>>,
    /// Running port-forwards, until stopped or Orrery quits.
    forwards: Mutex<Vec<PortForward>>,
    next_forward: AtomicU64,
    /// Long-lived helper tasks (idle-watch reaper, kubeconfig watcher, synthetic metrics poller) aborted on shutdown.
    background: Mutex<Vec<JoinHandle<()>>>,
}

impl ClusterManager {
    /// Loads kubeconfig (fast, local) and starts connecting every context in the
    /// background, watching the kubeconfig files for changes.
    pub fn start() -> Arc<Self> {
        Self::start_with_extra(Vec::new())
    }

    /// Loads kubeconfig from the environment plus `extra_paths` and starts
    /// connecting every context in the background, watching for file changes.
    pub fn start_with_extra(extra_paths: Vec<PathBuf>) -> Arc<Self> {
        let paths = kubeconfig::resolve_paths(&extra_paths);
        let fp = kubeconfig::fingerprint_paths(&paths);
        let set = kubeconfig::load_paths(&paths);
        let manager = Self::start_with_providers_and_extra(
            set,
            extra_paths,
            Some(fp),
            Arc::new(|_| Arc::new(Direct::new())),
        );
        manager.spawn_kubeconfig_watcher();
        manager
    }

    /// Parses an inline kubeconfig YAML document and starts connecting its contexts.
    pub fn start_from_yaml(yaml: &str, source: &std::path::Path) -> Result<Arc<Self>, String> {
        let set = kubeconfig::from_yaml(yaml, source)?;
        Ok(Self::start_with(set))
    }

    pub(crate) fn start_with(set: KubeconfigSet) -> Arc<Self> {
        Self::start_with_providers_and_extra(
            set,
            Vec::new(),
            None,
            Arc::new(|_| Arc::new(Direct::new())),
        )
    }

    #[cfg(test)]
    pub(crate) fn start_with_providers(
        set: KubeconfigSet,
        make_provider: impl Fn(&kubeconfig::ContextEntry) -> Arc<dyn ConnectionProvider>
        + Send
        + Sync
        + 'static,
    ) -> Arc<Self> {
        Self::start_with_providers_and_extra(set, Vec::new(), None, Arc::new(make_provider))
    }

    fn start_with_providers_and_extra(
        set: KubeconfigSet,
        extra_paths: Vec<PathBuf>,
        last_fingerprint: Option<PathFingerprint>,
        make_provider: ProviderFactory,
    ) -> Arc<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("orrery-io")
            .enable_all()
            .build()
            .expect("tokio runtime");
        let synthetic_pods: Option<usize> = std::env::var("ORRERY_SYNTHETIC_PODS")
            .ok()
            .and_then(|v| v.parse().ok());
        let mut names: Vec<&str> = set.contexts.iter().map(|c| c.name.as_str()).collect();
        if synthetic_pods.is_some() {
            names.push(crate::synthetic::NAME);
        }
        orrery_core::cluster::assign_colors(&names);
        let (info_tx, _) = watch::channel(0);
        let shared = Arc::new(Shared {
            store: Arc::new(Store::new()),
            info_tx,
        });
        let sessions: Vec<Arc<ClusterSession>> = set
            .contexts
            .iter()
            .map(|entry| {
                // Every context gets its own provider instance. Only `Direct` exists in
                // v0.1; per-context provider selection plugs in here.
                let provider = make_provider(entry);
                ClusterSession::new(
                    entry.clone(),
                    set.merged.clone(),
                    provider,
                    shared.clone(),
                    runtime.handle().clone(),
                )
            })
            .collect();
        for s in &sessions {
            s.start();
        }
        let sessions = Arc::new(RwLock::new(sessions));
        // Idle-watch reaper.
        let mut background = Vec::new();
        let reap = Arc::downgrade(&sessions);
        background.push(runtime.spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(30)).await;
                let Some(sessions) = reap.upgrade() else {
                    break;
                };
                let snapshot = sessions.read().unwrap().clone();
                for s in snapshot {
                    s.reap_idle(IDLE_WATCH_TIMEOUT);
                }
            }
        }));
        let synthetic = synthetic_pods.map(|n| crate::synthetic::populate(&shared.store, n));
        if synthetic.is_some() {
            let store = shared.store.clone();
            background.push(runtime.spawn(async move {
                let mut tick = 0u64;
                loop {
                    tokio::time::sleep(crate::session::METRICS_INTERVAL).await;
                    tick = tick.wrapping_add(1);
                    crate::synthetic::poll_metrics(&store, tick);
                }
            }));
        }
        Arc::new(Self {
            runtime: Some(runtime),
            shared,
            sessions,
            kubeconfig: RwLock::new(set),
            extra_paths: RwLock::new(extra_paths),
            last_fingerprint: Mutex::new(last_fingerprint),
            reload_lock: tokio::sync::Mutex::new(()),
            make_provider,
            synthetic,
            writable: Mutex::new(BTreeSet::new()),
            access: Default::default(),
            forwards: Mutex::new(Vec::new()),
            next_forward: AtomicU64::new(1),
            background: Mutex::new(background),
        })
    }

    fn spawn_kubeconfig_watcher(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        let task = self.rt().spawn(async move {
            loop {
                tokio::time::sleep(KUBECONFIG_POLL_INTERVAL).await;
                let Some(manager) = weak.upgrade() else {
                    break;
                };
                let extra = manager.extra_paths.read().unwrap().clone();
                let checked = tokio::task::spawn_blocking(move || {
                    let paths = kubeconfig::resolve_paths(&extra);
                    kubeconfig::fingerprint_paths(&paths)
                })
                .await;
                let Ok(fp) = checked else {
                    continue;
                };
                let changed = {
                    let guard = manager.last_fingerprint.lock().unwrap();
                    guard.as_ref() != Some(&fp)
                };
                if changed {
                    let summary = manager.reload_from_disk().await;
                    if summary.added > 0 || summary.removed > 0 || summary.updated > 0 {
                        tracing::info!(
                            target: "orrery::kubeconfig",
                            added = summary.added,
                            removed = summary.removed,
                            updated = summary.updated,
                            total = summary.total,
                            "reloaded kubeconfig after file change"
                        );
                    }
                }
            }
        });
        self.background.lock().unwrap().push(task);
    }

    /// Reloads kubeconfig files on the tokio runtime and reconciles running
    /// cluster sessions (adding new contexts, stopping removed ones, and
    /// reconnecting modified ones while keeping unchanged sessions alive).
    pub fn reload_kubeconfig(self: &Arc<Self>) -> oneshot::Receiver<ReloadSummary> {
        let (tx, rx) = oneshot::channel();
        let manager = Arc::clone(self);
        self.rt().spawn(async move {
            let summary = manager.reload_from_disk().await;
            let _ = tx.send(summary);
        });
        rx
    }

    /// Replaces the list of user-added extra kubeconfig files and immediately
    /// reloads contexts on the tokio runtime.
    pub fn set_extra_kubeconfigs(
        self: &Arc<Self>,
        paths: Vec<PathBuf>,
    ) -> oneshot::Receiver<ReloadSummary> {
        *self.extra_paths.write().unwrap() = paths;
        self.reload_kubeconfig()
    }

    /// Serializes reading `extra_paths`, loading from disk, updating
    /// `last_fingerprint`, and applying the diff under `reload_lock` so
    /// concurrent manual reloads and watcher ticks cannot overwrite newer state.
    async fn reload_from_disk(&self) -> ReloadSummary {
        let _guard = self.reload_lock.lock().await;
        let extra = self.extra_paths.read().unwrap().clone();
        let loaded = tokio::task::spawn_blocking(move || {
            let paths = kubeconfig::resolve_paths(&extra);
            let set = kubeconfig::load_paths(&paths);
            let fp = kubeconfig::fingerprint_paths(&paths);
            (set, fp)
        })
        .await;
        match loaded {
            Ok((set, fp)) => {
                *self.last_fingerprint.lock().unwrap() = Some(fp);
                self.apply_kubeconfig_locked(set).await
            }
            Err(e) => ReloadSummary {
                errors: vec![format!("reload cancelled: {e}")],
                total: self.clusters().len(),
                ..Default::default()
            },
        }
    }

    /// Applies a newly loaded [`KubeconfigSet`] to the running sessions.
    #[cfg(test)]
    pub(crate) async fn apply_kubeconfig(&self, set: KubeconfigSet) -> ReloadSummary {
        let _guard = self.reload_lock.lock().await;
        self.apply_kubeconfig_locked(set).await
    }

    async fn apply_kubeconfig_locked(&self, set: KubeconfigSet) -> ReloadSummary {
        let errors: Vec<String> = set
            .errors
            .iter()
            .map(|(p, e)| format!("{}: {e}", p.display()))
            .collect();
        // Guard against transient mid-write parse failures wiping every active
        // cluster session (e.g. a non-atomic editor save on ~/.kube/config).
        let current_len = self.sessions.read().unwrap().len();
        if !errors.is_empty() && set.contexts.is_empty() && current_len > 0 {
            self.kubeconfig.write().unwrap().errors = set.errors;
            self.shared.notify_info();
            return ReloadSummary {
                total: current_len + usize::from(self.synthetic.is_some()),
                errors,
                ..Default::default()
            };
        }

        let mut names: Vec<&str> = set.contexts.iter().map(|c| c.name.as_str()).collect();
        if self.synthetic.is_some() {
            names.push(crate::synthetic::NAME);
        }
        orrery_core::cluster::assign_colors(&names);

        let handle = self.rt().handle().clone();
        let mut added = 0usize;
        let mut updated = 0usize;
        let mut to_start: Vec<Arc<ClusterSession>> = Vec::new();
        let (removed, reset_ids, to_stop) = {
            let mut sessions = self.sessions.write().unwrap();
            let mut old_by_name: HashMap<String, Arc<ClusterSession>> = sessions
                .drain(..)
                .map(|s| (s.entry.name.clone(), s))
                .collect();
            let mut next = Vec::with_capacity(set.contexts.len());
            let mut replaced = Vec::new();
            for entry in &set.contexts {
                if let Some(existing) = old_by_name.remove(&entry.name) {
                    if existing.entry == *entry
                        && kubeconfig::context_config_equal(
                            existing.kubeconfig(),
                            &set.merged,
                            entry,
                        )
                    {
                        next.push(existing);
                        continue;
                    }
                    updated += 1;
                    replaced.push(existing);
                } else {
                    added += 1;
                }
                let provider = (self.make_provider)(entry);
                let fresh = ClusterSession::new(
                    entry.clone(),
                    set.merged.clone(),
                    provider,
                    self.shared.clone(),
                    handle.clone(),
                );
                to_start.push(fresh.clone());
                next.push(fresh);
            }
            let removed_sessions: Vec<Arc<ClusterSession>> = old_by_name.into_values().collect();
            let removed = removed_sessions.len();
            let mut stop_all = replaced;
            stop_all.extend(removed_sessions);
            // Both replaced and removed contexts must purge cached objects,
            // RBAC answers, production unlock state, and active port forwards.
            let reset_ids: Vec<ClusterId> = stop_all.iter().map(|s| s.id.clone()).collect();
            *sessions = next;
            (removed, reset_ids, stop_all)
        };

        *self.kubeconfig.write().unwrap() = set;

        for id in &reset_ids {
            self.shared.store.clear_cluster(id);
            self.writable.lock().unwrap().remove(id);
            self.access.lock().unwrap().clear_cluster(id);
            self.forwards
                .lock()
                .unwrap()
                .retain(|f| f.info().target.cluster != *id);
        }

        if !to_stop.is_empty() {
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                futures::future::join_all(to_stop.iter().map(|s| s.stop())),
            )
            .await;
        }
        for s in to_start {
            s.start();
        }
        self.shared.notify_info();

        let total = self.sessions.read().unwrap().len() + usize::from(self.synthetic.is_some());
        ReloadSummary {
            added,
            removed,
            updated,
            total,
            errors,
        }
    }

    pub(super) fn rt(&self) -> &Runtime {
        self.runtime.as_ref().expect("ClusterManager runtime alive")
    }

    pub fn store(&self) -> Arc<Store> {
        self.shared.store.clone()
    }

    /// Changes whenever any cluster's info (state, counts, version) changes.
    pub fn subscribe_clusters(&self) -> watch::Receiver<u64> {
        self.shared.info_tx.subscribe()
    }

    pub fn clusters(&self) -> Vec<ClusterInfo> {
        let mut out: Vec<ClusterInfo> = self
            .sessions
            .read()
            .unwrap()
            .iter()
            .map(|s| s.info())
            .collect();
        out.extend(self.synthetic.clone());
        out
    }

    pub fn current_context(&self) -> Option<String> {
        self.kubeconfig.read().unwrap().current_context.clone()
    }

    pub fn sources(&self) -> Vec<String> {
        self.kubeconfig
            .read()
            .unwrap()
            .sources
            .iter()
            .map(|p| p.display().to_string())
            .collect()
    }

    pub fn kubeconfig_errors(&self) -> Vec<String> {
        self.kubeconfig
            .read()
            .unwrap()
            .errors
            .iter()
            .map(|(p, e)| format!("{}: {e}", p.display()))
            .collect()
    }

    fn session(&self, id: &ClusterId) -> Option<Arc<ClusterSession>> {
        self.sessions
            .read()
            .unwrap()
            .iter()
            .find(|s| &s.id == id)
            .cloned()
    }

    /// Clears forwards and aborts background helper tasks, returning the bounded
    /// future that stops every cluster session and its connection provider.
    fn begin_shutdown(&self) -> impl std::future::Future<Output = ()> + Send + 'static {
        self.forwards.lock().unwrap().clear();
        for task in self.background.lock().unwrap().drain(..) {
            task.abort();
        }
        let sessions = self.sessions.read().unwrap().clone();
        async move {
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                futures::future::join_all(sessions.iter().map(|s| s.stop())),
            )
            .await;
        }
    }

    /// Stops active port-forwards, watches, and connection providers without
    /// blocking the calling thread. The returned receiver resolves once teardown
    /// completes (bounded at 2 s).
    pub fn shutdown(&self) -> oneshot::Receiver<()> {
        let (tx, rx) = oneshot::channel();
        let stop_all = self.begin_shutdown();
        self.rt().spawn(async move {
            stop_all.await;
            let _ = tx.send(());
        });
        rx
    }

    pub fn retry(&self, id: &ClusterId) {
        if let Some(s) = self.session(id) {
            s.retry();
        }
    }

    pub fn sign_in(&self, id: &ClusterId) {
        if let Some(s) = self.session(id) {
            s.sign_in();
        }
    }

    /// Declares that `kinds` are visible for `clusters`: starts watches as needed and
    /// keeps them alive. Call again periodically while the view stays visible.
    pub fn watch(&self, clusters: &[ClusterId], kinds: &[Kind]) {
        for id in clusters {
            if let Some(s) = self.session(id) {
                for k in kinds {
                    s.touch(*k);
                }
            }
        }
    }

    pub fn is_watching(&self, id: &ClusterId, kind: Kind) -> bool {
        self.session(id).is_some_and(|s| s.is_watching(kind))
    }

    /// Fetches the full object as JSON (Secret values redacted).
    pub fn fetch_object(
        &self,
        key: &ObjectKey,
    ) -> oneshot::Receiver<Result<serde_json::Value, String>> {
        self.fetch(key, orrery_core::yaml::redact_secret)
    }

    /// Fetches the full object for comparing it with another cluster's: a
    /// Secret's values are replaced by keyed fingerprints (see
    /// [`orrery_core::compare::fingerprint_secret`]) before they leave this
    /// call, so they can be compared but never shown.
    pub fn fetch_for_compare(
        &self,
        key: &ObjectKey,
    ) -> oneshot::Receiver<Result<serde_json::Value, String>> {
        self.fetch(key, orrery_core::compare::fingerprint_secret)
    }

    fn fetch(
        &self,
        key: &ObjectKey,
        secret: fn(&mut serde_json::Value),
    ) -> oneshot::Receiver<Result<serde_json::Value, String>> {
        let (tx, rx) = oneshot::channel();
        if self.is_synthetic(&key.cluster) {
            let mut result = crate::synthetic::object_json(&self.shared.store, key);
            if key.kind.meta().kind == "Secret"
                && let Ok(v) = &mut result
            {
                secret(v);
            }
            let _ = tx.send(result);
            return rx;
        }
        let Some(session) = self.session(&key.cluster) else {
            let _ = tx.send(Err("unknown cluster".into()));
            return rx;
        };
        let key = key.clone();
        self.rt().spawn(async move {
            let result = async {
                let api = dynamic_api(&session, key.kind, key.namespace.as_deref())?;
                let obj = api.get(&key.name).await.map_err(|e| e.to_string())?;
                let mut v = serde_json::to_value(&obj).map_err(|e| e.to_string())?;
                if key.kind.meta().kind == "Secret" {
                    secret(&mut v);
                }
                Ok::<_, String>(v)
            }
            .await;
            let _ = tx.send(result);
        });
        rx
    }

    /// Fetches a Deployment, StatefulSet or DaemonSet and what holds its
    /// rollout history: the ReplicaSets or ControllerRevisions of its
    /// namespace that match its selector (callers keep the ones it owns, see
    /// [`orrery_core::rollout::revisions`]). Fetched on demand rather than
    /// watched: revisions carry whole pod templates, which the store's
    /// compact summaries leave out.
    pub fn fetch_revisions(&self, key: &ObjectKey) -> oneshot::Receiver<Revisions> {
        let (tx, rx) = oneshot::channel();
        if self.is_synthetic(&key.cluster) {
            let _ = tx.send(crate::synthetic::revisions_json(&self.shared.store, key));
            return rx;
        }
        let Some(session) = self.session(&key.cluster) else {
            let _ = tx.send(Err("unknown cluster".into()));
            return rx;
        };
        let key = key.clone();
        self.rt().spawn(async move {
            let result = async {
                let ns = key.namespace.as_deref();
                let owner = dynamic_api(&session, key.kind, ns)?
                    .get(&key.name)
                    .await
                    .map_err(|e| e.to_string())?;
                let owner = serde_json::to_value(&owner).map_err(|e| e.to_string())?;
                let kind = orrery_core::rollout::revision_kind(key.kind)
                    .ok_or("this kind has no rollout history")?;
                let ar = kube::discovery::ApiResource::from_gvk_with_plural(
                    &kube::api::GroupVersionKind::gvk("apps", "v1", kind),
                    &format!("{}s", kind.to_lowercase()),
                );
                let client = session.client().ok_or("cluster is not connected")?;
                let api: Api<DynamicObject> = match ns {
                    Some(ns) => Api::namespaced_with(client, ns, &ar),
                    None => Api::all_with(client, &ar),
                };
                let mut params = kube::api::ListParams::default();
                if let Some(sel) = match_labels(&owner) {
                    params = params.labels(&sel);
                }
                let list = api.list(&params).await.map_err(|e| e.to_string())?;
                let items = list
                    .items
                    .iter()
                    .map(|o| {
                        let mut v = serde_json::to_value(o).map_err(|e| e.to_string())?;
                        // Listed items carry no kind; the history needs it.
                        if let Some(m) = v.as_object_mut() {
                            m.insert("kind".into(), kind.into());
                        }
                        Ok(v)
                    })
                    .collect::<Result<Vec<_>, String>>()?;
                Ok::<_, String>((owner, items))
            }
            .await;
            let _ = tx.send(result);
        });
        rx
    }

    fn is_synthetic(&self, id: &ClusterId) -> bool {
        self.synthetic.as_ref().is_some_and(|s| &s.id == id)
    }

    /// Starts streaming logs. Dropping the session stops the streams.
    pub fn open_logs(&self, cluster: &ClusterId, req: LogRequest) -> LogSession {
        match self.session(cluster).and_then(|s| s.client()) {
            Some(client) => LogSession::start(client, self.rt().handle(), req, 50_000),
            None => LogSession::failed(format!("{cluster} is not connected")),
        }
    }

    /// Clusters that cannot be searched/read right now, with the reason.
    pub fn unavailable(&self, clusters: &[ClusterId]) -> Vec<(ClusterId, String)> {
        clusters
            .iter()
            .filter_map(|id| {
                let info = self.session(id)?.info();
                (!info.state.is_usable()).then(|| {
                    let why = match info.state {
                        SessionState::AuthExpired => {
                            format!("its {} session expired", info.provider)
                        }
                        SessionState::Offline => "it is offline".to_string(),
                        SessionState::Connecting => "it is still connecting".to_string(),
                        _ => info.state.label().to_lowercase(),
                    };
                    (id.clone(), why)
                })
            })
            .collect()
    }
}

/// A workload and the ReplicaSets or ControllerRevisions next to it.
pub type Revisions = Result<(serde_json::Value, Vec<serde_json::Value>), String>;

/// The API resource serving `kind` on the session's cluster.
fn resource(session: &ClusterSession, kind: Kind) -> Option<kube::discovery::ApiResource> {
    builtin_resource(kind).or_else(|| {
        let d = session.discovered();
        d.flux.get(&kind).or(d.custom.get(&kind)).cloned()
    })
}

/// An untyped API for `kind` in `namespace` (all namespaces when `None`).
fn dynamic_api(
    session: &ClusterSession,
    kind: Kind,
    namespace: Option<&str>,
) -> Result<Api<DynamicObject>, String> {
    let client = session.client().ok_or("cluster is not connected")?;
    let ar = resource(session, kind).ok_or("resource kind not served by this cluster")?;
    Ok(match namespace {
        Some(ns) => Api::namespaced_with(client, ns, &ar),
        None => Api::all_with(client, &ar),
    })
}

/// `spec.selector.matchLabels` as a label selector (`a=b,c=d`).
fn match_labels(owner: &serde_json::Value) -> Option<String> {
    let m = owner.pointer("/spec/selector/matchLabels")?.as_object()?;
    let parts: Vec<String> = m
        .iter()
        .filter_map(|(k, v)| Some(format!("{k}={}", v.as_str()?)))
        .collect();
    (!parts.is_empty()).then(|| parts.join(","))
}

impl Drop for ClusterManager {
    fn drop(&mut self) {
        let stop_all = self.begin_shutdown();
        let Some(rt) = self.runtime.take() else {
            return;
        };
        if tokio::runtime::Handle::try_current().is_err() {
            rt.block_on(stop_all);
            // Don't block app shutdown on lingering in-flight requests.
            rt.shutdown_background();
        } else {
            // Tokio forbids dropping or blocking a runtime from inside another
            // runtime; finish teardown on a short-lived helper thread.
            let _ = std::thread::Builder::new()
                .name("orrery-shutdown".into())
                .spawn(move || {
                    rt.block_on(stop_all);
                    rt.shutdown_background();
                });
        }
    }
}

mod access;
mod mutate;
#[cfg(test)]
mod tests;

pub use mutate::CHANGED_MEANWHILE;
pub(crate) use mutate::{action_error, capitalized};
