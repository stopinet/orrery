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
            // Helm keeps old revisions as history; they are not search results.
            if o.key.kind == Kind::HelmChartRelease && o.label("status") == Some("superseded") {
                return;
            }
            // Helm's release Secrets show up as releases instead.
            if o.key.kind == Kind::Secret && o.label("owner") == Some("helm") {
                return;
            }
            let name = o.display_name();
            let s1 = fuzzy.score(name);
            scratch.clear();
            scratch.push_str(o.namespace());
            scratch.push('/');
            scratch.push_str(name);
            let s2 = fuzzy.score(&scratch).map(|s| s.saturating_sub(4));
            let Some(score) = s1.max(s2) else { return };
            // Exact name matches first; deployments before pods with the same score.
            let bonus = if name.eq_ignore_ascii_case(query.trim()) {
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
    latest_helm_hits(&mut hits);
    hits.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| {
                a.object
                    .display_name()
                    .len()
                    .cmp(&b.object.display_name().len())
            })
            .then_with(|| a.object.key.cmp(&b.object.key))
    });
    hits.truncate(limit);
    hits
}

/// Keeps one hit per Helm release: its newest revision (a failed revision stays
/// `failed` after a later one succeeds).
fn latest_helm_hits(hits: &mut Vec<SearchHit>) {
    use std::collections::HashMap;
    let rev = |o: &Object| -> i64 { o.label("version").and_then(|v| v.parse().ok()).unwrap_or(0) };
    let mut newest: HashMap<(ClusterId, String, String), i64> = HashMap::new();
    for h in hits
        .iter()
        .filter(|h| h.object.key.kind == Kind::HelmChartRelease)
    {
        let o = &h.object;
        let key = (
            o.key.cluster.clone(),
            o.namespace().to_string(),
            o.display_name().to_string(),
        );
        let r = rev(o);
        newest
            .entry(key)
            .and_modify(|m| *m = (*m).max(r))
            .or_insert(r);
    }
    if newest.is_empty() {
        return;
    }
    hits.retain(|h| {
        let o = &h.object;
        o.key.kind != Kind::HelmChartRelease
            || newest
                .get(&(
                    o.key.cluster.clone(),
                    o.namespace().to_string(),
                    o.display_name().to_string(),
                ))
                .is_some_and(|m| *m == rev(o))
    });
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
    fn helm_releases_by_release_name_newest_revision_only() {
        let store = Store::new();
        let rel = |name: &str, rev: &str, status: &str| {
            let mut o = pod(
                "c",
                "apps",
                &format!("sh.helm.release.v1.{name}.v{rev}"),
                "Running",
            );
            o.key.kind = Kind::HelmChartRelease;
            o.labels = vec![
                ("name".into(), name.into()),
                ("version".into(), rev.into()),
                ("status".into(), status.into()),
            ];
            o
        };
        store.upsert(rel("web", "1", "superseded"));
        store.upsert(rel("web", "2", "failed"));
        store.upsert(rel("web", "3", "deployed"));
        let clusters = [ClusterId::new("c")];
        let hits = search_store(&store, &clusters, &[Kind::HelmChartRelease], "web", 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].object.label("version"), Some("3"));
        // Helm's Secrets are found as releases, not as Secrets.
        let mut secret = rel("web", "3", "deployed");
        secret.key.kind = Kind::Secret;
        secret.labels.push(("owner".into(), "helm".into()));
        store.upsert(secret);
        let hits = search_store(
            &store,
            &clusters,
            &[Kind::HelmChartRelease, Kind::Secret],
            "web",
            10,
        );
        assert_eq!(hits.len(), 1);
        // Secret names do not match; release names do.
        assert!(
            search_store(&store, &clusters, &[Kind::HelmChartRelease], "shhelm", 10).is_empty()
        );
    }

    #[test]
    fn store_lists_loaded_kinds() {
        let store = Store::new();
        store.upsert(pod("a", "ns", "p", "Running"));
        assert_eq!(store.kinds(&[ClusterId::new("a")]), vec![Kind::Pod]);
        assert!(store.kinds(&[ClusterId::new("b")]).is_empty());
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
