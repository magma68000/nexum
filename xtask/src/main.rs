//! xtask — commandes de développement (NX-002).
//!
//! `cargo run -p xtask -- <bench|tck|eval|lint-prompt>`
//!
//! xtask est de l'outillage de développement (pas du code prod) : les
//! `unwrap`/`expect` y sont autorisés (règle NX-003).
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod bench;
mod eval;
mod graph;
mod lint_prompt;
mod tck;

use std::process::ExitCode;

fn main() -> ExitCode {
    let Some(cmd) = std::env::args().nth(1) else {
        eprintln!("usage : xtask <bench|tck|eval|lint-prompt>");
        return ExitCode::FAILURE;
    };
    match cmd.as_str() {
        "bench" => bench::run(),
        "tck" => tck::run(),
        "eval" => eval::run(),
        "lint-prompt" => lint_prompt::run(),
        other => {
            eprintln!("commande inconnue : {other:?}");
            eprintln!("usage : xtask <bench|tck|eval|lint-prompt>");
            ExitCode::FAILURE
        }
    }
}
