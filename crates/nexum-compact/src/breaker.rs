//! Compaction breaker (backlog NX-049, spec §7.3).
//!
//! `MAX_CONSECUTIVE_FAILURES` consecutive **auto** failures → auto goes
//! NOOP (`hard` and manual stay active). The counter is reset on any
//! successful compaction (auto, forced, or manual). The state is persisted
//! by the engine (`compaction_state`): it **survives a crash**.

/// Number of consecutive auto failures before auto goes NOOP.
pub const MAX_CONSECUTIVE_FAILURES: u32 = 3;

/// State of the breaker (one counter — persistence is on the engine side).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Breaker {
    /// Consecutive auto failures (0..=MAX_CONSECUTIVE_FAILURES and beyond).
    pub consecutive_failures: u32,
}

impl Breaker {
    /// Is auto NOOP? (`hard` and manual do not consult this flag — they
    /// bypass the breaker, spec §7.3.)
    #[must_use]
    pub fn is_auto_open(&self) -> bool {
        self.consecutive_failures >= MAX_CONSECUTIVE_FAILURES
    }

    /// Records an auto failure; returns `true` if the breaker just opened
    /// (the transition to NOOP is notifiable).
    pub fn record_failure(&mut self) -> bool {
        self.consecutive_failures += 1;
        self.consecutive_failures == MAX_CONSECUTIVE_FAILURES
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// NX-049: 3 consecutive failures open the breaker.
    #[test]
    fn opens_after_three_consecutive_failures() {
        let mut b = Breaker::default();
        assert!(!b.is_auto_open());
        assert!(!b.record_failure());
        assert!(!b.record_failure());
        assert!(b.record_failure());
        assert!(b.is_auto_open());
    }

    /// The counter goes beyond 3 (auto stays open, no underflow).
    #[test]
    fn counter_keeps_counting_when_open() {
        let mut b = Breaker::default();
        for _ in 0..MAX_CONSECUTIVE_FAILURES + 2 {
            b.record_failure();
        }
        assert!(b.is_auto_open());
        assert_eq!(b.consecutive_failures, MAX_CONSECUTIVE_FAILURES + 2);
    }
}
