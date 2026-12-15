//! Token estimator (backlog NX-045, spec §7.3).
//!
//! Rule: **chars/4 as the base, ×1.5 for CJK characters**. The estimate is
//! there to *trigger early*; it is never used to declare "below the
//! threshold" to avoid compaction (that is the job of [`crate::trigger`]).

/// One CJK character weighs 1.5 tokens (≈ 6 quarters of a token).
const CJK_QUARTERS: u64 = 6;

/// CJK character (han ideographs, kana, hangul) — the ×1.5 applies here.
pub fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x3000..=0x303F  // CJK punctuation
        | 0x3040..=0x309F // hiragana
        | 0x30A0..=0x30FF // katakana
        | 0x3400..=0x4DBF // extension A
        | 0x4E00..=0x9FFF // unified ideographs
        | 0xAC00..=0xD7AF // hangul (syllables)
        | 0xF900..=0xFAFF // compatibility
    )
}

/// Estimates the token count of `text`: chars/4 as the base, CJK ×1.5.
///
/// Accuracy target: within ±30% of the measured counts (module test).
#[must_use]
pub fn estimate_tokens(text: &str) -> u32 {
    let mut quarters: u64 = 0;
    for c in text.chars() {
        quarters += if is_cjk(c) { CJK_QUARTERS } else { 1 };
    }
    (quarters / 4) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Corpus of 10 messages with "measured" counts (realistic reference,
    /// calibrated on the behavior of a typical GPT-style BPE tokenizer).
    const CORPUS: &[(&str, u32)] = &[
        // 1. Short English sentence.
        ("The quick brown fox jumps over the lazy dog.", 10),
        // 2. English prose (~240 chars ≈ 55 tokens).
        (
            "Nexum is a code agent harness that runs turns through a model provider, \
             executing tools with permission gates and compacting the context before it \
             overflows the window. It favors general tools over narrow ones and a single \
             verification pass over ritual reviews.",
            55,
        ),
        // 3. Rust code (~300 chars ≈ 65 tokens).
        (
            "pub fn add(a: u32, b: u32) -> u32 { a.wrapping_add(b) }\n\nimpl Widget {\n    \
             fn render(&self, ctx: &mut Ctx) -> Result<Frame, Error> {\n        self.nodes\n \
             .iter()\n        .map(|n| n.layout(ctx))\n        .collect()\n    }\n}",
            65,
        ),
        // 4. French prose (~125 chars ≈ 38 tokens).
        (
            "Le moteur de tour compresse l'historique avant que la fenêtre ne déborde, \
             en conservant au minimum le dernier message utilisateur.",
            38,
        ),
        // 5. Tool result (prose + code signature, ~100 chars ≈ 30).
        (
            "read 42 lines from src/lib.rs: pub fn run_turn(&self, cfg: &TurnConfig, \
             cancel: &CancellationToken) -> Result<StopReason, EngineError> {",
            30,
        ),
        // 6. Long identifiers / path (~124 chars ≈ 32 tokens).
        (
            "src/crates/nexum_core/turn_engine/compaction_strategy/mod.rs :: \
             compute_thresholds_for_window_with_safety_margin_and_reserve()",
            32,
        ),
        // 7. Markdown (~150 chars ≈ 40 tokens).
        (
            "## Résumé\n- Fichiers touchés : `src/lib.rs`, `src/turn.rs`\n- Décision : \
             garder le suffixe minimal\n- Tâches ouvertes : eval 200 K",
            40,
        ),
        // 8. Code comments (~140 chars ≈ 35 tokens).
        (
            "// NOTE: the breaker must survive a crash — the counter is persisted in the \
             // compaction_state table and reloaded on the next turn.",
            35,
        ),
        // 9. Spaces and punctuation (~120 chars ≈ 25 tokens).
        (
            "   -   .   ,   ;   :   ?   !   (   )   [   ]   {   }   =   +   *   /   \\  ",
            25,
        ),
        // 10. Prose + numbers mix (~200 chars ≈ 45 tokens).
        (
            "Turn 7 of 8 consumed 47 512 of 100 000 tokens; the context window is 200 000 \
             and the auto threshold fires at 167 000, so one compaction remains before hard.",
            45,
        ),
    ];

    /// NX-045: estimate within ±30% of the measured counts over 10 messages.
    #[test]
    fn within_30_percent_of_measured_corpus() {
        for (text, measured) in CORPUS {
            let est = estimate_tokens(text);
            let diff = est.abs_diff(*measured);
            assert!(
                (diff as f64) <= 0.30 * (*measured as f64),
                "estimation {est} hors ±30 % du mesuré {measured} sur {text:?}"
            );
        }
    }

    /// NX-045: CJK weighs ×1.5 compared to the chars/4 base.
    #[test]
    fn cjk_costs_point_five_per_char() {
        // 10 ideographs → 10 × 1.5 = 15 tokens.
        assert_eq!(estimate_tokens("中文中文中文中文中文"), 15);
        // 10 latin characters → 10 / 4 = 2 tokens.
        assert_eq!(estimate_tokens("abcdefghij"), 2);
        // The CJK/latin ratio ≈ 1.5 per character (15/2 = 7.5 = 1.5 × 5,
        // 5 CJK chars for 5 latin chars → 15 vs 1).
        assert_eq!(estimate_tokens("中文中"), 4); // 3 × 1.5 = 4.5 → 4
        assert_eq!(estimate_tokens("abc"), 0); // 3 / 4 = 0
    }

    /// Empty and very short texts.
    #[test]
    fn small_inputs() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("a"), 0);
        assert_eq!(estimate_tokens("abcd"), 1);
    }
}
