pub fn parse_number(input: &str) -> Option<i64> {
    input.trim().parse().ok()
}
