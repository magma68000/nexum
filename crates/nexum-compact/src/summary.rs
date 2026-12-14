//! Summary call — pure parameters (backlog NX-048, spec §7.3).
//!
//! The call is executed by the engine (dedicated provider, thinking
//! disabled if the provider allows it); this module provides the **formula
//! for the dynamic `max_output`** and the **structured prompt** (analysis
//! block, then state snapshot). Budget invariant:
//! `estimated_input + max_output ≤ window`.

use crate::threshold::{SAFETY_MARGIN, SUMMARY_RESERVE};

/// Ceiling on the additional instructions (hooks) injected into the prompt.
pub const MAX_HOOK_INSTRUCTIONS_CHARS: u32 = 4_000;

/// `max_output_tokens` of the summary call (spec §7.3, budget invariant).
///
/// `min(SUMMARY_RESERVE, max(1, window − estimated_input − SAFETY_MARGIN))`:
/// `SUMMARY_RESERVE` is a **ceiling**, not a fixed budget — the summary
/// shrinks on small windows (down to 1) instead of overflowing.
#[must_use]
pub fn summary_max_output(estimated_input: u32, window: u32) -> u32 {
    let room = window
        .saturating_sub(estimated_input)
        .saturating_sub(SAFETY_MARGIN);
    SUMMARY_RESERVE.min(room.max(1))
}

/// Prompt of the summary call: analysis block, then **structured state
/// snapshot** (touched files, decisions, open tasks, swarm state).
///
/// `previous_summary`: the previous summary (rolling — it forms the stable
/// prefix, KV-cache compatible); `extra_instructions`: hooks capped at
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

    /// NX-048: the invariant `estimated_input + max_output ≤ window` holds
    /// at all times (in the regime where the call can fire: input < window).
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

    /// NX-048: on small windows the summary shrinks (dynamic ceiling),
    /// never any overflow.
    #[test]
    fn small_windows_shrink_the_reserve() {
        // window 10 K: effective 0, the room shrinks with the estimate.
        assert_eq!(summary_max_output(0, 10_000), 10_000 - SAFETY_MARGIN);
        assert_eq!(summary_max_output(9_000, 10_000), 1); // room zero → 1
        assert_eq!(summary_max_output(9_999, 10_000), 1);
        // The room can be zero → we stay at 1 (never 0).
        assert_eq!(summary_max_output(10_000, 10_000), 1);
    }

    /// The SUMMARY_RESERVE ceiling applies to large windows.
    #[test]
    fn reserve_is_a_ceiling() {
        assert_eq!(summary_max_output(0, 200_000), SUMMARY_RESERVE);
        assert_eq!(summary_max_output(167_000, 200_000), SUMMARY_RESERVE);
    }

    /// The prompt carries the structured snapshot and caps the hooks.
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

        let long: String = "x".repeat(10_000);
        let baseline = summary_prompt(None, None).matches('x').count();
        let p2 = summary_prompt(None, Some(&long));
        assert_eq!(
            p2.matches('x').count() as u32,
            MAX_HOOK_INSTRUCTIONS_CHARS + baseline as u32,
            "les hooks doivent être plafonnés à {MAX_HOOK_INSTRUCTIONS_CHARS} caractères"
        );
    }
}
