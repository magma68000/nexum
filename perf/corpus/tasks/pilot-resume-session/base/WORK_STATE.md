# Work state

The inventory module is partially implemented.

- `Item` struct: done.
- `total_units(items)`: done; returns the sum of item quantities.
- `total_value_cents(items)`: stubbed at 0. It must return the sum of
  `quantity as u64 * unit_price_cents as u64` for all items (no overflow).
- Public re-export in `src/lib.rs`: done.
- Remaining work: implement `total_value_cents` and keep `total_units` unchanged.
