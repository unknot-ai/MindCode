//! Executes one bounded Run: budget, deadlines, cancellation and the ReAct loop.

mod config;
mod control;
mod gate;
mod inbox;
mod permissions;
mod react_loop;
mod runtime;
mod scheduler;
mod shared_budget;

pub use config::{RunAllowance, RunConfig, RunInput, TaskRemaining};
pub use control::{
    ContextUpdates, EventSink, NoHooks, RunControl, RunHooks, RunRemote, UserAnswer,
};
pub use gate::DefaultCompletionGate;
pub use inbox::{Inbox, InboxError, InboxMessage, ReceiptStatus};
pub use permissions::{
    ApprovalMode, Approver, PermissionConfig, PermissionController, PermissionRequest,
};
pub use runtime::Runtime;
pub use scheduler::execution_groups;
pub use shared_budget::SharedBudget;

#[cfg(test)]
mod tests;
