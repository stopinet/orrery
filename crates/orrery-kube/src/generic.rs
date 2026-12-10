//! Converters for kinds shown as generic rows (see `orrery_core::generic`).
//!
//! These kinds are watched as `DynamicObject`s: one code path for built-in kinds and
//! custom resources, reading only the fields their columns and detail page need.

use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use kube::core::DynamicObject;
use orrery_core::custom::printer_columns;
use orrery_core::generic::{FieldValue, GenericInfo};
use orrery_core::object::StatusClass;
use orrery_core::quantity::parse_mem_bytes;
use orrery_core::{ClusterId, Kind, Object, ObjectData, jsonpath};
use serde_json::Value;

use crate::convert::base;

fn at<'a>(v: &'a Value, path: &[&str]) -> Option<&'a Value> {
    path.iter().try_fold(v, |v, p| v.get(p))
}

fn s(v: &Value, path: &[&str]) -> Option<String> {
    at(v, path).and_then(|v| match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    })
}

fn i(v: &Value, path: &[&str]) -> Option<i64> {
    at(v, path).and_then(|v| v.as_i64())
}

fn arr<'a>(v: &'a Value, path: &[&str]) -> &'a [Value] {
    at(v, path)
        .and_then(|v| v.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn len(v: &Value, path: &[&str]) -> FieldValue {
    FieldValue::Num(arr(v, path).len() as i64)
}

/// RFC 3339 timestamp (with or without fractional seconds) to unix seconds.
pub fn parse_time(t: &str) -> Option<i64> {
    t.parse::<k8s_openapi::jiff::Timestamp>()
        .ok()
        .map(|t| t.as_second())
}

fn time(v: &Value, path: &[&str]) -> FieldValue {
    FieldValue::Time(s(v, path).and_then(|t| parse_time(&t)))
}

fn condition<'a>(v: &'a Value, type_: &str) -> Option<&'a Value> {
    arr(v, &["status", "conditions"])
        .iter()
        .find(|c| c.get("type").and_then(|t| t.as_str()) == Some(type_))
}

fn condition_true(v: &Value, type_: &str) -> Option<bool> {
    condition(v, type_)
        .and_then(|c| c.get("status"))
        .and_then(|s| s.as_str())
        .map(|s| s == "True")
}

/// `k=v,k2=v2` for a label selector, or `<all>` when empty.
fn selector(v: Option<&Value>) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(Value::Object(m)) = v.and_then(|v| v.get("matchLabels")) {
        parts.extend(
            m.iter()
                .map(|(k, v)| format!("{k}={}", v.as_str().unwrap_or(""))),
        );
    }
    for e in v
        .and_then(|v| v.get("matchExpressions"))
        .and_then(|e| e.as_array())
        .into_iter()
        .flatten()
    {
        let key = e.get("key").and_then(|k| k.as_str()).unwrap_or("");
        let op = e.get("operator").and_then(|k| k.as_str()).unwrap_or("");
        let vals: Vec<&str> = e
            .get("values")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str())
            .collect();
        parts.push(match op {
            "Exists" => key.to_string(),
            "DoesNotExist" => format!("!{key}"),
            _ => format!("{key} {} ({})", op.to_lowercase(), vals.join(",")),
        });
    }
    if parts.is_empty() {
        "<all>".into()
    } else {
        parts.join(",")
    }
}

fn access_modes(v: &Value, path: &[&str]) -> FieldValue {
    let modes: Vec<&str> = arr(v, path)
        .iter()
        .filter_map(|m| m.as_str())
        .map(|m| match m {
            "ReadWriteOnce" => "RWO",
            "ReadOnlyMany" => "ROX",
            "ReadWriteMany" => "RWX",
            "ReadWriteOncePod" => "RWOP",
            other => other,
        })
        .collect();
    FieldValue::opt_text(Some(modes.join(",")))
}

fn bytes(v: &Value, path: &[&str]) -> FieldValue {
    FieldValue::Bytes(s(v, path).and_then(|q| parse_mem_bytes(&q)))
}

fn int_or_string(v: &Value, path: &[&str]) -> FieldValue {
    FieldValue::opt_text(s(v, path))
}

fn rbac_rule(r: &Value) -> String {
    let list = |k: &str| -> Vec<String> {
        r.get(k)
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str())
            .map(|s| {
                if s.is_empty() {
                    "core".to_string()
                } else {
                    s.to_string()
                }
            })
            .collect()
    };
    let verbs = list("verbs").join(", ");
    let resources = list("resources");
    let urls = list("nonResourceURLs");
    let mut what = if !resources.is_empty() {
        resources.join(", ")
    } else {
        urls.join(", ")
    };
    let names = list("resourceNames");
    if !names.is_empty() {
        what.push_str(&format!(" [{}]", names.join(", ")));
    }
    let groups = list("apiGroups");
    if !groups.is_empty() && groups != ["core"] {
        what.push_str(&format!(" ({})", groups.join(", ")));
    }
    format!("{verbs} · {what}")
}

fn subject(sub: &Value) -> String {
    let kind = sub.get("kind").and_then(|k| k.as_str()).unwrap_or("");
    let name = sub.get("name").and_then(|k| k.as_str()).unwrap_or("");
    match (kind, sub.get("namespace").and_then(|n| n.as_str())) {
        ("ServiceAccount", Some(ns)) => format!("SA {ns}/{name}"),
        ("ServiceAccount", None) => format!("SA {name}"),
        (k, _) => format!("{k} {name}"),
    }
}

fn webhook_target(w: &Value) -> String {
    let cc = w.get("clientConfig");
    if let Some(url) = cc.and_then(|c| c.get("url")).and_then(|u| u.as_str()) {
        return url.to_string();
    }
    match cc.and_then(|c| c.get("service")) {
        Some(svc) => {
            let ns = svc.get("namespace").and_then(|v| v.as_str()).unwrap_or("");
            let name = svc.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let port = svc.get("port").and_then(|v| v.as_i64()).unwrap_or(443);
            let path = svc.get("path").and_then(|v| v.as_str()).unwrap_or("");
            format!("{ns}/{name}:{port}{path}")
        }
        None => String::new(),
    }
}

fn generic(cluster: &ClusterId, kind: Kind, meta: &ObjectMeta, g: GenericInfo) -> Object {
    base(cluster, kind, meta, ObjectData::Generic(g))
}

/// Converts an object of a generic built-in or custom kind.
pub fn convert(cluster: &ClusterId, kind: Kind, o: &DynamicObject) -> Object {
    let d = &o.data;
    let mut g = GenericInfo::default();
    match kind {
        Kind::Lease => {
            g.fields = vec![
                FieldValue::opt_mono(s(d, &["spec", "holderIdentity"])),
                time(d, &["spec", "renewTime"]),
            ];
            if let Some(secs) = i(d, &["spec", "leaseDurationSeconds"]) {
                g.details
                    .push(("Lease duration".into(), format!("{secs}s")));
            }
        }
        Kind::EndpointSlice => {
            let eps = arr(d, &["endpoints"]);
            let mut ready = Vec::new();
            let mut not_ready = 0;
            for e in eps {
                let ok = e
                    .get("conditions")
                    .and_then(|c| c.get("ready"))
                    .and_then(|r| r.as_bool())
                    .unwrap_or(true);
                let addrs: Vec<String> = e
                    .get("addresses")
                    .and_then(|a| a.as_array())
                    .into_iter()
                    .flatten()
                    .filter_map(|a| a.as_str().map(str::to_string))
                    .collect();
                let target = e
                    .get("targetRef")
                    .map(|t| {
                        format!(
                            "{}/{}",
                            t.get("kind")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_lowercase(),
                            t.get("name").and_then(|v| v.as_str()).unwrap_or("")
                        )
                    })
                    .unwrap_or_default();
                g.details.push((
                    addrs.join(", "),
                    format!("{}{target}", if ok { "" } else { "not ready · " }),
                ));
                if ok {
                    ready.extend(addrs);
                } else {
                    not_ready += 1;
                }
            }
            let shown = if ready.is_empty() {
                FieldValue::Warn(if not_ready > 0 {
                    format!("<none ready> ({not_ready} not ready)")
                } else {
                    "<none>".into()
                })
            } else {
                let mut t = ready.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
                if ready.len() > 3 {
                    t.push_str(&format!(" +{}", ready.len() - 3));
                }
                FieldValue::Mono(t)
            };
            let ports: Vec<String> = arr(d, &["ports"])
                .iter()
                .map(|p| {
                    let port = p.get("port").and_then(|v| v.as_i64()).unwrap_or(0);
                    let proto = p.get("protocol").and_then(|v| v.as_str()).unwrap_or("TCP");
                    match p.get("name").and_then(|v| v.as_str()) {
                        Some(n) if !n.is_empty() => format!("{n}:{port}/{proto}"),
                        _ => format!("{port}/{proto}"),
                    }
                })
                .collect();
            let service = o
                .metadata
                .labels
                .as_ref()
                .and_then(|l| l.get("kubernetes.io/service-name"))
                .cloned();
            g.fields = vec![
                FieldValue::opt_mono(service),
                shown,
                FieldValue::opt_mono(Some(ports.join(", "))),
            ];
        }
        Kind::NetworkPolicy => {
            let types: Vec<&str> = arr(d, &["spec", "policyTypes"])
                .iter()
                .filter_map(|t| t.as_str())
                .collect();
            g.fields = vec![
                FieldValue::Mono(selector(at(d, &["spec", "podSelector"]))),
                FieldValue::opt_text(Some(types.join(", "))),
                len(d, &["spec", "ingress"]),
                len(d, &["spec", "egress"]),
            ];
        }
        Kind::HorizontalPodAutoscaler => {
            let target = format!(
                "{}/{}",
                s(d, &["spec", "scaleTargetRef", "kind"]).unwrap_or_default(),
                s(d, &["spec", "scaleTargetRef", "name"]).unwrap_or_default()
            );
            let current = arr(d, &["status", "currentMetrics"]);
            let mut targets = Vec::new();
            for m in arr(d, &["spec", "metrics"]) {
                let Some(res) = m.get("resource") else {
                    let t = m.get("type").and_then(|t| t.as_str()).unwrap_or("metric");
                    targets.push(t.to_lowercase());
                    continue;
                };
                let name = res.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let want = res.get("target");
                let cur = current
                    .iter()
                    .filter_map(|c| c.get("resource"))
                    .find(|r| r.get("name").and_then(|v| v.as_str()) == Some(name))
                    .and_then(|r| r.get("current"));
                let fmt = |v: Option<&Value>| -> String {
                    match v {
                        Some(v) => {
                            if let Some(p) = v.get("averageUtilization").and_then(|p| p.as_i64()) {
                                format!("{p}%")
                            } else if let Some(a) = v.get("averageValue").and_then(|a| a.as_str()) {
                                a.to_string()
                            } else {
                                "<unknown>".into()
                            }
                        }
                        None => "<unknown>".into(),
                    }
                };
                targets.push(format!("{name}: {}/{}", fmt(cur), fmt(want)));
            }
            let active = condition_true(d, "ScalingActive");
            let targets = targets.join(", ");
            g.fields = vec![
                FieldValue::Mono(target),
                if active == Some(false) {
                    FieldValue::Warn(targets)
                } else {
                    FieldValue::opt_mono(Some(targets))
                },
                FieldValue::Num(i(d, &["spec", "minReplicas"]).unwrap_or(1)),
                FieldValue::Num(i(d, &["spec", "maxReplicas"]).unwrap_or(0)),
                FieldValue::Num(i(d, &["status", "currentReplicas"]).unwrap_or(0)),
            ];
            for c in arr(d, &["status", "conditions"]) {
                if let (Some(t), Some(m)) = (s(c, &["type"]), s(c, &["message"])) {
                    g.details.push((t, m));
                }
            }
        }
        Kind::PodDisruptionBudget => {
            let allowed = i(d, &["status", "disruptionsAllowed"]).unwrap_or(0);
            g.fields = vec![
                int_or_string(d, &["spec", "minAvailable"]),
                int_or_string(d, &["spec", "maxUnavailable"]),
                FieldValue::Num(allowed),
                FieldValue::Text(format!(
                    "{}/{}",
                    i(d, &["status", "currentHealthy"]).unwrap_or(0),
                    i(d, &["status", "desiredHealthy"]).unwrap_or(0)
                )),
            ];
            if allowed == 0 {
                g.details.push((
                    "Disruptions".into(),
                    "No voluntary disruption is allowed right now (node drains will wait).".into(),
                ));
            }
        }
        Kind::PersistentVolumeClaim => {
            let phase = s(d, &["status", "phase"]).unwrap_or_else(|| "Pending".into());
            let class = match phase.as_str() {
                "Bound" => StatusClass::Ok,
                "Lost" => StatusClass::Problem,
                _ => StatusClass::Pending,
            };
            g.status = Some((phase, class));
            g.fields = vec![
                FieldValue::opt_mono(s(d, &["spec", "volumeName"])),
                bytes(d, &["status", "capacity", "storage"]),
                access_modes(d, &["spec", "accessModes"]),
                FieldValue::opt_text(s(d, &["spec", "storageClassName"])),
            ];
            if let Some(req) = s(d, &["spec", "resources", "requests", "storage"]) {
                g.details.push(("Requested".into(), req));
            }
        }
        Kind::PersistentVolume => {
            let phase = s(d, &["status", "phase"]).unwrap_or_else(|| "Pending".into());
            let class = match phase.as_str() {
                "Available" | "Bound" => StatusClass::Ok,
                "Released" => StatusClass::Completed,
                "Failed" => StatusClass::Problem,
                _ => StatusClass::Pending,
            };
            g.status = Some((phase, class));
            let claim = match (
                s(d, &["spec", "claimRef", "namespace"]),
                s(d, &["spec", "claimRef", "name"]),
            ) {
                (Some(ns), Some(n)) => Some(format!("{ns}/{n}")),
                (None, Some(n)) => Some(n),
                _ => None,
            };
            g.fields = vec![
                FieldValue::opt_mono(claim),
                bytes(d, &["spec", "capacity", "storage"]),
                access_modes(d, &["spec", "accessModes"]),
                FieldValue::opt_text(s(d, &["spec", "persistentVolumeReclaimPolicy"])),
                FieldValue::opt_text(s(d, &["spec", "storageClassName"])),
            ];
            if let Some(m) = s(d, &["status", "message"]) {
                g.details.push(("Message".into(), m));
            }
        }
        Kind::StorageClass => {
            let default = o
                .metadata
                .annotations
                .as_ref()
                .and_then(|a| a.get("storageclass.kubernetes.io/is-default-class"))
                .is_some_and(|v| v == "true");
            g.fields = vec![
                FieldValue::opt_mono(s(d, &["provisioner"])),
                FieldValue::Text(s(d, &["reclaimPolicy"]).unwrap_or_else(|| "Delete".into())),
                FieldValue::Text(
                    s(d, &["volumeBindingMode"]).unwrap_or_else(|| "Immediate".into()),
                ),
                if at(d, &["allowVolumeExpansion"]).and_then(|v| v.as_bool()) == Some(true) {
                    FieldValue::Text("Allowed".into())
                } else {
                    FieldValue::Empty
                },
                if default {
                    FieldValue::Text("Yes".into())
                } else {
                    FieldValue::Empty
                },
            ];
            if let Some(Value::Object(p)) = at(d, &["parameters"]) {
                for (k, v) in p {
                    g.details
                        .push((k.clone(), v.as_str().unwrap_or(&v.to_string()).to_string()));
                }
            }
        }
        Kind::ServiceAccount => {
            g.fields = vec![len(d, &["secrets"]), len(d, &["imagePullSecrets"])];
        }
        Kind::Role | Kind::ClusterRole => {
            let rules = arr(d, &["rules"]);
            let aggregated = at(d, &["aggregationRule"]).is_some();
            g.fields = vec![
                FieldValue::Text(kind.kind_name().into()),
                FieldValue::Num(rules.len() as i64),
            ];
            if aggregated {
                g.details.push((
                    "Aggregation".into(),
                    format!(
                        "rules collected from ClusterRoles matching {}",
                        arr(d, &["aggregationRule", "clusterRoleSelectors"])
                            .iter()
                            .map(|s| selector(Some(s)))
                            .collect::<Vec<_>>()
                            .join(" or ")
                    ),
                ));
            }
            for (n, r) in rules.iter().enumerate() {
                g.details.push((format!("Rule {}", n + 1), rbac_rule(r)));
            }
        }
        Kind::RoleBinding | Kind::ClusterRoleBinding => {
            let subjects: Vec<String> = arr(d, &["subjects"]).iter().map(subject).collect();
            let mut shown = subjects
                .iter()
                .take(2)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            if subjects.len() > 2 {
                shown.push_str(&format!(" +{}", subjects.len() - 2));
            }
            g.fields = vec![
                FieldValue::Text(kind.kind_name().into()),
                FieldValue::Mono(format!(
                    "{}/{}",
                    s(d, &["roleRef", "kind"]).unwrap_or_default(),
                    s(d, &["roleRef", "name"]).unwrap_or_default()
                )),
                FieldValue::opt_mono(Some(shown)),
            ];
            for sub in subjects {
                g.details.push(("Subject".into(), sub));
            }
        }
        Kind::CustomResourceDefinition => {
            let established = condition_true(d, "Established");
            let accepted = condition_true(d, "NamesAccepted");
            g.status = Some(match (accepted, established) {
                (Some(false), _) => (
                    condition(d, "NamesAccepted")
                        .and_then(|c| s(c, &["reason"]))
                        .unwrap_or_else(|| "NamesNotAccepted".into()),
                    StatusClass::Problem,
                ),
                (_, Some(true)) => ("Established".into(), StatusClass::Ok),
                _ => ("Not established".into(), StatusClass::Pending),
            });
            let versions: Vec<String> = arr(d, &["spec", "versions"])
                .iter()
                .filter(|v| v.get("served").and_then(|s| s.as_bool()).unwrap_or(false))
                .filter_map(|v| {
                    let name = v.get("name")?.as_str()?;
                    let storage = v.get("storage").and_then(|s| s.as_bool()) == Some(true);
                    Some(if storage {
                        format!("{name}*")
                    } else {
                        name.to_string()
                    })
                })
                .collect();
            g.fields = vec![
                FieldValue::opt_mono(s(d, &["spec", "group"])),
                FieldValue::opt_text(s(d, &["spec", "names", "kind"])),
                FieldValue::opt_text(Some(versions.join(", "))),
                FieldValue::opt_text(s(d, &["spec", "scope"])),
            ];
            g.details
                .push(("Versions".into(), "* = storage version".into()));
        }
        Kind::ValidatingWebhook | Kind::MutatingWebhook => {
            let hooks = arr(d, &["webhooks"]);
            let mut targets: Vec<String> = hooks.iter().map(webhook_target).collect();
            targets.dedup();
            let mut target = targets.first().cloned().unwrap_or_default();
            if targets.len() > 1 {
                target.push_str(&format!(" +{}", targets.len() - 1));
            }
            let mut policies: Vec<String> = hooks
                .iter()
                .map(|h| s(h, &["failurePolicy"]).unwrap_or_else(|| "Fail".into()))
                .collect();
            policies.sort();
            policies.dedup();
            g.fields = vec![
                FieldValue::Text(
                    if kind == Kind::MutatingWebhook {
                        "Mutating"
                    } else {
                        "Validating"
                    }
                    .into(),
                ),
                FieldValue::Num(hooks.len() as i64),
                FieldValue::opt_mono(Some(target)),
                FieldValue::opt_text(Some(if policies.len() > 1 {
                    "Mixed".into()
                } else {
                    policies.join("")
                })),
            ];
            for h in hooks {
                g.details.push((
                    s(h, &["name"]).unwrap_or_default(),
                    format!(
                        "{} · failure policy {}",
                        webhook_target(h),
                        s(h, &["failurePolicy"]).unwrap_or_else(|| "Fail".into())
                    ),
                ));
            }
        }
        Kind::PriorityClass => {
            g.fields = vec![
                FieldValue::Num(i(d, &["value"]).unwrap_or(0)),
                if at(d, &["globalDefault"]).and_then(|v| v.as_bool()) == Some(true) {
                    FieldValue::Text("Yes".into())
                } else {
                    FieldValue::Empty
                },
                FieldValue::Text(
                    s(d, &["preemptionPolicy"]).unwrap_or_else(|| "PreemptLowerPriority".into()),
                ),
            ];
            if let Some(desc) = s(d, &["description"]) {
                g.details.push(("Description".into(), desc));
            }
        }
        Kind::Custom(_) => custom(kind, o, &mut g),
        _ => {}
    }
    generic(cluster, kind, &o.metadata, g)
}

/// Custom resources: printer columns from the CRD, status from a Ready condition.
fn custom(kind: Kind, o: &DynamicObject, g: &mut GenericInfo) {
    let d = &o.data;
    let columns = printer_columns(kind);
    let mut meta_json: Option<Value> = None;
    g.fields = columns
        .iter()
        .map(|c| {
            let text = if c.json_path.trim_start_matches(['{', '$']).starts_with(".metadata") {
                let m = meta_json.get_or_insert_with(|| {
                    serde_json::json!({ "metadata": serde_json::to_value(&o.metadata).unwrap_or_default() })
                });
                jsonpath::text(m, &c.json_path)
            } else {
                jsonpath::text(d, &c.json_path)
            };
            match (c.type_.as_str(), text) {
                (_, None) => FieldValue::Empty,
                ("integer", Some(t)) => t
                    .parse()
                    .map(FieldValue::Num)
                    .unwrap_or(FieldValue::Text(t)),
                ("date", Some(t)) => FieldValue::Time(parse_time(&t)),
                (_, Some(t)) => FieldValue::Text(t),
            }
        })
        .collect();
    if let Some(ready) = condition(d, "Ready") {
        let status = ready.get("status").and_then(|s| s.as_str()).unwrap_or("");
        let reason = s(ready, &["reason"]);
        g.status = Some(match status {
            "True" => ("Ready".into(), StatusClass::Ok),
            "False" => (
                reason.unwrap_or_else(|| "Not ready".into()),
                StatusClass::Problem,
            ),
            _ => (
                reason.unwrap_or_else(|| "Unknown".into()),
                StatusClass::Pending,
            ),
        });
        if let Some(m) = s(ready, &["message"]) {
            g.details.push(("Ready".into(), m));
        }
    }
}

/// Helm release Secrets: `name`, `status`, `version` and `modifiedAt` labels, plus
/// the chart once its payload has been decoded (see [`crate::helm`]).
pub fn helm_release(
    cluster: &ClusterId,
    meta: &ObjectMeta,
    chart: Option<&crate::helm::ChartMeta>,
) -> Object {
    let label = |k: &str| meta.labels.as_ref().and_then(|l| l.get(k)).cloned();
    let status = label("status").unwrap_or_else(|| "unknown".into());
    let class = match status.as_str() {
        "deployed" => StatusClass::Ok,
        "failed" | "unknown" => StatusClass::Problem,
        "superseded" | "uninstalled" => StatusClass::Completed,
        _ => StatusClass::Pending,
    };
    let revision = label("version").and_then(|v| v.parse().ok()).unwrap_or(0);
    let updated = label("modifiedAt")
        .and_then(|v| v.parse().ok())
        .or_else(|| crate::convert::ts(&meta.creation_timestamp));
    let g = GenericInfo {
        status: Some((status, class)),
        fields: vec![
            FieldValue::Num(revision),
            FieldValue::opt_mono(chart.map(|c| c.label())),
            FieldValue::opt_text(chart.and_then(|c| c.app_version.clone())),
            FieldValue::Time(updated),
        ],
        details: vec![],
    };
    generic(cluster, Kind::HelmChartRelease, meta, g)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn dynobj(api_version: &str, kind: &str, body: Value) -> DynamicObject {
        let mut v = body;
        v["apiVersion"] = json!(api_version);
        v["kind"] = json!(kind);
        v["metadata"] = json!({"name": "x", "namespace": "ns"});
        serde_json::from_value(v).unwrap()
    }

    fn fields(o: &Object) -> Vec<FieldValue> {
        o.generic().unwrap().fields.clone()
    }

    fn cid() -> ClusterId {
        ClusterId::new("c")
    }

    #[test]
    fn pvc_bound_with_capacity() {
        let o = dynobj(
            "v1",
            "PersistentVolumeClaim",
            json!({"spec": {"volumeName": "pv-1", "accessModes": ["ReadWriteOnce"], "storageClassName": "standard"},
                   "status": {"phase": "Bound", "capacity": {"storage": "1Gi"}}}),
        );
        let x = convert(&cid(), Kind::PersistentVolumeClaim, &o);
        assert_eq!(x.status_text(), "Bound");
        assert_eq!(x.status_class(), StatusClass::Ok);
        assert_eq!(
            fields(&x),
            vec![
                FieldValue::Mono("pv-1".into()),
                FieldValue::Bytes(Some(1 << 30)),
                FieldValue::Text("RWO".into()),
                FieldValue::Text("standard".into()),
            ]
        );
    }

    #[test]
    fn binding_and_role_rules() {
        let o = dynobj(
            "rbac.authorization.k8s.io/v1",
            "RoleBinding",
            json!({"roleRef": {"kind": "Role", "name": "reader"},
                   "subjects": [{"kind": "ServiceAccount", "name": "app", "namespace": "ns"},
                                {"kind": "User", "name": "alice"},
                                {"kind": "Group", "name": "devs"}]}),
        );
        let x = convert(&cid(), Kind::RoleBinding, &o);
        assert_eq!(fields(&x)[1], FieldValue::Mono("Role/reader".into()));
        assert_eq!(
            fields(&x)[2],
            FieldValue::Mono("SA ns/app, User alice +1".into())
        );

        let r = dynobj(
            "rbac.authorization.k8s.io/v1",
            "Role",
            json!({"rules": [{"apiGroups": [""], "resources": ["pods"], "verbs": ["get", "list"]},
                             {"apiGroups": ["apps"], "resources": ["deployments"], "verbs": ["*"]}]}),
        );
        let x = convert(&cid(), Kind::Role, &r);
        assert_eq!(fields(&x)[1], FieldValue::Num(2));
        let d = &x.generic().unwrap().details;
        assert_eq!(d[0].1, "get, list · pods");
        assert_eq!(d[1].1, "* · deployments (apps)");
    }

    #[test]
    fn endpoint_slice_without_ready_endpoints_warns() {
        let o = dynobj(
            "discovery.k8s.io/v1",
            "EndpointSlice",
            json!({"addressType": "IPv4",
                   "endpoints": [{"addresses": ["10.0.0.1"], "conditions": {"ready": false}}],
                   "ports": [{"name": "http", "port": 8080, "protocol": "TCP"}]}),
        );
        let x = convert(&cid(), Kind::EndpointSlice, &o);
        assert_eq!(
            fields(&x)[1],
            FieldValue::Warn("<none ready> (1 not ready)".into())
        );
        assert_eq!(fields(&x)[2], FieldValue::Mono("http:8080/TCP".into()));
    }

    #[test]
    fn hpa_targets() {
        let o = dynobj(
            "autoscaling/v2",
            "HorizontalPodAutoscaler",
            json!({"spec": {"scaleTargetRef": {"kind": "Deployment", "name": "web"}, "minReplicas": 2, "maxReplicas": 5,
                            "metrics": [{"type": "Resource", "resource": {"name": "cpu", "target": {"type": "Utilization", "averageUtilization": 80}}}]},
                   "status": {"currentReplicas": 3,
                              "currentMetrics": [{"type": "Resource", "resource": {"name": "cpu", "current": {"averageUtilization": 45}}}]}}),
        );
        let x = convert(&cid(), Kind::HorizontalPodAutoscaler, &o);
        assert_eq!(fields(&x)[0], FieldValue::Mono("Deployment/web".into()));
        assert_eq!(fields(&x)[1], FieldValue::Mono("cpu: 45%/80%".into()));
        assert_eq!(fields(&x)[4], FieldValue::Num(3));
    }

    #[test]
    fn custom_resource_printer_columns_and_ready() {
        let kind =
            orrery_core::custom::register("cert-manager.io", "Certificate", "certificates", true);
        orrery_core::custom::set_columns(
            kind,
            vec![
                orrery_core::custom::PrinterColumn {
                    name: "Ready".into(),
                    json_path: r#".status.conditions[?(@.type=="Ready")].status"#.into(),
                    type_: "string".into(),
                },
                orrery_core::custom::PrinterColumn {
                    name: "Secret".into(),
                    json_path: ".spec.secretName".into(),
                    type_: "string".into(),
                },
                orrery_core::custom::PrinterColumn {
                    name: "Name".into(),
                    json_path: ".metadata.name".into(),
                    type_: "string".into(),
                },
            ],
        );
        let o = dynobj(
            "cert-manager.io/v1",
            "Certificate",
            json!({"spec": {"secretName": "web-tls"},
                   "status": {"conditions": [{"type": "Ready", "status": "False", "reason": "Issuing", "message": "waiting"}]}}),
        );
        let x = convert(&cid(), kind, &o);
        assert_eq!(
            fields(&x),
            vec![
                FieldValue::Text("False".into()),
                FieldValue::Text("web-tls".into()),
                FieldValue::Text("x".into()),
            ]
        );
        assert_eq!(x.status_text(), "Issuing");
        assert_eq!(x.status_class(), StatusClass::Problem);
    }

    #[test]
    fn helm_release_from_labels() {
        let meta = ObjectMeta {
            name: Some("sh.helm.release.v1.web.v3".into()),
            namespace: Some("apps".into()),
            labels: Some(
                [
                    ("name", "web"),
                    ("owner", "helm"),
                    ("status", "deployed"),
                    ("version", "3"),
                    ("modifiedAt", "1700000000"),
                ]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            ),
            ..Default::default()
        };
        let x = helm_release(&cid(), &meta, None);
        assert_eq!(x.display_name(), "web");
        assert_eq!(x.status_class(), StatusClass::Ok);
        assert_eq!(
            fields(&x),
            vec![
                FieldValue::Num(3),
                FieldValue::Empty,
                FieldValue::Empty,
                FieldValue::Time(Some(1_700_000_000))
            ]
        );
        let chart = crate::helm::ChartMeta {
            name: "nginx".into(),
            version: "18.2.4".into(),
            app_version: Some("1.27.3".into()),
        };
        let x = helm_release(&cid(), &meta, Some(&chart));
        assert_eq!(fields(&x)[1], FieldValue::Mono("nginx-18.2.4".into()));
        assert_eq!(fields(&x)[2], FieldValue::Text("1.27.3".into()));
    }

    #[test]
    fn custom_printer_columns_work_without_types_metadata() {
        let kind = orrery_core::custom::register("paged.orrery.dev", "Widget", "widgets", true);
        orrery_core::custom::set_columns(
            kind,
            vec![orrery_core::custom::PrinterColumn {
                name: "Phase".into(),
                json_path: ".status.phase".into(),
                type_: "string".into(),
            }],
        );
        // Paged ObjectList items omit `apiVersion` / `kind` (`types: None`).
        let mut o: DynamicObject = serde_json::from_value(serde_json::json!({
            "metadata": {"name": "w1", "namespace": "default"},
            "status": {"phase": "Active"}
        }))
        .unwrap();
        o.types = None;
        let converted = convert(&cid(), kind, &o);
        assert_eq!(fields(&converted), vec![FieldValue::Text("Active".into())]);
    }
}
