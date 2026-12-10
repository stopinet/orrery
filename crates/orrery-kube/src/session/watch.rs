//! Watch stream drivers, metrics polling, Helm chart metadata, and CRD printer columns.

use std::collections::{HashMap, HashSet};
use std::fmt::Debug;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use futures::{Stream, StreamExt};
use k8s_openapi::api::apps::v1::{DaemonSet, Deployment, ReplicaSet, StatefulSet};
use k8s_openapi::api::batch::v1::{CronJob, Job};
use k8s_openapi::api::core::v1::{
    ConfigMap, Event as KEvent, Namespace, Node, Pod, Secret, Service,
};
use k8s_openapi::api::networking::v1::Ingress;
use kube::Client;
use kube::api::{Api, ListParams};
use kube::core::{ApiResource, DynamicObject, GroupVersionKind, PartialObjectMeta};
use kube::runtime::WatchStreamExt as _;
use kube::runtime::watcher::{self, Event};
use orrery_core::store::Usage;
use orrery_core::{ClusterId, Kind, Object, ObjectKey, SessionState, Store};
use serde::de::DeserializeOwned;
use tokio::task::JoinHandle;

use super::{
    AbortOnDrop, ClusterSession, Discovered, HelmCharts, METRICS_INTERVAL, WatchHandle,
    builtin_resource, is_builtin_group, watcher_err,
};
use crate::convert;

impl ClusterSession {
    pub(super) fn spawn_watch(self: &Arc<Self>, kind: Kind) {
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
    pub(super) async fn drive<T, S, F>(self: Arc<Self>, kind: Kind, stream: S, convert: F)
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

    pub(super) async fn poll_metrics(self: Arc<Self>, generation: u64) {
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
pub(super) async fn fetch_helm_charts(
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
pub(super) async fn publish_helm_row(store: &Store, key: &ObjectKey, row: Object, every: Duration) {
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
pub(super) async fn supports_streaming_lists(client: &Client) -> bool {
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
pub(super) async fn discover(client: &Client) -> (Discovered, Vec<GroupRef>) {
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
pub(super) async fn discover_custom(
    client: &Client,
    groups: Vec<GroupRef>,
) -> HashMap<Kind, ApiResource> {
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
