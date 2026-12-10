//! Minimal, deterministic JSON-to-YAML emitter for the read-only YAML view.
//!
//! Kubernetes objects are JSON on the wire; YAML here is only for display, so a
//! small emitter avoids depending on a YAML crate. Strings that YAML would read as
//! something else are quoted; multi-line strings use block scalars.

use serde_json::Value;

/// Removes `metadata.managedFields` (hidden by default in the YAML view).
pub fn strip_managed_fields(v: &mut Value) {
    if let Some(meta) = v.get_mut("metadata").and_then(Value::as_object_mut) {
        meta.remove("managedFields");
    }
}

/// Placeholder shown in place of redacted Secret values.
pub(crate) const REDACTED: &str = "••••••••";

/// Top-level fields of a Kubernetes Secret that hold secret material.
pub(crate) const SECRET_FIELDS: [&str; 2] = ["data", "stringData"];

/// Applies `f` to every secret value inside a single `data` or `stringData`
/// entry (each value of a map, or a malformed non-null non-object value).
pub(crate) fn map_secret_field(entry: &mut Value, mut f: impl FnMut(&mut Value)) {
    match entry {
        Value::Object(map) => {
            for val in map.values_mut() {
                f(val);
            }
        }
        Value::Null => {}
        other => f(other),
    }
}

/// Applies `f` to every secret value under a Secret's `data` and `stringData`.
pub(crate) fn map_secret_values(v: &mut Value, mut f: impl FnMut(&str, &mut Value)) {
    for field in SECRET_FIELDS {
        if let Some(entry) = v.get_mut(field) {
            map_secret_field(entry, |val| f(field, val));
        }
    }
}

/// Replaces Secret values so they are never displayed.
pub fn redact_secret(v: &mut Value) {
    map_secret_values(v, |_, val| *val = Value::String(REDACTED.into()));
    if let Some(ann) = v
        .get_mut("metadata")
        .and_then(|m| m.get_mut("annotations"))
        .and_then(Value::as_object_mut)
    {
        // kubectl apply stores the full manifest (including values) here.
        if ann.contains_key("kubectl.kubernetes.io/last-applied-configuration") {
            ann.insert(
                "kubectl.kubernetes.io/last-applied-configuration".into(),
                Value::String(REDACTED.into()),
            );
        }
    }
}

pub fn to_yaml(v: &Value) -> String {
    let mut out = String::new();
    match v {
        Value::Object(map) if !map.is_empty() => write_map(&mut out, map, 0),
        Value::Array(items) if !items.is_empty() => write_seq(&mut out, items, 0),
        other => {
            out.push_str(&scalar(other));
            out.push('\n');
        }
    }
    out
}

fn indent(out: &mut String, n: usize) {
    for _ in 0..n {
        out.push(' ');
    }
}

fn write_map(out: &mut String, map: &serde_json::Map<String, Value>, level: usize) {
    for (k, v) in map {
        indent(out, level);
        out.push_str(&key(k));
        out.push(':');
        write_value_after_key(out, v, level);
    }
}

fn write_value_after_key(out: &mut String, v: &Value, level: usize) {
    match v {
        Value::Object(m) if !m.is_empty() => {
            out.push('\n');
            write_map(out, m, level + 2);
        }
        Value::Array(a) if !a.is_empty() => {
            out.push('\n');
            write_seq(out, a, level);
        }
        Value::String(s) if s.contains('\n') && block_safe(s) => {
            // Clip keeps one final newline, strip none, keep all of them.
            out.push_str(match s.len() - s.trim_end_matches('\n').len() {
                0 => " |-\n",
                1 => " |\n",
                _ => " |+\n",
            });
            for line in s.trim_end_matches('\n').split('\n') {
                if !line.is_empty() {
                    indent(out, level + 2);
                    out.push_str(line);
                }
                out.push('\n');
            }
            // Kept final newlines are empty lines (one is the last line's).
            for _ in 1..s.len() - s.trim_end_matches('\n').len() {
                out.push('\n');
            }
        }
        other => {
            out.push(' ');
            out.push_str(&scalar(other));
            out.push('\n');
        }
    }
}

fn write_seq(out: &mut String, items: &[Value], level: usize) {
    for item in items {
        indent(out, level);
        out.push_str("- ");
        match item {
            Value::Object(m) if !m.is_empty() => {
                let mut first = true;
                for (k, v) in m {
                    if !first {
                        indent(out, level + 2);
                    }
                    first = false;
                    out.push_str(&key(k));
                    out.push(':');
                    write_value_after_key(out, v, level + 2);
                }
            }
            Value::Array(a) if !a.is_empty() => {
                out.push('\n');
                write_seq(out, a, level + 2);
            }
            Value::String(s) if s.contains('\n') => {
                out.push_str(&quote(s));
                out.push('\n');
            }
            other => {
                out.push_str(&scalar(other));
                out.push('\n');
            }
        }
    }
}

fn key(k: &str) -> String {
    if needs_quotes(k) {
        quote(k)
    } else {
        k.to_string()
    }
}

fn scalar(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => {
            if needs_quotes(s) {
                quote(s)
            } else {
                s.clone()
            }
        }
        Value::Object(_) => "{}".into(),
        Value::Array(_) => "[]".into(),
    }
}

/// Whether a multi-line string reads back the same as a block scalar: its
/// first line with text does not start with a space (the indentation would be taken
/// from it), it has no blank-only lines before the end that a reader could
/// fold, and no characters a block scalar cannot hold.
fn block_safe(s: &str) -> bool {
    let body = s.trim_end_matches('\n');
    !body.is_empty()
        && !body
            .split('\n')
            .find(|l| !l.is_empty())
            .is_some_and(|l| l.starts_with([' ', '\t']))
        && body
            .split('\n')
            .all(|l| !l.ends_with([' ', '\t']) || !l.trim().is_empty())
        && !s.chars().any(|c| c != '\n' && escaped(c))
}

/// Characters written as escapes inside double quotes.
fn escaped(c: char) -> bool {
    c.is_control() || matches!(c, '\u{2028}' | '\u{2029}' | '\u{feff}')
}

fn needs_quotes(s: &str) -> bool {
    if s.is_empty() {
        return true;
    }
    let lower = s.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "true" | "false" | "yes" | "no" | "on" | "off" | "null" | "~" | "y" | "n"
    ) {
        return true;
    }
    // Numbers, also as YAML spells them (".inf", "0x1f", "1_000"), and
    // anything a reader could take for one.
    let numeric = lower.trim_start_matches(['+', '-']);
    if s.parse::<f64>().is_ok()
        || numeric.starts_with('.') && numeric[1..].starts_with(['i', 'n'])
        || numeric.starts_with("0x")
        || numeric.starts_with("0o")
        || numeric.starts_with("0b")
        || s.starts_with(|c: char| c.is_ascii_digit()) && s.replace('_', "").parse::<f64>().is_ok()
    {
        return true;
    }
    let first = s.chars().next().unwrap();
    if "-?:,[]{}#&*!|>'\"%@` ".contains(first) {
        return true;
    }
    if s.ends_with(' ') || s.ends_with(':') {
        return true;
    }
    s.contains(": ")
        || s.contains(" #")
        || s.contains(['\t', '\n', '\r'])
        || s.chars().any(escaped)
        || s.ends_with([' ', '\t'])
}

fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            c if escaped(c) => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn emits_nested_maps_and_lists() {
        let v = json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "web-0", "labels": {"app": "web"}, "managedFields": [{"manager": "x"}]},
            "spec": {"containers": [{"name": "web", "image": "nginx:1.27", "ports": [{"containerPort": 80}]}], "restartPolicy": "Always"},
            "status": {"ready": true, "empty": {}, "none": [], "n": null}
        });
        let mut v2 = v.clone();
        strip_managed_fields(&mut v2);
        let y = to_yaml(&v2);
        let expected = "\
apiVersion: v1
kind: Pod
metadata:
  name: web-0
  labels:
    app: web
spec:
  containers:
  - name: web
    image: nginx:1.27
    ports:
    - containerPort: 80
  restartPolicy: Always
status:
  ready: true
  empty: {}
  none: []
  \"n\": null
";
        assert_eq!(y, expected);
    }

    #[test]
    fn quotes_ambiguous_strings() {
        let v = json!({"a": "true", "b": "123", "c": "", "d": "x: y", "e": "plain", "f": "*", "g": "1.5"});
        let y = to_yaml(&v);
        assert!(y.contains("a: \"true\""));
        assert!(y.contains("b: \"123\""));
        assert!(y.contains("c: \"\""));
        assert!(y.contains("d: \"x: y\""));
        assert!(y.contains("e: plain"));
        assert!(y.contains("f: \"*\""));
        assert!(y.contains("g: \"1.5\""));
    }

    #[test]
    fn block_scalars() {
        let v = json!({"data": {"config.yaml": "a: 1\nb: 2\n"}});
        assert_eq!(to_yaml(&v), "data:\n  config.yaml: |\n    a: 1\n    b: 2\n");
    }

    #[test]
    fn redacts_secrets() {
        let mut v = json!({"kind": "Secret", "data": {"password": "aHVudGVyMg=="}});
        redact_secret(&mut v);
        assert_eq!(v["data"]["password"], REDACTED);
    }

    #[test]
    fn redacts_non_object_secret_fields_and_keeps_null() {
        let mut v = json!({
            "kind": "Secret",
            "data": "raw-secret-string",
            "stringData": ["secret-a", "secret-b"],
            "metadata": {
                "annotations": {
                    "kubectl.kubernetes.io/last-applied-configuration": "{\"data\":\"raw\"}"
                }
            }
        });
        redact_secret(&mut v);
        assert_eq!(v["data"], REDACTED);
        assert_eq!(v["stringData"], REDACTED);
        assert_eq!(
            v["metadata"]["annotations"]["kubectl.kubernetes.io/last-applied-configuration"],
            REDACTED
        );
        assert!(!v.to_string().contains("raw"));
        assert!(!v.to_string().contains("secret-a"));

        let mut null_fields = json!({"kind": "Secret", "data": null, "stringData": 12345});
        redact_secret(&mut null_fields);
        assert!(null_fields["data"].is_null());
        assert_eq!(null_fields["stringData"], REDACTED);
    }
}
