use mindcode_core::{AgentEvent, BoundaryReason, Message};
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Receives every event of a Run in order. Must return quickly and must not block.
pub type EventSink = Arc<dyn Fn(AgentEvent) + Send + Sync>;

/// Supplies context changes before a reasoning call. Returned messages are
/// committed before the context capacity check and are visible to later calls.
pub type ContextUpdates = Arc<dyn Fn(&[Message]) -> Vec<Message> + Send + Sync>;

/// Questions the Run asks its owner at safe points.
pub trait RunHooks: Send + Sync {
    /// Checked before each reasoning call, before each action starts and
    /// while the user is asked to approve one. A reason makes the Run stop
    /// at the next safe boundary.
    fn yield_requested(&self) -> Option<BoundaryReason> {
        None
    }

    /// Checked right before the Run asks the user a question. A reason makes
    /// the Run stop instead: input that is already waiting takes the place of
    /// the answer. After `None` the owner must hold such input back until the
    /// question is answered.
    fn question_preempted(&self) -> Option<BoundaryReason> {
        self.yield_requested()
    }

    /// Checked right before each reasoning call with the context about to be sent.
    fn context_pressure(&self, _messages: &[Message]) -> bool {
        false
    }
}

pub struct NoHooks;

impl RunHooks for NoHooks {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserAnswer {
    pub prompt_id: String,
    pub text: String,
}

/// The Run's side of its control channel.
pub struct RunControl {
    pub cancel: CancellationToken,
    pub events: EventSink,
    pub hooks: Arc<dyn RunHooks>,
    pub answers: mpsc::UnboundedReceiver<UserAnswer>,
}

/// The owner's side: cancel the Run or answer its question.
#[derive(Clone)]
pub struct RunRemote {
    cancel: CancellationToken,
    answers: mpsc::UnboundedSender<UserAnswer>,
}

impl RunControl {
    pub fn new(events: EventSink, hooks: Arc<dyn RunHooks>) -> (Self, RunRemote) {
        let cancel = CancellationToken::new();
        let (tx, rx) = mpsc::unbounded_channel();
        let control = Self {
            cancel: cancel.clone(),
            events,
            hooks,
            answers: rx,
        };
        (
            control,
            RunRemote {
                cancel,
                answers: tx,
            },
        )
    }

    /// Control without an observer, for callers that only need the result.
    pub fn detached() -> (Self, RunRemote) {
        Self::new(Arc::new(|_| {}), Arc::new(NoHooks))
    }
}

impl RunRemote {
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// Returns false when the Run has already ended.
    pub fn answer(&self, prompt_id: impl Into<String>, text: impl Into<String>) -> bool {
        self.answers
            .send(UserAnswer {
                prompt_id: prompt_id.into(),
                text: text.into(),
            })
            .is_ok()
    }
}
