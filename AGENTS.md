# AGENTS.md — Nexum

A Rust code agent harness, controllable through the ACP (Agent Client Protocol v1) protocol.
Reference document for agents (and humans) working in this repository.

## Language policy
- **English only** — all code, comments, documentation, user-facing messages, tests,
  issues, commit messages and assistant-facing docs must be written in English.
- Do not introduce French text anywhere in the repository.

## Reference material
- **Technical specification**: `docs/spec/nexum-harness-spec.md` — restored from Git history
  (commit `f86e70f`); it had been deleted by commit `ec48a54`. The spec is authoritative in
  case of discrepancy.
- **Issue backlog**: `docs/spec/backlog.md` — `NX-nnn` issues, Must/Should/Could priorities,
  dependencies, milestones M0→M7 (M7 in progress) — restored from Git history (commit
  `f86e70f`); same deletion history as above.
- **Prior art**: `docs/spec/prior-art.md` — design sources (Google, Anthropic, Antigravity,
  Qwen Code, Codex) and source → decision → issue traceability — restored from Git history
  (commit `f86e70f`); same deletion history as above.

## Workspace structure
| Crate | Role |
|---|---|
| `crates/nexum-core` | `TurnEngine`, budgets, clock |
| `crates/nexum-acp` | ACP v1 server (`agent-client-protocol` 5.8) |
| `crates/nexum-model` | `ModelProvider` trait + openai/mock backends |
| `crates/nexum-tools` | shell/PTY, fs, sql, permissions, filesystem confinement |
| `crates/nexum-context` | AGENTS.md map, memory, skills, repo map (conservative scan) |
| `crates/nexum-compact` | warn/auto/hard threshold scale, estimation, retention |
| `crates/nexum-swarm` | SQL board, members, worktrees, sleep/wake |
| `crates/nexum-verify` | completion criteria, single verification, KPI |
| `crates/nexum-store` | SQLite (WAL), migrations, redaction |
| `crates/nexum-eval` | macro evals + trace assertions |
| `crates/nexum-cli` | `nexum` binary: TUI (default without subcommand), `repl`, `run` (headless JSON), `--acp`, `doctor`, `audit` |
| `crates/nexum-tui` | first-party TUI (M7): conversation, approvals, startup resume |
| `xtask/` | bench, TCK, eval, prompt lint, A/B |

## Commands
CI gates (`.github/workflows/ci.yml`, ubuntu): `build` → `clippy` → `fmt` → `test` → `bench`.
- `cargo build --workspace`
- `cargo clippy --workspace -- -D warnings`
- `cargo fmt --all --check`
- `cargo test --workspace` — targeted: `cargo test -p nexum-tui`, `cargo test -p nexum-cli --test tui`
- `cargo run --release -p xtask -- bench` (non-regression gate, Windows Release baseline `bench/baseline.json` **committed**)
- `cargo run -p xtask -- tck` (ACP Test Compatibility Kit, 100 % required; report `target/tck/tck-report.md`)
- `cargo run -p xtask -- eval` (macro evals + trace)
- `cargo run -p xtask -- lint-prompt` (anti-patterns, 0 required)
- `cargo run -p xtask -- ab guard` (A/B eval; report archived in `.nexum/ab/`)
- `cargo run -p nexum-cli -- audit [--fast]` (KPI + TCK + bench + dead weight) / `doctor --session <id>`
- Minimal tested ACP client: `cargo test -p nexum-acp --example acp_client`

## Testing without an API
- `nexum --mock <file.json>`: scripted mock provider (JSON: `[{"text": "..."}, {"calls": [{"name": "fs", "args": {...}}]}]`); `--allow` auto-accepts permissions. No network — this is the TUI/e2e test mode.
- Tests against the **real model** are ignored by default (API cost); they require `NEXUM_MODEL`, `NEXUM_OPENAI_BASE_URL` (default `https://api.openai.com/v1`), `NEXUM_OPENAI_API_KEY` (or `OPENAI_API_KEY`). Run with `cargo test -p nexum-cli --test tui -- --ignored` (likewise `--test e2e`).

## Known pitfalls
- **Windows: `tests/e2e.rs` and `tests/tui.rs` share the `tests/support/` harness** (portable-pty direct, PTY pair kept alive in `Screen`). History: the old testty harness dropped the pair on function exit → ConPTY closed the child console (empty frames, timeout of `e2e_mock_full_session` on "mode:default"); this pitfall has been fixed since the port to the shared harness. A "no PTY output" failure (raw dump in `%TEMP%\nexum-pty-silence-*.txt`) signals a dead console, not a TUI bug.
- CI on **ubuntu**, local dev on **Windows**: shell/PTY tests handle both (`cfg!(windows)`), do not harden a single OS.
- `.nexum/` is gitignored (local store, regenerable A/B archive); **do not regenerate `bench/baseline.json` without reason** (the gate validates it).
- Workspace lints: `unsafe_code` forbidden; `unwrap`/`expect` are warnings (tolerated in tests and in `xtask`).

## Non-negotiable rules (detail: spec §1.3)
1. **General-purpose tools** (shell, fs, search, sql). Do not add narrow overlapping tools.
2. **No verification rituals**, no per-tool-call reviewer. A single end-of-task verification against explicit criteria.
3. **Delegation is proposed, never imposed.** No fixed sub-agent roles.
4. **No boosters** (IMPORTANT/MUST/CRITICAL) and no instruction to write reasoning; effort is controlled by a parameter.
5. Any added structure (rule, instruction, step, tool, sub-agent) **requires a joint score+cost A/B eval** (NX-100).
6. **No secrets** in logs, traces, artifacts or tool output returned to the model.
7. Compaction thresholds have a **single source**: `nexum-compact` (spec §7.3 constants).
8. The critical path and issue numbering live in `docs/spec/backlog.md` — do not renumber.

## When in doubt
1. Read the relevant spec section.
2. Read the relevant backlog issue ("Done when" criteria).
3. If a decision contradicts the spec: open an issue, do not silently modify the spec.
