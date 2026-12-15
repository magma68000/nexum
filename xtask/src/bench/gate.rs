//! Logique du gate de régression : seuils par classe + double garde IQR.
//!
//! Le ±5 % documentaire unique (dérive doc/code identifiée par l'audit) est
//! remplacé par des seuils par classe de scénario, adaptés à la variabilité
//! de chaque mécanisme de mesure :
//! - `in_process` (crates liées, déterministe) : ×1.10 ;
//! - `process` (spawn du binaire, Defender/page cache) : ×1.25 ;
//! - `pty` (ConPTY/ptmx, OS) : ×1.50.
//!
//! Les scénarios dont la variabilité inter-run mesurée dépasse le seuil de
//! classe reçoivent une surcharge explicite ([`SCENARIO_THRESHOLD_OVERRIDES`])
//! plutôt qu'un relèvement global de la classe.
//!
//! Double garde : régression seulement si Δ > seuil **et** Δ >
//! `max(2·IQR_baseline, 1 %·baseline)` — une baseline elle-même bruitée ne
//! déclenche pas, une baseline stable détecte au-delà du bruit minimal.

/// Classe de scénario (détermine le seuil de régression).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BenchClass {
    /// Scénario in-process (xtask lie les crates du workspace).
    InProcess,
    /// Scénario par spawn du binaire `nexum`.
    Process,
    /// Scénario PTY (coût OS dominant, plus bruité).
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

/// Seuils par défaut, calibrés sur la campagne de variabilité Windows V1
/// (voir docs/performance/PERFORMANCE_GATES.md).
pub const DEFAULT_THRESHOLDS: Thresholds = Thresholds {
    in_process: 1.10,
    process: 1.25,
    pty: 1.50,
};

/// Surcharges de seuil par scénario, calibrées sur la variabilité inter-run
/// observée (3 runs de référence + 3 runs de contrôle) :
/// - `repo_map` : scan disque de 200 fichiers, dérive inter-run jusqu'à
///   +18,7 % ;
/// - `redact_1mb` : mesure ~1,7 ms, dérive inter-run jusqu'à +21,9 %
///   (fréquence CPU / ordonnanceur).
///
/// Le seuil de classe reste le défaut : ces surcharges ne s'appliquent
/// qu'aux scénarios nommés.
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

    /// Seuil effectif d'un scénario : surcharge nominative si définie, sinon
    /// seuil de sa classe.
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
    /// Aucune baseline pour l'environnement courant (le callant décide :
    /// échec si `NEXUM_BENCH_REQUIRE_BASELINE=1`, sinon skip explicite).
    NoBaseline,
}

#[derive(Debug, Clone)]
pub struct Decision {
    pub verdict: Verdict,
    pub current: f64,
    pub baseline: Option<f64>,
    pub delta_pct: Option<f64>,
}

/// Décide la régression pour un benchmark.
///
/// `base` = `(médiane baseline, IQR baseline)` ; `None` ⇒ `NoBaseline`.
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
        // baseline 100 ± 0 ; mesure 104 < 110 → passe.
        let d = decide(
            BenchClass::InProcess,
            "turn_simple",
            104.0,
            Some((100.0, 0.0)),
            &t(),
        );
        assert_eq!(d.verdict, Verdict::Pass);
        // mesure 95 → passe (gain).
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
        // baseline stable 100 ; mesure 110 > 110 ? non : 110 n'est pas > 110.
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
            "110 = exactement le seuil : passe"
        );
        // 111 → Δ 11 % > 10 % et > max(0, 1) → régression.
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
        // baseline 100, IQR 20 (bruitée) : mesure 125 → Δ 25 % > seuil 10 %
        // mais Δ 25 < max(2·20, 1) = 40 → pas de régression (bruit).
        let d = decide(
            BenchClass::InProcess,
            "turn_simple",
            125.0,
            Some((100.0, 20.0)),
            &t(),
        );
        assert_eq!(d.verdict, Verdict::Pass);
        // mesure 150 → Δ 50 > 40 → régression malgré le bruit.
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
        // même Δ, classes différentes : pty passe où in_process échoue.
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
        // 120 % de la baseline : échoue en in_process par défaut, passe sur
        // les scénarios bruyants surchargés à ×1.35.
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
        // Au-delà de la surcharge, la régression reste détectée.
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
