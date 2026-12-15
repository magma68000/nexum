pub fn score(raw: u32) -> u32 {
    raw.min(100)
}

pub fn legacy_score(raw: u32) -> u32 {
    raw
}

pub fn summary(name: &str, raws: &[u32]) -> String {
    let total: u32 = raws.iter().map(|raw| legacy_score(*raw)).sum();
    format!("{name}: {total}")
}
