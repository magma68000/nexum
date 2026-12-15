#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum State {
    #[default]
    Idle,
    Running,
    Done,
}

impl State {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Idle | Self::Done)
    }
}
