//! Mutating and interactive cluster operations: shell, debug containers,
//! port-forwards, workload/Flux actions, YAML edits, and manifest apply.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use k8s_openapi::api::core::v1::Pod;
use kube::api::{Api, DeleteParams, Patch, PatchParams, PostParams, Preconditions};
use kube::core::DynamicObject;
use orrery_core::actions::{Action, Arg, FIELD_MANAGER, Request};
use orrery_core::{ClusterId, Kind, Object, ObjectKey};
use tokio::sync::oneshot;

use super::{ClusterManager, dynamic_api};
use crate::exec::{ShellRequest, ShellSession};
use crate::forward::{ForwardInfo, PortForward};

impl ClusterManager {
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
}

/// Ensures an update payload carries its optimistic-concurrency guards and
/// targets the expected object even if a caller bypassed `edit::prepare`.
pub(super) fn validate_update_body(
    key: &ObjectKey,
    body: &serde_json::Value,
) -> Result<(), String> {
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
