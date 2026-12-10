//! Kubernetes quantity parsing and formatting.

/// Parses a CPU quantity into millicores (`"250m"` -> 250, `"1.5"` -> 1500,
/// `"2500000n"` -> 3 rounded up).
pub fn parse_cpu_milli(s: &str) -> Option<u64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    if let Some(milli) = parse_decimal_milli(s) {
        return Some(milli);
    }
    let v = parse_quantity(s)?;
    let milli = (v * 1000.0).ceil();
    if !milli.is_finite() || milli < 0.0 {
        return None;
    }
    Some(milli as u64)
}

/// Exact decimal parsing to millicores (ceiling), avoiding IEEE-754 drift such
/// as `9.0 * 1e-3 * 1000.0 == 9.000000000000002` rounding up to `10`.
fn parse_decimal_milli(s: &str) -> Option<u64> {
    // Reject binary suffixes here so `parse_quantity` handles them.
    for suf in ["Ki", "Mi", "Gi", "Ti", "Pi", "Ei"] {
        if s.ends_with(suf) {
            return None;
        }
    }
    // Separate optional scientific exponent (`1e3`, `1E-3`) vs decimal suffix
    // (`n`, `u`, `m`, `k`, `M`, `G`, `T`, `P`, `E`). A trailing `E` with no
    // exponent is the exa suffix.
    let (mantissa, suffix_exp, sci_exp) = if let Some((base, exp_str)) = s.split_once(['e', 'E'])
        && !exp_str.is_empty()
    {
        let exp: i32 = exp_str.parse().ok()?;
        (base, 3i32, exp)
    } else {
        const DEC_MILLI: [(&str, i32); 9] = [
            ("n", -6),
            ("u", -3),
            ("m", 0),
            ("k", 6),
            ("M", 9),
            ("G", 12),
            ("T", 15),
            ("P", 18),
            ("E", 21),
        ];
        let mut found = (s, 3i32);
        for (suf, exp) in DEC_MILLI {
            if let Some(n) = s.strip_suffix(suf) {
                found = (n, exp);
                break;
            }
        }
        (found.0, found.1, 0i32)
    };
    let mantissa = mantissa.strip_prefix('+').unwrap_or(mantissa);
    if mantissa.is_empty() || mantissa.starts_with('-') {
        return None;
    }
    let (int_part, frac_part) = match mantissa.split_once('.') {
        Some((i, f)) => (i, f),
        None => (mantissa, ""),
    };
    if (int_part.is_empty() && frac_part.is_empty())
        || !int_part.bytes().all(|b| b.is_ascii_digit())
        || !frac_part.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let mut digits: u128 = 0;
    let mut extra_exp: i32 = 0;
    let mut has_remainder = false;
    for b in int_part.bytes().chain(frac_part.bytes()) {
        let d = (b - b'0') as u128;
        if let Some(next) = digits.checked_mul(10).and_then(|v| v.checked_add(d)) {
            digits = next;
        } else {
            // Saturated u128; track scale and non-zero dropped digits for ceil.
            extra_exp = extra_exp.checked_add(1)?;
            if d != 0 {
                has_remainder = true;
            }
        }
    }
    if digits == 0 && !has_remainder {
        return Some(0);
    }
    let frac_len = i32::try_from(frac_part.len()).ok()?;
    let total_exp = suffix_exp
        .checked_add(sci_exp)?
        .checked_add(extra_exp)?
        .checked_sub(frac_len)?;
    if total_exp >= 0 {
        let pow = u32::try_from(total_exp).ok()?;
        let factor = 10u128.checked_pow(pow)?;
        let val = digits.checked_mul(factor)?;
        if has_remainder {
            return Some(u64::MAX);
        }
        Some(u64::try_from(val).unwrap_or(u64::MAX))
    } else {
        let shift = (-total_exp) as u32;
        if shift > 38 {
            return Some(1);
        }
        let denom = 10u128.pow(shift);
        let q = digits / denom;
        let r = digits % denom;
        let ceil = if r != 0 || has_remainder { q + 1 } else { q };
        Some(u64::try_from(ceil).unwrap_or(u64::MAX))
    }
}

/// Parses a memory quantity into bytes (`"128Mi"`, `"1G"`, `"1e3"`).
pub fn parse_mem_bytes(s: &str) -> Option<u64> {
    let v = parse_quantity(s)?;
    let bytes = v.round();
    if !bytes.is_finite() || bytes < 0.0 {
        return None;
    }
    Some(bytes as u64)
}

/// Parses a non-negative finite quantity into its base unit as a float.
pub fn parse_quantity(s: &str) -> Option<f64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let (num, mult) = split_suffix(s)?;
    let n: f64 = num.parse().ok()?;
    if !n.is_finite() || n < 0.0 {
        return None;
    }
    let v = n * mult;
    if !v.is_finite() || v < 0.0 {
        return None;
    }
    Some(v)
}

fn split_suffix(s: &str) -> Option<(&str, f64)> {
    const BIN: [(&str, f64); 6] = [
        ("Ki", 1024.0),
        ("Mi", 1048576.0),
        ("Gi", 1073741824.0),
        ("Ti", 1099511627776.0),
        ("Pi", 1125899906842624.0),
        ("Ei", 1152921504606846976.0),
    ];
    for (suf, m) in BIN {
        if let Some(n) = s.strip_suffix(suf) {
            return Some((n, m));
        }
    }
    // Decimal exponent forms like 1e3 / 1E-3 are plain f64 syntax.
    if s.contains(['e', 'E']) && s.parse::<f64>().is_ok() {
        return Some((s, 1.0));
    }
    const DEC: [(&str, f64); 9] = [
        ("n", 1e-9),
        ("u", 1e-6),
        ("m", 1e-3),
        ("k", 1e3),
        ("M", 1e6),
        ("G", 1e9),
        ("T", 1e12),
        ("P", 1e15),
        ("E", 1e18),
    ];
    for (suf, m) in DEC {
        if let Some(n) = s.strip_suffix(suf) {
            return Some((n, m));
        }
    }
    Some((s, 1.0))
}

/// `12m`, `250m`, `1.9 cores`.
pub fn format_cpu(milli: u64) -> String {
    if milli >= 1000 {
        let cores = milli as f64 / 1000.0;
        if cores >= 10.0 {
            format!("{cores:.0} cores")
        } else {
            format!("{cores:.1} cores")
        }
    } else {
        format!("{milli}m")
    }
}

/// `210Mi`, `3.8Gi`, `512Ki`.
pub fn format_mem(bytes: u64) -> String {
    const KI: f64 = 1024.0;
    let b = bytes as f64;
    if b >= KI * KI * KI * KI {
        format!("{:.1}Ti", b / (KI * KI * KI * KI))
    } else if b >= KI * KI * KI {
        format!("{:.1}Gi", b / (KI * KI * KI))
    } else if b >= KI * KI {
        format!("{:.0}Mi", b / (KI * KI))
    } else if b >= KI {
        format!("{:.0}Ki", b / KI)
    } else {
        format!("{bytes}B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu() {
        assert_eq!(parse_cpu_milli("250m"), Some(250));
        assert_eq!(parse_cpu_milli("9m"), Some(9));
        assert_eq!(parse_cpu_milli("13m"), Some(13));
        assert_eq!(parse_cpu_milli("0.14"), Some(140));
        assert_eq!(parse_cpu_milli("1000u"), Some(1));
        assert_eq!(parse_cpu_milli("1"), Some(1000));
        assert_eq!(parse_cpu_milli("1.5"), Some(1500));
        assert_eq!(parse_cpu_milli("2500000n"), Some(3));
        assert_eq!(parse_cpu_milli("100u"), Some(1));
        assert_eq!(parse_cpu_milli("0m"), Some(0));
        assert_eq!(parse_cpu_milli("1e-3"), Some(1));
        assert_eq!(parse_cpu_milli(""), None);
        assert_eq!(parse_cpu_milli("abc"), None);
        assert_eq!(parse_cpu_milli("inf"), None);
        assert_eq!(parse_cpu_milli("NaN"), None);
        assert_eq!(parse_cpu_milli("-500m"), None);
        assert_eq!(parse_mem_bytes("inf"), None);
        assert_eq!(parse_mem_bytes("NaN"), None);
        assert_eq!(parse_mem_bytes("-10Mi"), None);
    }

    #[test]
    fn memory() {
        assert_eq!(parse_mem_bytes("128Mi"), Some(128 * 1024 * 1024));
        assert_eq!(parse_mem_bytes("1Gi"), Some(1 << 30));
        assert_eq!(parse_mem_bytes("1G"), Some(1_000_000_000));
        assert_eq!(parse_mem_bytes("1e3"), Some(1000));
        assert_eq!(parse_mem_bytes("12345"), Some(12345));
        assert_eq!(parse_mem_bytes("100Ki"), Some(102400));
        assert_eq!(parse_mem_bytes("1k"), Some(1000));
    }

    #[test]
    fn formatting() {
        assert_eq!(format_cpu(12), "12m");
        assert_eq!(format_cpu(1900), "1.9 cores");
        assert_eq!(format_mem(210 * 1024 * 1024), "210Mi");
        assert_eq!(format_mem(3891 * 1024 * 1024), "3.8Gi");
        assert_eq!(format_mem(512), "512B");
    }
}
