//! Applying YAML files: reading a file of one or more objects, the order
//! they are sent in, and what the cluster's dry run says each would do.
//!
//! Objects are sent as server-side apply with Orrery as the field manager,
//! one at a time, Namespaces and CustomResourceDefinitions first. Each is
//! first tried in a dry run and compared with the object on the cluster,
//! so the user sees what would change before anything is stored. What is
//! sent then carries the uid and resource version the check saw: an object
//! changed meanwhile is refused, not changed in a way that was not shown.

use std::fmt;

use serde_json::Value;
use yaml_rust2::{Yaml, YamlLoader};

use crate::compare::{TextDiff, fingerprint_secret};
use crate::edit::{ParseError, editable, to_json};
use crate::yaml::{REDACTED, SECRET_FIELDS, map_secret_field, map_secret_values, redact_secret};

/// More objects than this in one file are refused (each is a request, two
/// with the check).
pub const MAX_OBJECTS: usize = 500;

/// Reads every object of `text`: YAML documents separated by `---`, empty
/// ones skipped, and the items of a `List`. Each needs an apiVersion, a
/// kind and a name; the same object twice is refused.
pub fn parse(text: &str) -> Result<Vec<Value>, ParseError> {
    let docs = YamlLoader::load_from_str(text).map_err(ParseError::from_scan_error)?;
    let mut out = Vec::new();
    for (i, doc) in docs.into_iter().enumerate() {
        let n = i + 1;
        if matches!(doc, Yaml::Null) {
            continue;
        }
        let v = to_json(doc).map_err(|e| ParseError::new(format!("Document {n}: {e}")))?;
        if !v.is_object() {
            return Err(ParseError::new(format!(
                "Document {n} is not an object (a mapping at the top)"
            )));
        }
        let is_list = str_at(&v, "/kind").is_some_and(|k| k.ends_with("List"))
            && v.get("items").is_some_and(Value::is_array);
        if is_list {
            let Some(Value::Array(items)) = v.get("items").cloned() else {
                unreachable!()
            };
            for (j, item) in items.into_iter().enumerate() {
                if !item.is_object() {
                    return Err(ParseError::new(format!(
                        "Document {n}, item {}: not an object",
                        j + 1
                    )));
                }
                checked(&item)
                    .map_err(|e| ParseError::new(format!("Document {n}, item {}: {e}", j + 1)))?;
                out.push(item);
            }
        } else {
            checked(&v).map_err(|e| ParseError::new(format!("Document {n}: {e}")))?;
            out.push(v);
        }
        if out.len() > MAX_OBJECTS {
            return Err(ParseError::new(format!(
                "More than {MAX_OBJECTS} objects; apply the file in parts"
            )));
        }
    }
    if out.is_empty() {
        return Err(ParseError::new("The YAML holds no objects"));
    }
    for (i, a) in out.iter().enumerate() {
        if out[..i].iter().any(|b| same_object(a, b)) {
            return Err(ParseError::new(format!("{} appears twice", label(a))));
        }
    }
    Ok(out)
}

/// Why `v` cannot be applied as it is, if so.
fn checked(v: &Value) -> Result<(), String> {
    let present = |p: &str| str_at(v, p).is_some_and(|s| !s.is_empty());
    if !present("/apiVersion") {
        return Err("it has no apiVersion".into());
    }
    if !present("/kind") {
        return Err("it has no kind".into());
    }
    if !present("/metadata/name") {
        return Err(if present("/metadata/generateName") {
            "it has a generateName but no name; applying needs a fixed name".into()
        } else {
            "it has no metadata.name".into()
        });
    }
    // Only a string namespace is read; anything else would be dropped.
    if v.pointer("/metadata/namespace")
        .is_some_and(|ns| !ns.is_string() && !ns.is_null())
    {
        return Err("its metadata.namespace is not text".into());
    }
    Ok(())
}

fn str_at<'a>(v: &'a Value, path: &str) -> Option<&'a str> {
    v.pointer(path).and_then(Value::as_str)
}

/// The API group of an apiVersion (`apps/v1` is `apps`, `v1` the core
/// group, empty).
pub fn group(api_version: &str) -> &str {
    api_version.rsplit_once('/').map_or("", |(g, _)| g)
}

/// The version of an apiVersion (`apps/v1` is `v1`).
pub fn version(api_version: &str) -> &str {
    api_version.rsplit_once('/').map_or(api_version, |(_, v)| v)
}

/// Whether two objects of the file are the same object: the same group,
/// kind, namespace and name (the version does not matter). Compare again
/// after [`place`]: a namespace left out and the default one written out
/// are the same.
pub fn same_object(a: &Value, b: &Value) -> bool {
    let id = |v: &Value| {
        (
            group(str_at(v, "/apiVersion").unwrap_or_default()).to_string(),
            str_at(v, "/kind").map(str::to_string),
            str_at(v, "/metadata/namespace").map(str::to_string),
            str_at(v, "/metadata/name").map(str::to_string),
        )
    };
    id(a) == id(b)
}

/// How an object is named to the user: `Deployment shop/web`, or
/// `ClusterRole view` without a namespace.
pub fn label(v: &Value) -> String {
    let kind = str_at(v, "/kind").unwrap_or("Object");
    let name = str_at(v, "/metadata/name").unwrap_or_default();
    match str_at(v, "/metadata/namespace").filter(|ns| !ns.is_empty()) {
        Some(ns) => format!("{kind} {ns}/{name}"),
        None => format!("{kind} {name}"),
    }
}

fn is(v: &Value, group_name: &str, kind: &str) -> bool {
    str_at(v, "/apiVersion").is_some_and(|a| group(a) == group_name)
        && str_at(v, "/kind") == Some(kind)
}

fn is_namespace(v: &Value) -> bool {
    is(v, "", "Namespace")
}

fn is_crd(v: &Value) -> bool {
    is(v, "apiextensions.k8s.io", "CustomResourceDefinition")
}

fn is_secret(v: &Value) -> bool {
    is(v, "", "Secret")
}

/// Puts Namespaces first, then CustomResourceDefinitions, then the rest in
/// the file's order: what others are created in or of comes before them.
pub fn order(objects: &mut [Value]) {
    objects.sort_by_key(|v| {
        if is_namespace(v) {
            0
        } else if is_crd(v) {
            1
        } else {
            2
        }
    });
}

/// Whether `objects` creates the Namespace `ns`.
pub fn creates_namespace(objects: &[Value], ns: &str) -> bool {
    objects
        .iter()
        .any(|v| is_namespace(v) && str_at(v, "/metadata/name") == Some(ns))
}

/// Whether `objects` holds the CustomResourceDefinition that serves
/// `kind` in `api_version`.
pub fn defines_kind(objects: &[Value], api_version: &str, kind: &str) -> bool {
    defined_scope(objects, api_version, kind).is_some()
}

/// Whether the kind a CustomResourceDefinition of `objects` serves (see
/// [`defines_kind`]) is namespaced; `None` when none serves it.
pub fn defined_scope(objects: &[Value], api_version: &str, kind: &str) -> Option<bool> {
    objects
        .iter()
        .filter(|v| is_crd(v))
        .find(|crd| {
            str_at(crd, "/spec/group") == Some(group(api_version))
                && str_at(crd, "/spec/names/kind") == Some(kind)
                && crd
                    .pointer("/spec/versions")
                    .and_then(Value::as_array)
                    .is_some_and(|vs| {
                        vs.iter()
                            .any(|v| str_at(v, "/name") == Some(version(api_version)))
                    })
        })
        .map(|crd| str_at(crd, "/spec/scope") != Some("Cluster"))
}

/// Gives a namespaced object `namespace` when the file names none, and
/// takes the namespace off an object that has none (as kubectl ignores it).
pub fn place(obj: &mut Value, namespaced: bool, namespace: &str) {
    let Some(meta) = obj.get_mut("metadata").and_then(Value::as_object_mut) else {
        return;
    };
    let given = meta
        .get("namespace")
        .and_then(Value::as_str)
        .is_some_and(|ns| !ns.is_empty());
    if !namespaced {
        meta.remove("namespace");
    } else if !given {
        meta.insert("namespace".into(), Value::String(namespace.into()));
    }
}

/// The namespace an object (after [`place`]) is in.
pub fn namespace(obj: &Value) -> Option<&str> {
    str_at(obj, "/metadata/namespace")
}

/// Ties what is sent to the object the check saw: its uid and resource
/// version, so a change or a delete and create made meanwhile is refused.
pub fn guard(body: &mut Value, current: &Value) {
    let Some(meta) = body.get_mut("metadata").and_then(Value::as_object_mut) else {
        return;
    };
    for k in ["uid", "resourceVersion"] {
        match current.pointer(&format!("/metadata/{k}")) {
            Some(v) => meta.insert(k.into(), v.clone()),
            None => meta.remove(k),
        };
    }
}

/// What applying one object would do.
#[derive(Clone, Debug)]
pub enum Outcome {
    /// Created; the diff shows the whole object.
    Create(TextDiff),
    Change(TextDiff),
    Unchanged,
    /// Fields owned by another field manager would change: applied only
    /// when the user takes them over.
    Conflict(String),
    /// Cannot be tried before something earlier in the file exists (its
    /// Namespace or CustomResourceDefinition); sent after it.
    Waits(String),
    Failed(String),
}

impl Outcome {
    /// Whether applying sends the object.
    pub fn sends(&self) -> bool {
        matches!(
            self,
            Outcome::Create(_) | Outcome::Change(_) | Outcome::Waits(_)
        )
    }

    pub fn label(&self) -> &'static str {
        match self {
            Outcome::Create(_) => "Create",
            Outcome::Change(_) => "Change",
            Outcome::Unchanged => "Unchanged",
            Outcome::Conflict(_) => "Conflict",
            Outcome::Waits(_) => "After the file's own",
            Outcome::Failed(_) => "Refused",
        }
    }

    pub fn diff(&self) -> Option<&TextDiff> {
        match self {
            Outcome::Create(d) | Outcome::Change(d) => Some(d),
            _ => None,
        }
    }

    /// Why it is not sent, or what it waits for.
    pub fn reason(&self) -> Option<&str> {
        match self {
            Outcome::Conflict(why) | Outcome::Waits(why) | Outcome::Failed(why) => Some(why),
            _ => None,
        }
    }
}

/// The object without server-owned fields; for Secrets, values are replaced
/// with keyed fingerprints (see [`fingerprint_secret`]) so changes can be
/// detected without retaining raw secret material.
fn shown(v: &Value) -> Value {
    let mut v = editable(v);
    if is_secret(&v) {
        fingerprint_secret(&mut v);
    }
    v
}

/// Replaces fingerprinted Secret values with human-readable redacted markers
/// for display (`••••••••` for unchanged/added/removed values, and
/// `•••••••• (changed)` on the right side when an existing value changed).
fn redact_secret_diff(before: Option<&mut Value>, after: &mut Value) {
    let changed_marker = || Value::String(format!("{REDACTED} (changed)"));
    let redact_entry = |entry: &mut Value| {
        map_secret_field(entry, |v| *v = Value::String(REDACTED.into()));
    };

    let Some(before) = before else {
        map_secret_values(after, |_, v| *v = Value::String(REDACTED.into()));
        return;
    };

    for field in SECRET_FIELDS {
        match (before.get_mut(field), after.get_mut(field)) {
            (Some(Value::Object(b_map)), Some(Value::Object(a_map))) => {
                for (k, a_val) in a_map.iter_mut() {
                    let changed = b_map.get(k).is_some_and(|b_val| b_val != a_val);
                    *a_val = if changed {
                        changed_marker()
                    } else {
                        Value::String(REDACTED.into())
                    };
                }
                for b_val in b_map.values_mut() {
                    *b_val = Value::String(REDACTED.into());
                }
            }
            (Some(b), Some(a))
                if !b.is_null() && !a.is_null() && !b.is_object() && !a.is_object() =>
            {
                let changed = b != a;
                *b = Value::String(REDACTED.into());
                *a = if changed {
                    changed_marker()
                } else {
                    Value::String(REDACTED.into())
                };
            }
            (b, a) => {
                if let Some(b) = b {
                    redact_entry(b);
                }
                if let Some(a) = a {
                    redact_entry(a);
                }
            }
        }
    }
}

/// Compares the object on the cluster (`None` when there is none) with the
/// dry run's result.
pub fn review(current: Option<&Value>, result: &Value) -> Outcome {
    let mut after = shown(result);
    match current {
        None => {
            if is_secret(&after) {
                redact_secret_diff(None, &mut after);
            }
            let right: Vec<String> = crate::yaml::to_yaml(&after)
                .lines()
                .map(str::to_string)
                .collect();
            let edits = crate::diff::diff_lines::<String>(&[], &right);
            Outcome::Create(TextDiff {
                left: Vec::new(),
                right,
                edits,
            })
        }
        Some(current) => {
            let mut before = shown(current);
            if is_secret(&before) || is_secret(&after) {
                redact_secret_diff(Some(&mut before), &mut after);
            }
            let diff = TextDiff::of(&before, &after);
            if diff.changes() == 0 {
                Outcome::Unchanged
            } else {
                Outcome::Change(diff)
            }
        }
    }
}

/// One object of the file, checked.
#[derive(Clone)]
pub struct Checked {
    /// See [`label`].
    pub label: String,
    /// What is sent when applied: the object with its namespace (see
    /// [`place`]) and the guard (see [`guard`]).
    pub body: Value,
    pub outcome: Outcome,
}

impl fmt::Debug for Checked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut s = f.debug_struct("Checked");
        s.field("label", &self.label);
        if str_at(&self.body, "/kind") == Some("Secret") {
            let mut redacted = self.body.clone();
            redact_secret(&mut redacted);
            s.field("body", &redacted);
        } else {
            s.field("body", &self.body);
        }
        s.field("outcome", &self.outcome).finish()
    }
}

/// A line counting what a check found: "2 to create · 1 to change ·
/// 3 unchanged".
pub fn summary(checked: &[Checked]) -> String {
    let count = |f: fn(&Outcome) -> bool| checked.iter().filter(|c| f(&c.outcome)).count();
    let parts = [
        (count(|o| matches!(o, Outcome::Create(_))), "to create"),
        (count(|o| matches!(o, Outcome::Change(_))), "to change"),
        (
            count(|o| matches!(o, Outcome::Waits(_))),
            "after the file's own",
        ),
        (count(|o| matches!(o, Outcome::Unchanged)), "unchanged"),
        (count(|o| matches!(o, Outcome::Conflict(_))), "in conflict"),
        (count(|o| matches!(o, Outcome::Failed(_))), "refused"),
    ];
    parts
        .iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, what)| format!("{n} {what}"))
        .collect::<Vec<_>>()
        .join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_file_holds_documents_and_lists() {
        let text = "\
---
# a comment only
---
apiVersion: v1
kind: ConfigMap
metadata:
  name: a
data:
  k: v
---
apiVersion: v1
kind: List
items:
- apiVersion: v1
  kind: ConfigMap
  metadata: {name: b, namespace: shop}
- apiVersion: apps/v1
  kind: Deployment
  metadata: {name: b}
---
";
        let objects = parse(text).unwrap();
        let labels: Vec<String> = objects.iter().map(label).collect();
        assert_eq!(labels, ["ConfigMap a", "ConfigMap shop/b", "Deployment b"]);
    }

    #[test]
    fn what_cannot_be_applied_is_refused_by_document() {
        let err = |t: &str| parse(t).unwrap_err().message;
        assert_eq!(err(""), "The YAML holds no objects");
        assert_eq!(err("---\n---\n"), "The YAML holds no objects");
        assert!(err("a: [").starts_with("Not valid YAML"));
        let syntax = parse("apiVersion: v1\n  bad: indent\n").unwrap_err();
        assert_eq!(syntax.location.map(|l| l.line), Some(2));
        let cm = "apiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: a\n";
        assert_eq!(
            err(&format!("{cm}---\n- x\n")),
            "Document 2 is not an object (a mapping at the top)"
        );
        assert_eq!(
            err("kind: ConfigMap\nmetadata:\n  name: a\n"),
            "Document 1: it has no apiVersion"
        );
        assert_eq!(
            err("apiVersion: v1\nmetadata:\n  name: a\n"),
            "Document 1: it has no kind"
        );
        assert_eq!(
            err("apiVersion: v1\nkind: Pod\nmetadata:\n  generateName: a-\n"),
            "Document 1: it has a generateName but no name; applying needs a fixed name"
        );
        assert_eq!(
            err("apiVersion: v1\nkind: Pod\nmetadata:\n  name: ''\n"),
            "Document 1: it has no metadata.name"
        );
        assert_eq!(
            err("apiVersion: v1\nkind: Pod\nmetadata:\n  name: a\n  namespace: [x]\n"),
            "Document 1: its metadata.namespace is not text"
        );
        assert_eq!(
            err("apiVersion: v1\nkind: List\nitems:\n- 1\n"),
            "Document 1, item 1: not an object"
        );
        assert_eq!(err(&format!("{cm}---\n{cm}")), "ConfigMap a appears twice");
        // Another version of the same group is still the same object.
        let v1 = "apiVersion: example.com/v1\nkind: Widget\nmetadata: {name: w}\n";
        let v2 = "apiVersion: example.com/v2\nkind: Widget\nmetadata: {name: w}\n";
        assert_eq!(err(&format!("{v1}---\n{v2}")), "Widget w appears twice");
        // Another namespace or group is another object.
        let other_ns = "apiVersion: v1\nkind: ConfigMap\nmetadata: {name: a, namespace: x}\n";
        assert_eq!(parse(&format!("{cm}---\n{other_ns}")).unwrap().len(), 2);
        assert!(err("a: *x\n").starts_with("Not valid YAML") || err("a: *x\n").contains("alias"));
        let many: String = (0..=MAX_OBJECTS)
            .map(|i| format!("---\napiVersion: v1\nkind: ConfigMap\nmetadata: {{name: c{i}}}\n"))
            .collect();
        assert!(err(&many).starts_with("More than"));
    }

    #[test]
    fn namespaces_and_definitions_go_first() {
        let obj = |api: &str, kind: &str, name: &str| json!({"apiVersion": api, "kind": kind, "metadata": {"name": name}});
        let mut objects = vec![
            obj("apps/v1", "Deployment", "web"),
            obj("example.com/v1", "Widget", "w"),
            obj(
                "apiextensions.k8s.io/v1",
                "CustomResourceDefinition",
                "widgets.example.com",
            ),
            obj("v1", "ConfigMap", "c"),
            obj("v1", "Namespace", "shop"),
            // Another group's Namespace kind is not a Namespace.
            obj("example.com/v1", "Namespace", "fake"),
        ];
        order(&mut objects);
        let labels: Vec<String> = objects.iter().map(label).collect();
        assert_eq!(
            labels,
            [
                "Namespace shop",
                "CustomResourceDefinition widgets.example.com",
                "Deployment web",
                "Widget w",
                "ConfigMap c",
                "Namespace fake",
            ]
        );
        assert!(creates_namespace(&objects, "shop"));
        assert!(!creates_namespace(&objects, "fake"));
    }

    #[test]
    fn a_definition_in_the_file_serves_its_kind_and_versions() {
        let crd = json!({
            "apiVersion": "apiextensions.k8s.io/v1",
            "kind": "CustomResourceDefinition",
            "metadata": {"name": "widgets.example.com"},
            "spec": {
                "group": "example.com",
                "names": {"kind": "Widget", "plural": "widgets"},
                "versions": [{"name": "v1"}, {"name": "v1beta1"}],
            },
        });
        let objects = [crd];
        assert!(defines_kind(&objects, "example.com/v1", "Widget"));
        assert!(defines_kind(&objects, "example.com/v1beta1", "Widget"));
        assert!(!defines_kind(&objects, "example.com/v2", "Widget"));
        assert!(!defines_kind(&objects, "other.com/v1", "Widget"));
        assert!(!defines_kind(&objects, "example.com/v1", "Gadget"));
        // Namespaced unless the definition says Cluster.
        assert_eq!(
            defined_scope(&objects, "example.com/v1", "Widget"),
            Some(true)
        );
        let mut cluster = objects[0].clone();
        cluster["spec"]["scope"] = json!("Cluster");
        assert_eq!(
            defined_scope(&[cluster], "example.com/v1", "Widget"),
            Some(false)
        );
        assert_eq!((group("v1"), version("v1")), ("", "v1"));
        assert_eq!((group("apps/v1"), version("apps/v1")), ("apps", "v1"));
    }

    #[test]
    fn objects_get_the_default_namespace_only_when_namespaced() {
        let mut a = json!({"kind": "ConfigMap", "metadata": {"name": "a"}});
        place(&mut a, true, "shop");
        assert_eq!(namespace(&a), Some("shop"));
        let mut b = json!({"kind": "ConfigMap", "metadata": {"name": "b", "namespace": "web"}});
        place(&mut b, true, "shop");
        assert_eq!(namespace(&b), Some("web"));
        let mut e = json!({"kind": "ConfigMap", "metadata": {"name": "b", "namespace": ""}});
        place(&mut e, true, "shop");
        assert_eq!(namespace(&e), Some("shop"));
        let mut c = json!({"kind": "ClusterRole", "metadata": {"name": "c", "namespace": "web"}});
        place(&mut c, false, "shop");
        assert_eq!(namespace(&c), None);
    }

    #[test]
    fn what_is_sent_carries_the_checked_uid_and_version() {
        let mut body = json!({"metadata": {"name": "a", "uid": "typed", "resourceVersion": "1"}});
        let current = json!({"metadata": {"name": "a", "uid": "u-1", "resourceVersion": "41"}});
        guard(&mut body, &current);
        assert_eq!(body["metadata"]["uid"], "u-1");
        assert_eq!(body["metadata"]["resourceVersion"], "41");
        // Nothing on the cluster: nothing typed for them is kept either.
        guard(&mut body, &json!({}));
        assert!(body["metadata"].get("uid").is_none());
        assert!(body["metadata"].get("resourceVersion").is_none());
    }

    fn cm(data: Value) -> Value {
        json!({
            "apiVersion": "v1",
            "kind": "ConfigMap",
            "metadata": {
                "name": "a",
                "namespace": "shop",
                "uid": "u-1",
                "resourceVersion": "7",
                "managedFields": [{"manager": "orrery"}],
            },
            "data": data,
        })
    }

    #[test]
    fn the_dry_run_is_compared_with_the_cluster() {
        let current = cm(json!({"k": "v"}));
        let mut same = current.clone();
        same["metadata"]["resourceVersion"] = json!("8");
        same["metadata"]["managedFields"] = json!([{"manager": "other"}]);
        assert!(matches!(review(Some(&current), &same), Outcome::Unchanged));
        let changed = cm(json!({"k": "w"}));
        let Outcome::Change(d) = review(Some(&current), &changed) else {
            panic!("not a change")
        };
        assert_eq!(d.changes(), 1);
        let Outcome::Create(d) = review(None, &changed) else {
            panic!("not a create")
        };
        assert!(d.left.is_empty());
        assert!(d.right.iter().any(|l| l.contains("k: w")));
        assert!(
            !d.right
                .iter()
                .any(|l| l.contains("u-1") || l.contains("managedFields"))
        );
        assert_eq!(d.changes(), 1);
    }

    #[test]
    fn secret_values_never_reach_the_diff() {
        let secret = |v: &str| {
            json!({
                "apiVersion": "v1",
                "kind": "Secret",
                "metadata": {"name": "s", "annotations": {
                    "kubectl.kubernetes.io/last-applied-configuration": format!("{{\"data\":\"{v}\"}}"),
                }},
                "data": {"password": v, "user": "YWRtaW4="},
                "stringData": {"token": v},
            })
        };
        let text =
            |o: &Outcome| o.diff().unwrap().right.join("\n") + &o.diff().unwrap().left.join("\n");
        let created = review(None, &secret("c2VjcmV0"));
        let created_text = text(&created);
        assert!(!created_text.contains("c2VjcmV0"), "{created_text}");
        assert!(!created_text.contains("YWRtaW4="), "{created_text}");
        assert!(!created_text.contains("fingerprint:"), "{created_text}");
        assert!(
            created_text.contains("password: ••••••••"),
            "{created_text}"
        );

        let changed = review(Some(&secret("b2xk")), &secret("c2VjcmV0"));
        let t = text(&changed);
        assert!(!t.contains("c2VjcmV0") && !t.contains("b2xk"), "{t}");
        assert!(!t.contains("fingerprint:"), "{t}");
        assert!(matches!(changed, Outcome::Change(_)));
        let diff = changed.diff().unwrap();
        assert!(
            diff.right
                .iter()
                .any(|l| l.contains("password: •••••••• (changed)")),
            "{:?}",
            diff.right
        );
        assert!(
            diff.right.iter().any(|l| l.trim() == "user: ••••••••"),
            "{:?}",
            diff.right
        );
        assert!(matches!(
            review(Some(&secret("b2xk")), &secret("b2xk")),
            Outcome::Unchanged
        ));

        // Non-object Secret fields are also redacted without leaking values or fingerprints.
        let malformed_old = json!({"apiVersion": "v1", "kind": "Secret", "metadata": {"name": "s"}, "data": "raw-old"});
        let malformed_new = json!({"apiVersion": "v1", "kind": "Secret", "metadata": {"name": "s"}, "data": "raw-new"});
        let malformed_diff = review(Some(&malformed_old), &malformed_new);
        let mt = text(&malformed_diff);
        assert!(matches!(malformed_diff, Outcome::Change(_)));
        assert!(
            !mt.contains("raw-old") && !mt.contains("raw-new") && !mt.contains("fingerprint:"),
            "{mt}"
        );
        assert!(mt.contains("data: •••••••• (changed)"), "{mt}");
        assert!(matches!(
            review(Some(&malformed_old), &malformed_old),
            Outcome::Unchanged
        ));
    }

    #[test]
    fn checked_debug_redacts_secret_bodies() {
        let secret_item = Checked {
            label: "Secret s".into(),
            body: json!({
                "apiVersion": "v1",
                "kind": "Secret",
                "metadata": {
                    "name": "s",
                    "annotations": {
                        "kubectl.kubernetes.io/last-applied-configuration": "{\"data\":{\"k\":\"c2VjcmV0\"}}"
                    }
                },
                "data": {"k": "c2VjcmV0"},
                "stringData": "plain-secret",
            }),
            outcome: Outcome::Unchanged,
        };
        let dbg = format!("{secret_item:?}");
        assert!(!dbg.contains("c2VjcmV0"), "{dbg}");
        assert!(!dbg.contains("plain-secret"), "{dbg}");
        assert!(dbg.contains(REDACTED), "{dbg}");

        // Redact even if `apiVersion` was omitted on a constructed `Checked`.
        let no_api = Checked {
            label: "Secret s".into(),
            body: json!({"kind": "Secret", "data": {"k": "c2VjcmV0"}}),
            outcome: Outcome::Unchanged,
        };
        let no_api_dbg = format!("{no_api:?}");
        assert!(!no_api_dbg.contains("c2VjcmV0"), "{no_api_dbg}");
        assert!(no_api_dbg.contains(REDACTED), "{no_api_dbg}");

        let cm_item = Checked {
            label: "ConfigMap a".into(),
            body: cm(json!({"k": "visible"})),
            outcome: Outcome::Unchanged,
        };
        assert!(format!("{cm_item:?}").contains("visible"));
    }

    #[test]
    fn a_summary_counts_what_happens() {
        let item = |outcome| Checked {
            label: String::new(),
            body: Value::Null,
            outcome,
        };
        let checked = [
            item(Outcome::Create(TextDiff::default())),
            item(Outcome::Create(TextDiff::default())),
            item(Outcome::Change(TextDiff::default())),
            item(Outcome::Unchanged),
            item(Outcome::Failed("no".into())),
        ];
        assert_eq!(
            summary(&checked),
            "2 to create · 1 to change · 1 unchanged · 1 refused"
        );
        assert_eq!(checked.iter().filter(|c| c.outcome.sends()).count(), 3);
        assert!(Outcome::Waits("ns".into()).sends());
        assert!(!Outcome::Conflict("x".into()).sends());
    }
}
