use crate::EventSink;
use mindcode_core::{now_ms, AgentError, AgentEvent, AgentState, ErrorCode, EventKind, StateMachine};
use std::sync::Mutex;

/// Stamps events with sequence and state, and owns the Run's state machine.
pub(crate) struct Emitter {
    run_id: String,
    sink: EventSink,
    inner: Mutex<(u64, StateMachine)>,
}

impl Emitter {
    pub fn new(run_id: String, sink: EventSink) -> Self {
        Self {
            run_id,
            sink,
            inner: Mutex::new((0, StateMachine::new())),
        }
    }

    pub fn state(&self) -> AgentState {
        self.inner.lock().unwrap().1.state()
    }

    pub fn emit(&self, kind: EventKind) {
        // The sink runs under the lock so that events arrive in sequence order.
        let mut inner = self.inner.lock().unwrap();
        inner.0 += 1;
        (self.sink)(AgentEvent {
            seq: inner.0,
            run_id: self.run_id.clone(),
            timestamp_ms: now_ms(),
            state: inner.1.state(),
            kind,
        });
    }

    pub fn set_state(&self, next: AgentState) -> Result<(), AgentError> {
        let from = self
            .inner
            .lock()
            .unwrap()
            .1
            .transition(next)
            .map_err(|message| AgentError::new(ErrorCode::Internal, message))?;
        self.emit(EventKind::StateChanged { from, to: next });
        Ok(())
    }
}
