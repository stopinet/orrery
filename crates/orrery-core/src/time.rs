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

/// An RFC 3339 timestamp as Kubernetes writes them (`2026-03-01T12:30:00Z`,
/// optionally with fractional seconds or an offset) to unix seconds.
pub fn parse_rfc3339(t: &str) -> Option<i64> {
    parse_rfc3339_nanos(t).map(|(secs, _)| secs)
}

/// Like [`parse_rfc3339`], also returning the sub-second nanoseconds (`0..1e9`).
pub(crate) fn parse_rfc3339_nanos(t: &str) -> Option<(i64, u32)> {
    // Bytes throughout: slicing the `str` could split a multi-byte character.
    let b = t.as_bytes();
    let num = |r: std::ops::Range<usize>| -> Option<i64> {
        let digits = b.get(r)?;
        digits.iter().try_fold(0i64, |n, c| {
            c.is_ascii_digit().then(|| n * 10 + i64::from(c - b'0'))
        })
    };
    let at = |i: usize| b.get(i).copied();
    if at(4) != Some(b'-')
        || at(7) != Some(b'-')
        || !matches!(at(10), Some(b'T' | b't' | b' '))
        || at(13) != Some(b':')
        || at(16) != Some(b':')
    {
        return None;
    }
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, sec) = (num(11..13)?, num(14..16)?, num(17..19)?);
    // A leap second (`:60`) is accepted and counts as the next second.
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h >= 24 || mi >= 60 || sec > 60 {
        return None;
    }
    let mut rest = &b[19..];
    let mut nanos: u32 = 0;
    if let Some(frac) = rest.strip_prefix(b".") {
        let digits = frac.iter().take_while(|c| c.is_ascii_digit()).count();
        if digits == 0 {
            return None;
        }
        let mut scale = 100_000_000u32;
        for &c in &frac[..digits.min(9)] {
            nanos += u32::from(c - b'0') * scale;
            scale /= 10;
        }
        rest = &frac[digits..];
    }
    let offset = match rest {
        b"Z" | b"z" => 0,
        [sign @ (b'+' | b'-'), _, _, b':', _, _] => {
            let digits = |r: std::ops::Range<usize>| -> Option<i64> {
                rest[r].iter().try_fold(0i64, |n, c| {
                    c.is_ascii_digit().then(|| n * 10 + i64::from(c - b'0'))
                })
            };
            let (oh, om) = (digits(1..3)?, digits(4..6)?);
            if oh >= 24 || om >= 60 {
                return None;
            }
            let sign = if *sign == b'+' { 1 } else { -1 };
            sign * (oh * 3600 + om * 60)
        }
        _ => return None,
    };
    // Days from the civil date (Howard Hinnant's algorithm).
    let y = if mo <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some((days * 86400 + h * 3600 + mi * 60 + sec - offset, nanos))
}

fn unix_to_utc_parts(unix: i64) -> (i64, i64, i64, i64, i64, i64) {
    let (days, secs) = (unix.div_euclid(86400), unix.rem_euclid(86400));
    // Civil date from days (Howard Hinnant's algorithm).
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d, secs / 3600, secs % 3600 / 60, secs % 60)
}

/// Unix seconds as an RFC 3339 UTC timestamp (`2026-03-01T12:30:00Z`).
pub fn format_rfc3339(unix: i64) -> String {
    let (y, m, d, h, mi, s) = unix_to_utc_parts(unix);
    format!("{y:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

/// Unix seconds and nanoseconds as a fixed-width RFC 3339 UTC timestamp
/// (`2026-03-01T12:30:00.000000000Z`).
pub(crate) fn format_rfc3339_nanos(unix: i64, nanos: u32) -> String {
    let (y, m, d, h, mi, s) = unix_to_utc_parts(unix);
    format!("{y:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{nanos:09}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unix_seconds_format_as_rfc3339_and_parse_back() {
        assert_eq!(format_rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_rfc3339(1709209805), "2024-02-29T12:30:05Z");
        assert_eq!(format_rfc3339(951782400), "2000-02-29T00:00:00Z");
        assert_eq!(format_rfc3339(-1), "1969-12-31T23:59:59Z");
        for t in (-86400 * 400..86400 * 365 * 200).step_by(86400 * 7 + 3601) {
            assert_eq!(parse_rfc3339(&format_rfc3339(t)), Some(t), "{t}");
        }
    }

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

    #[test]
    fn kubernetes_timestamps_parse_to_unix_seconds() {
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339("2024-02-29T12:30:05Z"), Some(1709209805));
        assert_eq!(
            parse_rfc3339("2024-02-29T12:30:05.123456Z"),
            Some(1709209805)
        );
        assert_eq!(parse_rfc3339("2024-02-29T14:30:05+02:00"), Some(1709209805));
        assert_eq!(parse_rfc3339("2024-02-29"), None);
        assert_eq!(parse_rfc3339("2024-13-01T00:00:00Z"), None);
        assert_eq!(parse_rfc3339("not a timestamp at all"), None);
    }

    #[test]
    fn malformed_timestamps_are_rejected_without_panicking() {
        // Multi-byte characters where digits or separators belong.
        assert_eq!(parse_rfc3339("2024-01-01T00:00:00+0é00"), None);
        assert_eq!(parse_rfc3339("2024-01-01T00:00:00+é:00"), None);
        assert_eq!(parse_rfc3339("2024-01-01T00:00:00éZ"), None);
        assert_eq!(parse_rfc3339("2024-01-01T0é:00:00Z"), None);
        assert_eq!(parse_rfc3339("éééééééééééééééééééé"), None);
        assert_eq!(parse_rfc3339("2024-01-01T00:00:00.12é"), None);
        // Out of range clock fields and offsets.
        assert_eq!(parse_rfc3339("2024-01-01T99:00:00Z"), None);
        assert_eq!(parse_rfc3339("2024-01-01T24:00:00Z"), None);
        assert_eq!(parse_rfc3339("2024-01-01T00:75:00Z"), None);
        assert_eq!(parse_rfc3339("2024-01-01T00:00:61Z"), None);
        assert_eq!(parse_rfc3339("2024-01-01T00:00:00+24:00"), None);
        assert_eq!(parse_rfc3339("2024-01-01T00:00:00+01:60"), None);
        // The edges that are valid.
        assert_eq!(parse_rfc3339("1970-01-01T23:59:60Z"), Some(86400));
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00-23:59"), Some(86340));
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00.Z"), None);
    }

    #[test]
    fn rfc3339_nanoseconds_parse_with_padding_and_truncation() {
        assert_eq!(parse_rfc3339_nanos("1970-01-01T00:00:05Z"), Some((5, 0)));
        assert_eq!(
            parse_rfc3339_nanos("1970-01-01T00:00:05.1Z"),
            Some((5, 100_000_000))
        );
        assert_eq!(
            parse_rfc3339_nanos("1970-01-01T00:00:05.15-05:00"),
            Some((5 + 5 * 3600, 150_000_000))
        );
        assert_eq!(
            parse_rfc3339_nanos("1970-01-01T00:00:05.123456789999Z"),
            Some((5, 123_456_789))
        );
    }
}
