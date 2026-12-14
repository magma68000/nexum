//! Context compaction — **single source** of the thresholds (spec §7.3, rule 7).
//!
//! This crate is **pure** (graph §5.2): no I/O, no internal dependency;
//! it receives numbers and returns decisions. Orchestration (summary call,
//! persistence, eventing) lives in `nexum-core`.
//!
//! - [`estimate`]: token estimator (chars/4, CJK ×1.5) — NX-045
//! - [`thresholds`]: `compute_thresholds` + §7.3 table — NX-046
//! - [`trigger`]: warn/auto/hard decision on the real measurement — NX-047
//! - [`summary`]: summary call parameters (dynamic max_output) — NX-048
//! - [`breaker`]: 3 consecutive failures → auto NOOP — NX-049
//! - [`retention`]: retained suffix + stable prefix — NX-050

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
