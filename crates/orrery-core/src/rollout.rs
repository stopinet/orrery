//! Rollout history of Deployments, StatefulSets and DaemonSets.
//!
//! A Deployment keeps one ReplicaSet per pod template it has had, numbered by
//! the `deployment.kubernetes.io/revision` annotation; StatefulSets and
//! DaemonSets keep ControllerRevisions, whose `data` holds the template. This
//! module orders them, extracts their templates (normalised like a compared
//! object, see [`crate::compare::normalize`]) and says what changed between
//! consecutive revisions.

use serde_json::{Map, Value};

use crate::compare::{TextDiff, normalize};
use crate::kind::Kind;

/// Revision annotation of a Deployment's ReplicaSets.
pub const REVISION_ANNOTATION: &str = "deployment.kubernetes.io/revision";
/// Why a revision was made (`kubectl annotate ... kubernetes.io/change-cause=`).
pub const CHANGE_CAUSE_ANNOTATION: &str = "kubernetes.io/change-cause";

/// Whether `kind` has a rollout history.
pub fn has_revisions(kind: Kind) -> bool {
    matches!(kind, Kind::Deployment | Kind::StatefulSet | Kind::DaemonSet)
}

/// The kind holding a workload's revisions: ReplicaSets for a Deployment,
/// ControllerRevisions (`apps/v1`) otherwise.
pub fn revision_kind(kind: Kind) -> Option<&'static str> {
    match kind {
        Kind::Deployment => Some("ReplicaSet"),
        Kind::StatefulSet | Kind::DaemonSet => Some("ControllerRevision"),
        _ => None,
    }
}

/// Replica counts of a Deployment's ReplicaSet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Replicas {
    pub desired: u32,
    pub ready: u32,
}

/// One revision of a workload.
#[derive(Clone, Debug)]
pub struct Revision {
    pub number: i64,
    /// The ReplicaSet or ControllerRevision.
    pub name: String,
    /// Whether `name` is a ReplicaSet (it has a page to link to).
    pub replica_set: bool,
    /// Creation time, unix seconds.
    pub created: Option<i64>,
    /// Container images, init containers first.
    pub images: Vec<String>,
    /// ReplicaSets only.
    pub replicas: Option<Replicas>,
    pub change_cause: Option<String>,
    /// The revision the workload runs now (or is rolling out to).
    pub current: bool,
    /// The pod template, normalised.
    pub template: Value,
    /// The pod template as the revision holds it, to put back on a roll
    /// back (see [`restore_template`]).
    pub restore: Value,
}

fn str_at<'a>(v: &'a Value, pointer: &str) -> Option<&'a str> {
    v.pointer(pointer).and_then(Value::as_str)
}

fn annotation<'a>(v: &'a Value, name: &str) -> Option<&'a str> {
    v.pointer("/metadata/annotations")
        .and_then(|a| a.get(name))
        .and_then(Value::as_str)
}

/// Whether `item` is controlled by (or at least owned by) the object `uid`.
fn owned_by(item: &Value, uid: &str) -> bool {
    item.pointer("/metadata/ownerReferences")
        .and_then(Value::as_array)
        .is_some_and(|owners| owners.iter().any(|o| str_at(o, "/uid") == Some(uid)))
}

/// The pod template a revision object holds, normalised; `Null` if none.
pub fn template_of(item: &Value) -> Value {
    let template = if item.get("kind").and_then(Value::as_str) == Some("ControllerRevision") {
        // `data` is a strategic merge patch replacing the template.
        item.pointer("/data/spec/template")
    } else {
        item.pointer("/spec/template")
    };
    let mut t = template.cloned().unwrap_or(Value::Null);
    if let Some(m) = t.as_object_mut() {
        m.remove("$patch");
    }
    normalize(None, &mut t);
    if let Some(meta) = t.get_mut("metadata").and_then(Value::as_object_mut)
        && meta.is_empty()
    {
        t.as_object_mut().map(|m| m.remove("metadata"));
    }
    t
}

/// The pod template a roll back to `item` puts back, as `kubectl rollout
/// undo` does: a ReplicaSet's without the `pod-template-hash` label its
/// Deployment's controller adds, a ControllerRevision's without its patch
/// directive. `Null` if it holds none.
pub fn restore_template(item: &Value) -> Value {
    let controller_revision =
        item.get("kind").and_then(Value::as_str) == Some("ControllerRevision");
    let template = if controller_revision {
        item.pointer("/data/spec/template")
    } else {
        item.pointer("/spec/template")
    };
    let mut t = template.cloned().unwrap_or(Value::Null);
    if let Some(m) = t.as_object_mut() {
        m.remove("$patch");
    }
    if let Some(labels) = t
        .pointer_mut("/metadata/labels")
        .and_then(Value::as_object_mut)
    {
        labels.remove("pod-template-hash");
    }
    t
}

/// Images of a pod template, init containers first.
pub fn images(template: &Value) -> Vec<String> {
    containers(template)
        .iter()
        .filter_map(|(_, c)| str_at(c, "/image").map(str::to_string))
        .collect()
}

/// `(init, container)` of a pod template, init containers first.
fn containers(template: &Value) -> Vec<(bool, &Value)> {
    let mut out = Vec::new();
    for (field, init) in [("initContainers", true), ("containers", false)] {
        if let Some(list) = template
            .pointer(&format!("/spec/{field}"))
            .and_then(Value::as_array)
        {
            out.extend(list.iter().map(|c| (init, c)));
        }
    }
    out
}

/// The revisions of `owner` (a Deployment, StatefulSet or DaemonSet as
/// fetched) among `items` (ReplicaSets or ControllerRevisions of its
/// namespace; ones it does not own are skipped), newest first.
pub fn revisions(owner: &Value, items: &[Value]) -> Vec<Revision> {
    let uid = str_at(owner, "/metadata/uid").unwrap_or_default();
    let mut out: Vec<Revision> = items
        .iter()
        .filter(|i| !uid.is_empty() && owned_by(i, uid))
        .map(|item| {
            let replica_set =
                item.get("kind").and_then(Value::as_str) != Some("ControllerRevision");
            let number = if replica_set {
                annotation(item, REVISION_ANNOTATION)
                    .and_then(|r| r.parse().ok())
                    .unwrap_or(0)
            } else {
                item.get("revision").and_then(Value::as_i64).unwrap_or(0)
            };
            let template = template_of(item);
            Revision {
                number,
                name: str_at(item, "/metadata/name")
                    .unwrap_or_default()
                    .to_string(),
                replica_set,
                created: str_at(item, "/metadata/creationTimestamp")
                    .and_then(crate::time::parse_rfc3339),
                images: images(&template),
                replicas: replica_set.then(|| {
                    let n = |p: &str| item.pointer(p).and_then(Value::as_u64).unwrap_or(0) as u32;
                    Replicas {
                        desired: n("/spec/replicas"),
                        ready: n("/status/readyReplicas"),
                    }
                }),
                change_cause: annotation(item, CHANGE_CAUSE_ANNOTATION)
                    .filter(|c| !c.is_empty())
                    .map(str::to_string),
                current: false,
                template,
                restore: restore_template(item),
            }
        })
        .collect();
    out.sort_by(|a, b| {
        b.number
            .cmp(&a.number)
            .then_with(|| b.created.cmp(&a.created))
    });
    // A StatefulSet names the revision it rolls out to; otherwise (and for
    // Deployments and DaemonSets, whose newest revision is always the one
    // they roll out) the newest.
    let update = str_at(owner, "/status/updateRevision");
    let current = update
        .and_then(|name| out.iter().position(|r| r.name == name))
        .unwrap_or(0);
    if let Some(r) = out.get_mut(current) {
        r.current = true;
    }
    out
}

/// What changed in one area of the pod template between two revisions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    /// A container's image; `None` where the container did not exist.
    Image {
        container: String,
        from: Option<String>,
        to: Option<String>,
    },
    /// Environment variables of a container, by name.
    Env {
        container: String,
        added: Vec<String>,
        removed: Vec<String>,
        changed: Vec<String>,
    },
    /// Requests and limits of a container: `(field, from, to)` such as
    /// `("limits.memory", Some("128Mi"), Some("256Mi"))`.
    Resources {
        container: String,
        fields: Vec<(String, Option<String>, Option<String>)>,
    },
    /// A container's command or args.
    Command { container: String },
    /// The same containers in another order (init containers and the rest
    /// each keep their own order).
    ContainerOrder,
    /// Any other field of a container (`livenessProbe`, `ports`, ...).
    ContainerField { container: String, field: String },
    /// A pod template field outside the containers (`spec.volumes`,
    /// `metadata.annotations`, ...).
    Other(String),
}

impl Change {
    /// One line for the revision list.
    pub fn text(&self) -> String {
        match self {
            Change::Image {
                container,
                from,
                to,
            } => match (from, to) {
                (Some(f), Some(t)) => format!("{container}: image {f} → {t}"),
                (None, Some(t)) => format!("{container}: added ({t})"),
                (Some(_), None) => format!("{container}: removed"),
                (None, None) => format!("{container}: image"),
            },
            Change::Env {
                container,
                added,
                removed,
                changed,
            } => {
                let mut parts = Vec::new();
                parts.extend(added.iter().map(|n| format!("+{n}")));
                parts.extend(changed.iter().map(|n| format!("~{n}")));
                parts.extend(removed.iter().map(|n| format!("−{n}")));
                if parts.is_empty() {
                    // The same variables in another order.
                    format!("{container}: env reordered")
                } else {
                    format!("{container}: env {}", parts.join(" "))
                }
            }
            Change::Resources { container, fields } => {
                let parts: Vec<String> = fields
                    .iter()
                    .map(|(f, a, b)| {
                        format!(
                            "{f} {} → {}",
                            a.as_deref().unwrap_or("none"),
                            b.as_deref().unwrap_or("none")
                        )
                    })
                    .collect();
                format!("{container}: {}", parts.join(", "))
            }
            Change::Command { container } => format!("{container}: command or args"),
            Change::ContainerField { container, field } => format!("{container}: {field}"),
            Change::ContainerOrder => "containers reordered".into(),
            Change::Other(path) => path.clone(),
        }
    }
}

fn by_name(list: &[(bool, &Value)]) -> Vec<(String, Value)> {
    list.iter()
        .map(|(init, c)| {
            let name = str_at(c, "/name").unwrap_or_default();
            let label = if *init {
                format!("{name} (init)")
            } else {
                name.to_string()
            };
            (label, (*c).clone())
        })
        .collect()
}

/// Env vars of a container by name, each with its whole entry (value or
/// `valueFrom`) for comparing.
fn env_of(c: &Value) -> Vec<(String, Value)> {
    c.get("env")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .map(|e| {
                    (
                        str_at(e, "/name").unwrap_or_default().to_string(),
                        e.clone(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

fn resources_of(c: &Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for group in ["requests", "limits"] {
        if let Some(m) = c
            .pointer(&format!("/resources/{group}"))
            .and_then(Value::as_object)
        {
            for (k, v) in m {
                let text = match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                out.push((format!("{group}.{k}"), text));
            }
        }
    }
    out
}

/// What changed from template `old` to `new` (both from [`template_of`]),
/// containers first, in template order.
pub fn changes(old: &Value, new: &Value) -> Vec<Change> {
    let mut out = Vec::new();
    let (oc, nc) = (by_name(&containers(old)), by_name(&containers(new)));
    let find = |list: &[(String, Value)], name: &str| -> Option<Value> {
        list.iter().find(|(n, _)| n == name).map(|(_, c)| c.clone())
    };
    let mut names: Vec<String> = nc.iter().map(|(n, _)| n.clone()).collect();
    names.extend(
        oc.iter()
            .map(|(n, _)| n.clone())
            .filter(|n| !nc.iter().any(|(m, _)| m == n)),
    );
    // The containers both have, in each one's order.
    let common = |a: &[(String, Value)], b: &[(String, Value)]| -> Vec<String> {
        a.iter()
            .map(|(n, _)| n.clone())
            .filter(|n| b.iter().any(|(m, _)| m == n))
            .collect()
    };
    if common(&oc, &nc) != common(&nc, &oc) {
        out.push(Change::ContainerOrder);
    }
    for name in names {
        let (a, b) = (find(&oc, &name), find(&nc, &name));
        let image = |c: &Option<Value>| {
            c.as_ref()
                .and_then(|c| str_at(c, "/image"))
                .map(str::to_string)
        };
        let (Some(a), Some(b)) = (&a, &b) else {
            out.push(Change::Image {
                container: name.clone(),
                from: image(&a),
                to: image(&b),
            });
            continue;
        };
        if a == b {
            continue;
        }
        if a.get("image") != b.get("image") {
            out.push(Change::Image {
                container: name.clone(),
                from: image(&Some(a.clone())),
                to: image(&Some(b.clone())),
            });
        }
        let (ea, eb) = (env_of(a), env_of(b));
        if ea != eb {
            let get = |l: &[(String, Value)], n: &str| {
                l.iter().find(|(m, _)| m == n).map(|(_, v)| v.clone())
            };
            let added: Vec<String> = eb
                .iter()
                .filter(|(n, _)| get(&ea, n).is_none())
                .map(|(n, _)| n.clone())
                .collect();
            let removed: Vec<String> = ea
                .iter()
                .filter(|(n, _)| get(&eb, n).is_none())
                .map(|(n, _)| n.clone())
                .collect();
            let changed: Vec<String> = eb
                .iter()
                .filter(|(n, v)| get(&ea, n).is_some_and(|old| &old != v))
                .map(|(n, _)| n.clone())
                .collect();
            // Only reordered: still a change to the template.
            out.push(Change::Env {
                container: name.clone(),
                added,
                removed,
                changed,
            });
        }
        let (ra, rb) = (resources_of(a), resources_of(b));
        if ra != rb {
            let mut keys: Vec<String> = rb.iter().map(|(k, _)| k.clone()).collect();
            keys.extend(
                ra.iter()
                    .map(|(k, _)| k.clone())
                    .filter(|k| !rb.iter().any(|(m, _)| m == k)),
            );
            let get = |l: &[(String, String)], k: &str| {
                l.iter().find(|(m, _)| m == k).map(|(_, v)| v.clone())
            };
            let fields: Vec<_> = keys
                .into_iter()
                .filter_map(|k| {
                    let (x, y) = (get(&ra, &k), get(&rb, &k));
                    (x != y).then_some((k, x, y))
                })
                .collect();
            if !fields.is_empty() {
                out.push(Change::Resources {
                    container: name.clone(),
                    fields,
                });
            }
        }
        if a.get("command") != b.get("command") || a.get("args") != b.get("args") {
            out.push(Change::Command {
                container: name.clone(),
            });
        }
        let known = ["name", "image", "env", "resources", "command", "args"];
        let empty = Map::new();
        let (ma, mb) = (
            a.as_object().unwrap_or(&empty),
            b.as_object().unwrap_or(&empty),
        );
        let fields: Vec<&String> = mb.keys().chain(ma.keys()).collect();
        let mut seen = Vec::new();
        for f in fields {
            if known.contains(&f.as_str()) || seen.contains(&f) {
                continue;
            }
            seen.push(f);
            if ma.get(f) != mb.get(f) {
                out.push(Change::ContainerField {
                    container: name.clone(),
                    field: f.clone(),
                });
            }
        }
    }
    // Everything outside the containers, as paths one level into the
    // template's metadata and spec.
    for section in ["metadata", "spec"] {
        let empty = Map::new();
        let a = old
            .get(section)
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let b = new
            .get(section)
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let mut keys: Vec<&String> = b.keys().collect();
        keys.extend(a.keys().filter(|k| !b.contains_key(*k)));
        for k in keys {
            if section == "spec" && matches!(k.as_str(), "containers" | "initContainers") {
                continue;
            }
            let (x, y) = (a.get(k), b.get(k));
            if x == y {
                continue;
            }
            // Name the annotations and labels that changed.
            if section == "metadata" && matches!(k.as_str(), "annotations" | "labels") {
                let x = x.and_then(Value::as_object).unwrap_or(&empty);
                let y = y.and_then(Value::as_object).unwrap_or(&empty);
                let what = if k == "annotations" {
                    "annotation"
                } else {
                    "label"
                };
                let mut names: Vec<&String> = y.keys().collect();
                names.extend(x.keys().filter(|n| !y.contains_key(*n)));
                for n in names {
                    if x.get(n) != y.get(n) {
                        out.push(Change::Other(format!("{what} {n}")));
                    }
                }
                continue;
            }
            out.push(Change::Other(format!("{section}.{k}")));
        }
    }
    out
}

/// A revision and what changed in it since the one before (`None` for the
/// oldest kept).
#[derive(Clone, Debug)]
pub struct Entry {
    pub revision: Revision,
    pub changes: Option<Vec<Change>>,
}

/// [`revisions`] (newest first) with each one's [`changes`] against the next
/// older one, worked out once.
pub fn history(owner: &Value, items: &[Value]) -> Vec<Entry> {
    let revs = revisions(owner, items);
    let changes: Vec<Option<Vec<Change>>> = (0..revs.len())
        .map(|i| {
            revs.get(i + 1)
                .map(|prev| changes(&prev.template, &revs[i].template))
        })
        .collect();
    revs.into_iter()
        .zip(changes)
        .map(|(revision, changes)| Entry { revision, changes })
        .collect()
}

/// The line diff of two revisions' templates.
pub fn template_diff(old: &Value, new: &Value) -> TextDiff {
    TextDiff::of(old, new)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn template(image: &str, env: Value, memory: &str) -> Value {
        json!({
            "metadata": {"creationTimestamp": null, "labels": {"app": "web", "pod-template-hash": "abc"}},
            "spec": {
                "containers": [{
                    "name": "web",
                    "image": image,
                    "env": env,
                    "resources": {"limits": {"memory": memory}}
                }]
            }
        })
    }

    fn rs(name: &str, rev: &str, owner: &str, t: Value, created: &str) -> Value {
        json!({
            "kind": "ReplicaSet",
            "metadata": {
                "name": name,
                "creationTimestamp": created,
                "annotations": {REVISION_ANNOTATION: rev},
                "ownerReferences": [{"kind": "Deployment", "name": "web", "uid": owner, "controller": true}]
            },
            "spec": {"replicas": if rev == "10" { 3 } else { 0 }, "template": t},
            "status": {"readyReplicas": if rev == "10" { 2 } else { 0 }}
        })
    }

    #[test]
    fn a_roll_back_puts_the_template_back_as_kept() {
        // A Deployment's ReplicaSet: without the label its controller adds.
        let rs = json!({
            "kind": "ReplicaSet",
            "spec": {"template": template("web:1", json!([]), "64Mi")},
        });
        let t = restore_template(&rs);
        assert_eq!(t.pointer("/metadata/labels"), Some(&json!({"app": "web"})));
        assert_eq!(t.pointer("/spec/containers/0/image"), Some(&json!("web:1")));
        // Kept as it was, not normalised.
        assert!(t.pointer("/metadata/creationTimestamp").is_some());
        // A ControllerRevision: without its patch directive.
        let cr = json!({
            "kind": "ControllerRevision",
            "data": {"spec": {"template": {"$patch": "replace", "spec": {"containers": []}}}},
        });
        assert_eq!(restore_template(&cr), json!({"spec": {"containers": []}}));
        assert_eq!(
            restore_template(&json!({"kind": "ReplicaSet"})),
            Value::Null
        );
    }

    #[test]
    fn deployment_revisions_are_ordered_by_their_annotation_not_by_name_or_age() {
        let owner = json!({"metadata": {"uid": "d1"}});
        let t = template("web:1", json!([]), "128Mi");
        let items = vec![
            rs("web-a", "9", "d1", t.clone(), "2026-01-01T00:00:00Z"),
            // A rollback re-uses an old ReplicaSet with a new, higher number.
            rs("web-b", "10", "d1", t.clone(), "2025-12-01T00:00:00Z"),
            rs("web-c", "2", "d1", t.clone(), "2026-01-02T00:00:00Z"),
            rs(
                "other",
                "11",
                "someone-else",
                t.clone(),
                "2026-01-02T00:00:00Z",
            ),
        ];
        let revs = revisions(&owner, &items);
        let names: Vec<(&str, i64, bool)> = revs
            .iter()
            .map(|r| (r.name.as_str(), r.number, r.current))
            .collect();
        assert_eq!(
            names,
            vec![
                ("web-b", 10, true),
                ("web-a", 9, false),
                ("web-c", 2, false)
            ]
        );
        assert_eq!(
            revs[0].replicas,
            Some(Replicas {
                desired: 3,
                ready: 2
            })
        );
        assert!(revs[0].replica_set);
        assert_eq!(revs[0].images, vec!["web:1"]);
        assert_eq!(
            revs[0].created,
            crate::time::parse_rfc3339("2025-12-01T00:00:00Z")
        );
        // The template is normalised: no hash label, no null timestamp.
        assert_eq!(
            revs[0].template["metadata"],
            json!({"labels": {"app": "web"}})
        );
    }

    #[test]
    fn controller_revisions_carry_the_template_in_their_data() {
        let owner = json!({"metadata": {"uid": "s1"}, "status": {"updateRevision": "db-2", "currentRevision": "db-1"}});
        let cr = |name: &str, n: i64, image: &str| {
            json!({
                "kind": "ControllerRevision",
                "metadata": {"name": name, "ownerReferences": [{"uid": "s1"}],
                    "annotations": {CHANGE_CAUSE_ANNOTATION: format!("set image {image}")}},
                "revision": n,
                "data": {"spec": {"template": {
                    "$patch": "replace",
                    "metadata": {"labels": {"app": "db"}},
                    "spec": {"initContainers": [{"name": "init", "image": "busybox"}], "containers": [{"name": "db", "image": image}]}
                }}}
            })
        };
        let revs = revisions(
            &owner,
            &[
                cr("db-1", 1, "pg:15"),
                cr("db-3", 3, "pg:17"),
                cr("db-2", 2, "pg:16"),
            ],
        );
        let names: Vec<(&str, bool)> = revs.iter().map(|r| (r.name.as_str(), r.current)).collect();
        // The StatefulSet names the revision it rolls out to.
        assert_eq!(
            names,
            vec![("db-3", false), ("db-2", true), ("db-1", false)]
        );
        assert_eq!(revs[1].images, vec!["busybox", "pg:16"]);
        assert_eq!(revs[1].replicas, None);
        assert!(!revs[1].replica_set);
        assert_eq!(revs[1].change_cause.as_deref(), Some("set image pg:16"));
        assert!(revs[1].template.get("$patch").is_none());
    }

    #[test]
    fn changes_name_images_env_resources_and_commands() {
        let a = template_of(&json!({"spec": {"template": template(
            "web:1",
            json!([{"name": "A", "value": "1"}, {"name": "B", "value": "1"}, {"name": "C", "value": "1"}]),
            "128Mi"
        )}}));
        let mut b_t = template(
            "web:2",
            json!([{"name": "A", "value": "1"}, {"name": "B", "value": "2"}, {"name": "D", "value": "1"}]),
            "256Mi",
        );
        b_t["spec"]["containers"][0]["args"] = json!(["--verbose"]);
        b_t["spec"]["containers"][0]["readinessProbe"] = json!({"httpGet": {"path": "/"}});
        let b = template_of(&json!({"spec": {"template": b_t}}));
        let texts: Vec<String> = changes(&a, &b).iter().map(Change::text).collect();
        assert_eq!(
            texts,
            vec![
                "web: image web:1 → web:2",
                "web: env +D ~B −C",
                "web: limits.memory 128Mi → 256Mi",
                "web: command or args",
                "web: readinessProbe",
            ]
        );
    }

    #[test]
    fn changes_outside_containers_name_their_field_or_annotation() {
        let a = json!({"metadata": {"labels": {"app": "web"}}, "spec": {"containers": [{"name": "web", "image": "x"}]}});
        let b = json!({
            "metadata": {"labels": {"app": "web"}, "annotations": {"kubectl.kubernetes.io/restartedAt": "now"}},
            "spec": {"containers": [{"name": "web", "image": "x"}, {"name": "sidecar", "image": "envoy"}], "volumes": [{"name": "v"}]}
        });
        let texts: Vec<String> = changes(&a, &b).iter().map(Change::text).collect();
        assert_eq!(
            texts,
            vec![
                "sidecar: added (envoy)",
                "annotation kubectl.kubernetes.io/restartedAt",
                "spec.volumes",
            ]
        );
        assert!(changes(&a, &a).is_empty());
        let removed: Vec<String> = changes(&b, &a).iter().map(Change::text).collect();
        assert_eq!(removed[0], "sidecar: removed");
    }

    #[test]
    fn reordered_env_vars_and_containers_are_named_not_blank() {
        let c = |name: &str, env: Value| json!({"name": name, "image": "x", "env": env});
        let a = json!({"spec": {"containers": [
            c("web", json!([{"name": "A", "value": "1"}, {"name": "B", "value": "2"}])),
            c("sidecar", json!([]))
        ]}});
        let b = json!({"spec": {"containers": [
            c("sidecar", json!([])),
            c("web", json!([{"name": "B", "value": "2"}, {"name": "A", "value": "1"}]))
        ]}});
        let texts: Vec<String> = changes(&a, &b).iter().map(Change::text).collect();
        assert_eq!(texts, vec!["containers reordered", "web: env reordered"]);
        // An added container alone is not a reordering.
        let added = json!({"spec": {"containers": [
            c("web", json!([{"name": "A", "value": "1"}, {"name": "B", "value": "2"}])),
            c("debug", json!([])),
            c("sidecar", json!([]))
        ]}});
        let texts: Vec<String> = changes(&a, &added).iter().map(Change::text).collect();
        assert_eq!(texts, vec!["debug: added (x)"]);
    }

    #[test]
    fn history_pairs_each_revision_with_its_changes_since_the_one_before() {
        let owner = json!({"metadata": {"uid": "d1"}});
        let items = vec![
            rs(
                "web-a",
                "1",
                "d1",
                template("web:1", json!([]), "128Mi"),
                "2026-01-01T00:00:00Z",
            ),
            rs(
                "web-b",
                "2",
                "d1",
                template("web:2", json!([]), "128Mi"),
                "2026-01-02T00:00:00Z",
            ),
        ];
        let h = history(&owner, &items);
        assert_eq!(h.len(), 2);
        assert_eq!(h[0].revision.name, "web-b");
        let texts: Vec<String> = h[0].changes.iter().flatten().map(Change::text).collect();
        assert_eq!(texts, vec!["web: image web:1 → web:2"]);
        assert!(h[1].changes.is_none(), "the oldest has nothing before it");
    }

    #[test]
    fn the_template_diff_shows_only_what_changed() {
        let a = template_of(&json!({"spec": {"template": template("web:1", json!([]), "128Mi")}}));
        let b = template_of(&json!({"spec": {"template": template("web:2", json!([]), "128Mi")}}));
        let d = template_diff(&a, &b);
        assert_eq!(d.changes(), 1);
    }

    #[test]
    fn only_workloads_with_revisions_have_them() {
        assert!(has_revisions(Kind::Deployment));
        assert!(has_revisions(Kind::DaemonSet));
        assert!(!has_revisions(Kind::Job));
        assert_eq!(revision_kind(Kind::StatefulSet), Some("ControllerRevision"));
    }
}
