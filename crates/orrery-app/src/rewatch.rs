//! When a page re-declares the kinds it watches.
//!
//! Watches nobody declared for a while are stopped, so a visible page declares
//! its kinds again every 30 s (every sixth tick of the 5 s clock). Which kinds
//! some pages need depends on objects in the store (a Kustomization's
//! inventory, the nested objects below it), which may load after the page
//! opened: those pages declare again as soon as the buckets they work the
//! kinds out from change, rather than waiting for the next 30 s.

/// Ticks of the 5 s clock between keep-alive declarations.
const EVERY_TICKS: u64 = 6;

#[derive(Default)]
pub struct Rewatch {
    /// The tick of the last keep-alive.
    tick: Option<u64>,
    /// Fingerprint of the buckets the kinds were last worked out from.
    fingerprint: Option<u64>,
}

impl Rewatch {
    /// Whether to declare the watches now: on the first call, once on every
    /// sixth tick (the tick count stays the same across store changes in
    /// between, which must not each declare again), or when `fingerprint`
    /// changed. Pages whose kinds are fixed pass 0.
    pub fn due(&mut self, ticks: u64, fingerprint: u64) -> bool {
        let first = self.tick.is_none();
        let keep_alive = ticks.is_multiple_of(EVERY_TICKS) && self.tick != Some(ticks);
        let changed = self.fingerprint.is_some_and(|f| f != fingerprint);
        if keep_alive || first {
            self.tick = Some(ticks);
        }
        self.fingerprint = Some(fingerprint);
        first || keep_alive || changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn once_per_keep_alive_tick_and_when_the_store_changed() {
        let mut r = Rewatch::default();
        assert!(r.due(0, 1), "first");
        // Store changes while the tick count is still a multiple of six.
        assert!(!r.due(0, 1));
        assert!(!r.due(0, 1));
        assert!(!r.due(1, 1));
        assert!(!r.due(5, 1));
        assert!(r.due(6, 1), "keep-alive");
        assert!(!r.due(6, 1));
        // An object that decides the kinds loaded or changed.
        assert!(r.due(7, 2));
        assert!(!r.due(7, 2));
        assert!(r.due(12, 2));
        // Opened between keep-alive ticks: the first call still declares.
        let mut r = Rewatch::default();
        assert!(r.due(3, 0));
        assert!(!r.due(4, 0));
        assert!(r.due(6, 0));
    }
}
