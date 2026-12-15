#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub sku: String,
    pub quantity: u32,
    pub unit_price_cents: u32,
}

pub fn total_units(items: &[Item]) -> u32 {
    items.iter().map(|item| item.quantity).sum()
}

pub fn total_value_cents(_items: &[Item]) -> u64 {
    0
}
