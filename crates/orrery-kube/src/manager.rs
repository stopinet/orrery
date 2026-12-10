//! `ClusterManager`: owns the tokio runtime and one `ClusterSession` per context.
//!
//! Every method is non-blocking and safe to call from the UI thread; results come
//! back through the shared `Store`, the cluster-info watch channel or oneshot
//! receivers (all runtime-agnostic, so the GPUI executor can await them).

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use k8s_openapi::api::core::v1::Pod;
use kube::api::{Api, DeleteParams, Patch, PatchParams, PostParams, Preconditions};
use kube::core::DynamicObject;
use orrery_connect::{ConnectionProvider, Direct};
use orrery_core::actions::{Action, Arg, FIELD_MANAGER, Request};
use orrery_core::{ClusterId, ClusterInfo, Kind, Object, ObjectKey, SessionState, Store};
use tokio::runtime::Runtime;
use tokio::sync::{oneshot, watch};

use crate::exec::{ShellRequest, ShellSession};
use crate::forward::{ForwardInfo, PortForward};
use crate::kubeconfig::{self, KubeconfigSet};
use crate::logs::{LogRequest, LogSession};
use crate::session::{ClusterSession, IDLE_WATCH_TIMEOUT, Shared, builtin_resource};

pub struct ClusterManager {
    runtime: Runtime,
    shared: Arc<Shared>,
    sessions: Vec<Arc<ClusterSession>>,
    kubeconfig: KubeconfigSet,
    /// Performance harness cluster (`ORRERY_SYNTHETIC_PODS`).
    synthetic: Option<ClusterInfo>,
    /// Production clusters the user allowed changes to, until Orrery quits
    /// (see [`orrery_core::actions::needs_unlock`]). Never saved.
    writable: Mutex<BTreeSet<ClusterId>>,
    /// What the cluster said the user may do (see [`Self::denied`]).
    access: Arc<Mutex<AccessCache>>,
    /// Running port-forwards, until stopped or Orrery quits.
    forwards: Mutex<Vec<PortForward>>,
    next_forward: AtomicU64,
}

/// One question to the cluster: may the user `verb` `resource` of `group`
/// (or its `subresource`, such as a pod's `exec`) in `namespace`? Asked per
/// connection (`generation`): the account can be
/// another one after any reconnect, a sign-in or a refreshed credential.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct AccessQuestion {
    cluster: ClusterId,
    generation: u64,
    group: String,
    resource: String,
    subresource: Option<&'static str>,
    namespace: Option<String>,
    verb: &'static str,
}

#[derive(Clone, Debug, PartialEq)]
enum Answer {
    Allowed,
    Denied(String),
    /// The question itself failed; asked again after [`ACCESS_TIMEOUT`], and
    /// until then the action itself will tell.
    Unknown,
}

/// Answers are kept for [`ACCESS_TTL`] (roles change rarely, and a refusal
/// still reports itself) and asked again after that; a new connection asks
/// anew (see [`AccessQuestion`]).
#[derive(Default)]
struct AccessCache {
    entries: HashMap<AccessQuestion, Entry>,
}

#[derive(Default)]
struct Entry {
    /// The latest answer and when it came.
    answer: Option<(Instant, Answer)>,
    /// When the question was last sent, while unanswered.
    asking: Option<Instant>,
}

const ACCESS_TTL: Duration = Duration::from_secs(300);
/// A question still unanswered after this is asked again.
const ACCESS_TIMEOUT: Duration = Duration::from_secs(30);

impl AccessCache {
    /// The answer to show now (the latest, even when old) and whether to ask
    /// (again). Records that asking started when it says to ask.
    fn lookup(&mut self, q: &AccessQuestion, now: Instant) -> (Option<Answer>, bool) {
        let entry = self.entries.entry(q.clone()).or_default();
        let fresh = entry.answer.as_ref().is_some_and(|(at, answer)| {
            let keep = match answer {
                Answer::Unknown => ACCESS_TIMEOUT,
                _ => ACCESS_TTL,
            };
            now.duration_since(*at) < keep
        });
        let asking = entry
            .asking
            .is_some_and(|at| now.duration_since(at) < ACCESS_TIMEOUT);
        let ask = !fresh && !asking;
        if ask {
            entry.asking = Some(now);
        }
        (entry.answer.as_ref().map(|(_, a)| a.clone()), ask)
    }

    /// Records the answer to `q`; questions of the cluster's older
    /// connections are dropped.
    fn answer(&mut self, q: AccessQuestion, answer: Answer, now: Instant) {
        self.entries
            .retain(|k, _| k.cluster != q.cluster || k.generation >= q.generation);
        self.entries.insert(
            q,
            Entry {
                answer: Some((now, answer)),
                asking: None,
            },
        );
    }
}

impl ClusterManager {
    /// Loads kubeconfig (fast, local) and starts connecting every context in the
    /// background.
    pub fn start() -> Arc<Self> {
        Self::start_with(kubeconfig::load())
    }

    pub fn start_with(set: KubeconfigSet) -> Arc<Self> {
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
                let provider: Arc<dyn ConnectionProvider> = Arc::new(Direct::new());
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
        // Idle-watch reaper.
        let reap: Vec<_> = sessions.iter().map(Arc::downgrade).collect();
        runtime.spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(30)).await;
                for s in reap.iter().filter_map(|w| w.upgrade()) {
                    s.reap_idle(IDLE_WATCH_TIMEOUT);
                }
            }
        });
        let synthetic = synthetic_pods.map(|n| crate::synthetic::populate(&shared.store, n));
        if synthetic.is_some() {
            let store = shared.store.clone();
            runtime.spawn(async move {
                let mut tick = 0u64;
                loop {
                    tokio::time::sleep(crate::session::METRICS_INTERVAL).await;
                    tick = tick.wrapping_add(1);
                    crate::synthetic::poll_metrics(&store, tick);
                }
            });
        }
        Arc::new(Self {
            runtime,
            shared,
            sessions,
            kubeconfig: set,
            synthetic,
            writable: Mutex::new(BTreeSet::new()),
            access: Default::default(),
            forwards: Mutex::new(Vec::new()),
            next_forward: AtomicU64::new(1),
        })
    }

    pub fn store(&self) -> Arc<Store> {
        self.shared.store.clone()
    }

    /// Changes whenever any cluster's info (state, counts, version) changes.
    pub fn subscribe_clusters(&self) -> watch::Receiver<u64> {
        self.shared.info_tx.subscribe()
    }

    pub fn clusters(&self) -> Vec<ClusterInfo> {
        let mut out: Vec<ClusterInfo> = self.sessions.iter().map(|s| s.info()).collect();
        out.extend(self.synthetic.clone());
        out
    }

    pub fn current_context(&self) -> Option<String> {
        self.kubeconfig.current_context.clone()
    }

    pub fn sources(&self) -> Vec<String> {
        self.kubeconfig
            .sources
            .iter()
            .map(|p| p.display().to_string())
            .collect()
    }

    pub fn kubeconfig_errors(&self) -> Vec<String> {
        self.kubeconfig
            .errors
            .iter()
            .map(|(p, e)| format!("{}: {e}", p.display()))
            .collect()
    }

    fn session(&self, id: &ClusterId) -> Option<&Arc<ClusterSession>> {
        self.sessions.iter().find(|s| &s.id == id)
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
        let Some(session) = self.session(&key.cluster).cloned() else {
            let _ = tx.send(Err("unknown cluster".into()));
            return rx;
        };
        let key = key.clone();
        self.runtime.spawn(async move {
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
        let Some(session) = self.session(&key.cluster).cloned() else {
            let _ = tx.send(Err("unknown cluster".into()));
            return rx;
        };
        let key = key.clone();
        self.runtime.spawn(async move {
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

    /// Allows changes to a production cluster until [`Self::lock`] or quitting.
    pub fn allow_changes(&self, cluster: &ClusterId) {
        tracing::info!(target: "orrery::actions", cluster = %cluster, "changes allowed");
        self.writable.lock().unwrap().insert(cluster.clone());
    }

    pub fn lock(&self, cluster: &ClusterId) {
        tracing::info!(target: "orrery::actions", cluster = %cluster, "locked");
        self.writable.lock().unwrap().remove(cluster);
    }

    /// Whether a production cluster was allowed changes (always false for
    /// other clusters, which need no allowing).
    pub fn changes_allowed(&self, cluster: &ClusterId) -> bool {
        self.writable.lock().unwrap().contains(cluster)
    }

    /// Why nothing can be changed on `cluster` right now, if so: a production
    /// cluster not allowed changes, the performance test cluster, or a
    /// cluster that is not connected. [`Self::act`] refuses in these cases.
    pub fn change_blocked(&self, cluster: &ClusterId) -> Option<&'static str> {
        if self.is_synthetic(cluster) {
            return Some("The performance test cluster cannot be changed");
        }
        if orrery_core::actions::needs_unlock(cluster) && !self.changes_allowed(cluster) {
            return Some("Production is read-only until you allow changes");
        }
        match self.session(cluster) {
            Some(s) if s.info().state.is_usable() => None,
            _ => Some("The cluster is not connected"),
        }
    }

    /// Why the cluster would refuse `action` on `key` for the user's account
    /// (RBAC), if it said so: "Your account may not change deployments in
    /// payments". Asks the cluster (a SelfSubjectAccessReview) the first time
    /// and when the answer is old, and returns `None` until it answers or
    /// when it cannot; the cluster-info channel fires once an answer comes.
    /// Cheap to call on every frame.
    pub fn denied(&self, key: &ObjectKey, action: Action) -> Option<String> {
        // Run now reads the CronJob and creates a Job beside it: both are
        // asked about.
        let target = action.target_kind(key.kind);
        if target != key.kind {
            let job = ObjectKey::new(
                key.cluster.clone(),
                target,
                key.namespace.as_deref(),
                &key.name,
            );
            return self
                .access_denied(key, "get", None)
                .or_else(|| self.access_denied(&job, action.verb(), None));
        }
        self.access_denied(key, action.verb(), None)
    }

    /// Why a shell cannot be opened in pod `key` right now: changes are
    /// blocked on its cluster (a shell can change anything in the
    /// container, so it counts as a change), or the account may not exec.
    /// Asks the cluster like [`Self::denied`].
    pub fn shell_blocked(&self, key: &ObjectKey) -> Option<String> {
        if let Some(why) = self.change_blocked(&key.cluster) {
            return Some(why.to_string());
        }
        self.access_denied(key, "create", Some("exec"))
    }

    /// Opens a shell in `container` of pod `key`, in a terminal of `cols` by
    /// `rows` cells. Refused, as an at once ended session, when
    /// [`Self::change_blocked`] says so.
    pub fn open_shell(
        &self,
        key: &ObjectKey,
        container: &str,
        cols: u16,
        rows: u16,
    ) -> (ShellSession, crate::exec::ShellEvents) {
        if let Some(why) = self.change_blocked(&key.cluster) {
            return ShellSession::failed(why.to_string());
        }
        if key.kind != Kind::Pod {
            return ShellSession::failed("Shells only open on pods".into());
        }
        let Some(client) = self.session(&key.cluster).and_then(|s| s.client()) else {
            return ShellSession::failed("The cluster is not connected".into());
        };
        let req = ShellRequest {
            namespace: key.namespace.as_deref().unwrap_or_default().to_string(),
            pod: key.name.to_string(),
            container: container.to_string(),
            cols,
            rows,
            attach: false,
        };
        ShellSession::start(client, self.runtime.handle(), req)
    }

    /// Why a debug container cannot be added to pod `key` right now: changes
    /// are blocked on its cluster, or the account may not add ephemeral
    /// containers or attach to them. Asks the cluster like [`Self::denied`].
    pub fn debug_blocked(&self, key: &ObjectKey) -> Option<String> {
        if let Some(why) = self.change_blocked(&key.cluster) {
            return Some(why.to_string());
        }
        self.access_denied(key, "patch", Some("ephemeralcontainers"))
            .or_else(|| self.access_denied(key, "create", Some("attach")))
    }

    /// Adds a debug container running `image` to pod `key`, sharing the
    /// processes of `target`, and answers with its name once it runs (see
    /// [`crate::debug`]). Refused when [`Self::change_blocked`] says so.
    pub fn start_debug(
        &self,
        key: &ObjectKey,
        target: &str,
        image: &str,
    ) -> oneshot::Receiver<Result<String, String>> {
        let (tx, rx) = oneshot::channel();
        if let Some(why) = self.change_blocked(&key.cluster) {
            let _ = tx.send(Err(why.to_string()));
            return rx;
        }
        if key.kind != Kind::Pod {
            let _ = tx.send(Err("Debug containers can only be added to pods".into()));
            return rx;
        }
        let image = image.trim();
        if image.is_empty() {
            let _ = tx.send(Err("The debug container needs an image".into()));
            return rx;
        }
        let Some(client) = self.session(&key.cluster).and_then(|s| s.client()) else {
            let _ = tx.send(Err("The cluster is not connected".into()));
            return rx;
        };
        let expected_uid = self
            .shared
            .store
            .get(key)
            .map(|o| o.uid.clone())
            .filter(|u| !u.is_empty());
        let req = crate::debug::DebugRequest {
            namespace: key.namespace.as_deref().unwrap_or_default().to_string(),
            pod: key.name.to_string(),
            expected_uid,
            target: target.to_string(),
            image: image.to_string(),
        };
        let api: Api<Pod> = Api::namespaced(client, &req.namespace);
        self.runtime.spawn(async move {
            let result = crate::debug::start(api, &req).await;
            match &result {
                Ok(name) => tracing::info!(
                    target: "orrery::actions",
                    pod = %req.pod, container = %name, "debug container running"
                ),
                Err(e) => tracing::warn!(
                    target: "orrery::actions",
                    pod = %req.pod, error = %e, "debug container refused"
                ),
            }
            let _ = tx.send(result);
        });
        rx
    }

    /// Attaches to the shell of debug container `container` of pod `key`
    /// (see [`Self::start_debug`]), like [`Self::open_shell`].
    pub fn attach_debug(
        &self,
        key: &ObjectKey,
        container: &str,
        cols: u16,
        rows: u16,
    ) -> (ShellSession, crate::exec::ShellEvents) {
        if let Some(why) = self.change_blocked(&key.cluster) {
            return ShellSession::failed(why.to_string());
        }
        if key.kind != Kind::Pod {
            return ShellSession::failed("Shells only open on pods".into());
        }
        let Some(client) = self.session(&key.cluster).and_then(|s| s.client()) else {
            return ShellSession::failed("The cluster is not connected".into());
        };
        let req = ShellRequest {
            namespace: key.namespace.as_deref().unwrap_or_default().to_string(),
            pod: key.name.to_string(),
            container: container.to_string(),
            cols,
            rows,
            attach: true,
        };
        ShellSession::start(client, self.runtime.handle(), req)
    }

    /// Why ports of pod or Service `key` cannot be forwarded right now: the
    /// cluster is not connected (or not a real one), or the account may not
    /// forward to pods in its namespace. Forwarding reads, so it needs no
    /// allowing on production clusters.
    pub fn forward_blocked(&self, key: &ObjectKey) -> Option<String> {
        if self.is_synthetic(&key.cluster) {
            return Some("The performance test cluster has no ports to forward".into());
        }
        if !matches!(key.kind, Kind::Pod | Kind::Service) {
            return Some("Only pods and Services can be forwarded".into());
        }
        match self.session(&key.cluster) {
            Some(s) if s.info().state.is_usable() => {}
            _ => return Some("The cluster is not connected".into()),
        }
        // A Service is forwarded to its pods, so it is the pods' permission;
        // finding them reads the Service and its EndpointSlices.
        let in_namespace = |kind| {
            ObjectKey::new(
                key.cluster.clone(),
                kind,
                key.namespace.as_deref(),
                &key.name,
            )
        };
        let denied = self.access_denied(&in_namespace(Kind::Pod), "create", Some("portforward"));
        if key.kind != Kind::Service {
            return denied;
        }
        denied
            .or_else(|| self.access_denied(key, "get", None))
            .or_else(|| self.access_denied(&in_namespace(Kind::EndpointSlice), "list", None))
    }

    /// Forwards 127.0.0.1:`local_port` (any free port for 0) to `port` of pod
    /// or Service `key` until [`Self::stop_forward`] or Orrery quits. Without a local
    /// port, the pod's port number is used when it is free (as
    /// `kubectl port-forward` does), else any free port.
    pub fn start_forward(
        &self,
        key: &ObjectKey,
        port: u16,
        local_port: Option<u16>,
    ) -> Result<ForwardInfo, String> {
        if self.is_synthetic(&key.cluster) {
            return Err("The performance test cluster has no ports to forward".into());
        }
        if !matches!(key.kind, Kind::Pod | Kind::Service) {
            return Err("Only pods and Services can be forwarded".into());
        }
        let session = self
            .session(&key.cluster)
            .filter(|s| s.info().state.is_usable() && s.client().is_some())
            .ok_or("The cluster is not connected")?
            .clone();
        let client: crate::forward::ClientSource = Arc::new(move || session.client());
        let id = self.next_forward.fetch_add(1, Ordering::Relaxed);
        let shared = self.shared.clone();
        let notify: Arc<dyn Fn() + Send + Sync> = Arc::new(move || shared.notify_info());
        let start = |local| {
            PortForward::start(
                client.clone(),
                self.runtime.handle(),
                id,
                key.clone(),
                port,
                local,
                notify.clone(),
            )
        };
        let forward = match local_port {
            Some(local) => start(local)?,
            // Ports below 1024 need privileges; taken ones fail too.
            None => start(port).or_else(|_| start(0))?,
        };
        let info = forward.info();
        self.forwards.lock().unwrap().push(forward);
        self.shared.notify_info();
        Ok(info)
    }

    /// The running forwards, oldest first.
    pub fn forwards(&self) -> Vec<ForwardInfo> {
        self.forwards
            .lock()
            .unwrap()
            .iter()
            .map(PortForward::info)
            .collect()
    }

    pub fn stop_forward(&self, id: u64) {
        self.forwards.lock().unwrap().retain(|f| f.info().id != id);
        self.shared.notify_info();
    }

    /// Why the account may not `verb` the resource of `key` (or its
    /// `subresource`), as far as the cluster said; see [`Self::denied`].
    fn access_denied(
        &self,
        key: &ObjectKey,
        verb: &'static str,
        subresource: Option<&'static str>,
    ) -> Option<String> {
        if self.is_synthetic(&key.cluster) {
            return None;
        }
        let session = self.session(&key.cluster)?.clone();
        if !session.info().state.is_usable() {
            return None;
        }
        // The generation before the client: a client of a newer connection
        // than the question says is harmless, an older one is not.
        let generation = session.generation();
        let client = session.client()?;
        let ar = resource(&session, key.kind)?;
        let q = AccessQuestion {
            cluster: key.cluster.clone(),
            generation,
            group: ar.group.clone(),
            resource: ar.plural.clone(),
            subresource,
            namespace: key.namespace.as_deref().map(str::to_string),
            verb,
        };
        let (shown, ask) = self.access.lock().unwrap().lookup(&q, Instant::now());
        if ask {
            let cache = self.access.clone();
            let shared = self.shared.clone();
            self.runtime.spawn(async move {
                let answer = review(client, &q).await;
                if let Answer::Unknown = answer {
                    tracing::debug!(
                        target: "orrery::actions",
                        cluster = %q.cluster, resource = %q.resource,
                        "access review failed"
                    );
                }
                // An answer for a connection that has since been replaced is
                // not the current account's.
                if session.generation() == q.generation {
                    cache.lock().unwrap().answer(q, answer, Instant::now());
                    shared.notify_info();
                }
            });
        }
        match shown {
            Some(Answer::Denied(why)) => Some(why),
            _ => None,
        }
    }

    /// Sends one of the few changes Orrery makes (see [`orrery_core::actions`])
    /// and reports whether the cluster accepted it. Every attempt and its
    /// outcome is logged. The caller asks the user first; a change the
    /// cluster or the object cannot take right now (see
    /// [`Self::change_blocked`] and [`Action::blocked`]) is refused here too.
    pub fn act(
        &self,
        obj: &Object,
        action: Action,
        arg: Option<Arg>,
    ) -> oneshot::Receiver<Result<(), String>> {
        let (tx, rx) = oneshot::channel();
        let key = obj.key.clone();
        if !action.kinds().contains(&key.kind) {
            let _ = tx.send(Err(format!(
                "{} does not apply to {}",
                action.label(),
                key.kind.meta().kind
            )));
            return rx;
        }
        if let Some(why) = self.change_blocked(&key.cluster) {
            let _ = tx.send(Err(why.to_string()));
            return rx;
        }
        if obj.uid.trim().is_empty() {
            let _ = tx.send(Err("The object has no uid; cannot guard the change".into()));
            return rx;
        }
        if action == Action::Scale
            && let Some(Arg::Replicas(n)) = &arg
            && *n > orrery_core::actions::MAX_REPLICAS
        {
            let _ = tx.send(Err(format!(
                "Replicas cannot exceed {}",
                orrery_core::actions::MAX_REPLICAS
            )));
            return rx;
        }
        let now = orrery_core::time::format_rfc3339(orrery_core::time::now_unix());
        let Some(request) = action.request(obj, &now, arg.as_ref()) else {
            let _ = tx.send(Err(format!(
                "{} needs a value it was not given",
                action.label()
            )));
            return rx;
        };
        // Checked against the object as the store has it now (the caller's
        // copy may predate a pause, say); the uid guard below still comes
        // from the caller's copy.
        let live = self.shared.store.get(&key);
        if let Some(why) = self
            .change_blocked(&key.cluster)
            .or_else(|| action.blocked(live.as_deref().unwrap_or(obj)))
        {
            let _ = tx.send(Err(why.to_string()));
            return rx;
        }
        let Some(session) = self.session(&key.cluster).cloned() else {
            let _ = tx.send(Err("The cluster is not in the kubeconfig".into()));
            return rx;
        };
        tracing::info!(
            target: "orrery::actions",
            cluster = %key.cluster, kind = key.kind.meta().kind,
            namespace = key.namespace(), name = %key.name, action = action.label(),
            "sending"
        );
        self.runtime.spawn(async move {
            let result = async {
                let api = dynamic_api(&session, key.kind, key.namespace.as_deref())?;
                match request {
                    Request::MergePatch(body) => {
                        let params = PatchParams {
                            field_manager: Some(FIELD_MANAGER.into()),
                            ..Default::default()
                        };
                        api.patch(&key.name, &params, &Patch::Merge(&body))
                            .await
                            .map(drop)
                    }
                    Request::StrategicPatch(body) => {
                        let params = PatchParams {
                            field_manager: Some(FIELD_MANAGER.into()),
                            ..Default::default()
                        };
                        api.patch(&key.name, &params, &Patch::Strategic(&body))
                            .await
                            .map(drop)
                    }
                    Request::Delete { uid } => {
                        let params = DeleteParams {
                            preconditions: Some(Preconditions {
                                uid: Some(uid),
                                resource_version: None,
                            }),
                            ..Default::default()
                        };
                        api.delete(&key.name, &params).await.map(drop)
                    }
                    Request::CreateJobFrom { uid } => {
                        // The job template is read fresh, from the CronJob
                        // the dialog was about.
                        let cron = api.get(&key.name).await.map_err(|e| action_error(&e))?;
                        if cron.metadata.uid.as_deref() != Some(uid.as_str()) {
                            return Err(STALE.to_string());
                        }
                        let cron = serde_json::to_value(&cron).map_err(|e| e.to_string())?;
                        let job = orrery_core::actions::job_from_cron(&cron)
                            .ok_or("The CronJob has no job template")?;
                        let job: DynamicObject =
                            serde_json::from_value(job).map_err(|e| e.to_string())?;
                        let jobs = dynamic_api(&session, Kind::Job, key.namespace.as_deref())?;
                        let params = PostParams {
                            field_manager: Some(FIELD_MANAGER.into()),
                            ..Default::default()
                        };
                        jobs.create(&params, &job).await.map(drop)
                    }
                }
                .map_err(|e| action_error(&e))
            }
            .await;
            match &result {
                Ok(()) => tracing::info!(
                    target: "orrery::actions",
                    cluster = %key.cluster, kind = key.kind.meta().kind,
                    namespace = key.namespace(), name = %key.name, action = action.label(),
                    "accepted"
                ),
                Err(e) => tracing::warn!(
                    target: "orrery::actions",
                    cluster = %key.cluster, kind = key.kind.meta().kind,
                    namespace = key.namespace(), name = %key.name, action = action.label(),
                    error = %e, "refused"
                ),
            }
            let _ = tx.send(result);
        });
        rx
    }

    /// Why `key`'s YAML cannot be edited right now: changes are blocked on
    /// its cluster, the kind is not edited here (see
    /// [`orrery_core::edit::not_editable`]), or the account may not update
    /// it. Asks the cluster like [`Self::denied`].
    pub fn edit_blocked(&self, key: &ObjectKey) -> Option<String> {
        // What allowing changes would not fix comes first: told "read-only"
        // the user would allow changes only to be refused again.
        self.edit_denied(key)
            .or_else(|| self.change_blocked(&key.cluster).map(str::to_string))
    }

    /// Why `key` could not be edited even with changes allowed: the kind
    /// is not edited here, or the account may not update it (asked like
    /// [`Self::denied`]).
    pub fn edit_denied(&self, key: &ObjectKey) -> Option<String> {
        if let Some(why) = orrery_core::edit::not_editable(key.kind) {
            return Some(why.to_string());
        }
        self.access_denied(key, "update", None)
    }

    /// Sends an edited object (from [`orrery_core::edit::prepare`]) as an
    /// update of `key`; with `dry_run` the cluster only checks it (its
    /// validation and admission run, nothing is stored). Refused when
    /// [`Self::edit_blocked`] says so, and by the cluster when the object
    /// changed since the edit started.
    pub fn update_object(
        &self,
        key: &ObjectKey,
        body: serde_json::Value,
        dry_run: bool,
    ) -> oneshot::Receiver<Result<(), String>> {
        let (tx, rx) = oneshot::channel();
        let blocked =
            orrery_core::edit::not_editable(key.kind).or_else(|| self.change_blocked(&key.cluster));
        if let Some(why) = blocked {
            let _ = tx.send(Err(why.to_string()));
            return rx;
        }
        if let Err(why) = validate_update_body(key, &body) {
            let _ = tx.send(Err(why));
            return rx;
        }
        let Some(session) = self.session(&key.cluster).cloned() else {
            let _ = tx.send(Err("The cluster is not in the kubeconfig".into()));
            return rx;
        };
        let key = key.clone();
        if !dry_run {
            tracing::info!(
                target: "orrery::actions",
                cluster = %key.cluster, kind = key.kind.meta().kind,
                namespace = key.namespace(), name = %key.name, "sending edit"
            );
        }
        self.runtime.spawn(async move {
            let result = async {
                let api = dynamic_api(&session, key.kind, key.namespace.as_deref())?;
                let obj: DynamicObject = serde_json::from_value(body)
                    .map_err(|e| format!("The object cannot be sent: {e}"))?;
                let params = PostParams {
                    dry_run,
                    field_manager: Some(FIELD_MANAGER.into()),
                };
                api.replace(&key.name, &params, &obj)
                    .await
                    .map(drop)
                    .map_err(|e| edit_error(&e))
            }
            .await;
            if !dry_run {
                match &result {
                    Ok(()) => tracing::info!(
                        target: "orrery::actions",
                        cluster = %key.cluster, kind = key.kind.meta().kind,
                        namespace = key.namespace(), name = %key.name, "edit accepted"
                    ),
                    Err(e) => tracing::warn!(
                        target: "orrery::actions",
                        cluster = %key.cluster, kind = key.kind.meta().kind,
                        namespace = key.namespace(), name = %key.name, error = %e,
                        "edit refused"
                    ),
                }
            }
            let _ = tx.send(result);
        });
        rx
    }

    /// Why a file cannot be checked against `cluster` right now: the
    /// performance test cluster, or one that is not connected. A read-only
    /// production cluster can be checked (a dry run stores nothing); only
    /// [`Self::apply_checked`] needs changes allowed.
    pub fn check_blocked(&self, cluster: &ClusterId) -> Option<&'static str> {
        if self.is_synthetic(cluster) {
            return Some("The performance test cluster cannot be changed");
        }
        match self.session(cluster) {
            Some(s) if s.info().state.is_usable() => None,
            _ => Some("The cluster is not connected"),
        }
    }

    /// Checks the objects of a file (from [`orrery_core::apply::parse`])
    /// against `cluster` in dry runs; see [`crate::apply::check`].
    pub fn check_apply(
        &self,
        cluster: &ClusterId,
        objects: Vec<serde_json::Value>,
        namespace: String,
        force: bool,
    ) -> oneshot::Receiver<Result<Vec<orrery_core::apply::Checked>, String>> {
        let (tx, rx) = oneshot::channel();
        let client = match self.check_blocked(cluster) {
            Some(why) => Err(why.to_string()),
            None => self
                .session(cluster)
                .and_then(|s| s.client())
                .ok_or_else(|| "The cluster is not connected".to_string()),
        };
        let client = match client {
            Ok(c) => c,
            Err(why) => {
                let _ = tx.send(Err(why));
                return rx;
            }
        };
        self.runtime.spawn(async move {
            let checked = crate::apply::check(client, objects, &namespace, force).await;
            let _ = tx.send(Ok(checked));
        });
        rx
    }

    /// Applies the checked objects that change something (see
    /// [`crate::apply::send`]): each one's result, in order. Refused as a
    /// whole when [`Self::change_blocked`] says so.
    #[allow(clippy::type_complexity)]
    pub fn apply_checked(
        &self,
        cluster: &ClusterId,
        checked: Vec<orrery_core::apply::Checked>,
        namespace: String,
        force: bool,
    ) -> oneshot::Receiver<Result<Vec<(String, Result<(), String>)>, String>> {
        let (tx, rx) = oneshot::channel();
        let client = match self.change_blocked(cluster) {
            Some(why) => Err(why.to_string()),
            None => self
                .session(cluster)
                .and_then(|s| s.client())
                .ok_or_else(|| "The cluster is not connected".to_string()),
        };
        let client = match client {
            Ok(c) => c,
            Err(why) => {
                let _ = tx.send(Err(why));
                return rx;
            }
        };
        let sends = checked.iter().filter(|c| c.outcome.sends()).count();
        tracing::info!(
            target: "orrery::actions",
            cluster = %cluster, objects = sends, force, "applying a file"
        );
        self.runtime.spawn(async move {
            let sent = crate::apply::send(client, checked, &namespace, force).await;
            let _ = tx.send(Ok(sent));
        });
        rx
    }

    fn is_synthetic(&self, id: &ClusterId) -> bool {
        self.synthetic.as_ref().is_some_and(|s| &s.id == id)
    }

    /// Starts streaming logs. Dropping the session stops the streams.
    pub fn open_logs(&self, cluster: &ClusterId, req: LogRequest) -> LogSession {
        match self.session(cluster).and_then(|s| s.client()) {
            Some(client) => LogSession::start(client, self.runtime.handle(), req, 50_000),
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

/// Ensures an update payload carries its optimistic-concurrency guards and
/// targets the expected object even if a caller bypassed `edit::prepare`.
fn validate_update_body(key: &ObjectKey, body: &serde_json::Value) -> Result<(), String> {
    let field = |p: &str| {
        body.pointer(p)
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.trim().is_empty())
    };
    if field("/metadata/uid").is_none() || field("/metadata/resourceVersion").is_none() {
        return Err("The edited object is missing its uid or resourceVersion".into());
    }
    if field("/metadata/name") != Some(key.name.as_ref()) {
        return Err("The edited object's name does not match the target".into());
    }
    if key.kind.meta().namespaced && field("/metadata/namespace") != key.namespace.as_deref() {
        return Err("The edited object's namespace does not match the target".into());
    }
    Ok(())
}

/// A workload and the ReplicaSets or ControllerRevisions next to it.
pub type Revisions = Result<(serde_json::Value, Vec<serde_json::Value>), String>;

/// An action refused by its uid guard.
const STALE: &str =
    "The object was deleted and created again since the page loaded; nothing was changed";

/// A short reason for a refused change: the API server's message where there
/// is one ("pods \"web\" is forbidden: User ... cannot delete ..."), not the
/// whole error chain.
pub(crate) fn action_error(err: &kube::Error) -> String {
    match err {
        // The uid guard: the object was deleted and created again (a patch
        // is refused as changing the uid, a delete fails its precondition).
        kube::Error::Api(status)
            if (status.code == 422 && status.message.contains("metadata.uid"))
                || (status.code == 409
                    && (status.message.contains("Precondition failed: UID")
                        || status.message.contains("UID in the precondition"))) =>
        {
            STALE.into()
        }
        kube::Error::Api(status) if status.code == 409 && status.reason == "Conflict" => {
            format!("{}; nothing was changed", capitalized(&status.message))
        }
        kube::Error::Api(status) if !status.message.is_empty() => capitalized(&status.message),
        other => capitalized(&crate::session::error_chain(other)),
    }
}

/// What an edit's refusal means for the user.
fn edit_error(err: &kube::Error) -> String {
    match err {
        kube::Error::Api(status)
            if status.code == 409 && status.message.contains("the object has been modified") =>
        {
            CHANGED_MEANWHILE.into()
        }
        other => action_error(other),
    }
}

/// An edit refused because the object changed after the edit started.
pub const CHANGED_MEANWHILE: &str =
    "The object changed on the cluster since you started editing; nothing was saved";

/// `text` with a capital first letter: refusals are shown as a sentence of
/// their own. The API server's messages start in lower case ("pods \"web\" is
/// forbidden: ...").
pub(crate) fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// Asks the cluster whether the user may do what `q` asks.
async fn review(client: kube::Client, q: &AccessQuestion) -> Answer {
    use k8s_openapi::api::authorization::v1::{
        ResourceAttributes, SelfSubjectAccessReview, SelfSubjectAccessReviewSpec,
    };
    let review = SelfSubjectAccessReview {
        spec: SelfSubjectAccessReviewSpec {
            resource_attributes: Some(ResourceAttributes {
                group: Some(q.group.clone()),
                resource: Some(q.resource.clone()),
                subresource: q.subresource.map(str::to_string),
                namespace: q.namespace.clone(),
                verb: Some(q.verb.into()),
                ..Default::default()
            }),
            ..Default::default()
        },
        ..Default::default()
    };
    let api: Api<SelfSubjectAccessReview> = Api::all(client);
    match api.create(&Default::default(), &review).await {
        Ok(r) => match r.status {
            Some(st) if st.allowed => Answer::Allowed,
            // Not allowed by any authorizer; `denied` alone is an explicit
            // no, but both mean the request would fail.
            Some(_) => Answer::Denied(orrery_core::actions::denial(
                q.verb,
                &q.resource,
                q.subresource,
                q.namespace.as_deref(),
            )),
            None => Answer::Unknown,
        },
        Err(_) => Answer::Unknown,
    }
}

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
        // Don't block app shutdown on in-flight requests.
        let rt = std::mem::replace(
            &mut self.runtime,
            tokio::runtime::Builder::new_current_thread()
                .build()
                .expect("runtime"),
        );
        rt.shutdown_background();
    }
}

#[cfg(test)]
mod tests {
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
}
