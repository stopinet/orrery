//! Age formatting.

use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// kubectl-style compact age: `45s`, `41m`, `2h`, `9d`, `2y`.
pub fn format_age(seconds: i64) -> String {
    let s = seconds.max(0);
    if s < 120 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m", s / 60)
    } else if s < 48 * 3600 {
        let h = s / 3600;
        let m = (s % 3600) / 60;
        if h < 10 && m > 0 {
            format!("{h}h{m}m")
        } else {
            format!("{h}h")
        }
    } else if s < 365 * 86400 {
        format!("{}d", s / 86400)
    } else {
        format!("{}y", s / (365 * 86400))
    }
}

/// Age since a unix timestamp, or `–`.
pub fn age_since(ts: Option<i64>, now: i64) -> String {
    match ts {
        Some(t) => format_age(now - t),
        None => "–".into(),
    }
}

/// Long form used in detail views: `2h 04m`.
pub fn format_age_long(seconds: i64) -> String {
    let s = seconds.max(0);
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m {:02}s", s / 60, s % 60)
    } else if s < 86400 {
        format!("{}h {:02}m", s / 3600, (s % 3600) / 60)
    } else {
        format!("{}d {}h", s / 86400, (s % 86400) / 3600)
    }
}

/// "40s ago", "2m ago".
pub fn ago(ts: Option<i64>, now: i64) -> String {
    match ts {
        Some(t) => format!("{} ago", format_age(now - t)),
        None => "–".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ages() {
        assert_eq!(format_age(5), "5s");
        assert_eq!(format_age(41 * 60), "41m");
        assert_eq!(format_age(2 * 3600), "2h");
        assert_eq!(format_age(2 * 3600 + 5 * 60), "2h5m");
        assert_eq!(format_age(9 * 86400), "9d");
        assert_eq!(format_age_long(2 * 3600 + 4 * 60), "2h 04m");
        assert_eq!(age_since(None, 0), "–");
    }
}
