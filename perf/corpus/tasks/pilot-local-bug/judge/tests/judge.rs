use pilot_local_bug::clamp_percent;

#[test]
fn judge_clamps_percent_bounds() {
    assert_eq!(clamp_percent(-10), 0);
    assert_eq!(clamp_percent(0), 0);
    assert_eq!(clamp_percent(1), 1);
    assert_eq!(clamp_percent(57), 57);
    assert_eq!(clamp_percent(100), 100);
    assert_eq!(clamp_percent(250), 100);
}
