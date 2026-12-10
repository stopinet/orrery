//! Production read-only unlock state and cached SelfSubjectAccessReview (RBAC) checks.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use kube::api::Api;
use orrery_core::actions::Action;
use orrery_core::{ClusterId, ObjectKey};

use super::{ClusterManager, resource};

/// One question to the cluster: may the user `verb` `resource` of `group`
/// (or its `subresource`, such as a pod's `exec`) in `namespace`? Asked per
/// connection (`generation`): the account can be
/// another one after any reconnect, a sign-in or a refreshed credential.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct AccessQuestion {
    pub(super) cluster: ClusterId,
    pub(super) generation: u64,
    pub(super) group: String,
    pub(super) resource: String,
    pub(super) subresource: Option<&'static str>,
    pub(super) namespace: Option<String>,
    pub(super) verb: &'static str,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Answer {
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
pub(super) struct AccessCache {
    pub(super) entries: HashMap<AccessQuestion, Entry>,
}

#[derive(Default)]
pub(super) struct Entry {
    /// The latest answer and when it came.
    answer: Option<(Instant, Answer)>,
    /// When the question was last sent, while unanswered.
    asking: Option<Instant>,
}

pub(super) const ACCESS_TTL: Duration = Duration::from_secs(300);
/// A question still unanswered after this is asked again.
pub(super) const ACCESS_TIMEOUT: Duration = Duration::from_secs(30);

impl AccessCache {
    /// The answer to show now (the latest, even when old) and whether to ask
    /// (again). Records that asking started when it says to ask.
    pub(super) fn lookup(&mut self, q: &AccessQuestion, now: Instant) -> (Option<Answer>, bool) {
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
    pub(super) fn answer(&mut self, q: AccessQuestion, answer: Answer, now: Instant) {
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

    /// Drops every cached or in-flight RBAC decision for `cluster` (called when
    /// a context is removed or its session is replaced on kubeconfig reload).
    pub(super) fn clear_cluster(&mut self, cluster: &ClusterId) {
        self.entries.retain(|k, _| &k.cluster != cluster);
    }
}

impl ClusterManager {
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

    /// Why the account may not `verb` the resource of `key` (or its
    /// `subresource`), as far as the cluster said; see [`Self::denied`].
    pub(super) fn access_denied(
        &self,
        key: &ObjectKey,
        verb: &'static str,
        subresource: Option<&'static str>,
    ) -> Option<String> {
        if self.is_synthetic(&key.cluster) {
            return None;
        }
        let session = self.session(&key.cluster)?;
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
            self.rt().spawn(async move {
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
