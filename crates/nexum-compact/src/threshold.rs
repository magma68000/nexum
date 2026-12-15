//! Compaction thresholds — **the only ones in the whole workspace** (rule 7,
//! spec §7.3).
//!
//! `compute_thresholds` is a pure function: thresholds per window, the
//! absolute term is a **ceiling** (combined by `min`). The reference table
//! is locked in by test (backlog NX-046).

/// Ceiling on the summary call's `max_output`.
pub const SUMMARY_RESERVE: u32 = 20_000;
/// Distance auto → effective.
pub const AUTOCOMPACT_BUF: u32 = 13_000;
/// Distance warn → auto.
pub const WARN_BUF: u32 = 20_000;
/// Distance auto → hard (minimum).
pub const HARD_BUF: u32 = 3_000;
/// Margin of the summary call.
pub const SAFETY_MARGIN: u32 = 1_000;
/// Proportion of the window (configurable per session, 0.0..=1.0).
pub const DEFAULT_PCT: f32 = 0.85;

/// Thresholds of a window (tokens).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Thresholds {
    /// Client notification + signal to the model (data, not an injunction).
    pub warn: u32,
    /// Automatic compaction.
    pub auto: u32,
    /// Forced compaction (bypasses the breaker).
    pub hard: u32,
    /// Effective window (window − SUMMARY_RESERVE).
    pub effective: u32,
}

/// Computes the thresholds for a window and a proportion (spec §7.3, Q1).
///
/// Invariants: `warn ≤ auto ≤ hard ≤ window`; `hard ≥ auto + HARD_BUF` as
/// soon as `auto + HARD_BUF ≤ window` (beyond that, `hard` is clamped to
/// the window — small windows).
#[must_use]
pub fn compute_thresholds(window: u32, pct: f32) -> Thresholds {
    let p = pct.clamp(0.0, 1.0);
    let effective = window.saturating_sub(SUMMARY_RESERVE);
    let proportional = (p * window as f32).round() as u32;
    let ceiling = effective.saturating_sub(AUTOCOMPACT_BUF);
    let auto = if ceiling > 0 {
        proportional.min(ceiling)
    } else {
        proportional
    };
    let warn = auto.saturating_sub(WARN_BUF);
    let hard = window.min(
        effective
            .saturating_sub(HARD_BUF)
            .max(auto.saturating_add(HARD_BUF)),
    );
    Thresholds {
        warn,
        auto,
        hard,
        effective,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// NX-046: exact reference table (pct = 0.85).
    #[test]
    fn reference_table_is_exact() {
        // (window, effective, warn, auto, hard)
        let table: &[(u32, u32, u32, u32, u32)] = &[
            (10_000, 0, 0, 8_500, 10_000),
            (32_000, 12_000, 7_200, 27_200, 30_200),
            (64_000, 44_000, 11_000, 31_000, 41_000),
            (128_000, 108_000, 75_000, 95_000, 105_000),
            (200_000, 180_000, 147_000, 167_000, 177_000),
            (256_000, 236_000, 197_600, 217_600, 233_000),
            (1_000_000, 980_000, 830_000, 850_000, 977_000),
        ];
        for &(window, effective, warn, auto, hard) in table {
            let t = compute_thresholds(window, DEFAULT_PCT);
            assert_eq!(
                (t.effective, t.warn, t.auto, t.hard),
                (effective, warn, auto, hard),
                "§7.3 table violated for window = {window}"
            );
        }
    }

    /// NX-046: property invariants on a large sample.
    #[test]
    fn invariants_hold_for_sampled_windows() {
        let windows: [u32; 12] = [
            1_000, 8_000, 10_000, 16_384, 32_000, 64_000, 128_000, 200_000, 256_000, 512_000,
            1_000_000, 2_000_000,
        ];
        let pcts: [f32; 6] = [0.0, 0.25, 0.5, 0.85, 1.0, 2.0]; // 2.0 is clamped
        for &window in &windows {
            for &pct in &pcts {
                let t = compute_thresholds(window, pct);
                assert!(
                    t.warn <= t.auto && t.auto <= t.hard && t.hard <= window,
                    "invariant warn ≤ auto ≤ hard ≤ window violated (window={window}, pct={pct}): {t:?}"
                );
                if t.auto.saturating_add(HARD_BUF) <= window {
                    assert!(
                        t.hard >= t.auto + HARD_BUF,
                        "hard < auto + HARD_BUF (window={window}, pct={pct}) : {t:?}"
                    );
                }
            }
        }
    }

    /// The proportion is clamped to [0, 1].
    #[test]
    fn pct_is_clamped() {
        assert_eq!(
            compute_thresholds(128_000, -1.0),
            compute_thresholds(128_000, 0.0)
        );
        assert_eq!(
            compute_thresholds(128_000, 5.0),
            compute_thresholds(128_000, 1.0)
        );
    }

    /// Zero window: everything zero, no panic.
    #[test]
    fn zero_window_is_safe() {
        let t = compute_thresholds(0, DEFAULT_PCT);
        assert_eq!(
            t,
            Thresholds {
                warn: 0,
                auto: 0,
                hard: 0,
                effective: 0
            }
        );
    }
}
