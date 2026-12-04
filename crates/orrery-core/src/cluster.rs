//! Cluster identity, colours and session state.

use std::fmt;
use std::sync::Arc;

/// Identifies one cluster session. It is the kubeconfig context name, which is
/// unique within the merged kubeconfig.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ClusterId(Arc<str>);

impl ClusterId {
    pub fn new(name: impl AsRef<str>) -> Self {
        Self(Arc::from(name.as_ref()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The cluster's colour: the assigned one (see [`assign_colors`]) or the
    /// hash-based default.
    pub fn color(&self) -> u32 {
        if let Some(map) = ASSIGNED.read().unwrap().as_ref()
            && let Some(c) = map.get(&*self.0)
        {
            return *c;
        }
        cluster_color(&self.0)
    }

    /// Whether the context looks like a production cluster.
    pub fn is_production(&self) -> bool {
        is_production(&self.0)
    }
}

impl fmt::Debug for ClusterId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ClusterId({})", self.0)
    }
}

impl fmt::Display for ClusterId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for ClusterId {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

/// The fixed cluster palette (0xRRGGBB).
pub const CLUSTER_PALETTE: [u32; 6] = [0xC2645D, 0xB07A98, 0xC4A35A, 0x8F82BE, 0x5E9E6E, 0x6B93C4];

/// FNV-1a 32-bit hash; stable across platforms and releases, unlike `DefaultHasher`.
pub fn fnv1a(s: &str) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for b in s.as_bytes() {
        hash ^= u32::from(*b);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

/// Picks a palette colour for a context name.
pub fn cluster_color(name: &str) -> u32 {
    CLUSTER_PALETTE[(fnv1a(name) % CLUSTER_PALETTE.len() as u32) as usize]
}

static ASSIGNED: std::sync::RwLock<Option<std::collections::HashMap<String, u32>>> =
    std::sync::RwLock::new(None);

/// Assigns colours for a set of contexts: each context starts at its hash slot and
/// probes forward to the next unused palette colour, so up to six contexts never
/// share a colour. Contexts are processed in name order, which keeps the result
/// stable for a given kubeconfig regardless of file order.
pub fn plan_colors(names: &[&str]) -> std::collections::HashMap<String, u32> {
    let mut sorted: Vec<&str> = names.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let n = CLUSTER_PALETTE.len();
    let mut used = [0usize; CLUSTER_PALETTE.len()];
    let mut out = std::collections::HashMap::new();
    for name in sorted {
        let start = (fnv1a(name) % n as u32) as usize;
        let min_use = *used.iter().min().unwrap();
        let slot = (0..n)
            .map(|i| (start + i) % n)
            .find(|s| used[*s] == min_use)
            .unwrap_or(start);
        used[slot] += 1;
        out.insert(name.to_string(), CLUSTER_PALETTE[slot]);
    }
    out
}

/// Installs the colours for the loaded contexts (used by [`ClusterId::color`]).
pub fn assign_colors(names: &[&str]) {
    *ASSIGNED.write().unwrap() = Some(plan_colors(names));
}

/// Words that mark a production context when no `ORRERY_PRODUCTION` is set.
pub const DEFAULT_PRODUCTION_WORDS: [&str; 3] = ["prod", "production", "prd"];

/// Production contexts get a Production badge and stay read-only until the
/// user allows changes (see [`crate::actions`]). A context is production when
/// one of the words in its name is a production word (see
/// [`is_production_with`]): `prod`, `production` or `prd`, or the
/// comma-separated words in `ORRERY_PRODUCTION` when that is set (set but
/// empty: no context is production).
pub fn is_production(name: &str) -> bool {
    static WORDS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    let words = WORDS.get_or_init(|| match std::env::var("ORRERY_PRODUCTION") {
        Ok(v) => production_words(&v),
        Err(_) => DEFAULT_PRODUCTION_WORDS
            .iter()
            .map(|w| w.to_string())
            .collect(),
    });
    is_production_with(name, words)
}

/// `ORRERY_PRODUCTION` as words: comma-separated, trimmed, lower case.
pub fn production_words(setting: &str) -> Vec<String> {
    setting
        .split(',')
        .map(|w| w.trim().to_ascii_lowercase())
        .filter(|w| !w.is_empty())
        .collect()
}

/// Whether one of the words of a context name is in `words`. Words are split
/// at anything but letters and digits (so `eks:…/payments-prod`,
/// `gke_project_zone_prd` and `prod.eu` count) and compared whole, ignoring
/// case and a trailing number (`prod2`), so `nonprod`, `preprod` and
/// `product-dev` do not.
pub fn is_production_with(name: &str, words: &[impl AsRef<str>]) -> bool {
    name.to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .map(|w| w.trim_end_matches(|c: char| c.is_ascii_digit()))
        .filter(|w| !w.is_empty())
        .any(|w| words.iter().any(|p| p.as_ref() == w))
}

/// Connection state of one cluster session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SessionState {
    /// Not started yet, or connecting / re-connecting.
    Connecting,
    /// Connected; watches healthy.
    Live,
    /// Connected but some requests or watches fail (permissions, timeouts, missing APIs).
    Degraded,
    /// Credentials were rejected or the exec plugin failed; the user must sign in again.
    AuthExpired,
    /// The API server cannot be reached.
    Offline,
}

impl SessionState {
    pub fn label(self) -> &'static str {
        match self {
            SessionState::Connecting => "Connecting",
            SessionState::Live => "Live",
            SessionState::Degraded => "Degraded",
            SessionState::AuthExpired => "Auth expired",
            SessionState::Offline => "Offline",
        }
    }

    /// Whether resources can be read from this session.
    pub fn is_usable(self) -> bool {
        matches!(self, SessionState::Live | SessionState::Degraded)
    }
}

/// Summary of one cluster shown on the hub card, sidebar and palette.
#[derive(Clone, Debug)]
pub struct ClusterInfo {
    pub id: ClusterId,
    pub server: String,
    pub user: String,
    pub default_namespace: Option<String>,
    /// e.g. `v1.34.1`
    pub version: Option<String>,
    /// e.g. `kind`, `EKS`, `GKE`, `k3s`, from the server version / URL.
    pub distribution: Option<String>,
    pub state: SessionState,
    /// Human readable reason for a non-Live state.
    pub message: Option<String>,
    pub nodes: Option<usize>,
    pub pods: Option<usize>,
    /// Warning events seen in the last hour (when events are watched).
    pub warnings: Option<usize>,
    /// Display name of the connection provider (`Direct`, ...).
    pub provider: String,
    pub production: bool,
    /// Flux CRDs were discovered.
    pub flux: bool,
    /// The Flux and custom kinds this cluster serves (from discovery).
    pub optional_kinds: Vec<crate::Kind>,
    /// Discovery has run at least once.
    pub discovered: bool,
    /// Custom resource discovery (which runs after the cluster is live) has
    /// finished at least once.
    pub custom_discovered: bool,
    /// metrics.k8s.io is served.
    pub metrics: bool,
    /// Kubeconfig file the context came from.
    pub source: String,
}

impl ClusterInfo {
    pub fn new(id: ClusterId) -> Self {
        let production = id.is_production();
        Self {
            id,
            server: String::new(),
            user: String::new(),
            default_namespace: None,
            version: None,
            distribution: None,
            state: SessionState::Connecting,
            message: None,
            nodes: None,
            pods: None,
            warnings: None,
            provider: "Direct".into(),
            production,
            flux: false,
            optional_kinds: Vec::new(),
            discovered: false,
            custom_discovered: false,
            metrics: false,
            source: String::new(),
        }
    }
}

impl ClusterInfo {
    /// Whether this cluster serves `kind`: always for built-in kinds; for Flux
    /// kinds `None` until discovery has run.
    /// Changes whenever what [`ClusterInfo::serves`] answers may change (for
    /// views cached on the store revision, which discovery does not bump).
    pub fn served_signature(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (
            self.discovered,
            self.custom_discovered,
            &self.optional_kinds,
        )
            .hash(&mut h);
        h.finish()
    }

    pub fn serves(&self, kind: crate::Kind) -> Option<bool> {
        if !kind.is_optional() {
            Some(true)
        } else if kind.is_custom() && !self.custom_discovered {
            None
        } else if self.discovered {
            Some(self.optional_kinds.contains(&kind))
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn production_is_a_whole_word_of_the_context_name() {
        let d = DEFAULT_PRODUCTION_WORDS;
        for name in [
            "kind-orrery-prod",
            "PROD",
            "prod2-eu",
            "payments.production",
            "gke_acme_europe-west1_prd",
            "arn:aws:eks:eu-west-1:123456789012:cluster/payments-prod",
            "admin@prod-cluster",
        ] {
            assert!(is_production_with(name, &d), "{name}");
        }
        for name in [
            "nonprod-sandbox",
            "preprod",
            "product-dev",
            "kind-orrery-dev",
            "",
            "2",
        ] {
            assert!(!is_production_with(name, &d), "{name}");
        }
    }

    #[test]
    fn production_words_can_be_set() {
        let words = production_words(" Live , prd,,");
        assert_eq!(words, ["live", "prd"]);
        assert!(is_production_with("live-eu", &words));
        assert!(!is_production_with("kind-orrery-prod", &words));
        // Set but empty: nothing is production.
        assert!(!is_production_with("prod", &production_words("")));
    }

    #[test]
    fn colours_are_stable_and_from_palette() {
        let a = cluster_color("kind-orrery-a");
        assert_eq!(a, cluster_color("kind-orrery-a"));
        assert!(CLUSTER_PALETTE.contains(&a));
        // FNV-1a reference value for "a".
        assert_eq!(fnv1a("a"), 0xe40c292c);
    }

    #[test]
    fn colours_spread_over_palette() {
        let mut seen = std::collections::HashSet::new();
        for i in 0..60 {
            seen.insert(cluster_color(&format!("ctx-{i}")));
        }
        assert_eq!(seen.len(), CLUSTER_PALETTE.len());
    }

    #[test]
    fn planned_colours_avoid_collisions() {
        let names = ["kind-orrery-dev", "kind-orrery-prod", "a", "b", "c", "d"];
        let plan = plan_colors(&names);
        let distinct: std::collections::HashSet<_> = plan.values().collect();
        assert_eq!(distinct.len(), 6);
        // Stable regardless of input order.
        let mut rev = names;
        rev.reverse();
        assert_eq!(plan, plan_colors(&rev));
        // A single context keeps its hash colour.
        assert_eq!(plan_colors(&["x"])["x"], cluster_color("x"));
    }

    #[test]
    fn serves_optional_kinds_after_discovery() {
        use crate::Kind;
        let mut info = ClusterInfo::new(ClusterId::new("a"));
        assert_eq!(info.serves(Kind::Pod), Some(true));
        assert_eq!(info.serves(Kind::GitRepository), None);
        info.discovered = true;
        info.optional_kinds = vec![Kind::HelmRelease];
        // Custom kinds stay unknown until the background discovery has run.
        let custom = crate::custom::register("serves.orrery.dev", "Thing", "things", true);
        assert_eq!(info.serves(custom), None);
        info.custom_discovered = true;
        assert_eq!(info.serves(custom), Some(false));
        info.optional_kinds.push(custom);
        assert_eq!(info.serves(custom), Some(true));
        info.optional_kinds.pop();
        assert_eq!(info.serves(Kind::HelmRelease), Some(true));
        assert_eq!(info.serves(Kind::GitRepository), Some(false));
    }

    #[test]
    fn served_signature_follows_discovery() {
        use crate::Kind;
        let mut info = ClusterInfo::new(ClusterId::new("a"));
        let before = info.served_signature();
        info.discovered = true;
        let discovered = info.served_signature();
        assert_ne!(before, discovered);
        info.optional_kinds.push(Kind::HelmRelease);
        assert_ne!(discovered, info.served_signature());
        info.state = crate::SessionState::Live;
        let live = info.served_signature();
        info.pods = Some(3);
        assert_eq!(live, info.served_signature());
    }

    #[test]
    fn production_detection() {
        assert!(is_production("prod-eu-1"));
        assert!(is_production("gke_acme_PROD_cluster"));
        assert!(is_production("eks-production"));
        assert!(!is_production("staging-eu"));
        assert!(!is_production("kind-dev"));
    }
}
