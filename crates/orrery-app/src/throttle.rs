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
    running: bool,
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
            running: false,
            _task: None,
            _wake: None,
        }
    }

    /// The key the last finished build was for, and its value (while a
    /// rebuild for a new key runs, the previous one is still returned); `None`
    /// until the first build finishes. Starts `build` on a background
    /// thread when none is running and `key` differs from the last build's, or
    /// `rev` does and `every` has passed since it started. `slot` finds this
    /// cache in the page, for storing the result.
    pub fn get<T: 'static>(
        &mut self,
        key: &K,
        rev: u64,
        cx: &mut Context<T>,
        slot: fn(&mut T) -> &mut Self,
        build: impl FnOnce() -> V + Send + 'static,
    ) -> Option<(K, V)> {
        if self.due(key, rev, Instant::now()) {
            self.start(key, rev, Instant::now());
            let job = cx.background_executor().spawn(async move { build() });
            let key = key.clone();
            self._task = Some(cx.spawn(async move |this, cx| {
                let value = job.await;
                let _ = this.update(cx, |page, cx| {
                    slot(page).finish(key, value);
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
        (!self.running && k == key && *r != rev)
            .then(|| self.every.saturating_sub(now.duration_since(*at)))
    }

    fn value(&self) -> Option<(K, V)> {
        self.done.clone()
    }

    /// Whether a build for `key` at store revision `rev` should start at `now`.
    fn due(&self, key: &K, rev: u64, now: Instant) -> bool {
        !self.running
            && self.started.as_ref().is_none_or(|(k, r, at)| {
                k != key || (*r != rev && now.duration_since(*at) >= self.every)
            })
    }

    fn start(&mut self, key: &K, rev: u64, now: Instant) {
        self.started = Some((key.clone(), rev, now));
        self.running = true;
    }

    fn finish(&mut self, key: K, value: V) {
        self.done = Some((key, value));
        self.running = false;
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
                t.start(&key, rev, at);
                builds += 1;
                t.finish(key, builds);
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
    fn shows_the_last_value_while_one_builds_and_starts_one_at_a_time() {
        let mut t: Throttled<u32, &str> = Throttled::new(Duration::from_secs(1));
        let now = Instant::now();
        assert!(t.due(&0, 1, now));
        t.start(&0, 1, now);
        // Nothing to show yet, and no second build while the first runs.
        assert_eq!(t.value(), None);
        assert!(!t.due(&5, 1, now));
        t.finish(0, "first");
        assert_eq!(t.value(), Some((0, "first")));
        // A new key: the old value stays up, with the key it was built for.
        assert!(t.due(&5, 1, now));
        t.start(&5, 1, now);
        assert_eq!(t.value(), Some((0, "first")));
        t.finish(5, "second");
        assert_eq!(t.value(), Some((5, "second")));
        assert!(!t.due(&5, 1, now));
    }
}
