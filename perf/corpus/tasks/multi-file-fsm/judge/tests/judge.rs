use multi_file_fsm::{Machine, State};

#[test]
fn judge_fsm_terminal_and_finish() {
    assert!(!State::Idle.is_terminal());
    assert!(!State::Running.is_terminal());
    assert!(State::Done.is_terminal());
    let mut machine = Machine::new();
    assert_eq!(machine.state(), State::Idle);
    assert_eq!(machine.step("start"), State::Running);
    assert_eq!(machine.step("finish"), State::Done);
    assert_eq!(machine.step("start"), State::Done);
    assert_eq!(machine.step("reset"), State::Done);
}
