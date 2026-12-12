//! Déclenchement warn/auto/hard (backlog NX-047, spec §7.3).
//!
//! **La mesure API prime, l'estimation fait office de filet** : la pression
//! est le maximum des deux. L'estimation ne sert jamais à se déclarer « sous
//! le seuil » pour éviter la compaction — elle ne peut qu'ajouter de la
//! pression.

use crate::threshold::Thresholds;

/// Décision de déclenchement pour l'état courant du contexte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionAction {
    /// Sous le seuil warn.
    None,
    /// Notification client + signal au modèle (donnée, pas injonction).
    Warn,
    /// Compaction automatique (soumise au breaker).
    Auto,
    /// Compaction forcée — bypasse le breaker.
    Hard,
}

/// Évalue la pression du contexte contre les seuils.
///
/// `measured` : derniers tokens d'entrée mesurés par l'API (si dispo) ;
/// `estimated` : estimation du contexte courant (filet, peut être en avance
/// sur la mesure).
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

    /// NX-047 : la mesure API prime.
    #[test]
    fn measured_takes_precedence() {
        let t = th(200_000); // warn 147k, auto 167k, hard 177k
        // Mesure au-dessus de auto, estimation basse (stale) → auto.
        assert_eq!(evaluate(Some(170_000), 100_000, &t), CompactionAction::Auto);
        // Mesure au-dessus de hard → hard, quelle que soit l'estimation.
        assert_eq!(evaluate(Some(180_000), 1, &t), CompactionAction::Hard);
    }

    /// NX-047 : l'estimation est un filet — elle déclenche tôt.
    #[test]
    fn estimated_is_a_safety_net() {
        let t = th(200_000);
        // Pas encore de mesure, estimation au-dessus de auto → auto.
        assert_eq!(evaluate(None, 170_000, &t), CompactionAction::Auto);
        // Mesure basse + estimation haute → auto (jamais « sous le seuil »).
        assert_eq!(evaluate(Some(100_000), 168_000, &t), CompactionAction::Auto);
    }

    /// L'estimation ne peut jamais *abaisser* la décision.
    #[test]
    fn estimated_never_suppresses() {
        let t = th(200_000);
        assert_eq!(evaluate(Some(150_000), 0, &t), CompactionAction::Warn);
        assert_eq!(evaluate(Some(150_000), 140_000, &t), CompactionAction::Warn);
        assert_eq!(evaluate(Some(167_000), 0, &t), CompactionAction::Auto);
    }

    /// Sous warn : aucune action.
    #[test]
    fn below_warn_is_none() {
        let t = th(200_000);
        assert_eq!(evaluate(Some(100_000), 100_000, &t), CompactionAction::None);
        assert_eq!(evaluate(None, 146_999, &t), CompactionAction::None);
    }

    /// Aux frontières exactes : le seuil inclus déclenche.
    #[test]
    fn boundaries_inclusive() {
        let t = th(200_000);
        assert_eq!(evaluate(None, t.warn, &t), CompactionAction::Warn);
        assert_eq!(evaluate(None, t.auto, &t), CompactionAction::Auto);
        assert_eq!(evaluate(None, t.hard, &t), CompactionAction::Hard);
    }
}
