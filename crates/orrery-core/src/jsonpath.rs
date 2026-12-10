//! The JSONPath subset used by CRD `additionalPrinterColumns`.
//!
//! Supports `.field`, `['field']`, `[n]` (including negative indexes like
//! `[-1]`), `[*]` and filters of the form `[?(@.a.b=="value")]` (also `!=`,
//! single quotes, unquoted numbers/booleans, and nested bracket paths inside
//! filters such as `@.metadata.labels['app.kubernetes.io/name']`), which
//! covers the columns real CRDs declare
//! (`.status.conditions[?(@.type=="Ready")].status`).

use serde_json::Value;

/// Maximum nesting depth for recursive filter expressions.
const MAX_DEPTH: usize = 16;

#[derive(Debug, PartialEq)]
enum Step {
    Field(String),
    Index(isize),
    All,
    Filter {
        path: Vec<Step>,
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
    parse_steps(p, 0)
}

fn parse_steps(p: &str, depth: usize) -> Option<Vec<Step>> {
    if depth > MAX_DEPTH {
        return None;
    }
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
                steps.push(parse_bracket(inner, depth)?);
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

/// Tracks whether a byte scanner is currently inside a single- or double-quoted
/// string (honouring backslash escapes).
#[derive(Default)]
struct QuoteState {
    quote: Option<u8>,
    escape: bool,
}

impl QuoteState {
    fn in_quote(&mut self, ch: u8) -> bool {
        if self.escape {
            self.escape = false;
            return true;
        }
        match (self.quote, ch) {
            (Some(_), b'\\') => {
                self.escape = true;
                true
            }
            (Some(q), c) if c == q => {
                self.quote = None;
                true
            }
            (Some(_), _) => true,
            (None, b'"' | b'\'') => {
                self.quote = Some(ch);
                true
            }
            (None, _) => false,
        }
    }
}

/// Index of the `]` closing the bracket at `open`, tracking nested `[...]`
/// and skipping quoted strings (including backslash-escaped quotes).
fn find_close(p: &str, open: usize) -> Option<usize> {
    let mut qs = QuoteState::default();
    let mut depth: usize = 1;
    for (j, ch) in p.bytes().enumerate().skip(open + 1) {
        if qs.in_quote(ch) {
            continue;
        }
        match ch {
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(j);
                }
            }
            _ => {}
        }
    }
    None
}

/// Position of the first top-level `==` or `!=` outside quoted strings and
/// nested brackets/parentheses, and whether it is `!=`.
fn find_operator(f: &str) -> Option<(usize, bool)> {
    let b = f.as_bytes();
    let mut qs = QuoteState::default();
    let mut brackets: usize = 0;
    let mut parens: usize = 0;
    for (j, &ch) in b.iter().enumerate() {
        if qs.in_quote(ch) {
            continue;
        }
        match ch {
            b'[' => brackets += 1,
            b']' => brackets = brackets.saturating_sub(1),
            b'(' => parens += 1,
            b')' => parens = parens.saturating_sub(1),
            b'=' | b'!' if brackets == 0 && parens == 0 && b.get(j + 1) == Some(&b'=') => {
                return Some((j, ch == b'!'));
            }
            _ => {}
        }
    }
    None
}

fn unquote(s: &str) -> String {
    let s = s.trim();
    let b = s.as_bytes();
    if b.len() >= 2
        && ((b[0] == b'"' && b[b.len() - 1] == b'"') || (b[0] == b'\'' && b[b.len() - 1] == b'\''))
    {
        let inner = &s[1..s.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\'
                && let Some(next) = chars.next()
            {
                out.push(next);
            } else {
                out.push(c);
            }
        }
        out
    } else {
        s.to_string()
    }
}

fn parse_bracket(inner: &str, depth: usize) -> Option<Step> {
    if inner.is_empty() {
        return None;
    }
    if inner == "*" {
        return Some(Step::All);
    }
    if let Ok(n) = inner.parse::<isize>() {
        return Some(Step::Index(n));
    }
    if let Some(f) = inner
        .strip_prefix('?')
        .map(str::trim)
        .and_then(|f| f.strip_prefix('('))
        .and_then(|f| f.strip_suffix(')'))
    {
        let (at, negate) = find_operator(f)?;
        let (lhs, rhs) = (&f[..at], &f[at + 2..]);
        let lhs = lhs.trim().strip_prefix('@')?;
        if !lhs.is_empty() && !lhs.starts_with(['.', '[']) {
            return None;
        }
        let path = parse_steps(lhs, depth + 1)?;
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

fn eval<'a>(root: &'a Value, steps: &[Step]) -> Vec<&'a Value> {
    let mut cur: Vec<&Value> = vec![root];
    for step in steps {
        let mut next = Vec::new();
        for v in cur {
            match step {
                Step::Field(f) => next.extend(v.get(f)),
                Step::Index(n) => {
                    if let Value::Array(a) = v {
                        let idx = if *n >= 0 {
                            usize::try_from(*n).ok()
                        } else {
                            a.len().checked_sub(n.unsigned_abs())
                        };
                        if let Some(item) = idx.and_then(|i| a.get(i)) {
                            next.push(item);
                        }
                    }
                }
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
                            let eq = eval(item, path)
                                .into_iter()
                                .filter_map(scalar)
                                .any(|s| s == *value);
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

/// Evaluates `path` and returns the matched values.
pub fn select<'a>(root: &'a Value, path: &str) -> Vec<&'a Value> {
    let Some(steps) = parse(path) else {
        return Vec::new();
    };
    eval(root, &steps)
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

    #[test]
    fn negative_indexes() {
        let o = json!({
            "history": ["v1", "v2", "v3"],
            "empty": [],
            "map": {"-1": "literal-key"}
        });
        assert_eq!(text(&o, ".history[-1]").as_deref(), Some("v3"));
        assert_eq!(text(&o, ".history[-2]").as_deref(), Some("v2"));
        assert_eq!(text(&o, ".history[-3]").as_deref(), Some("v1"));
        assert_eq!(text(&o, ".history[-4]"), None);
        assert_eq!(text(&o, ".empty[-1]"), None);
        // Quoted `-1` stays a field lookup on objects.
        assert_eq!(text(&o, ".map['-1']").as_deref(), Some("literal-key"));
    }

    #[test]
    fn nested_brackets_inside_filters() {
        let o = json!({
            "items": [
                {
                    "name": "web",
                    "labels": {"app.kubernetes.io/name": "web", "a'b": "yes"},
                    "ports": [{"port": 80}, {"port": 443}],
                    "tags": ["dev", "prod"],
                    "checks": [{"kind": "http", "state": "ok"}]
                },
                {
                    "name": "api",
                    "labels": {"app.kubernetes.io/name": "api"},
                    "ports": [{"port": 8080}],
                    "tags": ["dev"],
                    "checks": [{"kind": "http", "state": "fail"}]
                }
            ],
            "scalars": ["alpha", "beta"]
        });
        assert_eq!(
            text(&o, r#".items[?(@['name']=="web")].ports[-1].port"#).as_deref(),
            Some("443")
        );
        assert_eq!(
            text(
                &o,
                r#".items[?(@.labels['app.kubernetes.io/name']=="web")].name"#
            )
            .as_deref(),
            Some("web")
        );
        assert_eq!(
            text(&o, ".items[?(@.ports[0].port==8080)].name").as_deref(),
            Some("api")
        );
        assert_eq!(
            text(&o, r#".items[?(@.tags[-1]=="prod")].name"#).as_deref(),
            Some("web")
        );
        // Nested filter inside a filter: outer `==` must not be confused with inner `==`.
        assert_eq!(
            text(
                &o,
                r#".items[?(@.checks[?(@.kind=="http")].state=="ok")].name"#
            )
            .as_deref(),
            Some("web")
        );
        // Escaped quote inside a bracketed key.
        assert_eq!(
            text(&o, r#".items[?(@.labels['a\'b']=="yes")].name"#).as_deref(),
            Some("web")
        );
        // Bare `@` matches scalar array elements directly.
        assert_eq!(
            text(&o, r#".scalars[?(@=="beta")]"#).as_deref(),
            Some("beta")
        );
        // Invalid/unbalanced paths return None cleanly.
        assert_eq!(text(&o, ".items[]"), None);
        assert_eq!(text(&o, ".items[?(@foo==\"web\")]"), None);
        assert_eq!(text(&o, ".items[?(@.labels['unclosed==\"web\")]"), None);
        let deep = format!(
            "{}{}",
            "[?(@".repeat(MAX_DEPTH + 2),
            "==1)]".repeat(MAX_DEPTH + 2)
        );
        assert_eq!(text(&o, &deep), None);
    }
}
