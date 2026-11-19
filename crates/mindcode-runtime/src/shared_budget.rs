use std::sync::Mutex;
use std::time::Duration;
use tokio::time::Instant;

struct State {
    steps: Option<u32>,
    tool_calls: Option<u32>,
    deadline: Option<Instant>,
}

/// Steps, tool calls and wall-clock time consumed jointly by several runtimes.
pub struct SharedBudget {
    state: Mutex<State>,
}

impl SharedBudget {
    pub fn new(steps: Option<u32>, tool_calls: Option<u32>, runtime: Option<Duration>) -> Self {
        Self {
            state: Mutex::new(State {
                steps,
                tool_calls,
                deadline: runtime.map(|d| Instant::now() + d),
            }),
        }
    }

    /// Starts a fresh allowance, e.g. for a new authorization epoch.
    pub fn reset(&self, steps: Option<u32>, tool_calls: Option<u32>, runtime: Option<Duration>) {
        *self.state.lock().unwrap() = State {
            steps,
            tool_calls,
            deadline: runtime.map(|d| Instant::now() + d),
        };
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.state.lock().unwrap().deadline
    }

    /// Consumes one reasoning step; false when none is left.
    pub fn try_take_step(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.deadline.is_some_and(|d| Instant::now() >= d) {
            return false;
        }
        match &mut state.steps {
            Some(0) => false,
            Some(left) => {
                *left -= 1;
                true
            }
            None => true,
        }
    }

    /// Reserves `count` tool calls atomically; all or nothing.
    pub fn try_reserve_tool_calls(&self, count: u32) -> bool {
        let mut state = self.state.lock().unwrap();
        match &mut state.tool_calls {
            Some(left) if *left < count => false,
            Some(left) => {
                *left -= count;
                true
            }
            None => true,
        }
    }

    /// Returns reserved tool calls that never started.
    pub fn refund_tool_calls(&self, count: u32) {
        if let Some(left) = &mut self.state.lock().unwrap().tool_calls {
            *left += count;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_and_tool_calls_are_bounded_and_refundable() {
        let budget = SharedBudget::new(Some(1), Some(3), None);
        assert!(budget.try_take_step());
        assert!(!budget.try_take_step());

        assert!(!budget.try_reserve_tool_calls(4));
        assert!(budget.try_reserve_tool_calls(3));
        assert!(!budget.try_reserve_tool_calls(1));
        budget.refund_tool_calls(2);
        assert!(budget.try_reserve_tool_calls(2));

        let unlimited = SharedBudget::new(None, None, None);
        assert!(unlimited.try_take_step());
        assert!(unlimited.try_reserve_tool_calls(1000));
    }

    #[tokio::test(start_paused = true)]
    async fn expired_deadline_blocks_steps() {
        let budget = SharedBudget::new(None, None, Some(Duration::from_secs(1)));
        assert!(budget.try_take_step());
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(!budget.try_take_step());
    }
}
