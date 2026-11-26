//! Kubernetes quantity parsing and formatting.

/// Parses a CPU quantity into millicores (`"250m"` -> 250, `"1.5"` -> 1500,
/// `"2500000n"` -> 3 rounded up).
pub fn parse_cpu_milli(s: &str) -> Option<u64> {
    let v = parse_quantity(s)?;
    Some((v * 1000.0).ceil().max(0.0) as u64)
}

/// Parses a memory quantity into bytes (`"128Mi"`, `"1G"`, `"1e3"`).
pub fn parse_mem_bytes(s: &str) -> Option<u64> {
    let v = parse_quantity(s)?;
    Some(v.round().max(0.0) as u64)
}

/// Parses a quantity into its base unit as a float.
pub fn parse_quantity(s: &str) -> Option<f64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let (num, mult) = split_suffix(s)?;
    let n: f64 = num.parse().ok()?;
    Some(n * mult)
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
        assert_eq!(parse_cpu_milli("1"), Some(1000));
        assert_eq!(parse_cpu_milli("1.5"), Some(1500));
        assert_eq!(parse_cpu_milli("2500000n"), Some(3));
        assert_eq!(parse_cpu_milli("100u"), Some(1));
        assert_eq!(parse_cpu_milli(""), None);
        assert_eq!(parse_cpu_milli("abc"), None);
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
