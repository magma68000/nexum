use local_bug_utf8::{char_count, truncate_chars};

#[test]
fn judge_counts_unicode_scalars() {
    assert_eq!(char_count("hello"), 5);
    assert_eq!(char_count("héllo"), 5);
    assert_eq!(char_count(""), 0);
    assert_eq!(truncate_chars("héllo", 2), "hé");
}
