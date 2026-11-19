use serde::{Deserialize, Serialize};

/// Phase of a single Run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentState {
    Idle,
    ContextBuilding,
    Thinking,
    ActionValidating,
    ActionExecuting,
    Observing,
    ContextUpdating,
    WaitingForUser,
    /// Stopped at a safe boundary; the task continues in another Run.
    Yielded,
    Final,
    Error,
    Cancelled,
    Timeout,
}

impl AgentState {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Yielded | Self::Final | Self::Error | Self::Cancelled | Self::Timeout
        )
    }

    pub fn can_transition(self, next: AgentState) -> bool {
        use AgentState::*;
        if self.is_terminal() {
            return false;
        }
        // Every running phase may be interrupted by these.
        if matches!(next, Cancelled) {
            return true;
        }
        if matches!(next, Error | Timeout) {
            return self != Idle;
        }
        match self {
            Idle => next == ContextBuilding,
            ContextBuilding => next == Thinking,
            Thinking => matches!(next, Yielded | ActionValidating | WaitingForUser | Final),
            ActionValidating => matches!(next, Yielded | ActionExecuting | Observing),
            ActionExecuting => matches!(next, ActionValidating | Yielded | Observing),
            Observing => next == ContextUpdating,
            ContextUpdating => matches!(next, Yielded | Thinking | WaitingForUser),
            WaitingForUser => next == Thinking,
            Yielded | Final | Error | Cancelled | Timeout => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StateMachine {
    state: AgentState,
}

impl Default for StateMachine {
    fn default() -> Self {
        Self {
            state: AgentState::Idle,
        }
    }
}

impl StateMachine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn state(&self) -> AgentState {
        self.state
    }

    /// Returns the previous state, or an error for a transition the table forbids.
    pub fn transition(&mut self, next: AgentState) -> Result<AgentState, String> {
        if !self.state.can_transition(next) {
            return Err(format!(
                "illegal state transition: {:?} -> {next:?}",
                self.state
            ));
        }
        Ok(std::mem::replace(&mut self.state, next))
    }
}

#[cfg(test)]
mod tests {
    use super::AgentState::*;
    use super::*;

    const ALL: [AgentState; 13] = [
        Idle,
        ContextBuilding,
        Thinking,
        ActionValidating,
        ActionExecuting,
        Observing,
        ContextUpdating,
        WaitingForUser,
        Yielded,
        Final,
        Error,
        Cancelled,
        Timeout,
    ];

    #[test]
    fn happy_path_through_one_action_round() {
        let mut machine = StateMachine::new();
        for next in [
            ContextBuilding,
            Thinking,
            ActionValidating,
            ActionExecuting,
            Observing,
            ContextUpdating,
            Thinking,
            Final,
        ] {
            machine.transition(next).unwrap();
        }
        assert_eq!(machine.state(), Final);
    }

    #[test]
    fn terminal_states_absorb() {
        for terminal in [Yielded, Final, Error, Cancelled, Timeout] {
            for next in ALL {
                assert!(!terminal.can_transition(next), "{terminal:?} -> {next:?}");
            }
        }
    }

    #[test]
    fn illegal_transitions_are_rejected() {
        assert!(!Idle.can_transition(Thinking));
        assert!(!Idle.can_transition(Error));
        assert!(!Thinking.can_transition(Observing));
        assert!(!Thinking.can_transition(ActionExecuting));
        assert!(!Observing.can_transition(Thinking));
        assert!(!Observing.can_transition(Yielded));
        assert!(!WaitingForUser.can_transition(Final));
        let mut machine = StateMachine::new();
        assert!(machine.transition(Final).is_err());
        assert_eq!(machine.state(), Idle);
    }

    #[test]
    fn cancel_is_reachable_from_every_running_state() {
        for state in ALL.into_iter().filter(|s| !s.is_terminal()) {
            assert!(state.can_transition(Cancelled), "{state:?}");
        }
    }

    #[test]
    fn execution_groups_loop_back_to_validation() {
        assert!(ActionExecuting.can_transition(ActionValidating));
        assert!(ActionValidating.can_transition(Observing));
    }
}
