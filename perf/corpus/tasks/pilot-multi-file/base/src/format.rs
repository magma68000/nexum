pub fn format_number(value: i64) -> String {
    if value < 0 {
        format!("{}", value.abs())
    } else {
        value.to_string()
    }
}
