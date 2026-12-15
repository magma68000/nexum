use multi_file_error::parse;

#[test]
fn judge_parse_trims_and_reports_line() {
    let entries = parse(" name = alpha \n# comment\nmode=fast").unwrap();
    assert_eq!(
        entries,
        vec![
            ("name".to_string(), "alpha".to_string()),
            ("mode".to_string(), "fast".to_string()),
        ]
    );
    let err = parse("ok=1\nbroken").unwrap_err();
    assert_eq!(err.line, 2);
    assert!(
        err.to_string().contains("line 2"),
        "display must include the line number"
    );
    assert!(parse(" = value").is_err());
}
