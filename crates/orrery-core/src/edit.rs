//! Editing an object's YAML: what the editor shows, reading back what the
//! user typed, and the object that is sent.
//!
//! The editor shows the object without what the server owns (`status`,
//! `managedFields`, the uid, the resource version and timestamps). What is
//! sent is the typed object with those put back from the copy the edit
//! started from, as a whole-object update: the resource version makes the
//! API server refuse it when the object changed meanwhile (nothing is
//! overwritten unseen), and the uid when it was deleted and created again.
//! The diff shown before sending is between the two editable texts, so it is
//! exactly what the user changed.

use std::fmt;

use serde_json::{Map, Number, Value};
use yaml_rust2::{ScanError, Yaml, YamlLoader};

use crate::compare::TextDiff;
use crate::{Kind, ObjectKey};

/// A 1-based line and column in YAML source text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceLocation {
    /// 1-based line number.
    pub line: usize,
    /// 1-based column number.
    pub column: usize,
}

impl SourceLocation {
    /// Converts the 1-based line number to a 0-based editor buffer row.
    pub fn row(self) -> usize {
        self.line.saturating_sub(1)
    }
}

/// An error returned while parsing or validating edited YAML, with optional
/// source location for syntax errors.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseError {
    pub message: String,
    pub location: Option<SourceLocation>,
}

impl ParseError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            location: None,
        }
    }

    pub(crate) fn from_scan_error(err: ScanError) -> Self {
        let marker = err.marker();
        let location = SourceLocation {
            line: marker.line().max(1),
            column: marker.col() + 1,
        };
        Self {
            message: format!("Not valid YAML: {err}"),
            location: Some(location),
        }
    }
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ParseError {}

impl From<String> for ParseError {
    fn from(message: String) -> Self {
        Self::new(message)
    }
}

impl From<&str> for ParseError {
    fn from(message: &str) -> Self {
        Self::new(message)
    }
}

/// Server-owned metadata, hidden while editing and put back before sending.
const SERVER_METADATA: [&str; 7] = [
    "managedFields",
    "uid",
    "resourceVersion",
    "generation",
    "creationTimestamp",
    "deletionTimestamp",
    "selfLink",
];

/// Why objects of `kind` cannot be edited here, if so.
pub fn not_editable(kind: Kind) -> Option<&'static str> {
    match kind {
        // Their values are never fetched in the clear: saving would write
        // the placeholders.
        Kind::Secret => Some("Secrets cannot be edited here: their values are never shown"),
        Kind::HelmChartRelease => {
            Some("A Helm release is changed with Helm (it is read from Helm's own records)")
        }
        _ => None,
    }
}

/// The object as the editor shows it (see the module docs).
pub fn editable(full: &Value) -> Value {
    let mut v = full.clone();
    if let Some(m) = v.as_object_mut() {
        m.remove("status");
        if let Some(meta) = m.get_mut("metadata").and_then(Value::as_object_mut) {
            for k in SERVER_METADATA {
                meta.remove(k);
            }
        }
    }
    v
}

/// The editor's starting text for `full`, or why it cannot be edited: the
/// text must read back as exactly the object, or saving it unchanged would
/// change it.
pub fn start(full: &Value) -> Result<String, String> {
    let shown = editable(full);
    let text = crate::yaml::to_yaml(&shown);
    match parse(&text) {
        Ok(back) if back == shown => Ok(text),
        _ => Err("This object cannot be shown as YAML that reads back the same".into()),
    }
}

/// Checks YAML syntax only and returns the failing line and column on error.
pub fn check_syntax(text: &str) -> Result<(), ParseError> {
    YamlLoader::load_from_str(text).map_err(ParseError::from_scan_error)?;
    Ok(())
}

/// Reads the editor's text: one YAML document holding a mapping.
pub fn parse(text: &str) -> Result<Value, ParseError> {
    let docs = YamlLoader::load_from_str(text).map_err(ParseError::from_scan_error)?;
    let mut docs = docs.into_iter();
    let doc = match (docs.next(), docs.next()) {
        (Some(doc), None) => doc,
        (None, _) => return Err(ParseError::new("The YAML is empty")),
        (Some(_), Some(_)) => {
            return Err(ParseError::new(
                "Only one object (one YAML document) can be saved",
            ));
        }
    };
    let v = to_json(doc).map_err(ParseError::new)?;
    if !v.is_object() {
        return Err(ParseError::new(
            "The YAML must be an object (a mapping at the top)",
        ));
    }
    Ok(v)
}

pub(crate) fn to_json(y: Yaml) -> Result<Value, String> {
    Ok(match y {
        Yaml::Null => Value::Null,
        Yaml::Boolean(b) => Value::Bool(b),
        Yaml::Integer(i) => Value::from(i),
        Yaml::String(s) => Value::String(s),
        Yaml::Real(s) => number(&s)?,
        Yaml::Array(items) => {
            Value::Array(items.into_iter().map(to_json).collect::<Result<_, _>>()?)
        }
        Yaml::Hash(map) => {
            let mut out = Map::new();
            for (k, v) in map {
                let k = match k {
                    Yaml::String(s) | Yaml::Real(s) => s,
                    Yaml::Integer(i) => i.to_string(),
                    Yaml::Boolean(b) => b.to_string(),
                    Yaml::Null => "null".into(),
                    _ => return Err("A key must be a plain value, not a list or mapping".into()),
                };
                out.insert(k, to_json(v)?);
            }
            Value::Object(out)
        }
        Yaml::Alias(_) => return Err("YAML aliases (*name) are not supported".into()),
        Yaml::BadValue => return Err("The YAML holds a value that cannot be read".into()),
    })
}

/// A number the YAML reader left as text: an integer too large for i64,
/// or a float. Integers stay integers (never rounded through a float), and
/// an exponent without a decimal point that comes out whole is one too
/// (`1e3` is 1000, as an int32 field wants it).
fn number(s: &str) -> Result<Value, String> {
    let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
    if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
        return s
            .trim_start_matches('+')
            .parse::<u64>()
            .map(Value::from)
            .map_err(|_| format!("{s} is too large a number"));
    }
    let f = s
        .parse::<f64>()
        .ok()
        .filter(|f| f.is_finite())
        .ok_or_else(|| format!("{s} is not a number JSON can hold"))?;
    if !s.contains('.') && f.fract() == 0.0 && f.abs() < 9.0e15 {
        return Ok(Value::from(f as i64));
    }
    Number::from_f64(f)
        .map(Value::Number)
        .ok_or_else(|| format!("{s} is not a number JSON can hold"))
}

/// Refusal of an edit whose object was deleted and created again.
pub const RECREATED: &str =
    "The object was deleted and created again since you started editing; nothing was saved";

/// The newer copy of the object to continue an edit against (after a change
/// made meanwhile): refused when it is another object by the same name, or
/// one that cannot be edited (see [`start`]).
pub fn rebase(base: &Value, newer: Value) -> Result<Value, String> {
    let uid = |v: &Value| v.pointer("/metadata/uid").cloned();
    if uid(base) != uid(&newer) {
        return Err(RECREATED.into());
    }
    start(&newer)?;
    Ok(newer)
}

/// A checked edit, ready to send.
#[derive(Clone, Debug)]
pub struct Prepared {
    /// The whole object to send.
    pub body: Value,
    /// What changed, between the editable texts.
    pub diff: TextDiff,
}

/// Checks the typed `text` against `base`, the object the edit started
/// from, and builds what is sent. Refused when it is not YAML, names
/// another object, or changes nothing.
pub fn prepare(key: &ObjectKey, base: &Value, text: &str) -> Result<Prepared, ParseError> {
    let edited = parse(text)?;
    let str_at = |v: &Value, p: &str| v.pointer(p).and_then(Value::as_str).map(str::to_string);
    for (path, what) in [("/apiVersion", "apiVersion"), ("/kind", "kind")] {
        if str_at(&edited, path) != str_at(base, path) {
            return Err(ParseError::new(format!(
                "The {what} cannot change (it is {})",
                str_at(base, path).unwrap_or_default()
            )));
        }
    }
    if str_at(&edited, "/metadata/name").as_deref() != Some(&*key.name) {
        return Err(ParseError::new(format!(
            "The name cannot change (it is {})",
            key.name
        )));
    }
    let namespace = str_at(&edited, "/metadata/namespace");
    if namespace.as_deref() != key.namespace.as_deref() {
        return Err(ParseError::new(match key.namespace.as_deref() {
            Some(ns) => format!("The namespace cannot change (it is {ns})"),
            None => "This object has no namespace".into(),
        }));
    }
    let diff = TextDiff::of(&editable(base), &editable(&edited));
    if diff.changes() == 0 {
        return Err(ParseError::new("Nothing changed"));
    }
    let mut body = edited;
    restore_server_fields(&mut body, base);
    Ok(Prepared { body, diff })
}

/// Puts what the server owns back from `base` (whatever the text said
/// about it): the resource version and uid are what guard the update.
fn restore_server_fields(body: &mut Value, base: &Value) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    match base.get("status") {
        Some(status) => obj.insert("status".into(), status.clone()),
        None => obj.remove("status"),
    };
    let meta = obj
        .entry("metadata")
        .or_insert_with(|| Value::Object(Map::new()));
    let Some(meta) = meta.as_object_mut() else {
        return;
    };
    for k in SERVER_METADATA {
        // managedFields left out keeps the server's.
        match base.pointer(&format!("/metadata/{k}")) {
            Some(v) if k != "managedFields" => meta.insert(k.into(), v.clone()),
            _ => meta.remove(k),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ClusterId;
    use serde_json::json;

    fn deployment() -> Value {
        json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {
                "name": "web",
                "namespace": "shop",
                "uid": "u-1",
                "resourceVersion": "41",
                "generation": 3,
                "creationTimestamp": "2026-01-01T00:00:00Z",
                "labels": {"app": "web"},
                "managedFields": [{"manager": "kubectl"}],
            },
            "spec": {"replicas": 2, "template": {"spec": {"containers": [
                {"name": "web", "image": "nginx:1.27", "args": ["--port", "8080"]}
            ]}}},
            "status": {"readyReplicas": 2},
        })
    }

    fn key() -> ObjectKey {
        ObjectKey::new(ClusterId::new("dev"), Kind::Deployment, Some("shop"), "web")
    }

    #[test]
    fn the_editor_shows_no_server_fields() {
        let text = start(&deployment()).unwrap();
        for hidden in [
            "status",
            "uid",
            "resourceVersion",
            "managedFields",
            "generation",
        ] {
            assert!(!text.contains(hidden), "{hidden} shown:\n{text}");
        }
        assert!(text.contains("replicas: 2"));
    }

    #[test]
    fn an_edit_sends_the_object_with_the_server_fields_back() {
        let base = deployment();
        let text = start(&base).unwrap().replace("replicas: 2", "replicas: 5");
        let p = prepare(&key(), &base, &text).unwrap();
        assert_eq!(p.body["spec"]["replicas"], 5);
        assert_eq!(p.body["metadata"]["resourceVersion"], "41");
        assert_eq!(p.body["metadata"]["uid"], "u-1");
        assert_eq!(p.body["status"], json!({"readyReplicas": 2}));
        assert!(p.body["metadata"].get("managedFields").is_none());
        assert_eq!(p.diff.changes(), 1);
        // The server's fields win over what was typed for them.
        let typed = format!("{text}status:\n  readyReplicas: 0\n");
        let typed = typed.replacen("metadata:\n", "metadata:\n  resourceVersion: \"1\"\n", 1);
        let p = prepare(&key(), &base, &typed).unwrap();
        assert_eq!(p.body["metadata"]["resourceVersion"], "41");
        assert_eq!(p.body["status"], json!({"readyReplicas": 2}));
    }

    #[test]
    fn an_edit_cannot_move_or_rename_the_object() {
        let base = deployment();
        let text = start(&base).unwrap();
        let err = |t: String| prepare(&key(), &base, &t).unwrap_err().message;
        assert_eq!(err(text.clone()), "Nothing changed");
        assert!(err(text.replace("name: web\n", "name: api\n")).starts_with("The name"));
        assert!(err(text.replace("namespace: shop", "namespace: x")).starts_with("The namespace"));
        assert!(err(text.replace("kind: Deployment", "kind: StatefulSet")).starts_with("The kind"));
        assert!(err(text.replace("apps/v1", "apps/v2")).starts_with("The apiVersion"));
        assert!(err("a: [".into()).starts_with("Not valid YAML"));
        assert!(err("- a\n".into()).starts_with("The YAML must be an object"));
        assert!(err(format!("{text}---\n{text}")).starts_with("Only one object"));
        assert_eq!(err(String::new()), "The YAML is empty");
        let cluster_wide = ObjectKey::new(ClusterId::new("dev"), Kind::Node, None, "web");
        let node = json!({"apiVersion": "v1", "kind": "Node", "metadata": {"name": "web"}});
        let t = "apiVersion: v1\nkind: Node\nmetadata:\n  name: web\n  namespace: shop\n";
        assert_eq!(
            prepare(&cluster_wide, &node, t).unwrap_err().message,
            "This object has no namespace"
        );
    }

    #[test]
    fn syntax_errors_report_line_and_column() {
        let err =
            parse("apiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: [unclosed\n").unwrap_err();
        assert!(err.message.starts_with("Not valid YAML"));
        let loc = err.location.expect("syntax error carries location");
        assert!(loc.line >= 4, "expected line >= 4, got {loc:?}");
        assert!(loc.column >= 1, "expected 1-based column, got {loc:?}");
        assert_eq!(loc.row(), loc.line - 1);

        // Indentation error on an exact line reports that line.
        let indent_err = parse("apiVersion: v1\nkind: ConfigMap\n  bad: indent\n").unwrap_err();
        let loc = indent_err.location.expect("indent error carries location");
        assert_eq!(loc.line, 3);
        assert_eq!(loc.row(), 2);

        // Non-syntax validation errors have no syntax location.
        assert_eq!(parse("").unwrap_err().location, None);
        assert_eq!(parse("- item\n").unwrap_err().location, None);

        // check_syntax succeeds on valid multi-doc YAML and reports locations on invalid YAML.
        assert!(check_syntax("a: 1\n---\nb: 2\n").is_ok());
        assert_eq!(
            check_syntax("a: 1\n  b: 2\n")
                .unwrap_err()
                .location
                .map(|l| l.line),
            Some(2)
        );
    }

    #[test]
    fn typed_yaml_reads_as_kubernetes_expects() {
        let v = parse(
            "a: yes\nb: 0o17\nc: 1.5\nd: ~\ne: 'on'\nf: [1, two]\ng: {h: 1}\n80: port\nn: -3\n",
        )
        .unwrap();
        // YAML 1.2: yes and on are words, not booleans.
        assert_eq!(v["a"], "yes");
        assert_eq!(v["b"], 15);
        assert_eq!(v["c"], 1.5);
        assert_eq!(v["d"], Value::Null);
        assert_eq!(v["e"], "on");
        assert_eq!(v["f"], json!([1, "two"]));
        assert_eq!(v["g"], json!({"h": 1}));
        assert_eq!(v["80"], "port");
        assert_eq!(v["n"], -3);
        assert!(parse("a: .nan\n").is_err());
    }

    #[test]
    fn numbers_keep_their_value() {
        let v = parse(
            "big: 18446744073709551615\nneg: -9223372036854775808\nexp: 1e3\nf: 1.0\nh: 0.5e1\n",
        )
        .unwrap();
        assert_eq!(v["big"], json!(u64::MAX));
        assert_eq!(v["neg"], json!(i64::MIN));
        assert!(v["exp"].is_i64() && v["exp"] == 1000);
        assert!(v["f"].is_f64() && v["f"] == 1.0);
        assert!(v["h"].is_f64() && v["h"] == 5.0);
        assert!(
            parse("x: 99999999999999999999\n")
                .unwrap_err()
                .message
                .contains("too large")
        );
        assert!(parse("x: .inf\n").is_err());
    }

    #[test]
    fn an_edit_continues_only_on_the_same_object() {
        let base = deployment();
        let mut newer = base.clone();
        newer["metadata"]["resourceVersion"] = json!("42");
        newer["spec"]["replicas"] = json!(3);
        assert_eq!(rebase(&base, newer.clone()).unwrap(), newer);
        // Deleted and created again: another uid.
        let mut other = newer.clone();
        other["metadata"]["uid"] = json!("u-2");
        assert_eq!(rebase(&base, other).unwrap_err(), RECREATED);
    }

    #[test]
    fn secrets_and_helm_releases_are_not_edited() {
        assert!(not_editable(Kind::Secret).is_some());
        assert!(not_editable(Kind::HelmChartRelease).is_some());
        assert!(not_editable(Kind::ConfigMap).is_none());
    }

    /// Every text the editor starts from reads back as the object: tricky
    /// strings, and many generated ones.
    #[test]
    fn the_shown_yaml_reads_back_the_same() {
        let tricky = [
            "",
            " ",
            "a ",
            " a",
            "true",
            "True",
            "no",
            "null",
            "~",
            "1",
            "1.5",
            "-1",
            "+1",
            ".inf",
            "-.Inf",
            ".NaN",
            "0x1F",
            "0o17",
            "0b101",
            "1_000",
            "1e3",
            "a: b",
            "a:",
            "#x",
            "a #b",
            "- x",
            "? x",
            ": x",
            "*x",
            "&x",
            "!x",
            "%x",
            "@x",
            "`x",
            "'x'",
            "\"x\"",
            "{x}",
            "[x]",
            "a\nb",
            "a\nb\n",
            "a\nb\n\n",
            "a\n\nb",
            " a\nb",
            "a \nb",
            "a\n \nb",
            "a\r\nb",
            "tab\there",
            "\u{85}",
            "a\u{2028}b",
            "\u{feff}x",
            "del\u{7f}",
            "é ü 中",
            "---",
            "...",
            "a\n",
            "\n",
            "\n\na",
            "x\t\ny",
        ];
        let mut strings: Vec<String> = tricky.iter().map(|s| s.to_string()).collect();
        // A small generator over the characters that matter to YAML.
        let alphabet: Vec<char> = "ab1 :#-\n\t'\"\\{}[],&*!|>%@`.~?\r\u{85}".chars().collect();
        let mut seed: u64 = 0x2545_f491_4f6c_dd1d;
        for _ in 0..4000 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let len = (seed % 11) as usize;
            let s: String = (0..len)
                .map(|i| alphabet[((seed >> (i * 5)) as usize) % alphabet.len()])
                .collect();
            strings.push(s);
        }
        let mut failed = Vec::new();
        for s in &strings {
            let obj = json!({
                "apiVersion": "v1",
                "kind": "ConfigMap",
                "metadata": {"name": "x", "annotations": {s.clone(): s}},
                "data": {"k": s, "list": [s, {"in": s}], "nested": [[s]]},
            });
            if start(&obj).is_err() {
                failed.push(s.clone());
            }
        }
        failed.dedup();
        assert!(failed.is_empty(), "do not read back: {failed:?}");
    }
}
