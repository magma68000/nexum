# rust-csv fixture (ab-corpus hard scenarios)

Vendored copy of the `csv` crate, pinned to a fixed upstream commit, used as a
"real repository" fixture for the ab-corpus scenarios that require searching
across several files before fixing.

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

3. **Scenario-specific injections** (bug, rename, option removal) are applied
   on top of this base fixture by the ab-corpus scenario definitions and are
   described in their own `FIXTURE.md` notes / scenario comments. The base
   fixture here is pristine except for the two changes above.

## Building / testing offline

From this directory (or any copy of it):

```
cargo build --offline
cargo test --offline
```

The relative `vendor` path in `.cargo/config.toml` makes the offline build
work without the network, including when the harness copies the fixture to a
temporary working copy.

## Cold/hot build measurements (Windows, rustc 1.98.1)

| Command | Cold | Hot |
|---|---|---|
| `cargo build` (lib) | ~2.5 s | — |
| `cargo test` (full) | ~10 s | ~0.4 s |

Well under the 120 s verification timeout used by the ab-corpus harness.
