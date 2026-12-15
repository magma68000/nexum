# Agent-efficiency bench (Performance Engineering V1.2)

Local, reproducible harness for measuring the Nexum agent in a deterministic
mock-replay mode, and a separate local probe for tracing overhead. This is a
new, additive bench: it does not modify `xtask bench` V2, its scenarios, its
thresholds, `bench/baseline.json`, or the production crates.

## Code layout

| Path | Role |
|---|---|
| `xtask/src/efficiency/mod.rs` | CLI entry point (`list`, `pin`, `validate`, `plan`, `run`, `tracing-overhead`, `trace-probe`, `selftest`) |
| `xtask/src/efficiency/corpus.rs` | Corpus manifest loading, path resolution, content-free directory hashing |
| `xtask/src/efficiency/schema.rs` | Versioned manifest and result schema (Rust types) |
| `xtask/src/efficiency/runner.rs` | Campaign runner: fresh workspace/store per attempt, isolated judge, report collection |
| `xtask/src/efficiency/workspace.rs` | Deterministic base repo, patch collection, hidden judge overlay |
| `xtask/src/efficiency/judge.rs` | Isolated external judge with pinned base and protected-path checks |
| `xtask/src/efficiency/provider.rs` | Recording model-provider decorator and mock-script parser (metadata only) |
| `xtask/src/efficiency/report.rs` | Aggregation, JSON and markdown rendering |
| `xtask/src/efficiency/validate.rs` | Corpus admission checks (pinned base, initial failure, reference fix, mock parse) |
| `xtask/src/efficiency/selftest.rs` | Runner self-tests (success, false completion, timeout, provider error, judge failure, pricing) |
| `xtask/src/efficiency/hash.rs` | Dependency-free SHA-256 for content-free fingerprints |
| `xtask/src/efficiency/process.rs` | Subprocess runner with hard wall timeout |
| `xtask/src/efficiency/tracing_overhead.rs` | Child-process tracing probe and parent orchestration |
| `xtask/src/efficiency/temp.rs` | Unique temporary directories cleaned on drop |
| `perf/corpus/corpus.json` | Corpus v1.0.0 manifest: 10 tasks (3 pilot + 7 extension), pinned base commits |
| `perf/corpus/tasks/<task>/` | Base workspace, solution, reference patch, hidden judge, mock script |
| `docs/performance/efficiency/result.schema.json` | JSON Schema 2020-12 for the `ResultReport` (schema_version 1) |
| `docs/performance/efficiency/example-local-result.json` | Sanitized example copied from a real local deterministic run (validated against the schema) |
| `xtask/src/graph.rs` | Internal dependency graph gate updated for the new `xtask -> nexum-compact` edge |

## Commands

```text
cargo run -p xtask -- efficiency list
cargo run -p xtask -- efficiency validate
cargo run -p xtask -- efficiency plan --mode local --all --repetitions 3 --campaigns 2
cargo run --release -p xtask -- efficiency run --mode local --all --repetitions 3 --campaigns 2 --candidates nexum --output target/efficiency/local-2campaigns.json --markdown target/efficiency/local-2campaigns.md
cargo run --release -p xtask -- efficiency selftest
cargo run --release -p xtask -- efficiency tracing-overhead
cargo run --release -p xtask -- efficiency trace-probe on|off <iterations> <warmup> <task_id>
```

`--mode local` replays the task `mock.json` scripts through the in-process
`TurnEngine`. It makes no network call and needs no API key. `--mode real` is
opt-in and requires explicit paid-run gates (`--authorize-paid`,
`sandbox-confirmed`, `--model`, `--pricing`, `--budget-usd`); none of the
numbers in this document come from real mode.

## What the local run measures and does not measure

The recorded local campaign ran `--all --repetitions 3 --campaigns 2 --candidates nexum`:
60 deterministic attempts = 10 tasks × 3 repetitions × 2 campaigns. Order is
reported by `order_index`: campaign 1 walks the manifest order, campaign 2
reverses the task order; each attempt gets a fresh workspace, a fresh SQLite
store and a separate judge copy.

- **A zero-tool-call or tool-call pass in local mode is mock replay, not a
  model-quality result.** The mock script is part of the corpus and its
  tokens are marked `source: "mock_synthetic"`. They are not real provider
  usage.
- **Cost is unavailable, not zero.** `cost.estimated_usd` is `null`,
  `billing`/pricing is absent (`pricing: null`), and
  `cost_per_verified_fix_usd` is `null` (`not available`). Local runs do not
  exercise the pricing path.
- **No OpenCode comparison.** Only the `nexum` candidate is present; OpenCode
  is an external real-model candidate and is rejected in local mode.
- **No SQLite recovery proof.** `pilot-resume-session` and the other
  `resume-*` tasks resume from a workspace state file (`WORK_STATE.md`); they
  do not reopen an interrupted SQLite session. No efficiency task is
  evidence of SQLite crash recovery.
- **Tracing-overhead probe does not resolve a cost.** The paired probe
  measures a `CountingSubscriber` with all levels enabled, atomic counting
  only, no formatting, no sink and no disk output. The observed median paired
  difference was −0.08 ms with ~1.95 ms sample standard deviation on ~30 ms
  turns; the overhead of that subscriber is **not resolved by this probe**,
  and the result must not be read as zero cost. It does not measure a
  production subscriber configuration.

### Tested boundaries and limits

- **Attempt timings (`wall_ms`)** start at the beginning of
  `execute_nexum_attempt` (before workspace and store setup) and end when
  the attempt returns. `wall_ms` therefore includes workspace creation, the
  agent turn, patch collection and the judge. `judge_ms` is a separate timer
  (`judge.rs`, including judge repo setup, patch application, hidden tests
  and the judge command). `agent_ms` starts just before `run_nexum_turn`.
  There is a residual setup/patch-collection portion not separately named.
- **Per-attempt metadata** is a fixed local script; the local run observed
  60/60 `patch_pass`, 0 false completions, 0 timeouts, 0 harness failures,
  0 retries, 2 model calls per attempt, and 1–2 tool calls depending on the
  task.
- **Statistics are limited to 3 repetitions per cell.** No p95/p99 is
  computed from three samples. Medians per campaign are compared as observed
  variation, not as performance gain; the two campaigns are identical
  deterministic runs and any difference is noise, not a speed-up.

## Campaign results (local deterministic, before gate fixes)

Source: `target/efficiency/local-2campaigns.json` (kept in the ignored
`target/` directory; the sanitized example in this directory is a copy of
that report and validates against `result.schema.json`).

Per task and campaign (all cells 3/3 `patch_pass`, 0 false completion,
0 timeout, 0 harness failure, 2 model calls per attempt in all cells):

| Task | Category | C1 pass | C2 pass | C1 median ms | C2 median ms | Delta ms | Delta % |
|---|---|---:|---:|---:|---:|---:|---:|
| `local-bug-boundary` | local_bug | 3/3 | 3/3 | 1472.0 | 1470.0 | −2.0 | −0.14% |
| `local-bug-utf8` | local_bug | 3/3 | 3/3 | 1576.0 | 1530.0 | −46.0 | −2.92% |
| `multi-file-cli` | multi_file | 3/3 | 3/3 | 1769.0 | 1814.0 | +45.0 | +2.54% |
| `multi-file-error` | multi_file | 3/3 | 3/3 | 1743.0 | 1822.0 | +79.0 | +4.53% |
| `multi-file-fsm` | multi_file | 3/3 | 3/3 | 1518.0 | 1514.0 | −4.0 | −0.26% |
| `pilot-local-bug` | local_bug | 3/3 | 3/3 | 1463.0 | 1431.0 | −32.0 | −2.19% |
| `pilot-multi-file` | multi_file | 3/3 | 3/3 | 1602.0 | 1693.0 | +91.0 | +5.68% |
| `pilot-resume-session` | session_resume | 3/3 | 3/3 | 1497.0 | 1461.0 | −36.0 | −2.40% |
| `resume-refactor` | session_resume | 3/3 | 3/3 | 1528.0 | 1536.0 | +8.0 | +0.52% |
| `resume-tests` | session_resume | 3/3 | 3/3 | 1513.0 | 1559.0 | +46.0 | +3.04% |

Totals: 60 attempts (30 per campaign), 60/60 evaluable, 60/60 successes, 0
patch failures, 0 timeouts, 0 harness failures, 0 false completions, 0
retries; aggregate median wall 1543.5 ms (min 1391, max 1910). Tokens in all
attempts: input 24, output 26, source `mock_synthetic`; `estimated_usd: null`.

### Tracing-overhead paired probe

Protocol (available via the existing `trace-probe` subcommand, no source
change): 12 pairs, child process per arm, 2 warmup turns + 1 measured turn per
child, alternating 6 OFF→ON and 6 ON→OFF. Raw outputs are in the ignored
`target/efficiency/tracing-overhead-paired-run4/`; the native aggregate
command `efficiency tracing-overhead` is in
`target/efficiency/tracing-overhead.json`.

- OFF median: 30.4002 ms; ON median: 31.6792 ms.
- Paired deltas (ON − OFF): median −0.0791 ms, mean −0.3016 ms, sample
  standard deviation 1.9495 ms, min −4.3420 ms, max +2.8550 ms.
- Every ON child reported `events: 6`; every OFF child reported `events: 0`.
- Verdict: **surcoût non résolu par cette sonde** — the paired median is
  within the noise of ~30 ms turns; it is not a measurement of zero cost.

### Gate status (measured after the above runs)

The 60 attempts and the tracing probes above were measured before the minimal
gate fixes (formatting, clippy equivalence edits in `hash.rs`, `provider.rs`,
`workspace.rs`, and the `graph.rs` allowed-edge addition for `xtask ->
nexum-compact`). Those fixes are semantically neutral for the efficiency
runner/clock/corpus/judge path; the campaign and probe reports were not
re-run after them. Do not treat them as measurements of a modified source
state beyond that note.

After the fixes, all workspace gates passed:

| Gate | Result |
|---|---|
| `cargo fmt --all --check` | pass |
| `cargo clippy --workspace -- -D warnings` | pass |
| `cargo test --workspace` | pass |
| `cargo run -p xtask -- lint-prompt` | 0 anti-patterns |
| `cargo run -p xtask -- tck` | 29 pass / 0 fail / 1 known gap |
| `cargo run -p xtask -- eval` | 10/10 scenarios |
| `cargo run --release -p xtask -- bench` | pass, 21 scenarios, 0 regression |

`bench/baseline.json` was unchanged (SHA-256
`8fe4f322265f773c767b42a820f35cf36e422742835c40ed37eaaaa2bab9d423`); no
threshold changed. Release bench results are autonomous measurements: the
baseline was generated at `8538086` and the gate compares by environment key.

## Validation

The example and the real report were validated against
`result.schema.json` with Draft 2020-12 validation: 0 errors.
