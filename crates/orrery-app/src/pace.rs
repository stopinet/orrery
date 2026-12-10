//! How often a page may fetch again while what it shows keeps changing (a
//! workload's status is written many times during a rollout).

use std::time::{Duration, Instant};

use gpui_kit::{Context, Task};

/// The least time between two fetches of the Compare and Revisions tabs.
pub const REFETCH_EVERY: Duration = Duration::from_secs(2);

pub struct Pace {
    every: Duration,
    last: Option<Instant>,
    /// A repaint once the next fetch may start.
    wake: Option<Task<()>>,
}

impl Pace {
    pub fn new(every: Duration) -> Self {
        Self {
            every,
            last: None,
            wake: None,
        }
    }

    /// Whether a fetch may start now (and if so, records it as started);
    /// otherwise asks for a repaint once it may. `slot` finds this pace in
    /// the page.
    pub fn start<T: 'static>(
        &mut self,
        cx: &mut Context<T>,
        slot: fn(&mut T) -> &mut Pace,
    ) -> bool {
        let wait = self
            .last
            .map(|t| self.every.saturating_sub(t.elapsed()))
            .unwrap_or_default();
        if wait.is_zero() {
            self.last = Some(Instant::now());
            return true;
        }
        if self.wake.is_none() {
            self.wake = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(wait).await;
                let _ = this.update(cx, |page, cx| {
                    slot(page).wake = None;
                    cx.notify();
                });
            }));
        }
        false
    }

    /// Drops any scheduled wake timer (used when a tab becomes hidden).
    pub fn cancel(&mut self) {
        self.wake = None;
    }
}
