#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub sku: String,
    pub quantity: u32,
    pub unit_price_cents: u32,
}

pub fn total_units(items: &[Item]) -> u32 {
    items.iter().map(|item| item.quantity).sum()
}

pub fn total_value_cents(items: &[Item]) -> u64 {
    items
        .iter()
        .map(|item| u64::from(item.quantity) * u64::from(item.unit_price_cents))
        .sum()
}
