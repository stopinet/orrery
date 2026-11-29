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

    /// A pod's readings within the window ending `now` (pruning happens only
    /// when a poll is recorded, and polling stops while nothing is watched).
    pub fn pod(&self, now: u32, namespace: &str, name: &str) -> Vec<Sample> {
        self.pods
            .get(&(Arc::from(namespace), Arc::from(name)))
            .map(|p| recent(&p.samples, now).collect())
            .unwrap_or_default()
    }

    pub fn node(&self, now: u32, name: &str) -> Vec<Sample> {
        self.nodes
            .get(name)
            .map(|s| recent(s, now).collect())
            .unwrap_or_default()
    }

    /// The cluster's usage over time: every node's readings summed per poll.
    /// A node missing from one poll (a failed scrape) counts with its last
    /// reading, so the sum does not dip; one gone for longer than
    /// [`GAP_SECS`] has joined or left, and the step is real.
    pub fn nodes_total(&self, now: u32) -> Vec<Sample> {
        let polls: std::collections::BTreeSet<u32> = self
            .nodes
            .values()
            .flat_map(|s| recent(s, now).map(|x| x.at))
            .collect();
        let mut sums: BTreeMap<u32, Usage> =
            polls.iter().map(|&at| (at, Usage::default())).collect();
        for series in self.nodes.values() {
            let readings: Vec<Sample> = recent(series, now).collect();
            let mut next = 0;
            let mut last: Option<Sample> = None;
            for &at in &polls {
                while readings.get(next).is_some_and(|r| r.at <= at) {
                    last = Some(readings[next]);
                    next += 1;
                }
                if let Some(r) = last.filter(|r| at - r.at <= GAP_SECS)
                    && let Some(u) = sums.get_mut(&at)
                {
                    u.cpu_milli += r.usage.cpu_milli;
                    u.mem_bytes += r.usage.mem_bytes;
                }
            }
        }
        sums.into_iter()
            .map(|(at, usage)| Sample { at, usage })
            .collect()
    }

    /// The summed readings of the pods in `namespace` owned by any of
    /// `owners`, including pods that have since been replaced.
    pub fn owned(&self, now: u32, namespace: &str, owners: &HashSet<&str>) -> Vec<Sample> {
        let mut sums: BTreeMap<u32, Usage> = BTreeMap::new();
        for ((ns, _), p) in &self.pods {
            if &**ns != namespace || !p.owners.iter().any(|o| owners.contains(&**o)) {
                continue;
            }
            for s in recent(&p.samples, now) {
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

/// A workload's request or limit from its running pods': the sum, only when
/// every pod sets it (one without a limit leaves the workload without one).
pub fn summed(values: impl IntoIterator<Item = Option<u64>>) -> Option<u64> {
    let mut any = false;
    let mut total = 0u64;
    for v in values {
        total = total.saturating_add(v?);
        any = true;
    }
    any.then_some(total)
}

/// The readings of `samples` within the window ending `now`.
fn recent(samples: &VecDeque<Sample>, now: u32) -> impl Iterator<Item = Sample> + '_ {
    let oldest = now.saturating_sub(WINDOW_SECS);
    samples.iter().copied().filter(move |s| s.at >= oldest)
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
            h.pod(15, "ns", "a")
                .iter()
                .map(|s| s.at)
                .collect::<Vec<_>>(),
            [0, 15]
        );
        // Without another poll, readings leave the window all the same.
        assert_eq!(h.pod(WINDOW_SECS + 5, "ns", "a").len(), 1);
        assert_eq!(h.owned(WINDOW_SECS + 16, "ns", &HashSet::from(["rs1"])), []);
        // Fifteen minutes later the first reading is gone.
        assert!(h.record_pods(WINDOW_SECS + 10, [reading("a", "rs1", u(30, 1))]));
        assert_eq!(
            h.pod(WINDOW_SECS + 10, "ns", "a")
                .iter()
                .map(|s| s.usage.cpu_milli)
                .collect::<Vec<_>>(),
            [20, 30]
        );
        // A pod not seen for the whole window is forgotten.
        assert!(h.record_pods(2 * WINDOW_SECS + 20, []));
        assert!(h.pod(2 * WINDOW_SECS + 20, "ns", "a").is_empty());
        assert!(h.pods.is_empty());
        // Nodes keep their own spacing.
        assert!(h.record_nodes(5, [("n1".into(), u(100, 5))]));
        assert!(!h.record_nodes(9, [("n1".into(), u(100, 5))]));
        assert_eq!(h.node(9, "n1").len(), 1);
        assert!(h.node(9, "n2").is_empty());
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
            h.owned(15, "ns", &owners),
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
        assert!(h.owned(15, "other", &owners).is_empty());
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

    #[test]
    fn a_workload_bound_needs_every_pod_to_set_it() {
        assert_eq!(summed([Some(100), Some(250)]), Some(350));
        assert_eq!(summed([Some(500), None, None]), None);
        assert_eq!(summed([]), None);
    }

    #[test]
    fn a_cluster_sums_its_nodes_per_poll() {
        let mut h = History::default();
        h.record_nodes(0, [("n1".into(), u(100, 10)), ("n2".into(), u(50, 5))]);
        h.record_nodes(15, [("n1".into(), u(200, 10)), ("n2".into(), u(50, 5))]);
        assert_eq!(
            h.nodes_total(15),
            [
                Sample {
                    at: 0,
                    usage: u(150, 15)
                },
                Sample {
                    at: 15,
                    usage: u(250, 15)
                },
            ]
        );
        assert_eq!(h.nodes_total(WINDOW_SECS + 10).len(), 1);
        // n2 is missing from one poll: its last reading stands in.
        h.record_nodes(30, [("n1".into(), u(200, 10))]);
        assert_eq!(h.nodes_total(30)[2].usage, u(250, 15));
        // Gone for longer: it left, and the cluster's usage steps down.
        h.record_nodes(90, [("n1".into(), u(200, 10))]);
        assert_eq!(h.nodes_total(90)[3].usage, u(200, 10));
    }
}
