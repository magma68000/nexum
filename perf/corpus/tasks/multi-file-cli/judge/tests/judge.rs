use multi_file_cli::{parse_flags, render_flags};

#[test]
fn judge_flags_and_render() {
    let flags = parse_flags(&["--name=nexum", "--verbose"]).unwrap();
    assert_eq!(flags.get("name").map(String::as_str), Some("nexum"));
    assert_eq!(flags.get("verbose").map(String::as_str), Some("true"));
    assert_eq!(render_flags(&flags), "name=nexum\nverbose=true");
    assert!(parse_flags(&["name=nexum"]).is_err());
    assert!(parse_flags(&["--=x"]).is_err());
}
