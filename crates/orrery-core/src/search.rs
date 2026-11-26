//! Fuzzy search for the command palette.

use std::sync::Arc;

use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};

use crate::cluster::ClusterId;
use crate::kind::Kind;
use crate::object::{Object, ObjectData};
use crate::store::Store;
use crate::view::{Tone, class_tone};

/// A fuzzy matcher that can be reused across many candidates.
pub struct Fuzzy {
    matcher: Matcher,
    pattern: Pattern,
    buf: Vec<char>,
    empty: bool,
}

impl Fuzzy {
    pub fn new(query: &str) -> Self {
        Self {
            matcher: Matcher::new(Config::DEFAULT),
            pattern: Pattern::parse(query, CaseMatching::Ignore, Normalization::Smart),
            buf: Vec::new(),
            empty: query.trim().is_empty(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.empty
    }

    /// Score of `text`, or `None` if it does not match. An empty query matches all.
    pub fn score(&mut self, text: &str) -> Option<u32> {
        if self.empty {
            return Some(0);
        }
        self.buf.clear();
        let hay = Utf32Str::new(text, &mut self.buf);
        self.pattern.score(hay, &mut self.matcher)
    }
}

#[derive(Clone, Debug)]
pub struct SearchHit {
    pub object: Arc<Object>,
    pub score: u32,
    /// Short state text (`2/3 ready`, `Running`, `ClusterIP`).
    pub state: String,
    pub tone: Tone,
}

fn state_of(o: &Object) -> (String, Tone) {
    match &o.data {
        ObjectData::Workload(w)
            if !matches!(o.key.kind, crate::Kind::Job | crate::Kind::CronJob) =>
        {
            let tone = if w.desired == 0 || w.ready >= w.desired {
                Tone::Ok
            } else if w.ready == 0 {
                Tone::Danger
            } else {
                Tone::Warning
            };
            (format!("{}/{} ready", w.ready, w.desired), tone)
        }
        ObjectData::Service(s) => (s.type_.clone(), Tone::Muted),
        ObjectData::Meta => (String::new(), Tone::Muted),
        _ => (o.status_text(), class_tone(o.status_class())),
    }
}

/// Searches the given kinds across clusters. Matches on `name`, then on
/// `namespace/name` so `payments/api` works.
pub fn search_store(
    store: &Store,
    clusters: &[ClusterId],
    kinds: &[Kind],
    query: &str,
    limit: usize,
) -> Vec<SearchHit> {
    let mut fuzzy = Fuzzy::new(query);
    if fuzzy.is_empty() {
        return Vec::new();
    }
    let mut hits = Vec::new();
    let mut scratch = String::new();
    for kind in kinds {
        store.for_each(clusters, *kind, |o| {
            let s1 = fuzzy.score(o.name());
            scratch.clear();
            scratch.push_str(o.namespace());
            scratch.push('/');
            scratch.push_str(o.name());
            let s2 = fuzzy.score(&scratch).map(|s| s.saturating_sub(4));
            let Some(score) = s1.max(s2) else { return };
            // Exact name matches first; deployments before pods with the same score.
            let bonus = if o.name().eq_ignore_ascii_case(query.trim()) {
                1000
            } else {
                0
            };
            let kind_bonus = match o.key.kind {
                Kind::Deployment | Kind::StatefulSet | Kind::DaemonSet => 3,
                Kind::Service => 2,
                Kind::Pod => 1,
                _ => 0,
            };
            let (state, tone) = state_of(o);
            hits.push(SearchHit {
                object: o.clone(),
                score: score + bonus + kind_bonus,
                state,
                tone,
            });
        });
    }
    hits.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.object.name().len().cmp(&b.object.name().len()))
            .then_with(|| a.object.key.cmp(&b.object.key))
    });
    hits.truncate(limit);
    hits
}

/// Ranks arbitrary items by fuzzy score of their label. Non-matching items are dropped;
/// an empty query keeps the input order.
pub fn rank<T: Clone>(items: &[T], query: &str, label: impl Fn(&T) -> String) -> Vec<T> {
    let mut fuzzy = Fuzzy::new(query);
    if fuzzy.is_empty() {
        return items.to_vec();
    }
    let mut scored: Vec<(u32, usize)> = items
        .iter()
        .enumerate()
        .filter_map(|(i, it)| fuzzy.score(&label(it)).map(|s| (s, i)))
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    scored.into_iter().map(|(_, i)| items[i].clone()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::testutil::pod;

    #[test]
    fn fuzzy_finds_across_clusters() {
        let store = Store::new();
        store.upsert(pod("prod", "payments", "payment-api-x2k4q", "Running"));
        store.upsert(pod(
            "staging",
            "payments",
            "payment-api-pl9zd",
            "CrashLoopBackOff",
        ));
        store.upsert(pod("staging", "search", "indexer-0", "Running"));
        let clusters = [ClusterId::new("prod"), ClusterId::new("staging")];
        let hits = search_store(&store, &clusters, &[Kind::Pod], "payapi", 10);
        assert_eq!(hits.len(), 2);
        let hits = search_store(&store, &clusters, &[Kind::Pod], "indexer-0", 10);
        assert_eq!(hits[0].object.name(), "indexer-0");
        assert!(search_store(&store, &clusters, &[Kind::Pod], "", 10).is_empty());
        // Only selected clusters are searched.
        let hits = search_store(&store, &clusters[..1], &[Kind::Pod], "payment", 10);
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn rank_commands() {
        let items = vec!["Go to Pods", "Go to Health", "Switch cluster: kind-a"];
        assert_eq!(
            rank(&items, "health", |s| s.to_string()),
            vec!["Go to Health"]
        );
        assert_eq!(rank(&items, "", |s| s.to_string()).len(), 3);
    }
}
