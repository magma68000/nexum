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
        "You summarize the history of a code agent session to compact its \
         context. First produce a short analysis block (progress, dead ends, \
         lessons learned), then a structured state snapshot.\n\n",
    );
    if let Some(prev) = previous_summary {
        out.push_str(
            "Existing snapshot to evolve (stable prefix — do not \
             rewrite it, update it):\n",
        );
        out.push_str(prev);
        out.push('\n');
    }
    out.push_str("\nState snapshot to produce (exact sections):\n");
    out.push_str("## Touched files\n");
    out.push_str("## Decisions\n");
    out.push_str("## Open tasks\n");
    out.push_str("## Swarm state\n");
    if let Some(hook) = extra_instructions {
        let hook: String = hook
            .chars()
            .take(MAX_HOOK_INSTRUCTIONS_CHARS as usize)
            .collect();
        out.push_str("\nAdditional instructions:\n");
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
                    "invariant violated (window={window}, est={est}, max_out={max_out})"
                );
                assert!(max_out >= 1, "max_output must remain ≥ 1");
                assert!(max_out <= SUMMARY_RESERVE, "SUMMARY_RESERVE is a ceiling");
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
        let p = summary_prompt(Some("## Decisions\n- choose A"), None);
        for section in [
            "## Touched files",
            "## Decisions",
            "## Open tasks",
            "## Swarm state",
        ] {
            assert!(p.contains(section), "missing section: {section}");
        }
        assert!(
            p.contains("choose A"),
            "the previous summary (prefix) must be present"
        );

        let long: String = "x".repeat(10_000);
        let baseline = summary_prompt(None, None).matches('x').count();
        let p2 = summary_prompt(None, Some(&long));
        assert_eq!(
            p2.matches('x').count() as u32,
            MAX_HOOK_INSTRUCTIONS_CHARS + baseline as u32,
            "hooks must be capped at {MAX_HOOK_INSTRUCTIONS_CHARS} characters"
        );
    }
}
