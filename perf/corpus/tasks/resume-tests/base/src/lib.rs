pub fn parse_duration_ms(input: &str) -> Option<u64> {
    let seconds: u64 = input.strip_suffix('s')?.parse().ok()?;
    Some(seconds * 1000)
}
