//! Sessions and tasks. A session owns one conversation and works on one task
//! at a time; a task is one user request or host wakeup and runs as bounded Runs.

mod compaction;
mod conversation;
mod session;
#[cfg(test)]
mod tests;

pub use compaction::{Compaction, ContextPolicy};
pub use conversation::{Conversation, ConversationNotice, ConversationStore, Replacement};
pub use session::{
    CompactionState, CompactionStatus, CompactionTrigger, ContextUsage, Engine, Question, RunRef,
    Session, SessionConfig, SessionError, SessionEvent, SessionSnapshot, TaskRequest, Wakeup,
};

#[cfg(test)]
pub(crate) mod testing {
    use std::path::{Path, PathBuf};

    /// A directory under the system temp dir, removed on drop.
    pub struct TempDir(PathBuf);

    impl TempDir {
        pub fn new() -> Self {
            let path = std::env::temp_dir().join(mindcode_core::new_id("mindcode-session"));
            std::fs::create_dir_all(&path).unwrap();
            Self(path.canonicalize().unwrap())
        }

        pub fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}
