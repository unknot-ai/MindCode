//! Process execution: commands run in their own process group, either to
//! completion or as sessions the model keeps interacting with.

mod risk;
mod session;
mod tools;

pub use session::{ExecConfig, ExecManager, ProcessSource, ProcessUpdate, SessionEnvironment};
pub use tools::exec_tools;
