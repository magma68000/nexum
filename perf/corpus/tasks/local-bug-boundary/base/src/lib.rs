pub fn take_last(values: &[i32], count: usize) -> Vec<i32> {
    let start = values.len() - count;
    values[start..].to_vec()
}
