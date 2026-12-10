//! Pure formatting helpers for exporting tables (CSV), logs, and filenames.

/// Formats a table as RFC 4180 CSV with LF line endings.
pub fn to_csv(headers: &[&str], rows: &[Vec<String>]) -> String {
    let mut out = String::new();
    write_csv_row(&mut out, headers.iter().copied());
    for row in rows {
        write_csv_row(&mut out, row.iter().map(String::as_str));
    }
    out
}

fn write_csv_row<'a>(out: &mut String, fields: impl IntoIterator<Item = &'a str>) {
    for (i, field) in fields.into_iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        if field.contains([',', '"', '\n', '\r']) {
            out.push('"');
            for ch in field.chars() {
                if ch == '"' {
                    out.push('"');
                }
                out.push(ch);
            }
            out.push('"');
        } else {
            out.push_str(field);
        }
    }
    out.push('\n');
}

/// Formats one log line for plain-text copy/export.
pub fn format_log_line(timestamp: Option<&str>, source: Option<&str>, text: &str) -> String {
    let mut out = String::new();
    if let Some(ts) = timestamp.filter(|s| !s.is_empty()) {
        out.push_str(ts);
        out.push(' ');
    }
    if let Some(src) = source.filter(|s| !s.is_empty()) {
        out.push('[');
        out.push_str(src);
        out.push_str("] ");
    }
    out.push_str(text);
    out
}

/// Replaces path separators and characters disallowed in filenames across
/// Linux, macOS, and Windows with `-`.
pub fn sanitize_filename(name: &str) -> String {
    let clean: String = name
        .chars()
        .map(|ch| match ch {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '-',
            c if c.is_control() => '-',
            c => c,
        })
        .collect();
    let trimmed = clean.trim().trim_matches('.');
    if trimmed.is_empty() {
        "export".to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_escapes_commas_quotes_and_newlines() {
        let csv = to_csv(
            &["Name", "Status", "Message"],
            &[
                vec!["api-1".into(), "Running".into(), "ok".into()],
                vec![
                    "api-2".into(),
                    "Error".into(),
                    "failed, said \"boom\"\nretry".into(),
                ],
            ],
        );
        assert_eq!(
            csv,
            "Name,Status,Message\napi-1,Running,ok\napi-2,Error,\"failed, said \"\"boom\"\"\nretry\"\n"
        );
    }

    #[test]
    fn log_line_formatting_includes_optional_timestamp_and_source() {
        assert_eq!(
            format_log_line(Some("2026-11-26T10:00:00Z"), Some("web-1/app"), "hello"),
            "2026-11-26T10:00:00Z [web-1/app] hello"
        );
        assert_eq!(format_log_line(None, None, "hello"), "hello");
        assert_eq!(
            format_log_line(Some(""), Some("web-1"), "hello"),
            "[web-1] hello"
        );
    }

    #[test]
    fn sanitize_filename_replaces_unsafe_chars() {
        assert_eq!(sanitize_filename("ns/pod:1*a?b"), "ns-pod-1-a-b");
        assert_eq!(sanitize_filename("..."), "export");
        assert_eq!(sanitize_filename("payment-api"), "payment-api");
    }
}
