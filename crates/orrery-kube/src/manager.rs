//! `ClusterManager`: owns the tokio runtime and one `ClusterSession` per context.
//!
//! Every method is non-blocking and safe to call from the UI thread; results come
//! back through the shared `Store`, the cluster-info watch channel or oneshot
//! receivers (all runtime-agnostic, so the GPUI executor can await them).

use std::sync::Arc;
use std::time::Duration;

use kube::api::Api;
use kube::core::DynamicObject;
use orrery_connect::{ConnectionProvider, Direct};
use orrery_core::{ClusterId, ClusterInfo, Kind, ObjectKey, SessionState, Store};
use tokio::runtime::Runtime;
use tokio::sync::{oneshot, watch};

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
        let (tx, rx) = oneshot::channel();
        let Some(session) = self.session(&key.cluster).cloned() else {
            let _ = tx.send(Err("unknown cluster".into()));
            return rx;
        };
        let key = key.clone();
        self.runtime.spawn(async move {
            let result = async {
                let client = session.client().ok_or("cluster is not connected")?;
                let ar = builtin_resource(key.kind)
                    .or_else(|| {
                        let d = session.discovered();
                        d.flux.get(&key.kind).or(d.custom.get(&key.kind)).cloned()
                    })
                    .ok_or("resource kind not served by this cluster")?;
                let api: Api<DynamicObject> = match &key.namespace {
                    Some(ns) => Api::namespaced_with(client, ns, &ar),
                    None => Api::all_with(client, &ar),
                };
                let obj = api.get(&key.name).await.map_err(|e| e.to_string())?;
                let mut v = serde_json::to_value(&obj).map_err(|e| e.to_string())?;
                if key.kind.meta().kind == "Secret" {
                    orrery_core::yaml::redact_secret(&mut v);
                }
                Ok::<_, String>(v)
            }
            .await;
            let _ = tx.send(result.map_err(|e: String| e));
        });
        rx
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
