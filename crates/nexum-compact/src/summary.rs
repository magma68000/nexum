//! Call de résumé — paramètres purs (backlog NX-048, spec §7.3).
//!
//! Le call est exécuté par le moteur (provider dédié, thinking désactivé si
//! le provider le permet) ; ce module fournit la **formule du `max_output`
//! dynamique** et le **prompt structuré** (bloc d'analyse puis snapshot
//! d'état). Invariant budgétaire : `estimated_input + max_output ≤ window`.

use crate::threshold::{SAFETY_MARGIN, SUMMARY_RESERVE};

/// Plafond des instructions additionnelles (hooks) injectées dans le prompt.
pub const MAX_HOOK_INSTRUCTIONS_CHARS: u32 = 4_000;

/// `max_output_tokens` du call de résumé (spec §7.3, invariant budgétaire).
///
/// `min(SUMMARY_RESERVE, max(1, window − estimated_input − SAFETY_MARGIN))`
/// : `SUMMARY_RESERVE` est un **plafond**, pas un budget fixe — le résumé se
/// rétrécit sur les petites fenêtres (jusqu'à 1) au lieu de déborder.
#[must_use]
pub fn summary_max_output(estimated_input: u32, window: u32) -> u32 {
    let room = window
        .saturating_sub(estimated_input)
        .saturating_sub(SAFETY_MARGIN);
    SUMMARY_RESERVE.min(room.max(1))
}

/// Prompt du call de résumé : bloc d'analyse puis **snapshot d'état
/// structuré** (fichiers touchés, décisions, tâches ouvertes, état du swarm).
///
/// `previous_summary` : le résumé précédent (rolling — il forme le préfixe
/// stable, compatible cache KV) ; `extra_instructions` : hooks plafonnés à
/// [`MAX_HOOK_INSTRUCTIONS_CHARS`].
#[must_use]
pub fn summary_prompt(previous_summary: Option<&str>, extra_instructions: Option<&str>) -> String {
    let mut out = String::with_capacity(1_024);
    out.push_str(
        "Tu résumes l'historique d'une session d'agent de code pour compacter son \
         contexte. Produis d'abord un bloc d'analyse court (progression, \
         impasses, leçons), puis un snapshot d'état structuré.\n\n",
    );
    if let Some(prev) = previous_summary {
        out.push_str(
            "Snapshot existant à faire évoluer (préfixe stable — ne le \
                      réécris pas, mets-le à jour) :\n",
        );
        out.push_str(prev);
        out.push('\n');
    }
    out.push_str("\nSnapshot d'état à produire (sections exactes) :\n");
    out.push_str("## Fichiers touchés\n");
    out.push_str("## Décisions\n");
    out.push_str("## Tâches ouvertes\n");
    out.push_str("## État du swarm\n");
    if let Some(hook) = extra_instructions {
        let hook: String = hook
            .chars()
            .take(MAX_HOOK_INSTRUCTIONS_CHARS as usize)
            .collect();
        out.push_str("\nInstructions additionnelles :\n");
        out.push_str(&hook);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::threshold::{SAFETY_MARGIN, SUMMARY_RESERVE};

    /// NX-048 : l'invariant `estimated_input + max_output ≤ window` tient à
    /// tout instant (dans le régime où le call peut partir : input < window).
    #[test]
    fn budget_invariant_holds() {
        for window in [1_000u32, 10_000, 32_000, 200_000, 1_000_000] {
            for est in [0u32, 1, window / 2, window - 10] {
                if est + 1 > window {
                    continue;
                }
                let max_out = summary_max_output(est, window);
                assert!(
                    est + max_out <= window,
                    "invariant violé (window={window}, est={est}, max_out={max_out})"
                );
                assert!(max_out >= 1, "max_output doit rester ≥ 1");
                assert!(max_out <= SUMMARY_RESERVE, "SUMMARY_RESERVE est un plafond");
            }
        }
    }

    /// NX-048 : sur les petites fenêtres le résumé se rétrécit (plafond
    /// dynamique), jamais de débordement.
    #[test]
    fn small_windows_shrink_the_reserve() {
        // window 10 K : effective 0, la room se rétrécit avec l'estimation.
        assert_eq!(summary_max_output(0, 10_000), 10_000 - SAFETY_MARGIN);
        assert_eq!(summary_max_output(9_000, 10_000), 1); // room nulle → 1
        assert_eq!(summary_max_output(9_999, 10_000), 1);
        // La room peut être nulle → on reste à 1 (jamais 0).
        assert_eq!(summary_max_output(10_000, 10_000), 1);
    }

    /// Le plafond SUMMARY_RESERVE s'applique aux grandes fenêtres.
    #[test]
    fn reserve_is_a_ceiling() {
        assert_eq!(summary_max_output(0, 200_000), SUMMARY_RESERVE);
        assert_eq!(summary_max_output(167_000, 200_000), SUMMARY_RESERVE);
    }

    /// Le prompt porte le snapshot structuré et plafonne les hooks.
    #[test]
    fn prompt_has_structured_snapshot_and_bounded_hooks() {
        let p = summary_prompt(Some("## Décisions\n- choisir A"), None);
        for section in [
            "## Fichiers touchés",
            "## Décisions",
            "## Tâches ouvertes",
            "## État du swarm",
        ] {
            assert!(p.contains(section), "section manquante : {section}");
        }
        assert!(
            p.contains("choisir A"),
            "le résumé précédent (préfixe) doit être présent"
        );

        let long: String = std::iter::repeat('x').take(10_000).collect();
        let baseline = summary_prompt(None, None).matches('x').count();
        let p2 = summary_prompt(None, Some(&long));
        assert_eq!(
            p2.matches('x').count() as u32,
            MAX_HOOK_INSTRUCTIONS_CHARS + baseline as u32,
            "les hooks doivent être plafonnés à {MAX_HOOK_INSTRUCTIONS_CHARS} caractères"
        );
    }
}
