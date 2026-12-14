//! Compaction de contexte — **source unique** des seuils (spec §7.3, règle 7).
//!
//! Ce crate est **pur** (graphe §5.2) : aucune I/O, aucune dépendance
//! interne ; il reçoit des nombres et renvoie des décisions. L'orchestration
//! (call de résumé, persistance, événementiel) vit dans `nexum-core`.
//!
//! - [`estimate`] : estimateur de tokens (chars/4, CJK ×1.5) — NX-045
//! - [`thresholds`] : `compute_thresholds` + table §7.3 — NX-046
//! - [`trigger`] : décision warn/auto/hard sur mesure réelle — NX-047
//! - [`summary`] : paramètres du call de résumé (max_output dynamique) — NX-048
//! - [`breaker`] : 3 échecs consécutifs → l'auto NOOP — NX-049
//! - [`retention`] : suffixe conservé + préfixe stable — NX-050

pub mod breaker;
pub mod estimate;
pub mod retention;
pub mod summary;
pub mod threshold;
pub mod trigger;

pub use breaker::{Breaker, MAX_CONSECUTIVE_FAILURES};
pub use estimate::estimate_tokens;
pub use retention::{CompactMessage, Role, plan_retention};
pub use summary::{MAX_HOOK_INSTRUCTIONS_CHARS, summary_max_output, summary_prompt};
pub use threshold::{
    AUTOCOMPACT_BUF, DEFAULT_PCT, HARD_BUF, SAFETY_MARGIN, SUMMARY_RESERVE, Thresholds, WARN_BUF,
    compute_thresholds,
};
pub use trigger::{CompactionAction, evaluate};
