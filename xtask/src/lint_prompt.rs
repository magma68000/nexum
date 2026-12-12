//! Lint de prompts (NX-067) — non câblé au M0 (M5).

use std::process::ExitCode;

/// Lance le lint des anti-patterns de prompt.
pub fn run() -> ExitCode {
    eprintln!("lint-prompt : non câblé au M0 — voir NX-067 (M5)");
    ExitCode::FAILURE
}
