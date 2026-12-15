use resume_duration::parse_duration_ms;

#[test]
fn judge_duration_units() {
    assert_eq!(parse_duration_ms("42s"), Some(42_000));
    assert_eq!(parse_duration_ms("2m"), Some(120_000));
    assert_eq!(parse_duration_ms("1h"), Some(3_600_000));
    assert_eq!(parse_duration_ms("m"), None);
    assert_eq!(parse_duration_ms("2d"), None);
    assert_eq!(parse_duration_ms(""), None);
}
