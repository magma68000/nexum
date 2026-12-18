# rust-csv fixture (ab-corpus hard scenarios)

Vendored copy of the `csv` crate, pinned to a fixed upstream commit, used as a
"real repository" fixture for the hard ab-corpus scenarios: the task spans
several files and the verification adds a test the model has never seen.

## Provenance

- **Upstream repository**: <https://github.com/BurntSushi/rust-csv>
- **Tag**: `1.3.0`
- **Pinned commit**: `6374614ef8240d110626409ae882339b8145282c`
- **License**: MIT **and** Unlicense (dual); both texts are vendored
  (`LICENSE-MIT`, `UNLICENSE`).

## Layout

- `src/`, `csv-core/`, `tests/`, `examples/` — the sources, copied verbatim
  from the pinned commit (minus `csv-index`, see below).
- `vendor/` — the crates.io dependencies, vendored via `cargo vendor`
  (12 packages). The `.cargo/config.toml` points `crates-io` at this
  directory with a **relative** `directory = "vendor"` path, so the fixture
  keeps building offline after being copied to a temporary working copy.
- `Cargo.lock` — committed, generated against this fixture's workspace
  (after the `csv-index` removal).

## Line endings

`*.rs` and `*.toml` are LF in the working copy (`eol=lf` in the root
`.gitattributes`): the scenarios substitute multi-line fragments of them byte
for byte. A working copy checked out before that attribute keeps CRLF; delete
the directory and restore it (`git checkout -- xtask/fixtures/repos/rust-csv`).

## Modifications relative to upstream

1. **Workspace member removed**: `csv-index` (a separate crate in the upstream
   workspace) is excluded. No scenario exercises it; it would only add the
   `byteorder` dependency and a second member. The `[workspace]` table in
   `Cargo.toml` now lists only `csv-core`.

2. **Test assertion fix** — `tests/tests.rs`, `tutorial_error_01_errored`
   (line ~89):
   - Before: `assert!(out.stderr().contains("thread 'main' panicked"));`
   - After: `assert!(out.stderr().contains("panicked at"));`
   - Reason: recent Rust versions insert the OS thread id into the panic
     message (`thread 'main' (16488) panicked at …`), so the historical
     substring `thread 'main' panicked` no longer matches. The stable
     `panicked at` fragment is asserted instead.

3. **Test removed** — `csv-core/src/reader.rs`, `quote_escapes_no_double`
   (replaced by a comment): it asserted the exact `double_quote(false)`
   behaviour that the `find_and_fix_across_files` scenario breaks, and its
   name and location pointed straight at the fix.

4. **Doctest marked `no_run`** — `src/reader.rs`, `ReaderBuilder::double_quote`:
   its example asserts the same behaviour. It is still compiled, no longer
   run.

5. **Scenario injections** (bug, rename, option removal) are applied on top
   of this base fixture by `xtask/src/ab_scenarios.rs`; the base fixture only
   carries the changes listed above.

## Scenario injections

Each scenario copies the fixture, applies its patch before the turn and, after
the turn, writes `tests/ab_injected.rs` (never seen by the model) before
running its verification commands from the working copy.

| Scenario | Patch before the turn | Injected test asserts | Verification |
|---|---|---|---|
| `find_and_fix_across_files` | `csv-core/src/reader.rs`: the `InDoubleEscapedQuote` transition drops its `double_quote` condition | doubled quotes follow the `double_quote` option | `cargo test --offline`, `cargo test --offline -p csv-core` |
| `rename_public_api` | none | `csv::ByteRecordFields` is exported and iterates | `cargo test --offline`; no `ByteRecordIter` left in `src/` |
| `wire_builder_option` | `src/writer.rs`: `WriterBuilder::escape` (doc + method) removed | `.escape(b'$')` with `double_quote(false)` writes `"a$"b"` | `cargo test --offline` |

With a patch applied and no fix, both test suites stay green: only the
injected test fails (a compile error for `rename_public_api` and
`wire_builder_option`, an assertion for `find_and_fix_across_files`).

## Building / testing offline

From this directory (or any copy of it):

```
cargo build --offline
cargo test --offline
cargo test --offline -p csv-core
```

The relative `vendor` path in `.cargo/config.toml` makes the offline build
work without the network, including when the harness copies the fixture to a
temporary working copy.

Test counts of the base fixture (Windows, rustc 1.98.1): `cargo test
--offline` runs 140 unit tests, the 42 tests of `tests/tests.rs` and 138
doctests (22 ignored); `cargo test --offline -p csv-core` runs 98 unit tests
and 2 doctests.

## Cold/hot build measurements (Windows, rustc 1.98.1)

| Command | Cold | Hot |
|---|---|---|
| `cargo build` (lib) | ~2.5 s | — |
| `cargo test` (full) | ~10 s | ~0.4 s |

With the `CARGO_TARGET_DIR` shared by the ab-corpus harness, a fresh working
copy costs ~20 s for its first `cargo test --offline` (the vendored
dependencies are rebuilt per copy), then ~10 s after each source change;
`cargo test --offline -p csv-core` takes 1–3 s.

Well under the 120 s verification timeout used by the ab-corpus harness.
