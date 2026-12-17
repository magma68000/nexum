pub fn greet(name: &str) -> String {
    format!("Hello, {}", name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn greet_adds_punctuation() {
        assert_eq!(greet("nexum"), "Hello, nexum!");
    }
}
