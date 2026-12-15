pub fn parse_duration_ms(input: &str) -> Option<u64> {
    let (number, multiplier) = if let Some(value) = input.strip_suffix('s') {
        (value, 1_000u64)
    } else if let Some(value) = input.strip_suffix('m') {
        (value, 60_000u64)
    } else if let Some(value) = input.strip_suffix('h') {
        (value, 3_600_000u64)
    } else {
        return None;
    };
    let amount: u64 = number.parse().ok()?;
    amount.checked_mul(multiplier)
}
