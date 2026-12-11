//! Comparing one object across clusters (dev against prod): what to ignore,
//! the line diff of the rest as YAML, and Secret keys compared without their
//! values.
//!
//! Every field that differs between clusters for reasons of their own (status,
//! server-assigned metadata, allocated IPs, controller bookkeeping) is listed
//! once, in [`NOISE`], and dropped by [`normalize`] before diffing. Rollout
//! history ([`crate::rollout`]) uses the same normalisation for pod templates.

use std::hash::BuildHasher;
use std::sync::OnceLock;

use serde_json::Value;

use crate::diff::{self, Edit};
use crate::kind::Kind;

/// A field dropped before comparing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Noise {
    /// A field at this path from the object's root, in every kind.
    Field(&'static [&'static str]),
    /// A field at this path, only in objects of this kind.
    KindField(Kind, &'static [&'static str]),
    /// A field of `metadata` (also of a pod template's metadata).
    Metadata(&'static str),
    /// An annotation (on the object and on its pod template).
    Annotation(&'static str),
    /// A label (on the object and on its pod template).
    Label(&'static str),
    /// A field of every item of the array at this path, only in objects of
    /// this kind.
    KindEach(Kind, &'static [&'static str], &'static str),
    /// The `uid` of every owner reference.
    OwnerUids,
    /// A Secret's `data` and `stringData`: compared key by key instead (see
    /// [`secret_keys`]), so the YAML neither shows nor double-counts them.
    SecretValues,
}

/// Everything [`normalize`] drops: per-cluster noise that says nothing about
/// how the object is configured.
pub const NOISE: &[Noise] = &[
    Noise::Field(&["status"]),
    Noise::Metadata("managedFields"),
    Noise::Metadata("resourceVersion"),
    Noise::Metadata("uid"),
    Noise::Metadata("creationTimestamp"),
    Noise::Metadata("generation"),
    Noise::Metadata("selfLink"),
    Noise::Metadata("deletionTimestamp"),
    Noise::Metadata("deletionGracePeriodSeconds"),
    Noise::OwnerUids,
    // kubectl apply's copy of the last manifest (for a Secret, its values).
    Noise::Annotation("kubectl.kubernetes.io/last-applied-configuration"),
    // Controller bookkeeping on Deployments and ReplicaSets.
    Noise::Annotation("deployment.kubernetes.io/revision"),
    Noise::Annotation("deployment.kubernetes.io/revision-history"),
    Noise::Annotation("deployment.kubernetes.io/desired-replicas"),
    Noise::Annotation("deployment.kubernetes.io/max-replicas"),
    // Volume binding, done by each cluster's provisioner.
    Noise::Annotation("pv.kubernetes.io/bind-completed"),
    Noise::Annotation("pv.kubernetes.io/bound-by-controller"),
    Noise::Annotation("volume.kubernetes.io/selected-node"),
    Noise::Annotation("volume.kubernetes.io/storage-provisioner"),
    Noise::Annotation("volume.beta.kubernetes.io/storage-provisioner"),
    // Hashes of a pod template, which include a per-cluster collision count.
    Noise::Label("pod-template-hash"),
    Noise::Label("controller-revision-hash"),
    // Addresses and volumes allocated by each cluster.
    Noise::KindField(Kind::Service, &["spec", "clusterIP"]),
    Noise::KindField(Kind::Service, &["spec", "clusterIPs"]),
    // Ports allocated per cluster for NodePort and LoadBalancer Services (an
    // explicitly chosen node port is ignored as well).
    Noise::KindEach(Kind::Service, &["spec", "ports"], "nodePort"),
    Noise::KindField(Kind::Service, &["spec", "healthCheckNodePort"]),
    Noise::KindField(Kind::PersistentVolumeClaim, &["spec", "volumeName"]),
    Noise::KindField(Kind::Pod, &["spec", "nodeName"]),
    Noise::SecretValues,
];

/// Drops [`NOISE`] from `v`, an object of `kind` (`None` for a bare pod
/// template, whose `metadata` is treated like an object's). Empty maps left
/// behind (annotations that only held noise) are removed too.
pub fn normalize(kind: Option<Kind>, v: &mut Value) {
    for noise in NOISE {
        match *noise {
            Noise::Field(path) => remove_path(v, path),
            Noise::KindField(k, path) if Some(k) == kind => remove_path(v, path),
            Noise::KindField(..) => {}
            Noise::KindEach(k, path, field) if Some(k) == kind => {
                let mut cur = Some(&mut *v);
                for p in path {
                    cur = cur.and_then(|c| c.get_mut(*p));
                }
                if let Some(items) = cur.and_then(Value::as_array_mut) {
                    for item in items.iter_mut().filter_map(Value::as_object_mut) {
                        item.remove(field);
                    }
                }
            }
            Noise::KindEach(..) => {}
            Noise::SecretValues => {
                // Helm release Secrets too: anything served as a Secret.
                if kind.is_some_and(|k| k.kind_name() == "Secret")
                    && let Some(m) = v.as_object_mut()
                {
                    m.remove("data");
                    m.remove("stringData");
                }
            }
            Noise::Metadata(field) => {
                for meta in metadatas(v) {
                    meta.remove(field);
                }
            }
            Noise::Annotation(name) => {
                for meta in metadatas(v) {
                    remove_entry(meta, "annotations", name);
                }
            }
            Noise::Label(name) => {
                for meta in metadatas(v) {
                    remove_entry(meta, "labels", name);
                }
            }
            Noise::OwnerUids => {
                if let Some(owners) = v
                    .pointer_mut("/metadata/ownerReferences")
                    .and_then(Value::as_array_mut)
                {
                    for o in owners.iter_mut().filter_map(Value::as_object_mut) {
                        o.remove("uid");
                    }
                }
            }
        }
    }
}

/// The object's metadata and its pod template's (Deployments, Jobs, ...;
/// a CronJob's sits one level deeper).
fn metadatas(v: &mut Value) -> Vec<&mut serde_json::Map<String, Value>> {
    let Some(root) = v.as_object_mut() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut spec = None;
    for (k, val) in root.iter_mut() {
        match k.as_str() {
            "metadata" => out.extend(val.as_object_mut()),
            "spec" => spec = Some(val),
            _ => {}
        }
    }
    if let Some(spec) = spec {
        let template = if spec.pointer("/jobTemplate/spec/template").is_some() {
            spec.pointer_mut("/jobTemplate/spec/template/metadata")
        } else {
            spec.pointer_mut("/template/metadata")
        };
        out.extend(template.and_then(Value::as_object_mut));
    }
    out
}

fn remove_path(v: &mut Value, path: &[&str]) {
    let Some((last, parents)) = path.split_last() else {
        return;
    };
    let mut cur = v;
    for p in parents {
        match cur.get_mut(*p) {
            Some(next) => cur = next,
            None => return,
        }
    }
    if let Some(m) = cur.as_object_mut() {
        m.remove(*last);
    }
}

/// Removes `name` from the map at `meta[field]`, and the map once empty.
fn remove_entry(meta: &mut serde_json::Map<String, Value>, field: &str, name: &str) {
    let Some(map) = meta.get_mut(field).and_then(Value::as_object_mut) else {
        return;
    };
    map.remove(name);
    if map.is_empty() {
        meta.remove(field);
    }
}

/// Prefix of a fingerprinted Secret value.
const FINGERPRINT: &str = "fingerprint:";

/// Replaces each value of a Secret's `data` and `stringData` with a keyed
/// fingerprint, so two Secrets can be compared key by key without their
/// values leaving the place they were fetched. The key is random per process:
/// a fingerprint cannot be checked against guesses elsewhere. Call this on the
/// fetched object before handing it on; the last-applied annotation, which
/// may hold the values too, is removed.
pub fn fingerprint_secret(v: &mut Value) {
    static KEY: OnceLock<std::collections::hash_map::RandomState> = OnceLock::new();
    let key = KEY.get_or_init(Default::default);
    let fingerprint = |field: &str, val: &Value| -> String {
        // `data` is base64 and `stringData` plain; either way the same text
        // means the same value within one field. Tag strings vs non-strings so
        // malformed non-string values cannot collide with string values.
        let hash = match val {
            Value::String(s) => key.hash_one((0u8, s.as_str())),
            other => key.hash_one((1u8, other.to_string())),
        };
        format!("{FINGERPRINT}{field}:{hash:016x}")
    };
    crate::yaml::map_secret_values(v, |field, val| {
        *val = Value::String(fingerprint(field, val));
    });
    if let Some(meta) = v.get_mut("metadata").and_then(Value::as_object_mut) {
        remove_entry(
            meta,
            "annotations",
            "kubectl.kubernetes.io/last-applied-configuration",
        );
    }
}

/// How one Secret key compares between two clusters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyState {
    Same,
    Differs,
    /// Only in the left (this) cluster.
    OnlyLeft,
    /// Only in the right (other) cluster.
    OnlyRight,
}

impl KeyState {
    pub fn label(self) -> &'static str {
        match self {
            KeyState::Same => "Same",
            KeyState::Differs => "Differs",
            KeyState::OnlyLeft | KeyState::OnlyRight => "Only in one cluster",
        }
    }
}

/// Every `data` key of two fingerprinted Secrets (see
/// [`fingerprint_secret`]), sorted, with how it compares.
pub fn secret_keys(left: &Value, right: &Value) -> Vec<(String, KeyState)> {
    let values = |v: &Value| -> std::collections::BTreeMap<String, String> {
        let mut out = std::collections::BTreeMap::new();
        for field in ["data", "stringData"] {
            if let Some(map) = v.get(field).and_then(Value::as_object) {
                for (k, val) in map {
                    out.insert(k.clone(), val.as_str().unwrap_or_default().to_string());
                }
            }
        }
        out
    };
    let (l, r) = (values(left), values(right));
    let mut keys: Vec<&String> = l.keys().chain(r.keys()).collect();
    keys.sort();
    keys.dedup();
    keys.into_iter()
        .map(|k| {
            let state = match (l.get(k), r.get(k)) {
                (Some(a), Some(b)) if a == b => KeyState::Same,
                (Some(_), Some(_)) => KeyState::Differs,
                (Some(_), None) => KeyState::OnlyLeft,
                _ => KeyState::OnlyRight,
            };
            (k.clone(), state)
        })
        .collect()
}

/// The normalised YAML of two versions of an object and their line diff.
#[derive(Clone, Debug, Default)]
pub struct TextDiff {
    pub left: Vec<String>,
    pub right: Vec<String>,
    pub edits: Vec<Edit>,
}

impl TextDiff {
    /// Diffs two already normalised values as YAML.
    pub fn of(left: &Value, right: &Value) -> TextDiff {
        let lines = |v: &Value| -> Vec<String> {
            let text = crate::yaml::to_yaml(v);
            text.lines().map(str::to_string).collect()
        };
        let (left, right) = (lines(left), lines(right));
        let edits = diff::diff_lines(&left, &right);
        TextDiff { left, right, edits }
    }

    pub fn changes(&self) -> usize {
        diff::change_count(&self.edits)
    }

    /// The text of the line an edit shows (the old line for deletions and
    /// unchanged lines, the new one for insertions).
    pub fn line(&self, e: Edit) -> &str {
        match e {
            Edit::Equal(i, _) | Edit::Delete(i) => &self.left[i],
            Edit::Insert(j) => &self.right[j],
        }
    }

    /// Whether both sides read the same as `other`'s (so its edits and
    /// collapsed rows are the same too).
    pub fn same_text(&self, other: &TextDiff) -> bool {
        self.left == other.left && self.right == other.right
    }

    /// Formats this diff as a single-hunk unified patch for `path`, preserving
    /// every line so a diff viewer can collapse unchanged context interactively.
    pub fn to_unified_patch(&self, path: &str) -> String {
        use std::fmt::Write as _;

        if self.left.is_empty() && self.right.is_empty() {
            return String::new();
        }
        let clean_path: String = path
            .chars()
            .map(|ch| {
                if matches!(ch, '\r' | '\n' | '\t') {
                    ' '
                } else {
                    ch
                }
            })
            .collect();
        let old_header = if self.left.is_empty() {
            "/dev/null".to_string()
        } else {
            format!("a/{clean_path}")
        };
        let new_header = if self.right.is_empty() {
            "/dev/null".to_string()
        } else {
            format!("b/{clean_path}")
        };
        let old_start = usize::from(!self.left.is_empty());
        let new_start = usize::from(!self.right.is_empty());
        let mut out = String::new();
        let _ = writeln!(out, "--- {old_header}");
        let _ = writeln!(out, "+++ {new_header}");
        let _ = writeln!(
            out,
            "@@ -{old_start},{} +{new_start},{} @@",
            self.left.len(),
            self.right.len()
        );
        for &edit in &self.edits {
            let (prefix, line) = match edit {
                Edit::Equal(i, _) => (' ', self.left[i].as_str()),
                Edit::Delete(i) => ('-', self.left[i].as_str()),
                Edit::Insert(j) => ('+', self.right[j].as_str()),
            };
            out.push(prefix);
            out.push_str(line);
            out.push('\n');
        }
        out
    }
}

/// The collapsed runs to keep open in `new` after a refetch: the ones open
/// in `old` when the text did not change (a status write fetches again but
/// leaves the normalised YAML alone), none otherwise, since the run starts
/// (old line numbers) may now point elsewhere.
pub fn carry_expanded(
    old: &TextDiff,
    expanded: &std::collections::HashSet<usize>,
    new: &TextDiff,
) -> std::collections::HashSet<usize> {
    if old.same_text(new) {
        expanded.clone()
    } else {
        Default::default()
    }
}

/// One object in two clusters, compared.
#[derive(Clone, Debug)]
pub struct Comparison {
    pub diff: TextDiff,
    /// For Secrets: every data key and how it compares.
    pub secret_keys: Option<Vec<(String, KeyState)>>,
}

impl Comparison {
    /// Compares `left` (this cluster's) with `right` (the other cluster's),
    /// both as fetched; Secrets fingerprinted (see [`fingerprint_secret`]).
    pub fn new(kind: Kind, left: &Value, right: &Value) -> Comparison {
        let secret = kind.kind_name() == "Secret";
        let secret_keys = secret.then(|| secret_keys(left, right));
        let (mut l, mut r) = (left.clone(), right.clone());
        normalize(Some(kind), &mut l);
        normalize(Some(kind), &mut r);
        Comparison {
            diff: TextDiff::of(&l, &r),
            secret_keys,
        }
    }

    /// Secret keys whose value differs or that only one cluster has.
    pub fn differing_keys(&self) -> usize {
        self.secret_keys
            .iter()
            .flatten()
            .filter(|(_, s)| *s != KeyState::Same)
            .count()
    }

    pub fn identical(&self) -> bool {
        self.diff.changes() == 0 && self.differing_keys() == 0
    }

    /// "3 changes", "1 change · 2 Secret keys differ", or that the two are
    /// identical apart from what is ignored.
    pub fn summary(&self) -> String {
        if self.identical() {
            return "Identical apart from status and metadata".into();
        }
        let mut parts = Vec::new();
        let n = self.diff.changes();
        if n > 0 {
            parts.push(plural(n, "change", "changes"));
        }
        let k = self.differing_keys();
        if k > 0 {
            parts.push(if k == 1 {
                "1 Secret key differs".to_string()
            } else {
                format!("{k} Secret keys differ")
            });
        }
        parts.join(" · ")
    }
}

pub(crate) fn plural(n: usize, one: &str, many: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {many}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn deployment(image: &str, replicas: u32, rv: &str) -> Value {
        json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {
                "name": "web",
                "namespace": "shop",
                "uid": format!("uid-{rv}"),
                "resourceVersion": rv,
                "generation": 4,
                "creationTimestamp": "2026-01-01T00:00:00Z",
                "selfLink": "/apis/apps/v1/namespaces/shop/deployments/web",
                "managedFields": [{"manager": "kubectl"}],
                "labels": {"app": "web"},
                "annotations": {
                    "deployment.kubernetes.io/revision": rv,
                    "kubectl.kubernetes.io/last-applied-configuration": "{...}"
                },
                "ownerReferences": [{"kind": "Thing", "name": "t", "uid": format!("o-{rv}")}]
            },
            "spec": {
                "replicas": replicas,
                "template": {
                    "metadata": {"creationTimestamp": null, "labels": {"app": "web", "pod-template-hash": rv}},
                    "spec": {"containers": [{"name": "web", "image": image}]}
                }
            },
            "status": {"replicas": replicas, "observedGeneration": 4}
        })
    }

    #[test]
    fn normalising_drops_every_kind_of_per_cluster_noise() {
        let mut v = deployment("web:1", 2, "17");
        normalize(Some(Kind::Deployment), &mut v);
        assert_eq!(
            v,
            json!({
                "apiVersion": "apps/v1",
                "kind": "Deployment",
                "metadata": {
                    "name": "web",
                    "namespace": "shop",
                    "labels": {"app": "web"},
                    "ownerReferences": [{"kind": "Thing", "name": "t"}]
                },
                "spec": {
                    "replicas": 2,
                    "template": {
                        "metadata": {"labels": {"app": "web"}},
                        "spec": {"containers": [{"name": "web", "image": "web:1"}]}
                    }
                }
            })
        );
    }

    #[test]
    fn kind_specific_noise_applies_only_to_its_kind() {
        let svc = json!({"spec": {"clusterIP": "10.0.0.1", "clusterIPs": ["10.0.0.1"], "ports": [{"port": 80}]}});
        let mut v = svc.clone();
        normalize(Some(Kind::Service), &mut v);
        assert_eq!(v, json!({"spec": {"ports": [{"port": 80}]}}));
        let mut v = svc.clone();
        normalize(Some(Kind::ConfigMap), &mut v);
        assert_eq!(v, svc);
    }

    #[test]
    fn services_ignore_node_ports_each_cluster_allocates() {
        let svc = |node_port: u32, health: u32, ip: &str| {
            json!({"kind": "Service", "spec": {
                "type": "LoadBalancer",
                "clusterIP": ip,
                "healthCheckNodePort": health,
                "ports": [{"port": 80, "nodePort": node_port}, {"port": 443, "nodePort": node_port + 1}]
            }})
        };
        let c = Comparison::new(
            Kind::Service,
            &svc(30080, 31000, "10.0.0.1"),
            &svc(32111, 30555, "10.9.9.9"),
        );
        assert!(c.identical(), "{:?}", c.diff.left);
        let mut v = svc(30080, 31000, "10.0.0.1");
        normalize(Some(Kind::Service), &mut v);
        assert_eq!(
            v,
            json!({"kind": "Service", "spec": {"type": "LoadBalancer", "ports": [{"port": 80}, {"port": 443}]}})
        );
        // Only Services: another kind's `ports` keep their fields.
        let mut pod = json!({"spec": {"ports": [{"nodePort": 1}]}});
        normalize(Some(Kind::Pod), &mut pod);
        assert_eq!(pod["spec"]["ports"][0]["nodePort"], 1);
    }

    #[test]
    fn expanded_runs_survive_a_refetch_only_while_the_text_is_unchanged() {
        let a = deployment("web:1", 2, "17");
        let b = deployment("web:2", 2, "18");
        let first = Comparison::new(Kind::Deployment, &a, &b).diff;
        let open: std::collections::HashSet<usize> = [0, 12].into_iter().collect();
        // A status write: new resource versions, same normalised text.
        let mut b2 = deployment("web:2", 2, "19");
        b2["status"]["replicas"] = json!(7);
        let again = Comparison::new(Kind::Deployment, &a, &b2).diff;
        assert_eq!(carry_expanded(&first, &open, &again), open);
        // A real change: run starts may have moved.
        let changed = Comparison::new(Kind::Deployment, &a, &deployment("web:3", 4, "20")).diff;
        assert!(carry_expanded(&first, &open, &changed).is_empty());
    }

    #[test]
    fn a_cronjobs_pod_template_metadata_is_normalised_too() {
        let mut v = json!({"spec": {"jobTemplate": {"spec": {"template": {
            "metadata": {"creationTimestamp": null, "labels": {"controller-revision-hash": "x"}}
        }}}}});
        normalize(Some(Kind::CronJob), &mut v);
        assert_eq!(
            v,
            json!({"spec": {"jobTemplate": {"spec": {"template": {"metadata": {}}}}}})
        );
    }

    #[test]
    fn objects_differing_only_in_noise_are_identical() {
        let a = deployment("web:1", 2, "17");
        let b = deployment("web:1", 2, "912");
        let c = Comparison::new(Kind::Deployment, &a, &b);
        assert!(c.identical());
        assert_eq!(c.summary(), "Identical apart from status and metadata");
    }

    #[test]
    fn changes_are_counted_per_changed_region() {
        let a = deployment("web:1", 2, "17");
        let b = deployment("web:2", 5, "912");
        let c = Comparison::new(Kind::Deployment, &a, &b);
        assert_eq!(c.summary(), "2 changes");
        let changed: Vec<&str> = c
            .diff
            .edits
            .iter()
            .filter(|e| !matches!(e, Edit::Equal(..)))
            .map(|e| c.diff.line(*e))
            .collect();
        assert_eq!(
            changed,
            vec![
                "  replicas: 2",
                "  replicas: 5",
                "        image: web:1",
                "        image: web:2",
            ]
        );
    }

    fn secret(data: Value) -> Value {
        json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": {"name": "db", "annotations": {
                "kubectl.kubernetes.io/last-applied-configuration": "{\"data\":{\"password\":\"aHVudGVyMg==\"}}"
            }},
            "type": "Opaque",
            "data": data
        })
    }

    #[test]
    fn secret_keys_compare_by_fingerprint_and_values_never_reach_the_yaml() {
        let mut a =
            secret(json!({"password": "aHVudGVyMg==", "user": "YWRtaW4=", "dev-only": "eA=="}));
        let mut b =
            secret(json!({"password": "c2VjcmV0", "user": "YWRtaW4=", "prod-only": "eQ=="}));
        fingerprint_secret(&mut a);
        fingerprint_secret(&mut b);
        for v in [&a, &b] {
            let text = v.to_string();
            for raw in ["aHVudGVyMg==", "YWRtaW4=", "c2VjcmV0", "eA==", "eQ=="] {
                assert!(!text.contains(raw), "{raw} leaked: {text}");
            }
        }
        let c = Comparison::new(Kind::Secret, &a, &b);
        assert_eq!(
            c.secret_keys.as_deref(),
            Some(
                &[
                    ("dev-only".to_string(), KeyState::OnlyLeft),
                    ("password".to_string(), KeyState::Differs),
                    ("prod-only".to_string(), KeyState::OnlyRight),
                    ("user".to_string(), KeyState::Same),
                ][..]
            )
        );
        // Each key counts once: in the table, not again as a YAML change.
        assert_eq!(c.summary(), "3 Secret keys differ");
        // The YAML never shows values or fingerprints.
        for line in c.diff.left.iter().chain(&c.diff.right) {
            assert!(!line.contains(FINGERPRINT), "{line}");
            assert!(!line.contains("last-applied"), "{line}");
        }
        // Keys are in the table only; the YAML has no data at all.
        assert!(c.diff.left.iter().all(|l| !l.contains("password")));
    }

    #[test]
    fn secrets_with_the_same_values_are_identical() {
        let mut a = secret(json!({"password": "aHVudGVyMg=="}));
        let mut b = secret(json!({"password": "aHVudGVyMg=="}));
        fingerprint_secret(&mut a);
        fingerprint_secret(&mut b);
        let c = Comparison::new(Kind::Secret, &a, &b);
        assert!(c.identical(), "{:?}", c.secret_keys);
    }

    #[test]
    fn fingerprints_non_object_and_non_string_secret_values() {
        let mut a = json!({"kind": "Secret", "data": "raw-a", "stringData": [1, 2]});
        let mut b = json!({"kind": "Secret", "data": "raw-b", "stringData": [1, 3]});
        let mut a_copy = a.clone();
        fingerprint_secret(&mut a);
        fingerprint_secret(&mut b);
        fingerprint_secret(&mut a_copy);

        assert!(!a.to_string().contains("raw-a"));
        assert!(!b.to_string().contains("raw-b"));
        assert_eq!(a["data"], a_copy["data"]);
        assert_ne!(a["data"], b["data"]);
        assert_ne!(a["stringData"], b["stringData"]);

        let mut null_data = json!({"kind": "Secret", "data": null});
        fingerprint_secret(&mut null_data);
        assert!(null_data["data"].is_null());

        let mut num = json!({"kind": "Secret", "data": {"k": 123}});
        let mut txt = json!({"kind": "Secret", "data": {"k": "123"}});
        fingerprint_secret(&mut num);
        fingerprint_secret(&mut txt);
        assert_ne!(num["data"]["k"], txt["data"]["k"]);
    }

    #[test]
    fn unified_patch_covers_modified_created_deleted_and_empty_diffs() {
        let modified = TextDiff::of(
            &json!({"kind": "ConfigMap", "data": {"a": "1"}}),
            &json!({"kind": "ConfigMap", "data": {"a": "2", "b": "3"}}),
        );
        let patch = modified.to_unified_patch("cm.yaml");
        assert!(patch.starts_with("--- a/cm.yaml\n+++ b/cm.yaml\n@@ -1,"));
        assert!(patch.contains("-  a: \"1\"\n") || patch.contains("-  a: '1'\n"));
        assert!(patch.contains("+  b: \"3\"\n") || patch.contains("+  b: '3'\n"));

        let created = TextDiff {
            left: Vec::new(),
            right: vec!["apiVersion: v1".into(), "kind: Namespace".into()],
            edits: vec![Edit::Insert(0), Edit::Insert(1)],
        };
        assert_eq!(
            created.to_unified_patch("ns.yaml"),
            "--- /dev/null\n+++ b/ns.yaml\n@@ -0,0 +1,2 @@\n+apiVersion: v1\n+kind: Namespace\n"
        );

        let deleted = TextDiff {
            left: vec!["apiVersion: v1".into()],
            right: Vec::new(),
            edits: vec![Edit::Delete(0)],
        };
        assert_eq!(
            deleted.to_unified_patch("old.yaml"),
            "--- a/old.yaml\n+++ /dev/null\n@@ -1,1 +0,0 @@\n-apiVersion: v1\n"
        );

        assert_eq!(TextDiff::default().to_unified_patch("empty.yaml"), "");
    }
}
