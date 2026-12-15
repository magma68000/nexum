use resume_refactor::{legacy_score, score, summary};

#[test]
fn judge_resume_summary_uses_score() {
    assert_eq!(score(150), 100);
    assert_eq!(legacy_score(150), 150);
    assert_eq!(summary("team", &[50, 120, 20]), "team: 170");
}
