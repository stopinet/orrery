//! The JSONPath subset used by CRD `additionalPrinterColumns`.
//!
//! Supports `.field`, `['field']`, `[n]`, `[*]` and filters of the form
//! `[?(@.a.b=="value")]` (also `!=`, single quotes and unquoted numbers/booleans),
//! which covers the columns real CRDs declare (`.status.conditions[?(@.type=="Ready")].status`).

use serde_json::Value;

#[derive(Debug, PartialEq)]
enum Step {
    Field(String),
    Index(usize),
    All,
    Filter {
        path: Vec<String>,
        value: String,
        negate: bool,
    },
}

fn parse(path: &str) -> Option<Vec<Step>> {
    let p = path.trim();
    let p = p
        .strip_prefix('{')
        .and_then(|p| p.strip_suffix('}'))
        .unwrap_or(p);
    let p = p.strip_prefix('$').unwrap_or(p);
    let b = p.as_bytes();
    let mut i = 0;
    let mut steps = Vec::new();
    while i < b.len() {
        match b[i] {
            b'.' => {
                i += 1;
                let start = i;
                while i < b.len() && b[i] != b'.' && b[i] != b'[' {
                    i += 1;
                }
                if i > start {
                    steps.push(Step::Field(p[start..i].to_string()));
                }
            }
            b'[' => {
                let end = find_close(p, i)?;
                let inner = p[i + 1..end].trim();
                steps.push(parse_bracket(inner)?);
                i = end + 1;
            }
            _ => {
                // A path without a leading dot (`spec.replicas`).
                let start = i;
                while i < b.len() && b[i] != b'.' && b[i] != b'[' {
                    i += 1;
                }
                steps.push(Step::Field(p[start..i].to_string()));
            }
        }
    }
    Some(steps)
}

/// Index of the `]` closing the bracket at `open`, skipping quoted strings.
fn find_close(p: &str, open: usize) -> Option<usize> {
    let mut quote: Option<u8> = None;
    for (j, ch) in p.bytes().enumerate().skip(open + 1) {
        match (quote, ch) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, b'"' | b'\'') => quote = Some(ch),
            (None, b']') => return Some(j),
            _ => {}
        }
    }
    None
}

/// Position of the first `==` or `!=` outside quoted strings, and whether it is `!=`.
fn find_operator(f: &str) -> Option<(usize, bool)> {
    let b = f.as_bytes();
    let mut quote: Option<u8> = None;
    for j in 0..b.len() {
        match (quote, b[j]) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, c @ (b'"' | b'\'')) => quote = Some(c),
            (None, c @ (b'=' | b'!')) if b.get(j + 1) == Some(&b'=') => {
                return Some((j, c == b'!'));
            }
            _ => {}
        }
    }
    None
}

fn unquote(s: &str) -> String {
    let s = s.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        s[1..s.len() - 1].to_string()
    } else {
        s.to_string()
    }
}

fn parse_bracket(inner: &str) -> Option<Step> {
    if inner == "*" {
        return Some(Step::All);
    }
    if let Ok(n) = inner.parse::<usize>() {
        return Some(Step::Index(n));
    }
    if let Some(f) = inner.strip_prefix("?(").and_then(|f| f.strip_suffix(')')) {
        let (at, negate) = find_operator(f)?;
        let (lhs, rhs) = (&f[..at], &f[at + 2..]);
        let lhs = lhs.trim().strip_prefix('@')?;
        let path = lhs
            .split('.')
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        return Some(Step::Filter {
            path,
            value: unquote(rhs),
            negate,
        });
    }
    Some(Step::Field(unquote(inner)))
}

fn scalar(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Null => None,
        other => Some(other.to_string()),
    }
}

/// Evaluates `path` and returns the matched values.
pub fn select<'a>(root: &'a Value, path: &str) -> Vec<&'a Value> {
    let Some(steps) = parse(path) else {
        return Vec::new();
    };
    let mut cur: Vec<&Value> = vec![root];
    for step in &steps {
        let mut next = Vec::new();
        for v in cur {
            match step {
                Step::Field(f) => next.extend(v.get(f)),
                Step::Index(n) => next.extend(v.get(*n)),
                Step::All => match v {
                    Value::Array(a) => next.extend(a.iter()),
                    Value::Object(o) => next.extend(o.values()),
                    _ => {}
                },
                Step::Filter {
                    path,
                    value,
                    negate,
                } => {
                    if let Value::Array(a) = v {
                        for item in a {
                            let mut x = Some(item);
                            for p in path {
                                x = x.and_then(|x| x.get(p));
                            }
                            let eq = x.and_then(scalar).is_some_and(|s| s == *value);
                            if eq != *negate {
                                next.push(item);
                            }
                        }
                    }
                }
            }
        }
        cur = next;
    }
    cur
}

/// Evaluates `path` to text the way kubectl prints it: matches joined by commas.
pub fn text(root: &Value, path: &str) -> Option<String> {
    let parts: Vec<String> = select(root, path).into_iter().filter_map(scalar).collect();
    (!parts.is_empty()).then(|| parts.join(","))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn obj() -> Value {
        json!({
            "spec": {"replicas": 3, "dnsNames": ["a.example.com", "b.example.com"], "x.y": "dotted"},
            "status": {"conditions": [
                {"type": "Issuing", "status": "False"},
                {"type": "Ready", "status": "True", "reason": "Ready"}
            ]}
        })
    }

    #[test]
    fn fields_indexes_and_wildcards() {
        let o = obj();
        assert_eq!(text(&o, ".spec.replicas").as_deref(), Some("3"));
        assert_eq!(text(&o, "spec.replicas").as_deref(), Some("3"));
        assert_eq!(
            text(&o, "$.spec.dnsNames[1]").as_deref(),
            Some("b.example.com")
        );
        assert_eq!(
            text(&o, ".spec.dnsNames[*]").as_deref(),
            Some("a.example.com,b.example.com")
        );
        assert_eq!(text(&o, ".spec['x.y']").as_deref(), Some("dotted"));
        assert_eq!(text(&o, ".spec.missing"), None);
    }

    #[test]
    fn condition_filters() {
        let o = obj();
        assert_eq!(
            text(&o, r#".status.conditions[?(@.type=="Ready")].status"#).as_deref(),
            Some("True")
        );
        assert_eq!(
            text(&o, ".status.conditions[?(@.type=='Issuing')].status").as_deref(),
            Some("False")
        );
        assert_eq!(
            text(&o, r#".status.conditions[?(@.type!="Ready")].type"#).as_deref(),
            Some("Issuing")
        );
        assert_eq!(text(&o, "{.spec.replicas}").as_deref(), Some("3"));
    }

    #[test]
    fn operators_inside_quotes() {
        let o = json!({"items": [
            {"message": "a!=b", "n": 1},
            {"message": "x==y", "n": 2},
            {"message": "other", "n": 3}
        ]});
        assert_eq!(
            text(&o, r#".items[?(@.message=="a!=b")].n"#).as_deref(),
            Some("1")
        );
        assert_eq!(
            text(&o, r#".items[?(@.message=='x==y')].n"#).as_deref(),
            Some("2")
        );
        assert_eq!(
            text(&o, r#".items[?(@.message!="a!=b")].n"#).as_deref(),
            Some("2,3")
        );
    }
}
