//! The few changes Orrery can make to a cluster, and exactly what each sends.
//!
//! Besides editing an object's YAML (see [`crate::edit`]), these are the "I
//! found the problem, now nudge it" actions: ask Flux to reconcile, suspend or
//! resume it (or a CronJob), restart a workload's pods, scale it, roll it back
//! to an earlier revision, delete a pod. Each is a single patch or delete of
//! one object, described here so the confirmation dialog can show the user the
//! exact change before it is sent.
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Action {
    /// Ask a Flux object's controller to reconcile now.
    Reconcile,
    /// Stop Flux reconciling an object, or a CronJob starting Jobs
    /// (`spec.suspend: true`).
    Suspend,
    /// Let Flux reconcile it again, right away, or the CronJob run again.
    Resume,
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
        }
    }

    /// The API verb the action needs on the object's resource, for asking the
    /// cluster beforehand whether the user may (see [`denial`]).
    pub fn verb(self) -> &'static str {
        match self {
            Action::DeletePod => "delete",
            _ => "patch",
        }
    }

    /// The kinds the action can be offered for (see [`available`]).
    pub fn kinds(self) -> &'static [Kind] {
        match self {
            Action::Reconcile => &Kind::FLUX,
            Action::Suspend | Action::Resume => &SUSPENDABLE,
            Action::Restart | Action::Rollback => {
                &[Kind::Deployment, Kind::StatefulSet, Kind::DaemonSet]
            }
            Action::Scale => &[Kind::Deployment, Kind::StatefulSet],
            Action::DeletePod => &[Kind::Pod],
        }
    }

    /// The actions offered as buttons and palette commands. Roll back is
    /// offered on a revision instead (the Revisions tab).
    pub const ALL: [Action; 6] = [
        Action::Reconcile,
        Action::Suspend,
        Action::Resume,
        Action::Restart,
        Action::Scale,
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
            Action::Scale => {
                let Some(Arg::Replicas(n)) = arg else {
                    return None;
                };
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
        Kind::Deployment | Kind::StatefulSet => vec![Action::Scale, Action::Restart],
        Kind::DaemonSet => vec![Action::Restart],
        Kind::CronJob => {
            let suspended = obj.workload().is_some_and(|w| w.suspend);
            vec![if suspended {
                Action::Resume
            } else {
                Action::Suspend
            }]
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
        (_, Some("portforward")) => format!("forward ports of {resource}"),
        ("delete", _) => format!("delete {resource}"),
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
    if action == Action::DeletePod {
        // "delete pod web" and "delete web" both work.
        if let Some((word, after)) = rest.split_once(char::is_whitespace)
            && word.eq_ignore_ascii_case("pod")
        {
            rest = after.trim_start();
        } else if rest.eq_ignore_ascii_case("pod") {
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
mod tests {
    use super::*;
    use crate::ClusterId;
    use crate::object::{FluxInfo, OwnerRef};

    fn obj(kind: Kind, data: ObjectData) -> Object {
        Object {
            key: ObjectKey::new(ClusterId::new("dev"), kind, Some("apps"), "web"),
            uid: "u-1".into(),
            resource_version: "1".into(),
            created: None,
            labels: vec![],
            owners: vec![],
            data,
        }
    }

    fn flux(suspended: bool) -> ObjectData {
        ObjectData::Flux(FluxInfo {
            suspended,
            ..Default::default()
        })
    }

    #[test]
    fn flux_objects_offer_reconcile_and_suspend_or_resume() {
        for kind in Kind::FLUX {
            assert_eq!(
                available(&obj(kind, flux(false))),
                [Action::Reconcile, Action::Suspend],
                "{kind:?}"
            );
            assert_eq!(
                available(&obj(kind, flux(true))),
                [Action::Resume],
                "{kind:?}"
            );
        }
    }

    #[test]
    fn workloads_restart_and_pods_delete_unless_already_deleting() {
        for kind in [Kind::Deployment, Kind::StatefulSet] {
            assert_eq!(
                available(&obj(kind, ObjectData::Meta)),
                [Action::Scale, Action::Restart]
            );
        }
        assert_eq!(
            available(&obj(Kind::DaemonSet, ObjectData::Meta)),
            [Action::Restart]
        );
        let pod = |deleting| {
            let mut p = crate::object::testutil::pod("dev", "apps", "web", "Running");
            if let ObjectData::Pod(info) = &mut p.data {
                info.deleting = deleting;
            }
            p
        };
        assert_eq!(available(&pod(false)), [Action::DeletePod]);
        assert!(available(&pod(true)).is_empty());
        for kind in [Kind::ReplicaSet, Kind::Job, Kind::Service, Kind::Secret] {
            assert!(
                available(&obj(kind, ObjectData::Meta)).is_empty(),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn patches_carry_the_uid_guard_and_the_time() {
        let now = "2026-12-04T18:00:00Z";
        let k = obj(Kind::Kustomization, flux(false));
        assert_eq!(
            Action::Reconcile.request(&k, now, None).unwrap(),
            Request::MergePatch(json!({
                "metadata": {"uid": "u-1", "annotations": {RECONCILE_ANNOTATION: now}}
            }))
        );
        assert_eq!(
            Action::Suspend.request(&k, now, None).unwrap(),
            Request::MergePatch(json!({"metadata": {"uid": "u-1"}, "spec": {"suspend": true}}))
        );
        assert_eq!(
            Action::Resume.request(&k, now, None).unwrap(),
            Request::MergePatch(json!({
                "metadata": {"uid": "u-1", "annotations": {RECONCILE_ANNOTATION: now}},
                "spec": {"suspend": false}
            }))
        );
        let d = obj(Kind::Deployment, ObjectData::Meta);
        assert_eq!(
            Action::Restart.request(&d, now, None).unwrap(),
            Request::MergePatch(json!({
                "metadata": {"uid": "u-1"},
                "spec": {"template": {"metadata": {"annotations": {RESTART_ANNOTATION: now}}}}
            }))
        );
        assert_eq!(
            Action::DeletePod
                .request(&obj(Kind::Pod, ObjectData::Meta), now, None)
                .unwrap(),
            Request::Delete { uid: "u-1".into() }
        );
    }

    #[test]
    fn the_shown_change_leaves_out_the_uid_guard() {
        let k = obj(Kind::Kustomization, flux(false));
        let shown = Action::Suspend
            .request(&k, "t", None)
            .unwrap()
            .describe(&k.key);
        assert!(
            !shown.contains("u-1") && !shown.contains("metadata"),
            "{shown}"
        );
        assert!(shown.contains("\"suspend\": true"), "{shown}");
        let shown = Action::Reconcile
            .request(&k, "t", None)
            .unwrap()
            .describe(&k.key);
        assert!(
            shown.contains(RECONCILE_ANNOTATION) && !shown.contains("uid"),
            "{shown}"
        );
        let p = obj(Kind::Pod, ObjectData::Meta);
        assert_eq!(
            Action::DeletePod
                .request(&p, "t", None)
                .unwrap()
                .describe(&p.key),
            "DELETE Pod web"
        );
    }

    #[test]
    fn dialog_titles_name_the_kind_once() {
        let d = obj(Kind::Deployment, ObjectData::Meta);
        assert_eq!(Action::Restart.title(&d, None), "Restart Deployment web?");
        let k = obj(Kind::Kustomization, flux(false));
        assert_eq!(
            Action::Suspend.title(&k, None),
            "Suspend Kustomization web?"
        );
        let p = obj(Kind::Pod, ObjectData::Meta);
        assert_eq!(Action::DeletePod.title(&p, None), "Delete pod web?");
    }

    #[test]
    fn restart_is_blocked_where_it_would_replace_no_pods() {
        let w = |paused, on_delete| {
            obj(
                Kind::Deployment,
                ObjectData::Workload(crate::object::WorkloadInfo {
                    paused,
                    on_delete,
                    ..Default::default()
                }),
            )
        };
        assert_eq!(Action::Restart.blocked(&w(false, false)), None);
        assert!(
            Action::Restart
                .blocked(&w(true, false))
                .unwrap()
                .contains("paused")
        );
        assert!(
            Action::Restart
                .blocked(&w(false, true))
                .unwrap()
                .contains("OnDelete")
        );
        // Still offered, so the button can say why it is greyed out.
        assert!(available(&w(true, false)).contains(&Action::Restart));
        assert_eq!(
            Action::Reconcile.blocked(&obj(Kind::Kustomization, flux(false))),
            None
        );
    }

    #[test]
    fn deleting_a_pod_says_whether_anything_recreates_it() {
        let mut p = obj(Kind::Pod, ObjectData::Meta);
        assert!(
            Action::DeletePod
                .explain(&p, None, None)
                .contains("gone for good")
        );
        p.owners.push(OwnerRef {
            group: "apps".into(),
            kind: "ReplicaSet".into(),
            name: "web-1".into(),
            uid: "r".into(),
            controller: true,
        });
        let owner = |desired, complete| {
            obj(
                Kind::ReplicaSet,
                ObjectData::Workload(crate::object::WorkloadInfo {
                    desired,
                    complete,
                    ..Default::default()
                }),
            )
        };
        let explain =
            |p: &Object, o: Option<Object>| Action::DeletePod.explain(p, o.as_ref(), None);
        assert!(
            explain(&p, Some(owner(3, false))).ends_with("ReplicaSet web-1 creates a new one.")
        );
        assert!(explain(&p, Some(owner(0, false))).contains("scaled to zero"));
        assert!(explain(&p, None).contains("if it still wants one"));
        for kind in ["StatefulSet", "DaemonSet"] {
            p.owners[0].kind = kind.into();
            assert!(explain(&p, Some(owner(1, false))).ends_with("creates a new one."));
        }
        p.owners[0].kind = "Job".into();
        assert!(explain(&p, Some(owner(1, true))).contains("has finished"));
        assert!(explain(&p, Some(owner(1, false))).contains("still running and creates"));
        assert!(explain(&p, None).contains("a finished Job does not"));
        p.owners[0].kind = "Workflow".into();
        assert!(explain(&p, None).contains("up to its Workflow web-1"));
    }

    #[test]
    fn a_pods_owner_is_looked_up_only_for_kinds_whose_state_matters() {
        let mut p = obj(Kind::Pod, ObjectData::Meta);
        assert_eq!(Action::DeletePod.owner_key(&p), None);
        let owner = |group: &str, kind: &str| OwnerRef {
            group: group.into(),
            kind: kind.into(),
            name: "o".into(),
            uid: "r".into(),
            controller: true,
        };
        p.owners = vec![owner("apps", "ReplicaSet")];
        let key = Action::DeletePod.owner_key(&p).unwrap();
        assert_eq!(
            (key.kind, key.namespace(), &*key.name),
            (Kind::ReplicaSet, "apps", "o")
        );
        p.owners = vec![owner("batch", "Job")];
        assert_eq!(Action::DeletePod.owner_key(&p).unwrap().kind, Kind::Job);
        // A custom `Job` is not a batch Job.
        p.owners = vec![owner("example.com", "Job")];
        assert_eq!(Action::DeletePod.owner_key(&p), None);
        assert_eq!(Action::Restart.owner_key(&p), None);
    }

    #[test]
    fn oci_helm_repositories_take_no_flux_actions() {
        let repo = obj(
            Kind::HelmRepository,
            ObjectData::Flux(FluxInfo {
                static_source: true,
                ..Default::default()
            }),
        );
        for a in [Action::Reconcile, Action::Suspend, Action::Resume] {
            assert!(a.blocked(&repo).unwrap().contains("OCI"), "{a:?}");
        }
        assert_eq!(
            Action::Reconcile.blocked(&obj(Kind::HelmRepository, flux(false))),
            None
        );
    }

    #[test]
    fn only_production_clusters_need_unlocking_by_typing_their_name() {
        let prod = ClusterId::new("kind-orrery-prod");
        assert!(needs_unlock(&prod));
        assert!(!needs_unlock(&ClusterId::new("kind-orrery-dev")));
        assert!(unlock_matches(&prod, " kind-orrery-prod "));
        assert!(!unlock_matches(&prod, "kind-orrery-PROD"));
        assert!(!unlock_matches(&prod, "kind-orrery"));
        assert!(!unlock_matches(&prod, ""));
    }

    #[test]
    fn palette_queries_starting_with_an_action_search_for_its_objects() {
        assert_eq!(parse_command("restart web"), Some((Action::Restart, "web")));
        assert_eq!(
            parse_command("  Reconcile  apps/podinfo "),
            Some((Action::Reconcile, "apps/podinfo"))
        );
        assert_eq!(parse_command("suspend"), Some((Action::Suspend, "")));
        assert_eq!(parse_command("resume x"), Some((Action::Resume, "x")));
        assert_eq!(
            parse_command("delete pod web-1"),
            Some((Action::DeletePod, "web-1"))
        );
        assert_eq!(
            parse_command("delete web-1"),
            Some((Action::DeletePod, "web-1"))
        );
        assert_eq!(parse_command("delete pod"), Some((Action::DeletePod, "")));
        // "podinfo" is a name, not the word "pod".
        assert_eq!(
            parse_command("delete podinfo-1"),
            Some((Action::DeletePod, "podinfo-1"))
        );
        assert_eq!(parse_command("res"), None);
        assert_eq!(parse_command("restarts"), None);
        assert_eq!(parse_command("web restart"), None);
        assert_eq!(parse_command(""), None);
    }

    fn workload(kind: Kind, info: crate::object::WorkloadInfo) -> Object {
        obj(kind, ObjectData::Workload(info))
    }

    #[test]
    fn cron_jobs_suspend_and_resume_without_flux() {
        let cron = |suspend| {
            workload(
                Kind::CronJob,
                crate::object::WorkloadInfo {
                    suspend,
                    ..Default::default()
                },
            )
        };
        assert_eq!(available(&cron(false)), [Action::Suspend]);
        assert_eq!(available(&cron(true)), [Action::Resume]);
        // No Flux annotation on a CronJob.
        assert_eq!(
            Action::Resume.request(&cron(true), "t", None),
            Some(Request::MergePatch(
                json!({"metadata": {"uid": "u-1"}, "spec": {"suspend": false}})
            ))
        );
        assert_eq!(
            Action::Suspend.request(&cron(false), "t", None),
            Some(Request::MergePatch(
                json!({"metadata": {"uid": "u-1"}, "spec": {"suspend": true}})
            ))
        );
        assert!(
            Action::Suspend
                .explain(&cron(false), None, None)
                .contains("no new Jobs")
        );
        assert!(
            !Action::Resume
                .explain(&cron(true), None, None)
                .contains("Flux")
        );
    }

    #[test]
    fn scale_sets_replicas_and_warns_at_zero() {
        let d = workload(
            Kind::Deployment,
            crate::object::WorkloadInfo {
                desired: 2,
                ..Default::default()
            },
        );
        assert_eq!(Action::Scale.request(&d, "t", None), None);
        assert_eq!(
            Action::Scale.request(&d, "t", Some(&Arg::Replicas(5))),
            Some(Request::MergePatch(
                json!({"metadata": {"uid": "u-1"}, "spec": {"replicas": 5}})
            ))
        );
        assert!(Action::Scale.destructive(Some(&Arg::Replicas(0))));
        assert!(!Action::Scale.destructive(Some(&Arg::Replicas(1))));
        let explain = Action::Scale.explain(&d, None, Some(&Arg::Replicas(5)));
        assert!(
            explain.contains("5 pods") && explain.contains("wants 2"),
            "{explain}"
        );
        assert!(
            Action::Scale
                .explain(&d, None, Some(&Arg::Replicas(0)))
                .contains("no pods")
        );
        // A revision is not a replica count.
        let r = Arg::Revision(RollbackTo {
            number: 1,
            template: json!({}),
        });
        assert_eq!(Action::Scale.request(&d, "t", Some(&r)), None);
    }

    #[test]
    fn rollback_replaces_the_template_whole() {
        let mut info = crate::object::WorkloadInfo::default();
        let d = workload(Kind::Deployment, info.clone());
        let to = Arg::Revision(RollbackTo {
            number: 3,
            template: json!({"metadata": {"labels": {"app": "web"}}, "spec": {"containers": []}}),
        });
        assert_eq!(
            Action::Rollback.request(&d, "t", Some(&to)),
            Some(Request::StrategicPatch(json!({
                "metadata": {"uid": "u-1"},
                "spec": {"template": {
                    "metadata": {"labels": {"app": "web"}},
                    "spec": {"containers": []},
                    "$patch": "replace"
                }}
            })))
        );
        assert_eq!(Action::Rollback.request(&d, "t", None), None);
        assert_eq!(
            Action::Rollback.title(&d, Some(&to)),
            "Roll back Deployment web to revision 3?"
        );
        assert!(
            Action::Rollback
                .explain(&d, None, Some(&to))
                .contains("revision 3")
        );
        // The uid guard is not shown as a change.
        let shown = Action::Rollback
            .request(&d, "t", Some(&to))
            .unwrap()
            .describe(&d.key);
        assert!(
            !shown.contains("u-1") && shown.contains("$patch"),
            "{shown}"
        );
        assert_eq!(Action::Rollback.blocked(&d), None);
        info.paused = true;
        let paused = workload(Kind::Deployment, info.clone());
        assert!(
            Action::Rollback
                .blocked(&paused)
                .unwrap()
                .contains("paused")
        );
        info.paused = false;
        info.on_delete = true;
        let on_delete = workload(Kind::StatefulSet, info);
        assert!(
            Action::Rollback
                .blocked(&on_delete)
                .unwrap()
                .contains("OnDelete")
        );
        // Offered on a revision, not as a button or palette command.
        assert!(!Action::ALL.contains(&Action::Rollback));
    }

    #[test]
    fn each_action_is_offered_only_for_its_kinds() {
        for action in Action::ALL {
            for kind in Kind::ALL {
                let data = match kind {
                    k if Kind::FLUX.contains(&k) => flux(action == Action::Resume),
                    Kind::CronJob => ObjectData::Workload(crate::object::WorkloadInfo {
                        suspend: action == Action::Resume,
                        ..Default::default()
                    }),
                    _ => ObjectData::Meta,
                };
                let offered = available(&obj(kind, data)).contains(&action);
                assert_eq!(
                    offered,
                    action.kinds().contains(&kind),
                    "{action:?} on {kind:?}"
                );
            }
        }
    }

    #[test]
    fn denials_name_the_change_and_the_namespace() {
        assert_eq!(Action::DeletePod.verb(), "delete");
        assert_eq!(Action::Restart.verb(), "patch");
        assert_eq!(Action::Reconcile.verb(), "patch");
        assert_eq!(
            denial("patch", "deployments", None, Some("payments")),
            "Your account may not change deployments in payments"
        );
        assert_eq!(
            denial("delete", "pods", None, None),
            "Your account may not delete pods"
        );
        assert_eq!(
            denial("create", "pods", Some("exec"), Some("web")),
            "Your account may not open shells in pods in web"
        );
        assert_eq!(
            denial("create", "pods", Some("portforward"), None),
            "Your account may not forward ports of pods"
        );
    }

    #[test]
    fn replica_counts_are_digits_within_the_limit() {
        assert_eq!(parse_replicas("3"), Some(3));
        assert_eq!(parse_replicas(" 0 "), Some(0));
        assert_eq!(parse_replicas("10000"), Some(MAX_REPLICAS));
        for bad in [
            "",
            "10001",
            "-1",
            "+2",
            "1.5",
            "2e3",
            "99999999999999999999",
            "٣",
        ] {
            assert_eq!(parse_replicas(bad), None, "{bad:?}");
        }
    }
}
