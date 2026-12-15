pub fn char_count(input: &str) -> usize {
    input.len()
}

pub fn truncate_chars(input: &str, max_chars: usize) -> String {
    input.chars().take(max_chars).collect()
}
