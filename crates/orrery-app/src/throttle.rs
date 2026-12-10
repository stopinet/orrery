//! A derived value (a graph, the causes card, the Flux overview rows) built on a
//! background thread: rebuilt as soon as what it depends on changes (`key`, e.g.
//! which graph nodes are open) and at most every so often when only the store
//! changed (`rev`), so busy clusters do not rebuild it every frame and repaints
//! that change neither (panning, zooming) reuse it. The page keeps showing the
//! last value while the next one builds, so a large cluster never stalls a
//! frame.

use std::time::{Duration, Instant};

use gpui_kit::gpui::{Context, Task};

/// How often derived views may be rebuilt while only the store changes.
pub const REBUILD_EVERY: Duration = Duration::from_secs(1);

pub struct Throttled<K, V> {
    every: Duration,
    /// The last finished build and the key it was built for.
    done: Option<(K, V)>,
    /// Key, store revision and time of the last build started.
    started: Option<(K, u64, Instant)>,
    /// Number of builds started; the last one is the one that counts.
    generation: u64,
    /// The generation of the last build started, while it runs.
    running: Option<u64>,
    /// Replaced (which cancels it) when a newer build starts.
    _task: Option<Task<()>>,
    /// A repaint once a skipped store change may be built.
    _wake: Option<Task<()>>,
}

impl<K, V> Throttled<K, V>
where
    K: PartialEq + Clone + 'static,
    V: Clone + Send + 'static,
{
    pub fn new(every: Duration) -> Self {
        Self {
            every,
            done: None,
            started: None,
            generation: 0,
            running: None,
            _task: None,
            _wake: None,
        }
    }

    /// The key the last finished build was for, and its value (while a
    /// rebuild for a new key runs, the previous one is still returned); `None`
    /// until the first build finishes. Starts `build` on a background thread
    /// when `key` differs from the last build's (at once, dropping the result
    /// of one still running for an older key), or when `rev` does, none is
    /// running and `every` has passed since the last started. `slot` finds
    /// this cache in the page, for storing the result.
    pub fn get<T: 'static>(
        &mut self,
        key: &K,
        rev: u64,
        cx: &mut Context<T>,
        slot: fn(&mut T) -> &mut Self,
        build: impl FnOnce() -> V + Send + 'static,
    ) -> Option<(K, V)> {
        if self.due(key, rev, Instant::now()) {
            let generation = self.start(key, rev, Instant::now());
            let job = cx.background_executor().spawn(async move {
                // A build that panics must not leave the cache waiting for it.
                let built = std::panic::catch_unwind(std::panic::AssertUnwindSafe(build));
                if built.is_err() {
                    tracing::error!("building a derived view panicked");
                }
                built.ok()
            });
            let key = key.clone();
            self._task = Some(cx.spawn(async move |this, cx| {
                let value = job.await;
                let _ = this.update(cx, |page, cx| {
                    slot(page).finish(generation, key, value);
                    cx.notify();
                });
            }));
        } else if let Some(wait) = self.wait(key, rev, Instant::now())
            && self._wake.is_none()
        {
            // The store changed too soon after the last build: come back when
            // it may be rebuilt, even if nothing repaints the page before then.
            self._wake = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(wait).await;
                let _ = this.update(cx, |page, cx| {
                    slot(page)._wake = None;
                    cx.notify();
                });
            }));
        }
        self.value()
    }

    /// How long until a build for a store change already seen may start.
    fn wait(&self, key: &K, rev: u64, now: Instant) -> Option<Duration> {
        let (k, r, at) = self.started.as_ref()?;
        (self.running.is_none() && k == key && *r != rev)
            .then(|| self.every.saturating_sub(now.duration_since(*at)))
    }

    fn value(&self) -> Option<(K, V)> {
        self.done.clone()
    }

    /// Whether a build for `key` at store revision `rev` should start at `now`.
    fn due(&self, key: &K, rev: u64, now: Instant) -> bool {
        self.started.as_ref().is_none_or(|(k, r, at)| {
            k != key
                || (self.running.is_none() && *r != rev && now.duration_since(*at) >= self.every)
        })
    }

    /// Records a build starting; returns its generation.
    fn start(&mut self, key: &K, rev: u64, now: Instant) -> u64 {
        self.started = Some((key.clone(), rev, now));
        self.generation += 1;
        self.running = Some(self.generation);
        self.generation
    }

    /// Cancels any in-flight background rebuild or pending wake timer while
    /// keeping the last finished value cached (used when a panel is hidden).
    pub fn cancel(&mut self) {
        if self.running.take().is_some() {
            // Allow the next `get` when visible again to start fresh for the
            // latest store revision instead of assuming the cancelled build ran.
            self.started = None;
        }
        self._task = None;
        self._wake = None;
    }

    /// A build finished: kept if it is the last one started (an older one
    /// would replace newer state); `None` when it failed.
    fn finish(&mut self, generation: u64, key: K, value: Option<V>) {
        if self.running == Some(generation) {
            self.running = None;
            if let Some(value) = value {
                self.done = Some((key, value));
            }
        }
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
        // What a frame at `at` shows, the build (if one starts) finishing at once.
        let mut frame = |t: &mut Throttled<u32, u32>, key, rev, at| {
            if t.due(&key, rev, at) {
                let g = t.start(&key, rev, at);
                builds += 1;
                t.finish(g, key, Some(builds));
            }
            t.value().map(|(_, v)| v)
        };
        assert_eq!(frame(&mut t, 0, 1, ms(0)), Some(1));
        // Nothing changed (panning, zooming): reused.
        assert_eq!(frame(&mut t, 0, 1, ms(5)), Some(1));
        // The store changed, but too soon: reused.
        assert_eq!(frame(&mut t, 0, 2, ms(300)), Some(1));
        // A node was opened: rebuilt at once, even right after a build.
        assert_eq!(frame(&mut t, 7, 2, ms(310)), Some(2));
        assert_eq!(frame(&mut t, 7, 3, ms(900)), Some(2));
        // The store changed and the period passed: rebuilt.
        assert_eq!(frame(&mut t, 7, 3, ms(1400)), Some(3));
        // A change too soon says when to come back for it.
        assert_eq!(t.wait(&7, 4, ms(1700)), Some(Duration::from_millis(700)));
        assert_eq!(t.wait(&7, 3, ms(1700)), None);
        // Time alone does not rebuild.
        assert_eq!(frame(&mut t, 7, 3, ms(9000)), Some(3));
    }

    #[test]
    fn shows_the_last_value_while_one_builds() {
        let mut t: Throttled<u32, &str> = Throttled::new(Duration::from_secs(1));
        let now = Instant::now();
        let later = now + Duration::from_secs(5);
        assert!(t.due(&0, 1, now));
        let g = t.start(&0, 1, now);
        // Nothing to show yet, and no second build for a store change while
        // the first runs.
        assert_eq!(t.value(), None);
        assert!(!t.due(&0, 2, later));
        t.finish(g, 0, Some("first"));
        assert_eq!(t.value(), Some((0, "first")));
        // A new key: the old value stays up, with the key it was built for.
        assert!(t.due(&5, 1, now));
        let g = t.start(&5, 1, now);
        assert_eq!(t.value(), Some((0, "first")));
        t.finish(g, 5, Some("second"));
        assert_eq!(t.value(), Some((5, "second")));
        assert!(!t.due(&5, 1, now));
    }

    #[test]
    fn a_new_key_does_not_wait_for_a_running_build() {
        let mut t: Throttled<u32, &str> = Throttled::new(Duration::from_secs(1));
        let now = Instant::now();
        let old = t.start(&0, 1, now);
        // A node opened while the store-triggered build runs: built at once.
        assert!(t.due(&1, 1, now));
        let new = t.start(&1, 1, now);
        // The older build finishing late does not replace anything.
        t.finish(old, 0, Some("old"));
        assert_eq!(t.value(), None);
        assert!(!t.due(&1, 2, now + Duration::from_secs(5)), "still running");
        t.finish(new, 1, Some("new"));
        assert_eq!(t.value(), Some((1, "new")));
    }

    #[test]
    fn a_failed_build_does_not_stop_later_ones() {
        let mut t: Throttled<u32, &str> = Throttled::new(Duration::from_secs(1));
        let now = Instant::now();
        let g = t.start(&0, 1, now);
        t.finish(g, 0, None);
        assert_eq!(t.value(), None);
        // Not again for the same state, but on the next store change.
        assert!(!t.due(&0, 1, now + Duration::from_secs(5)));
        assert!(t.due(&0, 2, now + Duration::from_secs(5)));
    }

    #[test]
    fn cancel_preserves_done_value_and_re_enables_interrupted_build() {
        let mut t: Throttled<u32, &str> = Throttled::new(Duration::from_secs(1));
        let now = Instant::now();
        let g1 = t.start(&0, 1, now);
        t.finish(g1, 0, Some("first"));
        // Start a second build and cancel it before it finishes.
        let g2 = t.start(&0, 2, now + Duration::from_secs(2));
        t.cancel();
        assert_eq!(t.value(), Some((0, "first")));
        // Late finish from the cancelled build is ignored.
        t.finish(g2, 0, Some("stale"));
        assert_eq!(t.value(), Some((0, "first")));
        // Next check is immediately due since the build was cancelled.
        assert!(t.due(&0, 2, now + Duration::from_secs(2)));
    }
}
