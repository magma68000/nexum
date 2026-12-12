//! Seuils de compaction — **seuls dans tout le workspace** (règle 7, spec §7.3).
//!
//! `compute_thresholds` est une fonction pure : seuil par fenêtre, le terme
//! absolu est un **plafond** (combiné par `min`). La table de référence est
//! verrouillée par test (backlog NX-046).

/// Plafond de `max_output` du call de résumé.
pub const SUMMARY_RESERVE: u32 = 20_000;
/// Distance auto → effective.
pub const AUTOCOMPACT_BUF: u32 = 13_000;
/// Distance warn → auto.
pub const WARN_BUF: u32 = 20_000;
/// Distance auto → hard (minimum).
pub const HARD_BUF: u32 = 3_000;
/// Marge du call de résumé.
pub const SAFETY_MARGIN: u32 = 1_000;
/// Proportion de la fenêtre (configurable par session, 0.0..=1.0).
pub const DEFAULT_PCT: f32 = 0.85;

/// Seuils d'une fenêtre (tokens).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Thresholds {
    /// Notification client + signal au modèle (donnée, pas injonction).
    pub warn: u32,
    /// Compaction automatique.
    pub auto: u32,
    /// Compaction forcée (bypasse le breaker).
    pub hard: u32,
    /// Fenêtre effective (window − SUMMARY_RESERVE).
    pub effective: u32,
}

/// Calcule les seuils pour une fenêtre et une proportion (spec §7.3, Q1).
///
/// Invariants : `warn ≤ auto ≤ hard ≤ window` ; `hard ≥ auto + HARD_BUF`
/// dès que `auto + HARD_BUF ≤ window` (au-delà, `hard` est clampé à la
/// fenêtre — petites fenêtres).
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

    /// NX-046 : table de référence exacte (pct = 0.85).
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
                "table §7.3 violée pour window = {window}"
            );
        }
    }

    /// NX-046 : invariants de propriété sur un large échantillon.
    #[test]
    fn invariants_hold_for_sampled_windows() {
        let windows: [u32; 12] = [
            1_000, 8_000, 10_000, 16_384, 32_000, 64_000, 128_000, 200_000, 256_000, 512_000,
            1_000_000, 2_000_000,
        ];
        let pcts: [f32; 6] = [0.0, 0.25, 0.5, 0.85, 1.0, 2.0]; // 2.0 est clampé
        for &window in &windows {
            for &pct in &pcts {
                let t = compute_thresholds(window, pct);
                assert!(
                    t.warn <= t.auto && t.auto <= t.hard && t.hard <= window,
                    "invariant warn ≤ auto ≤ hard ≤ window violé (window={window}, pct={pct}) : {t:?}"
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

    /// La proportion est clampée à [0, 1].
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

    /// Fenêtre nulle : tout zéro, aucune panique.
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
