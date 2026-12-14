//! Breaker de compaction (backlog NX-049, spec §7.3).
//!
//! `MAX_CONSECUTIVE_FAILURES` échecs **auto** consécutifs → l'auto passe en
//! NOOP (le `hard` et le manuel restent actifs). Le compteur se réinitialise
//! sur toute compaction réussie (auto, forcée ou manuelle). L'état est
//! persisté par le moteur (`compaction_state`) : il **survit au crash**.

/// Nombre d'échecs auto consécutifs avant NOOP de l'auto.
pub const MAX_CONSECUTIVE_FAILURES: u32 = 3;

/// État du breaker (un compteur — la persistance est côté moteur).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Breaker {
    /// Échecs auto consécutifs (0..=MAX_CONSECUTIVE_FAILURES et au-delà).
    pub consecutive_failures: u32,
}

impl Breaker {
    /// L'auto est-elle NOOP ? (le `hard` et le manuel ne consultent pas ce
    /// drapeau — ils bypasent le breaker, spec §7.3.)
    #[must_use]
    pub fn is_auto_open(&self) -> bool {
        self.consecutive_failures >= MAX_CONSECUTIVE_FAILURES
    }

    /// Enregistre un échec auto ; renvoie `true` si le breaker vient
    /// d'ouvrir (le passage à NOOP est notifiable).
    pub fn record_failure(&mut self) -> bool {
        self.consecutive_failures += 1;
        self.consecutive_failures == MAX_CONSECUTIVE_FAILURES
    }

    /// Réinitialise le compteur (compaction réussie : auto, forcée ou
    /// manuelle).
    pub fn record_success(&mut self) {
        self.consecutive_failures = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// NX-049 : 3 échecs consécutifs ouvrent le breaker.
    #[test]
    fn opens_after_three_consecutive_failures() {
        let mut b = Breaker::default();
        assert!(!b.is_auto_open());
        assert!(!b.record_failure());
        assert!(!b.record_failure());
        assert!(b.record_failure());
        assert!(b.is_auto_open());
    }

    /// NX-049 : une compaction réussie (forcée ou manuelle) réinitialise.
    #[test]
    fn success_resets_the_counter() {
        let mut b = Breaker::default();
        for _ in 0..MAX_CONSECUTIVE_FAILURES {
            b.record_failure();
        }
        assert!(b.is_auto_open());
        b.record_success();
        assert!(!b.is_auto_open());
        // Et l'auto repart d'un compteur frais.
        assert!(!b.record_failure());
    }

    /// Le compteur dépasse 3 (l'auto reste ouverte, pas de sous-débordement).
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
