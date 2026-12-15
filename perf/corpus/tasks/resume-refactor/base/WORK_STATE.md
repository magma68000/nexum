# Work state

The scoring migration is half complete.

Completed:
- `score(raw: u32) -> u32` caps values at 100.
- `legacy_score(raw: u32) -> u32` is the old implementation and returns `raw`.

Remaining:
- `summary(name: &str, raws: &[u32]) -> String` still calls `legacy_score`.
- It must call `score`, sum the capped scores, and return `"{name}: {total}"`.
- Keep `score` and `legacy_score` unchanged.
