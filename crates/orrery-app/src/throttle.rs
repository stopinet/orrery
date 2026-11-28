//! A cached value that is rebuilt right away when what it depends on changes
//! (`key`, e.g. which graph nodes are open) and at most every so often when only
//! the store changed (`rev`), so busy clusters do not rebuild it every frame and
//! repaints that change neither (panning, zooming) reuse it.

use std::time::{Duration, Instant};

/// How often derived views (the graph, the causes card) may be rebuilt while
/// only the store changes.
pub const REBUILD_EVERY: Duration = Duration::from_secs(1);

pub struct Throttled<K, V> {
    every: Duration,
    entry: Option<Entry<K, V>>,
}

struct Entry<K, V> {
    key: K,
    rev: u64,
    at: Instant,
    value: V,
}

impl<K: PartialEq + Clone, V: Clone> Throttled<K, V> {
    pub fn new(every: Duration) -> Self {
        Self { every, entry: None }
    }

    /// The cached value, or `build()` when there is none, `key` differs, or
    /// `rev` differs and `every` has passed since the last build.
    pub fn get(&mut self, key: &K, rev: u64, now: Instant, build: impl FnOnce() -> V) -> V {
        if let Some(e) = &self.entry
            && e.key == *key
            && (e.rev == rev || now.duration_since(e.at) < self.every)
        {
            return e.value.clone();
        }
        let value = build();
        self.entry = Some(Entry {
            key: key.clone(),
            rev,
            at: now,
            value: value.clone(),
        });
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rebuilds_on_key_change_at_once_and_on_store_change_at_most_every_period() {
        let mut t: Throttled<u32, u32> = Throttled::new(Duration::from_secs(1));
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        let mut builds = 0;
        let mut get = |t: &mut Throttled<u32, u32>, key, rev, at| {
            t.get(&key, rev, at, || {
                builds += 1;
                builds
            })
        };
        assert_eq!(get(&mut t, 0, 1, ms(0)), 1);
        // Nothing changed (panning, zooming): reused.
        assert_eq!(get(&mut t, 0, 1, ms(5)), 1);
        // The store changed, but too soon: reused.
        assert_eq!(get(&mut t, 0, 2, ms(300)), 1);
        // A node was opened: rebuilt at once, even right after a build.
        assert_eq!(get(&mut t, 7, 2, ms(310)), 2);
        assert_eq!(get(&mut t, 7, 3, ms(900)), 2);
        // The store changed and the period passed: rebuilt.
        assert_eq!(get(&mut t, 7, 3, ms(1400)), 3);
        // Time alone does not rebuild.
        assert_eq!(get(&mut t, 7, 3, ms(9000)), 3);
    }
}
