use pilot_resume_session::{Item, total_units, total_value_cents};

fn item(quantity: u32, unit_price_cents: u32) -> Item {
    Item {
        sku: "sku".to_string(),
        quantity,
        unit_price_cents,
    }
}

#[test]
fn judge_resume_inventory_total() {
    let items = [item(2, 150), item(3, 99)];
    assert_eq!(total_units(&items), 5);
    assert_eq!(total_value_cents(&items), 597);
    assert_eq!(total_value_cents(&[]), 0);
}
