//! nexum-verify — completion criteria, single verification pass (M5).
//!
//! **Score** layer (offline, pure): KPI (`NX-075`), "false completion"
//! detection on traces, A/B comparison (`NX-076`). The **Guard** (live
//! verification inside the turn loop) lives in `nexum-core::verification`
//! (spec §5.2: the engine must run it, and `core` cannot depend on
//! `verify`). This crate consumes raw counters and does no I/O.

/// Raw counters of a corpus (provided by the store or the evals).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KpiRaw {
    /// Total number of turns, finished or not.
    pub total_turns: u64,
    /// Turns ended `verified` (verifier pass).
    pub verified: u64,
    /// Turns ended `end_turn` (answer with no tool).
    pub end_turn: u64,
    /// Turns ended `budget` (exhaustion / objective mode without evidence).
    pub budget: u64,
    /// Cancelled turns.
    pub cancelled: u64,
    /// Turns still in progress (`ended_at IS NULL`).
    pub in_progress: u64,
    /// Tokens consumed (sum of `budgets.spent_tokens`).
    pub total_tokens: u64,
    /// Number of compactions.
    pub total_compactions: u64,
}

/// KPI (spec §11 / `NX-075`): success rate, verifier pass, cost per turn,
/// compactions, cancellations.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Kpi {
    /// Total number of turns.
    pub total_turns: u64,
    /// (end_turn + verified) / total.
    pub success_rate: f64,
    /// verified / (verified + budget) — `None` if no verification took place.
    pub verifier_pass_rate: Option<f64>,
    /// Tokens per turn.
    pub cost_per_turn: f64,
    /// Number of compactions.
    pub total_compactions: u64,
    /// cancelled / total.
    pub cancel_rate: f64,
    /// Turns still in progress (`ended_at IS NULL`) — resume pending.
    pub in_progress: u64,
}

impl Kpi {
    /// "Green" for the audit: no turn in progress and, if there are turns,
    /// a strictly positive success rate.
    #[must_use]
    pub fn is_green(&self) -> bool {
        self.in_progress == 0 && (self.total_turns == 0 || self.success_rate > 0.0)
    }
}

/// Computes the KPI from the raw counters (pure).
#[must_use]
pub fn compute_kpi(raw: &KpiRaw) -> Kpi {
    let total = raw.total_turns;
    let success = raw.verified.saturating_add(raw.end_turn);
    let success_rate = ratio(success, total);
    // Verifier pass rate: only meaningful if a verification took place
    // (turn `verified`, or `budget` from an objective mode without evidence).
    let verifier_pass_rate = (raw.verified + raw.budget > 0)
        .then(|| ratio(raw.verified, raw.verified.saturating_add(raw.budget)));
    let cost_per_turn = if total > 0 {
        raw.total_tokens as f64 / total as f64
    } else {
        0.0
    };
    let cancel_rate = ratio(raw.cancelled, total);
    Kpi {
        total_turns: total,
        success_rate,
        verifier_pass_rate,
        cost_per_turn,
        total_compactions: raw.total_compactions,
        cancel_rate,
        in_progress: raw.in_progress,
    }
}

fn ratio(num: u64, den: u64) -> f64 {
    if den == 0 {
        0.0
    } else {
        num as f64 / den as f64
    }
}

// --------------------------------------------------------------------------
// A/B eval (rule 5 / NX-100, NX-076)
// --------------------------------------------------------------------------

/// Measurement of one side of the A/B: score (0..=1) + cost (tokens).
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AbSide {
    /// Aggregated score (0..=1): fraction of "successful" runs (corpus criterion).
    pub score: f64,
    /// Total cost (tokens).
    pub cost: u64,
    /// Number of runs.
    pub runs: u64,
}

/// A/B report (rule 5 / `NX-100`): a structure measured **with** and
/// **without** on the same corpus; the report (score + cost) is archived;
/// a structure without measured gain is removed.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AbReport {
    /// Name of the measured structure.
    pub structure: String,
    /// Measurement "with the structure".
    pub with: AbSide,
    /// Measurement "without the structure".
    pub without: AbSide,
    /// Timestamp (ms).
    pub created_at: i64,
}

impl AbReport {
    /// Measured gain (rule 5): the score does not regress **and** the cost
    /// does not increase, with at least one of the two strictly improved.
    #[must_use]
    pub fn has_gain(&self) -> bool {
        let eps = 1e-9;
        let score_ok = self.with.score >= self.without.score - eps;
        let cost_ok = self.with.cost <= self.without.cost;
        let score_better = self.with.score > self.without.score + eps;
        let cost_better = self.with.cost < self.without.cost;
        score_ok && cost_ok && (score_better || cost_better)
    }

    /// Serializes to JSON (for the `.nexum/ab/` archive).
    pub fn to_json(&self) -> serde_json::Value {
        // `AbReport` is guaranteed serializable; `unwrap_or_default` avoids
        // `expect` (workspace lint) without masking a real failure.
        serde_json::to_value(self).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Empty corpus → zero KPI, verifier pass `None`.
    #[test]
    fn empty_corpus() {
        let k = compute_kpi(&KpiRaw::default());
        assert_eq!(k.total_turns, 0);
        assert_eq!(k.success_rate, 0.0);
        assert!(k.verifier_pass_rate.is_none());
        assert!(k.is_green(), "empty corpus = green (nothing in progress)");
    }

    /// Success rate and cost per turn.
    #[test]
    fn success_and_cost() {
        let raw = KpiRaw {
            total_turns: 10,
            end_turn: 7,
            verified: 3,
            total_tokens: 1_000,
            ..Default::default()
        };
        let k = compute_kpi(&raw);
        assert!((k.success_rate - 1.0).abs() < 1e-9, "10/10 succeeded");
        assert!(
            (k.cost_per_turn - 100.0).abs() < 1e-9,
            "1000 tokens / 10 turns"
        );
    }

    /// Verifier pass rate: verified / (verified + budget).
    #[test]
    fn verifier_pass_rate() {
        let raw = KpiRaw {
            total_turns: 10,
            verified: 6,
            budget: 4,
            ..Default::default()
        };
        let k = compute_kpi(&raw);
        assert!((k.verifier_pass_rate.unwrap() - 0.6).abs() < 1e-9);
        // The budget is counted in the denominator (false completion).
        assert!(
            (k.success_rate - 0.6).abs() < 1e-9,
            "only verified+end_turn are successes"
        );
    }

    /// Cancellation rate.
    #[test]
    fn cancel_rate() {
        let raw = KpiRaw {
            total_turns: 10,
            cancelled: 2,
            end_turn: 8,
            ..Default::default()
        };
        let k = compute_kpi(&raw);
        assert!((k.cancel_rate - 0.2).abs() < 1e-9);
    }

    /// Reported compactions.
    #[test]
    fn compactions_reported() {
        let raw = KpiRaw {
            total_turns: 3,
            end_turn: 3,
            total_compactions: 5,
            ..Default::default()
        };
        assert_eq!(compute_kpi(&raw).total_compactions, 5);
    }

    /// A/B: gain if the score improves at constant cost.
    #[test]
    fn ab_gain_score_up() {
        let r = AbReport {
            structure: "guard".into(),
            with: AbSide {
                score: 0.9,
                cost: 100,
                runs: 10,
            },
            without: AbSide {
                score: 0.7,
                cost: 100,
                runs: 10,
            },
            created_at: 0,
        };
        assert!(r.has_gain());
    }

    /// A/B: gain if the cost drops at constant score.
    #[test]
    fn ab_gain_cost_down() {
        let r = AbReport {
            structure: "x".into(),
            with: AbSide {
                score: 0.8,
                cost: 80,
                runs: 10,
            },
            without: AbSide {
                score: 0.8,
                cost: 120,
                runs: 10,
            },
            created_at: 0,
        };
        assert!(r.has_gain());
    }

    /// A/B: no gain if the score regresses (even at lower cost).
    #[test]
    fn ab_no_gain_score_down() {
        let r = AbReport {
            structure: "x".into(),
            with: AbSide {
                score: 0.5,
                cost: 50,
                runs: 10,
            },
            without: AbSide {
                score: 0.8,
                cost: 120,
                runs: 10,
            },
            created_at: 0,
        };
        assert!(!r.has_gain());
    }

    /// A/B: no gain if nothing improves.
    #[test]
    fn ab_no_gain_equal() {
        let r = AbReport {
            structure: "x".into(),
            with: AbSide {
                score: 0.8,
                cost: 100,
                runs: 10,
            },
            without: AbSide {
                score: 0.8,
                cost: 100,
                runs: 10,
            },
            created_at: 0,
        };
        assert!(!r.has_gain());
    }

    /// A/B: stable JSON serialization (archiving).
    #[test]
    fn ab_json_roundtrip() {
        let r = AbReport {
            structure: "guard".into(),
            with: AbSide {
                score: 0.9,
                cost: 100,
                runs: 10,
            },
            without: AbSide {
                score: 0.7,
                cost: 100,
                runs: 10,
            },
            created_at: 42,
        };
        let v = r.to_json();
        assert_eq!(v["structure"], "guard");
        assert_eq!(v["with"]["score"], serde_json::json!(0.9));
        let back: AbReport = serde_json::from_value(v).unwrap();
        assert_eq!(back, r);
    }
}
