//! The last few minutes of CPU and memory readings, kept in memory only, so a
//! pod, node or workload page can tell a brief spike from steady pressure.
//!
//! Readings are recorded each time metrics are polled (while pods or nodes are
//! being watched). Times are whole seconds on the store's own clock.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;

use crate::store::Usage;

/// How far back readings are kept.
pub const WINDOW_SECS: u32 = 15 * 60;
/// Polls closer together than this (an extra poll when pods become visible)
/// do not add a reading.
pub const MIN_SPACING_SECS: u32 = 10;
/// Readings further apart than this are not joined: polling stopped in between.
pub const GAP_SECS: u32 = 60;

/// One reading.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sample {
    pub at: u32,
    pub usage: Usage,
}

struct PodSeries {
    /// Uids of the pod's owners at the last reading that knew them.
    owners: Vec<Arc<str>>,
    samples: VecDeque<Sample>,
}

/// One pod's reading as polled: namespace, name, owner uids and usage.
pub type PodReading = ((Arc<str>, Arc<str>), Vec<Arc<str>>, Usage);

#[derive(Default)]
pub struct History {
    pods: HashMap<(Arc<str>, Arc<str>), PodSeries>,
    nodes: HashMap<Arc<str>, VecDeque<Sample>>,
    last_pods: Option<u32>,
    last_nodes: Option<u32>,
}

impl History {
    /// Records a pod poll at `at`; `false` when it came too soon after the last.
    pub fn record_pods(&mut self, at: u32, readings: impl IntoIterator<Item = PodReading>) -> bool {
        if self
            .last_pods
            .is_some_and(|l| at < l.saturating_add(MIN_SPACING_SECS))
        {
            return false;
        }
        self.last_pods = Some(at);
        for (key, owners, usage) in readings {
            let series = self.pods.entry(key).or_insert_with(|| PodSeries {
                owners: Vec::new(),
                samples: VecDeque::new(),
            });
            // A reading for a pod not (or no longer) in the store keeps the
            // owners seen before.
            if !owners.is_empty() && series.owners != owners {
                series.owners = owners;
            }
            series.samples.push_back(Sample { at, usage });
        }
        self.prune(at);
        true
    }

    /// Records a node poll at `at`; `false` when it came too soon after the last.
    pub fn record_nodes(
        &mut self,
        at: u32,
        readings: impl IntoIterator<Item = (Arc<str>, Usage)>,
    ) -> bool {
        if self
            .last_nodes
            .is_some_and(|l| at < l.saturating_add(MIN_SPACING_SECS))
        {
            return false;
        }
        self.last_nodes = Some(at);
        for (name, usage) in readings {
            self.nodes
                .entry(name)
                .or_default()
                .push_back(Sample { at, usage });
        }
        self.prune(at);
        true
    }

    /// Drops readings older than the window, and pods and nodes left without any.
    fn prune(&mut self, now: u32) {
        let oldest = now.saturating_sub(WINDOW_SECS);
        let trim = |s: &mut VecDeque<Sample>| {
            while s.front().is_some_and(|x| x.at < oldest) {
                s.pop_front();
            }
            !s.is_empty()
        };
        self.pods.retain(|_, p| trim(&mut p.samples));
        self.nodes.retain(|_, s| trim(s));
    }

    pub fn pod(&self, namespace: &str, name: &str) -> Vec<Sample> {
        self.pods
            .get(&(Arc::from(namespace), Arc::from(name)))
            .map(|p| p.samples.iter().copied().collect())
            .unwrap_or_default()
    }

    pub fn node(&self, name: &str) -> Vec<Sample> {
        self.nodes
            .get(name)
            .map(|s| s.iter().copied().collect())
            .unwrap_or_default()
    }

    /// The summed readings of the pods in `namespace` owned by any of
    /// `owners`, including pods that have since been replaced.
    pub fn owned(&self, namespace: &str, owners: &HashSet<&str>) -> Vec<Sample> {
        let mut sums: BTreeMap<u32, Usage> = BTreeMap::new();
        for ((ns, _), p) in &self.pods {
            if &**ns != namespace || !p.owners.iter().any(|o| owners.contains(&**o)) {
                continue;
            }
            for s in &p.samples {
                let u = sums.entry(s.at).or_default();
                u.cpu_milli += s.usage.cpu_milli;
                u.mem_bytes += s.usage.mem_bytes;
            }
        }
        sums.into_iter()
            .map(|(at, usage)| Sample { at, usage })
            .collect()
    }
}

/// A sparkline of one quantity (CPU or memory) over the window, in fractions
/// of the chart: `x` 0 is the start of the window and 1 now, `y` 0 is zero and
/// 1 the top of the scale.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Line {
    /// Runs of readings joined by a line; a gap in polling starts a new run.
    pub runs: Vec<Vec<(f32, f32)>>,
    /// Where the request and limit lines go, if they fit the scale.
    pub request: Option<f32>,
    pub limit: Option<f32>,
    /// The highest reading, and the last one if it is recent.
    pub peak: u64,
    pub current: Option<u64>,
}

/// Lays out `value` of `samples` up to `now`. The scale follows the readings
/// (and the request) rather than the limit, so a spike under a generous limit
/// still shows; the limit line is drawn only when it is within the scale.
pub fn line(
    samples: &[Sample],
    now: u32,
    value: impl Fn(&Usage) -> u64,
    request: Option<u64>,
    limit: Option<u64>,
) -> Line {
    let peak = samples.iter().map(|s| value(&s.usage)).max().unwrap_or(0);
    let request = request.filter(|r| *r > 0);
    let limit = limit.filter(|l| *l > 0);
    let scale = peak.max(request.unwrap_or(0)).max(1) as f64 * 1.15;
    let y = |v: u64| (v as f64 / scale).min(1.0) as f32;
    let x = |at: u32| {
        let ago = now.saturating_sub(at).min(WINDOW_SECS);
        1.0 - ago as f32 / WINDOW_SECS as f32
    };
    let mut runs: Vec<Vec<(f32, f32)>> = Vec::new();
    let mut last: Option<u32> = None;
    for s in samples {
        if last.is_none_or(|l| s.at.saturating_sub(l) > GAP_SECS) {
            runs.push(Vec::new());
        }
        if let Some(run) = runs.last_mut() {
            run.push((x(s.at), y(value(&s.usage))));
        }
        last = Some(s.at);
    }
    Line {
        runs,
        request: request.map(y),
        limit: limit.filter(|l| (*l as f64) <= scale).map(y),
        peak,
        current: samples
            .last()
            .filter(|s| now.saturating_sub(s.at) <= GAP_SECS)
            .map(|s| value(&s.usage)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(cpu: u64, mem: u64) -> Usage {
        Usage {
            cpu_milli: cpu,
            mem_bytes: mem,
        }
    }

    fn reading(name: &str, owner: &str, usage: Usage) -> PodReading {
        (("ns".into(), name.into()), vec![owner.into()], usage)
    }

    #[test]
    fn keeps_fifteen_minutes_and_skips_polls_too_close_together() {
        let mut h = History::default();
        assert!(h.record_pods(0, [reading("a", "rs1", u(10, 1))]));
        // An extra poll a few seconds later adds nothing.
        assert!(!h.record_pods(4, [reading("a", "rs1", u(99, 1))]));
        assert!(h.record_pods(15, [reading("a", "rs1", u(20, 1))]));
        assert_eq!(
            h.pod("ns", "a").iter().map(|s| s.at).collect::<Vec<_>>(),
            [0, 15]
        );
        // Fifteen minutes later the first reading is gone.
        assert!(h.record_pods(WINDOW_SECS + 10, [reading("a", "rs1", u(30, 1))]));
        assert_eq!(
            h.pod("ns", "a")
                .iter()
                .map(|s| s.usage.cpu_milli)
                .collect::<Vec<_>>(),
            [20, 30]
        );
        // A pod not seen for the whole window is forgotten.
        assert!(h.record_pods(2 * WINDOW_SECS + 20, []));
        assert!(h.pod("ns", "a").is_empty());
        assert!(h.pods.is_empty());
        // Nodes keep their own spacing.
        assert!(h.record_nodes(5, [("n1".into(), u(100, 5))]));
        assert!(!h.record_nodes(9, [("n1".into(), u(100, 5))]));
        assert_eq!(h.node("n1").len(), 1);
        assert!(h.node("n2").is_empty());
    }

    #[test]
    fn a_workload_sums_its_pods_including_replaced_ones() {
        let mut h = History::default();
        h.record_pods(
            0,
            [
                reading("web-1", "rs-old", u(100, 10)),
                reading("web-2", "rs-old", u(50, 10)),
                reading("db-1", "sts", u(500, 500)),
            ],
        );
        // A rollout: the old pods are gone, a new one runs.
        h.record_pods(
            15,
            [
                reading("web-3", "rs-new", u(70, 20)),
                reading("db-1", "sts", u(400, 500)),
            ],
        );
        let owners: HashSet<&str> = HashSet::from(["deploy", "rs-old", "rs-new"]);
        assert_eq!(
            h.owned("ns", &owners),
            [
                Sample {
                    at: 0,
                    usage: u(150, 20)
                },
                Sample {
                    at: 15,
                    usage: u(70, 20)
                },
            ]
        );
        // Another namespace's pods with the same owner uid do not count.
        assert!(h.owned("other", &owners).is_empty());
    }
    #[test]
    fn a_line_scales_to_the_readings_and_breaks_at_gaps_in_polling() {
        let cpu = |at, v| Sample { at, usage: u(v, 0) };
        let samples = [cpu(100, 50), cpu(115, 100), cpu(400, 20)];
        let now = 415;
        let l = line(&samples, now, |u| u.cpu_milli, Some(80), Some(10_000));
        // The poll at 400 came after a gap: a second run.
        assert_eq!(l.runs.len(), 2);
        assert_eq!(l.runs[0].len(), 2);
        // Now is the right edge, fifteen minutes ago the left.
        assert_eq!(l.runs[1][0].0, 1.0 - 15.0 / WINDOW_SECS as f32);
        assert!(l.runs[0][0].0 > 0.0);
        // The peak sits below the top; the request is drawn, the generous
        // limit is not.
        let top = l.runs[0][1].1;
        assert!((top - 1.0 / 1.15).abs() < 1e-6, "{top}");
        assert!((l.request.unwrap() - 0.8 / 1.15).abs() < 1e-6);
        assert_eq!(l.limit, None);
        assert_eq!((l.peak, l.current), (100, Some(20)));
        // No recent reading: no current value.
        assert_eq!(
            line(&samples, now + GAP_SECS + 1, |u| u.cpu_milli, None, None).current,
            None
        );
        // A request above every reading sets the scale, and a limit within it shows.
        let l = line(&samples, now, |u| u.cpu_milli, Some(200), Some(220));
        assert!((l.request.unwrap() - 1.0 / 1.15).abs() < 1e-6);
        assert!(l.limit.is_some());
        assert_eq!(line(&[], now, |u| u.cpu_milli, None, None), Line::default());
    }
}
