//! warn/auto/hard triggering (backlog NX-047, spec §7.3).
//!
//! **The API measurement takes precedence, the estimate is a safety net**:
//! the pressure is the maximum of the two. The estimate is never used to
//! declare "below the threshold" to avoid compaction — it can only add
//! pressure.

use crate::threshold::Thresholds;

/// Trigger decision for the current state of the context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionAction {
    /// Below the warn threshold.
    None,
    /// Client notification + signal to the model (data, not an injunction).
    Warn,
    /// Automatic compaction (subject to the breaker).
    Auto,
    /// Forced compaction — bypasses the breaker.
    Hard,
}

/// Evaluates the context pressure against the thresholds.
///
/// `measured`: last input tokens measured by the API (if available);
/// `estimated`: estimate of the current context (safety net, may be ahead
/// of the measurement).
#[must_use]
pub fn evaluate(measured: Option<u32>, estimated: u32, th: &Thresholds) -> CompactionAction {
    let pressure = measured.unwrap_or(0).max(estimated);
    if pressure >= th.hard {
        CompactionAction::Hard
    } else if pressure >= th.auto {
        CompactionAction::Auto
    } else if pressure >= th.warn {
        CompactionAction::Warn
    } else {
        CompactionAction::None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::threshold::compute_thresholds;

    fn th(window: u32) -> Thresholds {
        compute_thresholds(window, crate::threshold::DEFAULT_PCT)
    }

    /// NX-047: the API measurement takes precedence.
    #[test]
    fn measured_takes_precedence() {
        let t = th(200_000); // warn 147k, auto 167k, hard 177k
        // Measurement above auto, low (stale) estimate → auto.
        assert_eq!(evaluate(Some(170_000), 100_000, &t), CompactionAction::Auto);
        // Measurement above hard → hard, whatever the estimate.
        assert_eq!(evaluate(Some(180_000), 1, &t), CompactionAction::Hard);
    }

    /// NX-047: the estimate is a safety net — it triggers early.
    #[test]
    fn estimated_is_a_safety_net() {
        let t = th(200_000);
        // No measurement yet, estimate above auto → auto.
        assert_eq!(evaluate(None, 170_000, &t), CompactionAction::Auto);
        // Low measurement + high estimate → auto (never "below the threshold").
        assert_eq!(evaluate(Some(100_000), 168_000, &t), CompactionAction::Auto);
    }

    /// The estimate can never *lower* the decision.
    #[test]
    fn estimated_never_suppresses() {
        let t = th(200_000);
        assert_eq!(evaluate(Some(150_000), 0, &t), CompactionAction::Warn);
        assert_eq!(evaluate(Some(150_000), 140_000, &t), CompactionAction::Warn);
        assert_eq!(evaluate(Some(167_000), 0, &t), CompactionAction::Auto);
    }

    /// Below warn: no action.
    #[test]
    fn below_warn_is_none() {
        let t = th(200_000);
        assert_eq!(evaluate(Some(100_000), 100_000, &t), CompactionAction::None);
        assert_eq!(evaluate(None, 146_999, &t), CompactionAction::None);
    }

    /// At the exact boundaries: the included threshold triggers.
    #[test]
    fn boundaries_inclusive() {
        let t = th(200_000);
        assert_eq!(evaluate(None, t.warn, &t), CompactionAction::Warn);
        assert_eq!(evaluate(None, t.auto, &t), CompactionAction::Auto);
        assert_eq!(evaluate(None, t.hard, &t), CompactionAction::Hard);
    }
}
