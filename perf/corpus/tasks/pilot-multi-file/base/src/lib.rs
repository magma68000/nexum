pub mod format;
pub mod parse;

pub fn normalize_number(input: &str) -> Option<String> {
    let value = parse::parse_number(input)?;
    Some(format::format_number(value))
}
