//! Lifecycle for the experimental Jitter-seeded legacy DRBG (QEMU fixture).
//! Pure state machine so host tests can exercise expiry and fail-closed paths.
//! No clock access and no source I/O here.

/// Default request budget and state age before a reseed is required.
pub(crate) const DEFAULT_WINDOW: u64 = 1 << 16;
pub(crate) const DEFAULT_MAX_AGE_MS: u64 = 30_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Access {
    Granted,
    Expired,
    Failed,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Lifecycle {
    window: u64,
    max_age_ms: u64,
    seeded_ms: u64,
    requests: u64,
    failed: bool,
}

impl Lifecycle {
    pub(crate) fn new(now_ms: u64, window: u64, max_age_ms: u64) -> Self {
        Self { window, max_age_ms, seeded_ms: now_ms, requests: 0, failed: false }
    }

    /// Never serve state after the request budget or age limit. Once failed
    /// the state stays unavailable until the machine restarts.
    pub(crate) fn access(&mut self, now_ms: u64) -> Access {
        if self.failed { return Access::Failed; }
        if self.expired(now_ms) { return Access::Expired; }
        self.requests += 1;
        Access::Granted
    }

    pub(crate) fn expired(&self, now_ms: u64) -> bool {
        self.requests >= self.window
            || now_ms.saturating_sub(self.seeded_ms) >= self.max_age_ms
    }

    pub(crate) fn reseed_due(&self, now_ms: u64) -> bool {
        !self.failed && self.expired(now_ms)
    }

    pub(crate) fn reseeded(&mut self, now_ms: u64) {
        if self.failed { return; }
        self.seeded_ms = now_ms;
        self.requests = 0;
    }

    pub(crate) fn fail(&mut self) {
        self.failed = true;
    }

    pub(crate) fn healthy(&self) -> bool {
        !self.failed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serves_only_within_window_and_then_requires_reseed() {
        let mut l = Lifecycle::new(100, 3, 1_000);
        assert_eq!(l.access(100), Access::Granted);
        assert_eq!(l.access(101), Access::Granted);
        assert_eq!(l.access(102), Access::Granted);
        assert!(l.reseed_due(102));
        assert!(l.reseed_due(103));
        assert_eq!(l.access(103), Access::Expired);
        l.reseeded(104);
        assert!(!l.reseed_due(104));
        assert_eq!(l.access(104), Access::Granted);
    }

    #[test]
    fn age_limit_expires_state_even_with_unused_budget() {
        let mut l = Lifecycle::new(50, 100, 25);
        assert_eq!(l.access(74), Access::Granted);
        assert!(!l.reseed_due(74));
        assert!(l.reseed_due(75));
        assert_eq!(l.access(75), Access::Expired);
        // Clock moving backwards is treated as zero elapsed time, never expired.
        assert!(!l.expired(10));
        l.reseeded(20);
        assert!(!l.reseed_due(20));
        assert_eq!(l.access(44), Access::Granted);
        assert!(l.expired(45));
    }

    #[test]
    fn failure_is_permanent_and_blocks_reseed_and_access() {
        let mut l = Lifecycle::new(0, 1, 10);
        l.fail();
        assert!(!l.healthy());
        assert_eq!(l.access(0), Access::Failed);
        assert!(!l.reseed_due(100));
        l.reseeded(5);
        assert_eq!(l.access(5), Access::Failed);
    }

    #[test]
    fn zero_window_never_grants() {
        let mut l = Lifecycle::new(0, 0, 1_000);
        assert_eq!(l.access(0), Access::Expired);
        assert!(l.reseed_due(0));
    }
}
