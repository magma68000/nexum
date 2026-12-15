use std::collections::BTreeMap;

pub fn render_flags(flags: &BTreeMap<String, String>) -> String {
    flags
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join("\n")
}
