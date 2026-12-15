use std::collections::BTreeMap;

pub fn parse_flags(args: &[&str]) -> Result<BTreeMap<String, String>, String> {
    let mut map = BTreeMap::new();
    for arg in args {
        let Some(rest) = arg.strip_prefix("--") else {
            return Err(format!("invalid flag: {arg}"));
        };
        if rest.is_empty() {
            return Err("empty key".to_string());
        }
        let (key, value) = match rest.split_once('=') {
            Some((key, value)) => (key, value),
            None => (rest, "true"),
        };
        if key.is_empty() {
            return Err("empty key".to_string());
        }
        map.insert(key.to_string(), value.to_string());
    }
    Ok(map)
}
