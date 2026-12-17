pub struct Config {
    pub name: String,
}

impl Config {
    pub fn default() -> Config {
        Config {
            name: "nexum".to_string(),
        }
    }
}
