# Work state

`parse_duration_ms` currently supports only whole seconds with an `s` suffix.

Completed:
- `parse_duration_ms("42s") == Some(42_000)`
- invalid input returns `None`

Remaining:
- add `m` suffix (minutes) and `h` suffix (hours)
- reject an empty numeric part or non-numeric value
- keep `s` behavior unchanged
