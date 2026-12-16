# Specification Restoration & Documentation Consistency — Report

> Mission: Chantier 1 (Specification Restoration & Documentation Consistency)
> Date: 2026-12-16
> Branch: `docs/spec-restoration-v1` (from `main` @ `3de6885`)
> Scope: restore reference documents + reconcile documentation. **No Rust code
> or product behavior changed.**

## 1. State captured before any modification

| Item | Value |
|---|---|
| Branch | `main` |
| HEAD | `3de6885` (merge PR #4 `perf/nexum-incremental-v1`) |
| Working tree | clean (0 staged / 0 unstaged / 0 untracked) |
| `docs/spec/` at HEAD | absent (empty) |
| `docs/spec-restoration-v1` | did not exist (local or remote) |

## 2. Historical verification of the three documents

The three reference documents existed in Git history. Their latest version is
in commit `f86e70f` (parent of `ec48a54`). Commit `ec48a54`
("chore: finalize Nexum Stabilization V1") deleted them:

| File | Lines deleted in `ec48a54` | Latest blob |
|---|---|---|
| `docs/spec/nexum-harness-spec.md` | 558 | `94aa34f2c858099fa4cc21710deb305c01d96af0` |
| `docs/spec/backlog.md` | 506 | `185922a77f33fe03a87a91cb12f3979f1d3ea676` |
| `docs/spec/prior-art.md` | 145 | `bc43da8aad06c64a46cb0c5b80089bc5ae95cdbf` |
| `docs/spec/tck-report.md` | 36 | (not restored — per decision #5) |

The deletion is **committed** (`ec48a54` is on `main`), contradicting the
previous descriptions in `AGENTS.md`/`README.md`/`SECURITY.md` which claimed
"deleted, uncommitted".

## 3. Restoration

Restored with `git restore --source=f86e70f -- docs/spec/...` (3 files, not
`tck-report.md`). Fidelity verified byte-for-byte via `git hash-object`:

| File | Blob at `f86e70f` | Blob after restore | Match |
|---|---|---|---|
| `nexum-harness-spec.md` | `94aa34f…96af0` | `94aa34f…96af0` | ✅ |
| `backlog.md` | `185922a…3ea676` | `185922a…3ea676` | ✅ |
| `prior-art.md` | `bc43da8…95cdbf` | `bc43da8…95cdbf` | ✅ |

No translation, no reformatting, no re-encoding. The files remain in French
(decision #1: faithful restoration; English migration is a separate track).

## 4. Divergence table (D1–D6) — status and justification

### D1 — Language contradiction (blocking, requires a decision)

- **Finding**: `AGENTS.md` mandates "English only" for all documentation, yet
  the restored spec/backlog/prior-art (and `README.md`, `SECURITY.md`,
  `docs/roadmap/*`, `docs/performance/*`, `nexum-issues/*`, `CHANGELOG.md`)
  are in French.
- **Status**: **NOT RESOLVED — explicitly deferred** per decision #1 (English
  migration is a distinct future track). This is a *known, documented*
  contradiction, not an oversight.

### D2 — Incorrect "uncommitted" description

- **Finding**: `AGENTS.md`, `README.md`, `SECURITY.md` described the deleted
  spec files as "deleted, uncommitted". Actually the deletion is a commit
  (`ec48a54`).
- **Status**: **RESOLVED**. All three files corrected to state "deleted by
  commit `ec48a54`, restored from `f86e70f`".

### D3 — Spec restoration language vs English-only policy

- **Finding**: faithful restoration (French) conflicts with the English-only
  policy.
- **Status**: **NOT RESOLVED — deferred** (decision #1). The restored files are
  the authoritative French reference; a future dedicated track will translate
  them. No specification was rewritten or invented.

### D4 — NX-033 / NX-FU-02 reintroduction

- **Finding**: `nexum-issues/README.md` and `NX-FU-02` mention "NX-033" as
  "partial, assumed (fail-closed)". The historical backlog + inventory
  prohibit reintroducing NX-033 without a formalized spec (NX-FU-02 is the
  only valid entry point).
- **Status**: **RESOLVED as consistent** (documented, no change needed). The
  current wording treats NX-FU-02 as the valid entry point and does not
  re-open NX-033 as an active issue. No contradiction in practice; flagged for
  line-level re-verification at the next issue-touching track.

### D5 — README "bench ±5 %" obsolete

- **Finding**: `README.md` documented a uniform "±5 %" bench gate. The actual
  gate (`docs/performance/PERFORMANCE_GATES.md`) uses per-class thresholds
  (×1.10 / ×1.25 / ×1.50) + named overrides (`repo_map` ×1.35, `redact_1mb`
  ×1.35) + an IQR double-guard.
- **Status**: **RESOLVED**. `README.md` updated to reference
  "seuils par classe, voir PERFORMANCE_GATES.md". Note: `CHANGELOG.md` (a
  historical journal) still contains "baseline ±5 %" at M0 — left untouched
  (historical record), flagged as a residual divergence.

### D6 — Crate table discrepancies

- **Finding**: `README.md` and `AGENTS.md` list 12 crates (`nexum-tui`
  included, `nexum-eval` present). The restored spec §5.1 lists 11 crates
  (no `nexum-tui`, no `nexum-eval`, `xtask` present) and describes `nexum-tools`
  as "shell/PTY, fs, search, sql" and `nexum-context` as "repo map
  (tree-sitter)".
- **Status**: **PARTIALLY RESOLVED — residual documented**. Verified against
  code: the actual crate set is **12** (matches `README`/`AGENTS.md`); the
  `search` tool and tree-sitter repo map do **not** exist in the code
  (registrar has only fs/shell/sql; `repo_map.rs` is a conservative symbol
  scan, no tree-sitter dependency). The spec §5.1 is therefore **stale** in
  this respect. Per the rules, the spec is **not silently modified**; this is
  recorded as a known spec-vs-code discrepancy to be resolved in a dedicated
  spec-consistency track (or an issue). `README`/`AGENTS.md` were left as-is
  for crate structure because they already match the code.

### Additional divergence found (beyond D1–D6)

- **`docs/spec/tck-report.md` is obsolete by design**: the TCK report is now
  generated under `target/tck/tck-report.md` (code comment: "no more
  dependency on docs/spec/"). The historical `docs/spec/tck-report.md` (36
  lines) was intentionally **not restored** (decision #5). No conflict.

## 5. Modified files

| File | Nature |
|---|---|
| `docs/spec/nexum-harness-spec.md` | restored (new, untracked→to be committed) |
| `docs/spec/backlog.md` | restored |
| `docs/spec/prior-art.md` | restored |
| `AGENTS.md` | D2 correction (3 reference-material entries) |
| `README.md` | D2 + D5 correction (spec ref, bench gate, backlog ref) |
| `SECURITY.md` | D2 correction (spec ref) |

No `.rs` file, `Cargo.toml`, `Cargo.lock`, or any product code touched.

## 6. Actual CI state (recorded honestly)

- **Reported CI failure (owner report)**: GitHub Actions run `49625902298`
  failed on the Ubuntu job at the `cargo test --workspace` step, as reported by
  the repository owner.
- The logs of that run could **not** be consulted from the current environment:
  `gh` CLI is not installed and no authenticated GitHub API access is
  available. No conclusion is drawn about the cause of the failure.
- `ci.yml` defines two jobs: `ci` (ubuntu-latest) and `windows` (windows-latest).
- Per `docs/performance/PERFORMANCE_GATES.md` (authoritative), the ubuntu bench
  job runs in **observation mode** (`SANS DÉCISION`, exit 0) because no Linux
  baseline is committed (`NEXUM_BENCH_REQUIRE_BASELINE` is not enabled).
- The only failure recorded in repository documents is Windows ConPTY-related
  (`e2e_mock_full_session`, `nexum-issues/P0-D-sql-readonly.md`), noted as
  pre-existing and environment-specific. This does not explain the reported
  Ubuntu failure above.
- **Conclusion**: the global gates are **not** declared green. This mission
  performed no build/test run; it is documentation-only. Gate validation is
  deferred to a dedicated CI run (or the next track's regression gate), which
  must be executed on appropriate platforms before any "VALIDATED" claim.

## 7. Verdict

- **Chantier 1 restoration**: VALIDATED (byte-exact restoration, D2/D5/D6
  resolved, D1/D3 explicitly deferred by decision).
- **Residual risks**: D1/D3 language contradiction remains open (deferred);
  spec §5.1 stale wrt `search`/tree-sitter (documented, not modified).
