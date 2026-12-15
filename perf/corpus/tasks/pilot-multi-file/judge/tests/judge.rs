use pilot_multi_file::normalize_number;

#[test]
fn judge_normalize_trims_and_keeps_sign() {
    assert_eq!(normalize_number(" 42 "), Some("42".to_string()));
    assert_eq!(normalize_number("\t-7\n"), Some("-7".to_string()));
    assert_eq!(normalize_number("0"), Some("0".to_string()));
    assert_eq!(normalize_number("12x"), None);
    assert_eq!(normalize_number(""), None);
}
