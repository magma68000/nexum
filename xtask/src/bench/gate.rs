//! Regression gate logic: per-class thresholds + double IQR guard.
//!
//! The single documentary ±5 % (doc/code drift identified by the audit) is
//! replaced by per-scenario-class thresholds adapted to the variability of
//! each measurement mechanism:
//! - `in_process` (linked crates, deterministic): ×1.10;
//! - `process` (binary spawn, Defender/page cache): ×1.25;
//! - `pty` (ConPTY/ptmx, OS): ×1.50.
//!
//! Scenarios whose measured inter-run variability exceeds the class threshold
//! receive an explicit override ([`SCENARIO_THRESHOLD_OVERRIDES`]) rather than
//! a global class increase.
//!
//! Double guard: a regression is declared only if Δ > threshold **and** Δ >
//! `max(2·IQR_baseline, 1 %·baseline)` — a noisy baseline does not trigger,
//! a stable baseline detects beyond the minimal noise floor.

/// Scenario class (determines the regression threshold).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BenchClass {
    /// In-process scenario (xtask links the workspace crates).
    InProcess,
    /// Scenario spawning the `nexum` binary.
    Process,
    /// PTY scenario (OS cost dominant, noisier).
    Pty,
}

impl BenchClass {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::InProcess => "in_process",
            Self::Process => "process",
            Self::Pty => "pty",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Thresholds {
    pub in_process: f64,
    pub process: f64,
    pub pty: f64,
}

/// Default thresholds, calibrated on the Windows V1 variability campaign
/// (see docs/performance/PERFORMANCE_GATES.md).
pub const DEFAULT_THRESHOLDS: Thresholds = Thresholds {
    in_process: 1.10,
    process: 1.25,
    pty: 1.50,
};

/// Per-scenario threshold overrides, calibrated on the observed inter-run
/// variability (3 reference runs + 3 control runs):
/// - `repo_map`: 200-file disk scan, inter-run drift up to +18.7 %;
/// - `redact_1mb`: measurement ~1.7 ms, inter-run drift up to +21.9 %
///   (CPU frequency / scheduler).
///
/// The class threshold remains the default: these overrides apply only to
/// the named scenarios.
pub const SCENARIO_THRESHOLD_OVERRIDES: &[(&str, f64)] =
    &[("repo_map", 1.35), ("redact_1mb", 1.35)];

impl Thresholds {
    #[must_use]
    pub fn for_class(&self, class: BenchClass) -> f64 {
        match class {
            BenchClass::InProcess => self.in_process,
            BenchClass::Process => self.process,
            BenchClass::Pty => self.pty,
        }
    }

    /// Effective threshold for a scenario: named override if defined, otherwise
    /// the scenario's class threshold.
    #[must_use]
    pub fn for_scenario(&self, class: BenchClass, name: &str) -> f64 {
        SCENARIO_THRESHOLD_OVERRIDES
            .iter()
            .find(|(n, _)| *n == name)
            .map_or_else(|| self.for_class(class), |(_, threshold)| *threshold)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    Regression,
    /// No baseline for the current environment (the caller decides:
    /// failure if `NEXUM_BENCH_REQUIRE_BASELINE=1`, otherwise explicit skip).
    NoBaseline,
}

#[derive(Debug, Clone)]
pub struct Decision {
    pub verdict: Verdict,
    pub current: f64,
    pub baseline: Option<f64>,
    pub delta_pct: Option<f64>,
}

/// Decides the regression for a benchmark.
///
/// `base` = `(baseline median, baseline IQR)`; `None` ⇒ `NoBaseline`.
#[must_use]
pub fn decide(
    class: BenchClass,
    name: &str,
    current: f64,
    base: Option<(f64, f64)>,
    thresholds: &Thresholds,
) -> Decision {
    let Some((baseline, iqr)) = base else {
        return Decision {
            verdict: Verdict::NoBaseline,
            current,
            baseline: None,
            delta_pct: None,
        };
    };
    let delta_pct = (current - baseline) / baseline * 100.0;
    let threshold = thresholds.for_scenario(class, name);
    let noise_floor = (2.0 * iqr).max(baseline * 0.01);
    let is_regression = current > baseline * threshold && (current - baseline) > noise_floor;
    Decision {
        verdict: if is_regression {
            Verdict::Regression
        } else {
            Verdict::Pass
        },
        current,
        baseline: Some(baseline),
        delta_pct: Some(delta_pct),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t() -> Thresholds {
        DEFAULT_THRESHOLDS
    }

    #[test]
    fn no_baseline() {
        let d = decide(BenchClass::InProcess, "turn_simple", 100.0, None, &t());
        assert_eq!(d.verdict, Verdict::NoBaseline);
        assert!(d.baseline.is_none());
    }

    #[test]
    fn stable_within_threshold_passes() {
        // baseline 100 ± 0; measurement 104 < 110 → passes.
        let d = decide(
            BenchClass::InProcess,
            "turn_simple",
            104.0,
            Some((100.0, 0.0)),
            &t(),
        );
        assert_eq!(d.verdict, Verdict::Pass);
        // measurement 95 → passes (improvement).
        let d = decide(
            BenchClass::InProcess,
            "turn_simple",
            95.0,
            Some((100.0, 0.0)),
            &t(),
        );
        assert_eq!(d.verdict, Verdict::Pass);
        assert!(d.delta_pct.unwrap() < 0.0);
    }

    #[test]
    fn regression_beyond_threshold_fails() {
        // stable baseline 100; measurement 110 > 110? no: 110 is not > 110.
        let d = decide(
            BenchClass::InProcess,
            "turn_simple",
            110.0,
            Some((100.0, 0.0)),
            &t(),
        );
        assert_eq!(
            d.verdict,
            Verdict::Pass,
            "110 = exactly the threshold: passes"
        );
        // 111 → Δ 11 % > 10 % and > max(0, 1) → regression.
        let d = decide(
            BenchClass::InProcess,
            "turn_simple",
            111.0,
            Some((100.0, 0.0)),
            &t(),
        );
        assert_eq!(d.verdict, Verdict::Regression);
    }

    #[test]
    fn noisy_baseline_guard() {
        // baseline 100, IQR 20 (noisy): measurement 125 → Δ 25 % > threshold 10 %
        // but Δ 25 < max(2·20, 1) = 40 → not a regression (noise).
        let d = decide(
            BenchClass::InProcess,
            "turn_simple",
            125.0,
            Some((100.0, 20.0)),
            &t(),
        );
        assert_eq!(d.verdict, Verdict::Pass);
        // measurement 150 → Δ 50 > 40 → regression despite noise.
        let d = decide(
            BenchClass::InProcess,
            "turn_simple",
            150.0,
            Some((100.0, 20.0)),
            &t(),
        );
        assert_eq!(d.verdict, Verdict::Regression);
    }

    #[test]
    fn thresholds_by_class() {
        // same Δ, different classes: pty passes where in_process fails.
        let d = decide(
            BenchClass::InProcess,
            "turn_simple",
            124.0,
            Some((100.0, 0.0)),
            &t(),
        );
        assert_eq!(d.verdict, Verdict::Regression);
        let d = decide(
            BenchClass::Pty,
            "turn_shell",
            124.0,
            Some((100.0, 0.0)),
            &t(),
        );
        assert_eq!(d.verdict, Verdict::Pass, "124 < 150 (pty)");
    }

    #[test]
    fn scenario_overrides_apply_only_to_named_scenarios() {
        // 120 % of baseline: fails in_process by default, passes on
        // noisy scenarios overridden to ×1.35.
        assert_eq!(
            decide(
                BenchClass::InProcess,
                "turn_simple",
                120.0,
                Some((100.0, 0.0)),
                &t()
            )
            .verdict,
            Verdict::Regression
        );
        assert_eq!(
            decide(
                BenchClass::InProcess,
                "repo_map",
                120.0,
                Some((100.0, 0.0)),
                &t()
            )
            .verdict,
            Verdict::Pass
        );
        // Beyond the override, the regression is still detected.
        assert_eq!(
            decide(
                BenchClass::InProcess,
                "repo_map",
                136.0,
                Some((100.0, 0.0)),
                &t()
            )
            .verdict,
            Verdict::Regression
        );
    }
}
