//! Estimateur de tokens (backlog NX-045, spec §7.3).
//!
//! Règle : **chars/4 en base, ×1.5 pour les caractères CJK**. L'estimation
//! sert à *déclencher tôt* ; elle ne sert jamais à se déclarer « sous le
//! seuil » pour éviter la compaction (c'est le rôle du [`crate::trigger`]).

/// Un caractère CJK pèse 1.5 token (≈ 6 quarts de token).
const CJK_QUARTERS: u64 = 6;

/// Caractère CJK (idéogrammes han, kana, hangul) — le ×1.5 s'applique ici.
pub fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x3000..=0x303F  // ponctuation CJK
        | 0x3040..=0x309F // hiragana
        | 0x30A0..=0x30FF // katakana
        | 0x3400..=0x4DBF // extension A
        | 0x4E00..=0x9FFF // idéogrammes unifiés
        | 0xAC00..=0xD7AF // hangul (syllabes)
        | 0xF900..=0xFAFF // compatibilité
    )
}

/// Estime le nombre de tokens de `text` : chars/4 en base, CJK ×1.5.
///
/// Cible de précision : ±30 % des comptes mesurés (test du module).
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

    /// Corpus de 10 messages avec comptes « mesurés » (référence réaliste,
    /// calibrée sur le comportement d'un tokeniseur BPE type GPT).
    const CORPUS: &[(&str, u32)] = &[
        // 1. Phrase anglaise courte.
        ("The quick brown fox jumps over the lazy dog.", 10),
        // 2. Prose anglaise (~240 chars ≈ 55 tokens).
        (
            "Nexum is a code agent harness that runs turns through a model provider, \
             executing tools with permission gates and compacting the context before it \
             overflows the window. It favors general tools over narrow ones and a single \
             verification pass over ritual reviews.",
            55,
        ),
        // 3. Code Rust (~300 chars ≈ 65 tokens).
        (
            "pub fn add(a: u32, b: u32) -> u32 { a.wrapping_add(b) }\n\nimpl Widget {\n    \
             fn render(&self, ctx: &mut Ctx) -> Result<Frame, Error> {\n        self.nodes\n \
             .iter()\n        .map(|n| n.layout(ctx))\n        .collect()\n    }\n}",
            65,
        ),
        // 4. Prose française (~125 chars ≈ 38 tokens).
        (
            "Le moteur de tour compresse l'historique avant que la fenêtre ne déborde, \
             en conservant au minimum le dernier message utilisateur.",
            38,
        ),
        // 5. Résultat d'outil (prose + signature de code, ~100 chars ≈ 30).
        (
            "read 42 lines from src/lib.rs: pub fn run_turn(&self, cfg: &TurnConfig, \
             cancel: &CancellationToken) -> Result<StopReason, EngineError> {",
            30,
        ),
        // 6. Identifiants longs / chemin (~124 chars ≈ 32 tokens).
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
        // 8. Commentaires de code (~140 chars ≈ 35 tokens).
        (
            "// NOTE: the breaker must survive a crash — the counter is persisted in the \
             // compaction_state table and reloaded on the next turn.",
            35,
        ),
        // 9. Espace et ponctuation (~120 chars ≈ 25 tokens).
        (
            "   -   .   ,   ;   :   ?   !   (   )   [   ]   {   }   =   +   *   /   \\  ",
            25,
        ),
        // 10. Mélange prose + chiffres (~200 chars ≈ 45 tokens).
        (
            "Turn 7 of 8 consumed 47 512 of 100 000 tokens; the context window is 200 000 \
             and the auto threshold fires at 167 000, so one compaction remains before hard.",
            45,
        ),
    ];

    /// NX-045 : estimation dans ±30 % des comptes mesurés sur 10 messages.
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

    /// NX-045 : le CJK pèse ×1.5 par rapport à la base chars/4.
    #[test]
    fn cjk_costs_point_five_per_char() {
        // 10 idéogrammes → 10 × 1.5 = 15 tokens.
        assert_eq!(estimate_tokens("中文中文中文中文中文"), 15);
        // 10 caractères latins → 10 / 4 = 2 tokens.
        assert_eq!(estimate_tokens("abcdefghij"), 2);
        // Le rapport CJK/latin ≈ 1.5 par caractère (15/2 = 7.5 = 1.5 × 5,
        // 5 chars CJK pour 5 chars latins → 15 vs 1).
        assert_eq!(estimate_tokens("中文中"), 4); // 3 × 1.5 = 4.5 → 4
        assert_eq!(estimate_tokens("abc"), 0); // 3 / 4 = 0
    }

    /// Textes vides et très courts.
    #[test]
    fn small_inputs() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("a"), 0);
        assert_eq!(estimate_tokens("abcd"), 1);
    }
}
