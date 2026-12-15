use crate::State;

#[derive(Debug, Default)]
pub struct Machine {
    state: State,
}

impl Machine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn state(&self) -> State {
        self.state
    }

    pub fn step(&mut self, event: &str) -> State {
        self.state = match (self.state, event) {
            (State::Idle, "start") => State::Running,
            (State::Running, "finish") => State::Done,
            (State::Running, "reset") => State::Idle,
            (State::Done, _) => State::Done,
            (state, _) => state,
        };
        self.state
    }
}
