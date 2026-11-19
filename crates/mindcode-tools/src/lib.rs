//! Tools the agent can call: the tool contract, the registry and executor
//! behind the runtime's `ActionExecutor`, and the built-in file and process tools.

#[cfg(not(unix))]
compile_error!("mindcode-tools supports Unix only");

mod exec;
mod executor;
mod files;
mod registry;
mod tool;
mod workspace;

pub use exec::{
    exec_tools, ExecConfig, ExecManager, ProcessSource, ProcessUpdate, SessionEnvironment,
};
pub use executor::ToolExecutor;
pub use files::{EditTool, ReadTool, WriteTool};
pub use registry::ToolRegistry;
pub use tool::{failure, Plan, Tool};
pub use workspace::Workspace;

use std::sync::Arc;

/// The built-in tools in the order they are offered to the model: `read`,
/// `write`, `edit`, `command`, `write_stdin`, `close_stdin`, `kill_session`.
pub fn builtin_tools(workspace: &Workspace, exec: Arc<ExecManager>) -> Vec<Arc<dyn Tool>> {
    let mut tools: Vec<Arc<dyn Tool>> = vec![
        Arc::new(ReadTool::new(workspace.clone())),
        Arc::new(WriteTool::new(workspace.clone())),
        Arc::new(EditTool::new(workspace.clone())),
    ];
    tools.extend(exec_tools(workspace, exec));
    tools
}

#[cfg(test)]
pub(crate) mod testing {
    use std::path::{Path, PathBuf};

    /// A directory under the system temp dir, removed on drop.
    pub struct TempDir(PathBuf);

    impl TempDir {
        pub fn new() -> Self {
            let path = std::env::temp_dir().join(mindcode_core::new_id("mindcode-tools"));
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
