//! nexum-verify — Critères de complétion, vérification unique (M5).
//!
//! Couche **Score** (hors-ligne, pure) : KPI (`NX-075`), détection de
//! « fausse complétion » sur traces, comparaison A/B (`NX-076`). Le **Guard**
//! (vérification live dans la boucle de tour) vit dans `nexum-core::verification`
//! (spec §5.2 : le moteur doit l'exécuter, et `core` ne peut pas dépendre de
//! `verify`). Ce crate consomme des compteurs bruts et ne fait aucune I/O.

/// Compteurs bruts d'un corpus (fournis par le store ou les evals).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KpiRaw {
    /// Nombre total de tours terminés ou non.
    pub total_turns: u64,
    /// Tours finis `verified` (vérificateur pass).
    pub verified: u64,
    /// Tours finis `end_turn` (réponse sans outil).
    pub end_turn: u64,
    /// Tours finis `budget` (épuisement / mode objectif sans preuve).
    pub budget: u64,
    /// Tours annulés.
    pub cancelled: u64,
    /// Tours en erreur.
    pub error: u64,
    /// Tours encore en cours (`ended_at IS NULL`).
    pub in_progress: u64,
    /// Tokens consommés (somme `budgets.spent_tokens`).
    pub total_tokens: u64,
    /// Nombre de compactions.
    pub total_compactions: u64,
}

/// KPI (spec §11 / `NX-075`) : taux de succès, pass du vérificateur,
/// coût/tour, compactions, annulations.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Kpi {
    /// Nombre total de tours.
    pub total_turns: u64,
    /// (end_turn + verified) / total.
    pub success_rate: f64,
    /// verified / (verified + budget) — `None` si aucune vérification n'a eu lieu.
    pub verifier_pass_rate: Option<f64>,
    /// Tokens par tour.
    pub cost_per_turn: f64,
    /// Nombre de compactions.
    pub total_compactions: u64,
    /// cancelled / total.
    pub cancel_rate: f64,
    /// Tours encore en cours (`ended_at IS NULL`) — reprise en attente.
    pub in_progress: u64,
}

impl Kpi {
    /// « Vert » pour l'audit : aucun tour en cours et, s'il y a des tours,
    /// un taux de succès strictement positif.
    #[must_use]
    pub fn is_green(&self) -> bool {
        self.in_progress == 0 && (self.total_turns == 0 || self.success_rate > 0.0)
    }
}

/// Calcule les KPI depuis les compteurs bruts (pur).
#[must_use]
pub fn compute_kpi(raw: &KpiRaw) -> Kpi {
    let total = raw.total_turns;
    let success = raw.verified.saturating_add(raw.end_turn);
    let success_rate = ratio(success, total);
    // Taux de pass du vérificateur : significatif seulement si une
    // vérification a eu lieu (turn `verified` ou `budget` issu d'un mode
    // objectif sans preuve).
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
// Eval A/B (règle 5 / NX-100, NX-076)
// --------------------------------------------------------------------------

/// Mesure d'un côté de l'A/B : score (0..=1) + coût (tokens).
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AbSide {
    /// Score agrégé (0..=1) : fraction de runs « réussis » (critère du corpus).
    pub score: f64,
    /// Coût total (tokens).
    pub cost: u64,
    /// Nombre de runs.
    pub runs: u64,
}

/// Rapport A/B (règle 5 / `NX-100`) : une structure mesurée **avec** et
/// **sans** sur le même corpus ; le rapport (score + coût) est archivé ; une
/// structure sans gain mesuré est retirée.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AbReport {
    /// Nom de la structure mesurée.
    pub structure: String,
    /// Mesure « avec la structure ».
    pub with: AbSide,
    /// Mesure « sans la structure ».
    pub without: AbSide,
    /// Horodatage (ms).
    pub created_at: i64,
}

impl AbReport {
    /// Gain mesuré (règle 5) : le score ne régresse pas **et** le coût ne
    /// augmente pas, avec au moins l'un des deux strictement amélioré.
    #[must_use]
    pub fn has_gain(&self) -> bool {
        let eps = 1e-9;
        let score_ok = self.with.score >= self.without.score - eps;
        let cost_ok = self.with.cost <= self.without.cost;
        let score_better = self.with.score > self.without.score + eps;
        let cost_better = self.with.cost < self.without.cost;
        score_ok && cost_ok && (score_better || cost_better)
    }

    /// Sérialise en JSON (pour l'archive `.nexum/ab/`).
    pub fn to_json(&self) -> serde_json::Value {
        // `AbReport` est garantie sérialisable ; `unwrap_or_default` évite
        // `expect` (lint workspace) sans masquer d'échec réel.
        serde_json::to_value(self).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Corpus vide → KPI nuls, pass du vérificateur `None`.
    #[test]
    fn empty_corpus() {
        let k = compute_kpi(&KpiRaw::default());
        assert_eq!(k.total_turns, 0);
        assert_eq!(k.success_rate, 0.0);
        assert!(k.verifier_pass_rate.is_none());
        assert!(k.is_green(), "corps vide = vert (rien en cours)");
    }

    /// Taux de succès et coût/tour.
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
        assert!((k.success_rate - 1.0).abs() < 1e-9, "10/10 réussis");
        assert!(
            (k.cost_per_turn - 100.0).abs() < 1e-9,
            "1000 tokens / 10 tours"
        );
    }

    /// Taux de pass du vérificateur : verified / (verified + budget).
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
        // Le budget est compté dans le dénominateur (fausse complétion).
        assert!(
            (k.success_rate - 0.6).abs() < 1e-9,
            "seuls verified+end_turn sont succès"
        );
    }

    /// Taux d'annulation.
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

    /// Compactions rapportées.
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

    /// A/B : gain si le score s'améliore à coût constant.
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

    /// A/B : gain si le coût baisse à score constant.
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

    /// A/B : pas de gain si le score régresse (même à moindre coût).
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

    /// A/B : pas de gain si rien ne s'améliore.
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

    /// A/B : sérialisation JSON stable (archivage).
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
