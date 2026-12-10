//! The few changes Orrery can make to a cluster, and exactly what each sends.
//!
//! Besides editing an object's YAML (see [`crate::edit`]), these are the "I
//! found the problem, now nudge it" actions: ask Flux to reconcile, suspend or
//! resume it (or a CronJob), restart a workload's pods, scale it, roll it back
//! to an earlier revision, pause or resume a Deployment's rollout, run a
//! CronJob now, cordon or uncordon a node, delete a pod. Each is a single
//! patch, delete or create of one object, described here so the confirmation
//! dialog can show the user the exact change before it is sent.
//!
//! Production clusters (see [`crate::cluster::is_production`]) stay read-only
//! until the user allows changes for that cluster, which lasts until Orrery
//! quits.

use serde_json::{Value, json};

use crate::object::{Object, ObjectData};
use crate::{Kind, ObjectKey};

/// The annotation Flux controllers watch to reconcile now (`flux reconcile`).
pub const RECONCILE_ANNOTATION: &str = "reconcile.fluxcd.io/requestedAt";
/// The pod template annotation `kubectl rollout restart` sets.
pub const RESTART_ANNOTATION: &str = "kubectl.kubernetes.io/restartedAt";
/// Field manager recorded on Orrery's patches.
pub const FIELD_MANAGER: &str = "orrery";
/// The annotation `kubectl create job --from=cronjob/…` puts on the Job.
pub const INSTANTIATE_ANNOTATION: &str = "cronjob.kubernetes.io/instantiate";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Action {
    /// Ask a Flux object's controller to reconcile now.
    Reconcile,
    /// Stop Flux reconciling an object, or a CronJob starting Jobs
    /// (`spec.suspend: true`).
    Suspend,
    /// Let Flux reconcile it again, right away, the CronJob run again, or a
    /// paused Deployment roll out again (`spec.paused: false`).
    Resume,
    /// Pause a Deployment's rollout (`spec.paused: true`).
    Pause,
    /// Start a Job from a CronJob's job template now.
    RunNow,
    /// Mark a node unschedulable.
    Cordon,
    /// Let pods be scheduled on a node again.
    Uncordon,
    /// Replace a workload's pods with a rolling update.
    Restart,
    /// Delete a pod (its controller, if any, creates a new one).
    DeletePod,
    /// Set a Deployment's or StatefulSet's replicas ([`Arg::Replicas`]).
    Scale,
    /// Put an earlier revision's pod template back ([`Arg::Revision`]).
    Rollback,
}

/// What an action that needs more than the object is made with.
#[derive(Clone, Debug, PartialEq)]
pub enum Arg {
    Replicas(u32),
    Revision(RollbackTo),
}

/// The revision a roll back returns to.
#[derive(Clone, Debug, PartialEq)]
pub struct RollbackTo {
    pub number: i64,
    /// Its pod template, as [`crate::rollout::restore_template`] gives it.
    pub template: Value,
}

/// The most replicas a scale asks for (a typo guard, far below int32).
pub const MAX_REPLICAS: u32 = 10_000;

/// What an action sends.
#[derive(Clone, Debug, PartialEq)]
pub enum Request {
    /// A JSON merge patch (`application/merge-patch+json`).
    MergePatch(Value),
    /// A strategic merge patch, for replacing a pod template whole
    /// (`$patch: replace`), as `kubectl rollout undo` sends.
    StrategicPatch(Value),
    /// A delete, only if the object still has this uid (a pod recreated under
    /// the same name since the page was drawn is left alone).
    Delete { uid: String },
    /// A Job created from the CronJob's job template (see [`job_from_cron`]),
    /// read fresh when sent, only if the CronJob still has this uid.
    CreateJobFrom { uid: String },
}

impl Action {
    pub fn label(self) -> &'static str {
        match self {
            Action::Reconcile => "Reconcile",
            Action::Suspend => "Suspend",
            Action::Resume => "Resume",
            Action::Restart => "Restart",
            Action::DeletePod => "Delete pod",
            Action::Scale => "Scale",
            Action::Rollback => "Roll back",
            Action::Pause => "Pause",
            Action::RunNow => "Run now",
            Action::Cordon => "Cordon",
            Action::Uncordon => "Uncordon",
        }
    }

    /// The API verb the action needs on the object's resource, for asking the
    /// cluster beforehand whether the user may (see [`denial`]).
    pub fn verb(self) -> &'static str {
        match self {
            Action::DeletePod => "delete",
            Action::RunNow => "create",
            _ => "patch",
        }
    }

    /// The kind whose resource the action changes, when it is not `kind`
    /// itself: Run now creates a Job.
    pub fn target_kind(self, kind: Kind) -> Kind {
        match self {
            Action::RunNow => Kind::Job,
            _ => kind,
        }
    }

    /// The kinds the action can be offered for (see [`available`]).
    pub fn kinds(self) -> &'static [Kind] {
        match self {
            Action::Reconcile => &Kind::FLUX,
            Action::Suspend => &SUSPENDABLE,
            Action::Resume => &RESUMABLE,
            Action::Pause => &[Kind::Deployment],
            Action::RunNow => &[Kind::CronJob],
            Action::Cordon | Action::Uncordon => &[Kind::Node],
            Action::Restart | Action::Rollback => {
                &[Kind::Deployment, Kind::StatefulSet, Kind::DaemonSet]
            }
            Action::Scale => &[Kind::Deployment, Kind::StatefulSet],
            Action::DeletePod => &[Kind::Pod],
        }
    }

    /// The actions offered as buttons and palette commands. Roll back is
    /// offered on a revision instead (the Revisions tab).
    pub const ALL: [Action; 10] = [
        Action::Reconcile,
        Action::Suspend,
        Action::Resume,
        Action::Pause,
        Action::Restart,
        Action::Scale,
        Action::RunNow,
        Action::Cordon,
        Action::Uncordon,
        Action::DeletePod,
    ];

    /// Whether the action needs an [`Arg`].
    pub fn needs_arg(self) -> bool {
        matches!(self, Action::Scale | Action::Rollback)
    }

    /// Past tense, for the notification once the cluster accepted it.
    pub fn done(self) -> &'static str {
        match self {
            Action::Reconcile => "Reconcile requested",
            Action::Suspend => "Suspended",
            Action::Resume => "Resumed",
            Action::Restart => "Restart started",
            Action::DeletePod => "Deleted",
            Action::Scale => "Scaled",
            Action::Rollback => "Roll back started",
            Action::Pause => "Rollout paused",
            Action::RunNow => "Job started",
            Action::Cordon => "Cordoned",
            Action::Uncordon => "Uncordoned",
        }
    }

    /// Whether the action takes something away (the confirm button is red):
    /// scaling to zero does.
    pub fn destructive(self, arg: Option<&Arg>) -> bool {
        match self {
            Action::Suspend | Action::DeletePod => true,
            Action::Scale => matches!(arg, Some(Arg::Replicas(0))),
            _ => false,
        }
    }

    /// The confirmation dialog's question: "Restart Deployment web?",
    /// "Delete pod web-1?", "Roll back Deployment web to revision 3?".
    pub fn title(self, obj: &Object, arg: Option<&Arg>) -> String {
        match (self, arg) {
            (Action::DeletePod, _) => format!("Delete pod {}?", obj.key.name),
            (Action::Pause, _) => format!("Pause the rollout of Deployment {}?", obj.key.name),
            (Action::Resume, _) if obj.key.kind == Kind::Deployment => {
                format!("Resume the rollout of Deployment {}?", obj.key.name)
            }
            (Action::RunNow, _) => format!("Run CronJob {} now?", obj.key.name),
            (Action::Rollback, Some(Arg::Revision(r))) => format!(
                "Roll back {} {} to revision {}?",
                obj.key.kind.meta().kind,
                obj.key.name,
                r.number
            ),
            _ => format!(
                "{} {} {}?",
                self.label(),
                obj.key.kind.meta().kind,
                obj.key.name
            ),
        }
    }

    /// What it does to `obj`, in a sentence, for the confirmation dialog.
    /// `owner` is the object at [`Self::owner_key`], when the store has it.
    pub fn explain(self, obj: &Object, owner: Option<&Object>, arg: Option<&Arg>) -> String {
        let kind = obj.key.kind.meta().kind;
        let cron = obj.key.kind == Kind::CronJob;
        match self {
            Action::Pause => "The rollout is paused: changes to the pod template (a new image, \
                 a restart, a roll back) are not rolled out until it is resumed. Running pods \
                 stay, and scaling still works."
                .to_string(),
            Action::Resume if obj.key.kind == Kind::Deployment => {
                "The rollout carries on: a pod template changed while it was paused rolls \
                 out now, replacing pods."
                    .to_string()
            }
            Action::RunNow => {
                let suspended = obj.workload().is_some_and(|w| w.suspend);
                format!(
                    "Starts a Job now from this CronJob's job template, as kubectl create job \
                     --from=cronjob does. It runs alongside any Job already running, whatever \
                     the concurrency policy, and the schedule is unchanged{}.",
                    if suspended {
                        " (the CronJob stays suspended)"
                    } else {
                        ""
                    }
                )
            }
            Action::Cordon => "Marks the node unschedulable: no new pods are placed on it. \
                 Pods already running on it stay; nothing is drained."
                .to_string(),
            Action::Uncordon => "Lets new pods be placed on the node again.".to_string(),
            Action::Suspend if cron => "The CronJob starts no new Jobs until it is resumed. \
                 Jobs already running carry on."
                .to_string(),
            Action::Resume if cron => {
                "The CronJob starts Jobs on its schedule again. A run missed while it was \
                 suspended may start at once, unless its startingDeadlineSeconds has passed."
                    .to_string()
            }
            Action::Scale => {
                let now = obj.workload().map(|w| w.desired);
                match (arg, now) {
                    (Some(Arg::Replicas(0)), _) => format!(
                        "Sets this {kind} to no pods: every pod of it is stopped until it is \
                         scaled up again."
                    ),
                    (Some(Arg::Replicas(n)), Some(now)) => format!(
                        "Sets this {kind} to {n} pod{} (it wants {now} now). If an autoscaler \
                         manages it, the autoscaler sets the count again.",
                        if *n == 1 { "" } else { "s" }
                    ),
                    _ => format!("Sets how many pods this {kind} runs."),
                }
            }
            Action::Rollback => {
                let to = match arg {
                    Some(Arg::Revision(r)) => format!("revision {}", r.number),
                    _ => "an earlier revision".to_string(),
                };
                format!(
                    "Puts the pod template of {to} back in place, as kubectl rollout undo \
                     does with the template: a new rollout replaces the pods. Replicas, \
                     annotations and the rest of the {kind} stay as they are, and anything \
                     managing it from Git (Flux, Argo CD) may put its own template back."
                )
            }
            Action::Reconcile => format!(
                "Asks Flux to reconcile this {kind} now instead of at its next interval. \
                 Nothing in Git changes."
            ),
            Action::Suspend => format!(
                "Flux stops reconciling this {kind}: changes in Git are not applied and \
                 drift is not corrected until it is resumed. What it applied keeps running."
            ),
            Action::Resume => format!("Flux reconciles this {kind} again, starting right away."),
            Action::Restart => format!(
                "Replaces every pod of this {kind} with a rolling update, as \
                 kubectl rollout restart does. The pod template is otherwise unchanged."
            ),
            Action::DeletePod => match obj.owners.iter().find(|o| o.controller) {
                // A finished Job and a ReplicaSet scaled to zero (the previous
                // one of a Deployment mid-rollout) make no new pod; without the
                // owner in the store, say so only as a condition.
                Some(o)
                    if matches!(o.kind.as_str(), "ReplicaSet" | "StatefulSet" | "DaemonSet") =>
                {
                    match owner.and_then(Object::workload) {
                        Some(w) if w.desired == 0 => format!(
                            "Deletes this pod. Its {} {} wants no pods (scaled to zero), so \
                             nothing replaces it.",
                            o.kind, o.name
                        ),
                        Some(_) => {
                            format!(
                                "Deletes this pod; its {} {} creates a new one.",
                                o.kind, o.name
                            )
                        }
                        None => format!(
                            "Deletes this pod; its {} {} creates a new one if it still wants one.",
                            o.kind, o.name
                        ),
                    }
                }
                Some(o) if o.kind == "Job" => match owner.and_then(Object::workload) {
                    Some(w) if w.complete || w.job_failed => format!(
                        "Deletes this pod. Its Job {} has finished and does not create a new \
                         one: the pod and its logs are gone for good.",
                        o.name
                    ),
                    Some(_) => format!(
                        "Deletes this pod; its Job {} is still running and creates a new one.",
                        o.name
                    ),
                    None => format!(
                        "Deletes this pod. Its Job {} creates a new one only while it is still \
                         running; a finished Job does not, and the pod's logs are gone with it.",
                        o.name
                    ),
                },
                Some(o) => format!(
                    "Deletes this pod. Whether a new one is created is up to its {} {}.",
                    o.kind, o.name
                ),
                None => "Deletes this pod. Nothing owns it, so nothing creates it again: \
                         it is gone for good."
                    .to_string(),
            },
        }
    }

    /// The object whose state [`Self::explain`] takes into account: a pod's
    /// controlling ReplicaSet, StatefulSet, DaemonSet or Job.
    pub fn owner_key(self, obj: &Object) -> Option<ObjectKey> {
        if self != Action::DeletePod {
            return None;
        }
        let o = obj.owners.iter().find(|o| o.controller)?;
        let kind = match (o.group.as_str(), o.kind.as_str()) {
            ("apps", "ReplicaSet") => Kind::ReplicaSet,
            ("apps", "StatefulSet") => Kind::StatefulSet,
            ("apps", "DaemonSet") => Kind::DaemonSet,
            ("batch", "Job") => Kind::Job,
            _ => return None,
        };
        Some(ObjectKey::new(
            obj.key.cluster.clone(),
            kind,
            obj.key.namespace.as_deref(),
            &o.name,
        ))
    }

    /// Why `obj` cannot take this action right now, if it cannot: a restart
    /// of a paused Deployment or of a StatefulSet or DaemonSet that replaces
    /// pods only when they are deleted would be accepted but replace nothing.
    pub fn blocked(self, obj: &Object) -> Option<&'static str> {
        if let ObjectData::Flux(f) = &obj.data
            && f.static_source
        {
            return Some(
                "Flux does not reconcile OCI Helm repositories (type: oci), so this would change nothing",
            );
        }
        let w = obj.workload()?;
        match self {
            Action::Restart if w.paused => Some(
                "The rollout is paused, so a restart would replace no pods until it is resumed",
            ),
            Action::Restart if w.on_delete => Some(
                "Its update strategy is OnDelete: pods are replaced only when deleted, so a restart would replace none",
            ),
            Action::Rollback if w.on_delete => Some(
                "Its update strategy is OnDelete: pods are replaced only when deleted, so a roll back would replace none",
            ),
            // As kubectl, which refuses to roll back a paused Deployment.
            Action::Rollback if w.paused => {
                Some("The rollout is paused: resume it before rolling back")
            }
            _ => None,
        }
    }

    /// What is sent, with `now` (RFC 3339) as the requested or restart time;
    /// `None` when the action needs an [`Arg`] it was not given.
    pub fn request(self, obj: &Object, now: &str, arg: Option<&Arg>) -> Option<Request> {
        // The uid makes a patch fail rather than change an object that was
        // deleted and created again under the same name.
        let uid = obj.uid.as_str();
        Some(match self {
            Action::Resume if obj.key.kind == Kind::CronJob => Request::MergePatch(json!({
                "metadata": { "uid": uid },
                "spec": { "suspend": false }
            })),
            Action::Resume if obj.key.kind == Kind::Deployment => Request::MergePatch(json!({
                "metadata": { "uid": uid },
                "spec": { "paused": false }
            })),
            Action::Pause => Request::MergePatch(json!({
                "metadata": { "uid": uid },
                "spec": { "paused": true }
            })),
            Action::RunNow => Request::CreateJobFrom {
                uid: uid.to_string(),
            },
            Action::Cordon | Action::Uncordon => Request::MergePatch(json!({
                "metadata": { "uid": uid },
                "spec": { "unschedulable": self == Action::Cordon }
            })),
            Action::Scale => {
                let Some(Arg::Replicas(n)) = arg else {
                    return None;
                };
                if *n > MAX_REPLICAS {
                    return None;
                }
                Request::MergePatch(json!({
                    "metadata": { "uid": uid },
                    "spec": { "replicas": n }
                }))
            }
            Action::Rollback => {
                let Some(Arg::Revision(r)) = arg else {
                    return None;
                };
                let mut template = r.template.clone();
                template
                    .as_object_mut()?
                    .insert("$patch".into(), json!("replace"));
                Request::StrategicPatch(json!({
                    "metadata": { "uid": uid },
                    "spec": { "template": template }
                }))
            }
            Action::Reconcile => Request::MergePatch(json!({
                "metadata": { "uid": uid, "annotations": { RECONCILE_ANNOTATION: now } }
            })),
            Action::Suspend => Request::MergePatch(json!({
                "metadata": { "uid": uid },
                "spec": { "suspend": true }
            })),
            // As `flux resume`: unsuspend and ask for a reconcile at once.
            Action::Resume => Request::MergePatch(json!({
                "metadata": { "uid": uid, "annotations": { RECONCILE_ANNOTATION: now } },
                "spec": { "suspend": false }
            })),
            Action::Restart => Request::MergePatch(json!({
                "metadata": { "uid": uid },
                "spec": { "template": { "metadata": { "annotations": { RESTART_ANNOTATION: now } } } }
            })),
            Action::DeletePod => Request::Delete {
                uid: uid.to_string(),
            },
        })
    }
}

/// The kinds that can be suspended and resumed: Flux's and CronJobs.
const SUSPENDABLE: [Kind; 6] = [
    Kind::Kustomization,
    Kind::HelmRelease,
    Kind::GitRepository,
    Kind::HelmRepository,
    Kind::OciRepository,
    Kind::CronJob,
];

/// [`SUSPENDABLE`] and paused Deployments.
const RESUMABLE: [Kind; 7] = [
    Kind::Kustomization,
    Kind::HelmRelease,
    Kind::GitRepository,
    Kind::HelmRepository,
    Kind::OciRepository,
    Kind::CronJob,
    Kind::Deployment,
];

/// The Job `kubectl create job --from=cronjob/<name>` makes from `cron` (the
/// CronJob as the API server returns it): its job template's labels,
/// annotations and spec, the instantiate annotation, and the CronJob as its
/// controlling owner (so deleting the CronJob deletes it). The name is
/// generated by the server from `<name>-manual-`.
pub fn job_from_cron(cron: &Value) -> Option<Value> {
    let meta = cron.get("metadata")?;
    let name = meta.get("name")?.as_str()?;
    let uid = meta.get("uid")?.as_str()?;
    let template = cron.pointer("/spec/jobTemplate")?;
    let mut annotations = template
        .pointer("/metadata/annotations")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    annotations.insert(INSTANTIATE_ANNOTATION.into(), json!("manual"));
    let mut metadata = json!({
        "generateName": format!("{name}-manual-"),
        "annotations": annotations,
        "ownerReferences": [{
            "apiVersion": "batch/v1",
            "kind": "CronJob",
            "name": name,
            "uid": uid,
            "controller": true,
            "blockOwnerDeletion": true,
        }],
    });
    if let Some(ns) = meta.get("namespace") {
        metadata["namespace"] = ns.clone();
    }
    if let Some(labels) = template.pointer("/metadata/labels") {
        metadata["labels"] = labels.clone();
    }
    Some(json!({
        "apiVersion": "batch/v1",
        "kind": "Job",
        "metadata": metadata,
        "spec": template.get("spec")?.clone(),
    }))
}

impl Request {
    /// The change as the dialog shows it: the patch as YAML-ish JSON, or the
    /// delete.
    pub fn describe(&self, key: &ObjectKey) -> String {
        match self {
            Request::MergePatch(v) | Request::StrategicPatch(v) => {
                // The uid is a guard, not a change.
                let mut shown = v.clone();
                if let Some(meta) = shown.get_mut("metadata").and_then(Value::as_object_mut) {
                    meta.remove("uid");
                    if meta.is_empty() {
                        shown.as_object_mut().map(|m| m.remove("metadata"));
                    }
                }
                serde_json::to_string_pretty(&shown).unwrap_or_default()
            }
            Request::Delete { .. } => format!("DELETE {} {}", key.kind.meta().kind, key.name),
            Request::CreateJobFrom { .. } => format!(
                "CREATE Job {}-manual-… in {}\n  from the job template of CronJob {}, owned by it\n  annotation {INSTANTIATE_ANNOTATION}: manual",
                key.name,
                key.namespace(),
                key.name
            ),
        }
    }
}

/// The actions offered for `obj`, in button order. A suspended Flux object
/// offers Resume instead of Reconcile and Suspend.
pub fn available(obj: &Object) -> Vec<Action> {
    match obj.key.kind {
        k if Kind::FLUX.contains(&k) => {
            let suspended = matches!(&obj.data, ObjectData::Flux(f) if f.suspended);
            if suspended {
                vec![Action::Resume]
            } else {
                vec![Action::Reconcile, Action::Suspend]
            }
        }
        Kind::Deployment => {
            let paused = obj.workload().is_some_and(|w| w.paused);
            vec![
                Action::Scale,
                Action::Restart,
                if paused {
                    Action::Resume
                } else {
                    Action::Pause
                },
            ]
        }
        Kind::StatefulSet => vec![Action::Scale, Action::Restart],
        Kind::Node => {
            let cordoned = matches!(&obj.data, ObjectData::Node(n) if n.unschedulable);
            vec![if cordoned {
                Action::Uncordon
            } else {
                Action::Cordon
            }]
        }
        Kind::DaemonSet => vec![Action::Restart],
        Kind::CronJob => {
            let suspended = obj.workload().is_some_and(|w| w.suspend);
            vec![
                if suspended {
                    Action::Resume
                } else {
                    Action::Suspend
                },
                Action::RunNow,
            ]
        }
        Kind::Pod => {
            let deleting = matches!(&obj.data, ObjectData::Pod(p) if p.deleting);
            if deleting {
                vec![]
            } else {
                vec![Action::DeletePod]
            }
        }
        _ => vec![],
    }
}

/// Why a button is greyed out when the cluster said the user may not `verb`
/// `resource` (a plural such as "deployments") in `namespace`.
pub fn denial(
    verb: &str,
    resource: &str,
    subresource: Option<&str>,
    namespace: Option<&str>,
) -> String {
    let what = match (verb, subresource) {
        (_, Some("exec")) => format!("open shells in {resource}"),
        (_, Some("attach")) => format!("attach to containers in {resource}"),
        (_, Some("ephemeralcontainers")) => format!("add debug containers to {resource}"),
        (_, Some("portforward")) => format!("forward ports of {resource}"),
        ("delete", _) => format!("delete {resource}"),
        ("create", _) => format!("create {resource}"),
        ("get", _) => format!("read {resource}"),
        ("list", _) => format!("list {resource}"),
        _ => format!("change {resource}"),
    };
    match namespace {
        Some(ns) => format!("Your account may not {what} in {ns}"),
        None => format!("Your account may not {what}"),
    }
}

/// A palette query that starts with an action ("restart web", "delete pod
/// api-7f", "reconcile apps"): the action and what is left to search for.
/// The whole word is needed, so a search for "res" stays a search.
pub fn parse_command(query: &str) -> Option<(Action, &str)> {
    let query = query.trim_start();
    let (first, rest) = query.split_once(char::is_whitespace).unwrap_or((query, ""));
    let action = Action::ALL.into_iter().find(|a| {
        let verb = a.label().split(' ').next().unwrap_or_default();
        first.eq_ignore_ascii_case(verb)
    })?;
    let mut rest = rest.trim_start();
    // The label's second word may be typed or left out: "delete pod web" and
    // "delete web", "run now backup" and "run backup". So "run now" alone
    // searches for nothing yet; a CronJob called "now" is "run now now".
    if let Some((_, second)) = action.label().split_once(' ') {
        if let Some((word, after)) = rest.split_once(char::is_whitespace)
            && word.eq_ignore_ascii_case(second)
        {
            rest = after.trim_start();
        } else if rest.eq_ignore_ascii_case(second) {
            rest = "";
        }
    }
    Some((action, rest.trim_end()))
}

/// A typed replica count: digits only, at most [`MAX_REPLICAS`].
pub fn parse_replicas(typed: &str) -> Option<u32> {
    let typed = typed.trim();
    if typed.is_empty() || !typed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    typed.parse().ok().filter(|n| *n <= MAX_REPLICAS)
}

/// Whether changes to `cluster` need the user to allow them first.
pub fn needs_unlock(cluster: &crate::ClusterId) -> bool {
    cluster.is_production()
}

/// Whether `typed` confirms allowing changes to `cluster`: the context name,
/// ignoring surrounding spaces.
pub fn unlock_matches(cluster: &crate::ClusterId, typed: &str) -> bool {
    typed.trim() == cluster.as_str()
}

#[cfg(test)]
mod tests;
