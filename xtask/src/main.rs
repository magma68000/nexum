//! xtask — development commands (NX-002).
//!
//! `cargo run -p xtask -- <bench|tck|eval|lint-prompt|efficiency>`
//!
//! xtask is development tooling (not production code): `unwrap`/`expect`
//! are allowed in it (rule NX-003).
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod ab;
mod bench;
mod efficiency;
mod eval;
mod graph;
mod lint_prompt;
mod tck;
mod tck_stdio;

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first() else {
        eprintln!("usage : xtask <bench|tck|eval|lint-prompt|ab|efficiency>");
        return ExitCode::FAILURE;
    };
    match cmd.as_str() {
        "bench" => bench::run(),
        "tck" => tck::run(),
        "eval" => eval::run(),
        "lint-prompt" => lint_prompt::run(),
        "ab" => {
            let Some(structure) = args.get(1) else {
                eprintln!("usage : xtask ab <structure> (connue : guard)");
                return ExitCode::FAILURE;
            };
            ab::run(structure)
        }
        "efficiency" => efficiency::run(&args[1..]),
        other => {
            eprintln!("unknown command: {other:?}");
            eprintln!("usage : xtask <bench|tck|eval|lint-prompt|ab|efficiency>");
            ExitCode::FAILURE
        }
    }
}
