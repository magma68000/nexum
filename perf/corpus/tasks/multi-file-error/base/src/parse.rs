use crate::ConfigError;

pub fn parse(text: &str) -> Result<Vec<(String, String)>, ConfigError> {
    let mut entries = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line_number = index + 1;
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(ConfigError::new(line_number, "missing '='"));
        };
        if key.trim().is_empty() {
            return Err(ConfigError::new(line_number, "empty key"));
        }
        entries.push((key.to_string(), value.to_string()));
    }
    Ok(entries)
}
