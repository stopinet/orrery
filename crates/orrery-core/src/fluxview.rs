//! One row per Flux Kustomization and HelmRelease across clusters, with what
//! is broken below each: the model of the Flux overview page.

use std::collections::HashSet;
use std::sync::Arc;

use crate::cluster::ClusterId;
use crate::graph::{self, Options};
use crate::kind::Kind;
use crate::object::{Object, ObjectData, ObjectKey};
use crate::store::Store;

/// Kinds the overview lists.
pub const KINDS: [Kind; 2] = [Kind::Kustomization, Kind::HelmRelease];

#[derive(Clone, Debug)]
pub struct Row {
    pub object: Arc<Object>,
    /// Distinct objects that need attention at and below it, nested
    /// Kustomizations and HelmReleases included.
    pub problems: usize,
    /// The most important of them and how it is reached.
    pub cause: Option<TopCause>,
    /// Kinds its graph needs that are still on their first list.
    pub listing: Vec<Kind>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TopCause {
    /// From just below the object to the culprit; empty when the object itself
    /// failed.
    pub path: Vec<Step>,
    /// What is wrong, in one line.
    pub detail: String,
    /// Further causes not shown.
    pub more: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    pub kind: String,
    pub name: String,
    /// Set when the object exists (links to it).
    pub key: Option<ObjectKey>,
}

/// How a row stands, most urgent first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Standing {
    /// The object itself is not ready.
    Failing,
    /// Ready, but something below it needs attention.
    Attention,
    /// Not reconciled yet (no Ready condition).
    Reconciling,
    Suspended,
    Ok,
}

impl Row {
    fn flux(&self) -> Option<&crate::object::FluxInfo> {
        match &self.object.data {
            ObjectData::Flux(f) => Some(f),
            _ => None,
        }
    }

    pub fn standing(&self) -> Standing {
        let Some(f) = self.flux() else {
            return Standing::Reconciling;
        };
        match f.ready {
            Some(false) => Standing::Failing,
            _ if self.problems > 0 => Standing::Attention,
            _ if f.suspended => Standing::Suspended,
            None => Standing::Reconciling,
            Some(true) => Standing::Ok,
        }
    }

    pub fn suspended(&self) -> bool {
        self.flux().is_some_and(|f| f.suspended)
    }

    /// The applied revision; for a HelmRelease without one, its chart version.
    pub fn revision(&self) -> Option<&str> {
        let f = self.flux()?;
        f.revision.as_deref().or(f.chart_version.as_deref())
    }

    pub fn needs_attention(&self) -> bool {
        matches!(self.standing(), Standing::Failing | Standing::Attention)
    }
}

/// Rows of `clusters` (in that order), most urgent first within each cluster.
/// `served` says whether a cluster serves a kind.
pub fn rows(
    store: &Store,
    clusters: &[ClusterId],
    served: &dyn Fn(&ClusterId, Kind) -> bool,
) -> Vec<Row> {
    let none = HashSet::new();
    let mut out: Vec<(usize, Row)> = Vec::new();
    for (ci, cluster) in clusters.iter().enumerate() {
        let served = |k: Kind| served(cluster, k);
        // Who owns what, once per cluster rather than per graph.
        let index = graph::Index::new(store, cluster);
        for kind in KINDS {
            // Not `for_each`: building graphs reads the store again.
            for o in store.list(std::slice::from_ref(cluster), kind) {
                let opts = |expand_all| Options {
                    expanded: &none,
                    expand_all,
                    served: &served,
                };
                // Closed nested objects and groups still count their problems,
                // so the cheap build gives the count; only troubled objects
                // get the full one that finding the causes needs.
                let Some(g) = graph::build_with(store, &index, &o.key, &opts(false)) else {
                    continue;
                };
                let problems = g.problems();
                let cause = (problems > 0)
                    .then(|| graph::build_with(store, &index, &o.key, &opts(true)))
                    .flatten()
                    .and_then(|g| top_cause(&g));
                out.push((
                    ci,
                    Row {
                        object: o.clone(),
                        problems,
                        cause,
                        listing: g.listing,
                    },
                ));
            }
        }
    }
    out.sort_by(|(ca, a), (cb, b)| {
        ca.cmp(cb)
            .then_with(|| a.standing().cmp(&b.standing()))
            .then_with(|| b.problems.cmp(&a.problems))
            .then_with(|| a.object.key.kind.title().cmp(b.object.key.kind.title()))
            .then_with(|| a.object.key.namespace.cmp(&b.object.key.namespace))
            .then_with(|| a.object.key.name.cmp(&b.object.key.name))
    });
    out.into_iter().map(|(_, r)| r).collect()
}

fn top_cause(g: &graph::Graph) -> Option<TopCause> {
    let causes = graph::causes(g);
    let first = causes.first()?;
    Some(TopCause {
        path: first
            .path
            .iter()
            .map(|&i| {
                let n = &g.nodes[i];
                Step {
                    kind: n.kind.clone(),
                    name: n.name.clone(),
                    key: match n.state {
                        graph::NodeState::Found(_) => n.key.clone(),
                        _ => None,
                    },
                }
            })
            .collect(),
        detail: first.detail.clone(),
        more: causes.len() - 1,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::tests::{ks, kustomization, web};

    #[test]
    fn rows_put_the_most_urgent_first_and_name_the_culprit() {
        let store = Store::new();
        let (a, b) = (ClusterId::new("a"), ClusterId::new("b"));
        // a: one healthy, one failing itself, one ready with a crashing pod below.
        let crashing = kustomization(&a, &["ns_web_apps_Deployment"]);
        store.replace_all(
            &a,
            Kind::Kustomization,
            vec![
                ks(&a, "infra", Some(true), &[]),
                ks(&a, "broken", Some(false), &[]),
                crashing,
            ],
        );
        web(&store, &a);
        // b: one healthy.
        store.replace_all(
            &b,
            Kind::Kustomization,
            vec![ks(&b, "infra", Some(true), &[])],
        );
        for c in [&a, &b] {
            for k in [
                Kind::GitRepository,
                Kind::HelmRelease,
                Kind::Service,
                Kind::Job,
            ] {
                store.replace_all(c, k, vec![]);
            }
        }
        for k in [Kind::Deployment, Kind::ReplicaSet, Kind::Pod] {
            store.replace_all(&b, k, vec![]);
        }
        let rows = rows(&store, &[a.clone(), b.clone()], &|_, _| true);
        let names: Vec<(&str, &str, Standing)> = rows
            .iter()
            .map(|r| {
                (
                    r.object.key.cluster.as_str(),
                    &*r.object.key.name,
                    r.standing(),
                )
            })
            .collect();
        // The source GitRepository "fleet" is missing everywhere: every row has
        // it as a problem except where the object's own failure comes first.
        assert_eq!(names[0], ("a", "broken", Standing::Failing));
        assert_eq!(names.last().unwrap().0, "b");

        // Without the missing source, the healthy ones are fine.
        let fleet = |c: &ClusterId| {
            let mut o = ks(c, "fleet", Some(true), &[]);
            o.key = ObjectKey::new(c.clone(), Kind::GitRepository, Some("flux-system"), "fleet");
            o
        };
        store.replace_all(&a, Kind::GitRepository, vec![fleet(&a)]);
        store.replace_all(&b, Kind::GitRepository, vec![fleet(&b)]);
        let rows = super::rows(&store, &[a.clone(), b.clone()], &|_, _| true);
        let summary: Vec<(&str, &str, Standing, usize)> = rows
            .iter()
            .map(|r| {
                (
                    r.object.key.cluster.as_str(),
                    &*r.object.key.name,
                    r.standing(),
                    r.problems,
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                ("a", "broken", Standing::Failing, 1),
                ("a", "apps", Standing::Attention, 1),
                ("a", "infra", Standing::Ok, 0),
                ("b", "infra", Standing::Ok, 0),
            ]
        );
        // The failing one is its own cause; the other names the crashing pod
        // and the way down to it.
        let broken = rows[0].cause.as_ref().unwrap();
        assert!(broken.path.is_empty() && broken.detail.contains("kustomize build failed"));
        let apps = rows[1].cause.as_ref().unwrap();
        let path: Vec<&str> = apps.path.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(path, ["web", "web-new", "web-new-b"]);
        assert!(apps.path.iter().all(|s| s.key.is_some()));
        assert!(rows[2].cause.is_none());
        assert!(rows.iter().all(|r| r.listing.is_empty()));
    }

    #[test]
    fn suspended_and_unreconciled_rank_after_problems() {
        let store = Store::new();
        let a = ClusterId::new("a");
        let mut paused = ks(&a, "paused", Some(true), &[]);
        if let ObjectData::Flux(f) = &mut paused.data {
            f.suspended = true;
        }
        store.replace_all(
            &a,
            Kind::Kustomization,
            vec![
                ks(&a, "new", None, &[]),
                paused,
                ks(&a, "ok", Some(true), &[]),
            ],
        );
        // No source kind served: nothing is missing, nothing loads.
        let served = |_: &ClusterId, k: Kind| k == Kind::Kustomization;
        let rows = rows(&store, std::slice::from_ref(&a), &served);
        let order: Vec<(&str, Standing)> = rows
            .iter()
            .map(|r| (&*r.object.key.name, r.standing()))
            .collect();
        assert_eq!(
            order,
            [
                ("new", Standing::Reconciling),
                ("paused", Standing::Suspended),
                ("ok", Standing::Ok)
            ]
        );
        assert!(rows[1].suspended());
    }
}
