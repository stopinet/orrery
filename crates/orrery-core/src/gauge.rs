//! CPU / memory usage bars: geometry and colour rules.

/// Colour level of a usage bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GaugeLevel {
    /// Info blue.
    Normal,
    /// Usage above the request, or at least 80% of the limit.
    Warning,
    /// At least 90% of the limit.
    Danger,
}

/// A resolved gauge: positions are fractions of the bar width (0..=1).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Gauge {
    pub usage: u64,
    pub request: Option<u64>,
    pub limit: Option<u64>,
    pub fill: f32,
    pub request_pos: Option<f32>,
    pub limit_pos: Option<f32>,
    pub level: GaugeLevel,
}

/// Computes a usage bar.
///
/// The bar's full width is the limit (or the usage, if it exceeds the limit). Without
/// a limit it is the request × 1.25 (or usage × 1.25 when usage exceeds the request).
pub fn gauge(usage: u64, request: Option<u64>, limit: Option<u64>) -> Gauge {
    let request = request.filter(|r| *r > 0);
    let limit = limit.filter(|l| *l > 0);
    let scale = match (limit, request) {
        (Some(l), _) => l.max(usage) as f64,
        (None, Some(r)) => r.max(usage) as f64 * 1.25,
        (None, None) => usage as f64 * 1.25,
    };
    let frac = |v: u64| -> f32 {
        if scale <= 0.0 {
            0.0
        } else {
            ((v as f64 / scale).clamp(0.0, 1.0)) as f32
        }
    };
    Gauge {
        usage,
        request,
        limit,
        fill: frac(usage),
        request_pos: request.map(frac),
        limit_pos: limit.map(frac),
        level: level(usage, request, limit),
    }
}

/// Colour rule: danger at ≥ 90% of the limit; warning above the request or at ≥ 80%
/// of the limit; normal otherwise.
pub fn level(usage: u64, request: Option<u64>, limit: Option<u64>) -> GaugeLevel {
    let of_limit = limit.filter(|l| *l > 0).map(|l| usage as f64 / l as f64);
    if of_limit.is_some_and(|f| f >= 0.9) {
        return GaugeLevel::Danger;
    }
    let over_request = request.filter(|r| *r > 0).is_some_and(|r| usage > r);
    if over_request || of_limit.is_some_and(|f| f >= 0.8) {
        return GaugeLevel::Warning;
    }
    GaugeLevel::Normal
}

/// Level for cluster-wide bars on the health page (used vs allocatable).
pub fn cluster_level(used_fraction: f64) -> GaugeLevel {
    if used_fraction >= 0.85 {
        GaugeLevel::Danger
    } else if used_fraction >= 0.7 {
        GaugeLevel::Warning
    } else {
        GaugeLevel::Normal
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_under_request() {
        let g = gauge(100, Some(250), Some(500));
        assert_eq!(g.level, GaugeLevel::Normal);
        assert!((g.fill - 0.2).abs() < 1e-6);
        assert!((g.request_pos.unwrap() - 0.5).abs() < 1e-6);
        assert_eq!(g.limit_pos, Some(1.0));
    }

    #[test]
    fn warning_over_request() {
        assert_eq!(level(260, Some(250), Some(1000)), GaugeLevel::Warning);
        // over request without limit
        assert_eq!(level(310, Some(100), None), GaugeLevel::Warning);
    }

    #[test]
    fn warning_at_80_percent_of_limit() {
        assert_eq!(level(400, Some(500), Some(500)), GaugeLevel::Warning);
        assert_eq!(level(399, Some(500), Some(500)), GaugeLevel::Normal);
    }

    #[test]
    fn danger_at_90_percent_of_limit() {
        assert_eq!(level(450, Some(1000), Some(500)), GaugeLevel::Danger);
        assert_eq!(level(3891, Some(2048), Some(4096)), GaugeLevel::Danger);
        assert_eq!(level(449, Some(1000), Some(500)), GaugeLevel::Warning);
    }

    #[test]
    fn scale_without_limit_is_request_times_1_25() {
        let g = gauge(60, Some(100), None);
        assert!((g.fill - 0.48).abs() < 1e-6);
        assert!((g.request_pos.unwrap() - 0.8).abs() < 1e-6);
        assert_eq!(g.limit_pos, None);
    }

    #[test]
    fn usage_beyond_limit_clamps() {
        let g = gauge(1200, Some(500), Some(1000));
        assert_eq!(g.fill, 1.0);
        assert_eq!(g.level, GaugeLevel::Danger);
    }

    #[test]
    fn no_request_no_limit() {
        let g = gauge(100, None, None);
        assert!((g.fill - 0.8).abs() < 1e-6);
        assert_eq!(g.level, GaugeLevel::Normal);
        let z = gauge(0, None, None);
        assert_eq!(z.fill, 0.0);
    }
}
