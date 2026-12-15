use local_bug_boundary::take_last;

#[test]
fn judge_take_last_bounds() {
    let values = [1, 2, 3];
    assert_eq!(take_last(&values, 2), vec![2, 3]);
    assert_eq!(take_last(&values, 0), Vec::<i32>::new());
    assert_eq!(take_last(&values, 9), vec![1, 2, 3]);
    assert_eq!(take_last(&[], 3), Vec::<i32>::new());
}
