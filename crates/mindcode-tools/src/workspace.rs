use mindcode_core::{FileIntent, FileOp};
use std::io;
use std::path::{Component, Path, PathBuf};

/// The directory the agent works in. Paths outside of it stay reachable but
/// are marked so that the permission layer can ask first.
#[derive(Clone, Debug)]
pub struct Workspace {
    root: PathBuf,
}

impl Workspace {
    pub fn new(root: impl AsRef<Path>) -> io::Result<Self> {
        let root = root.as_ref().canonicalize()?;
        if !root.is_dir() {
            return Err(io::Error::other("workspace root is not a directory"));
        }
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn contains(&self, path: &Path) -> bool {
        path.starts_with(&self.root)
    }

    /// The absolute location `raw` refers to, with symlinks resolved as far
    /// as the path exists. Relative paths are relative to the workspace root.
    pub fn resolve(&self, raw: &str) -> Result<PathBuf, String> {
        if raw.is_empty() || raw.chars().any(char::is_control) {
            return Err("path must be non-empty and free of control characters".into());
        }
        let expanded = match raw.strip_prefix("~/") {
            Some(rest) => match std::env::var_os("HOME") {
                Some(home) => PathBuf::from(home).join(rest),
                None => return Err("cannot expand ~ without HOME".into()),
            },
            None => self.root.join(raw),
        };
        let mut lexical = PathBuf::new();
        for component in expanded.components() {
            match component {
                Component::CurDir => {}
                Component::ParentDir => {
                    lexical.pop();
                }
                other => lexical.push(other),
            }
        }
        // Resolve symlinks in the part that exists, then re-attach the rest.
        let mut existing = lexical.clone();
        let mut missing = Vec::new();
        loop {
            match existing.canonicalize() {
                Ok(resolved) => {
                    let mut path = resolved;
                    path.extend(missing.iter().rev());
                    return Ok(path);
                }
                Err(_) => match existing.file_name() {
                    Some(name) => {
                        missing.push(name.to_os_string());
                        existing.pop();
                    }
                    None => return Err(format!("path cannot be resolved: {raw}")),
                },
            }
        }
    }

    pub fn file_intent(&self, operation: FileOp, raw: &str) -> Result<FileIntent, String> {
        let path = self.resolve(raw)?;
        Ok(FileIntent {
            operation,
            raw_path: raw.to_string(),
            outside_workspace: !self.contains(&path),
            path,
        })
    }

    /// How a path is shown to the model: relative inside the workspace,
    /// absolute outside of it.
    pub fn display(&self, path: &Path) -> String {
        path.strip_prefix(&self.root)
            .unwrap_or(path)
            .to_string_lossy()
            .into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;
    use std::fs;

    #[test]
    fn resolves_relative_absolute_and_missing_paths() {
        let dir = TempDir::new();
        let workspace = Workspace::new(dir.path()).unwrap();
        fs::create_dir(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("src/a.rs"), "x").unwrap();

        let inside = workspace.file_intent(FileOp::Read, "src/./a.rs").unwrap();
        assert_eq!(inside.path, dir.path().join("src/a.rs"));
        assert!(!inside.outside_workspace);
        assert_eq!(workspace.display(&inside.path), "src/a.rs");

        let missing = workspace
            .file_intent(FileOp::Write, "new/dir/b.rs")
            .unwrap();
        assert_eq!(missing.path, dir.path().join("new/dir/b.rs"));
        assert!(!missing.outside_workspace);

        let escaped = workspace.file_intent(FileOp::Read, "src/../../x").unwrap();
        assert!(escaped.outside_workspace);
        assert_eq!(escaped.path, dir.path().parent().unwrap().join("x"));

        let absolute = workspace.file_intent(FileOp::Read, "/etc/hosts").unwrap();
        assert!(absolute.outside_workspace);
        assert_eq!(
            workspace.display(&absolute.path),
            absolute.path.to_string_lossy()
        );

        assert!(workspace.resolve("").is_err());
        assert!(workspace.resolve("a\nb").is_err());
    }

    #[test]
    fn symlinks_leaving_the_workspace_are_detected() {
        let dir = TempDir::new();
        let outside = TempDir::new();
        let workspace = Workspace::new(dir.path()).unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();

        let through = workspace
            .file_intent(FileOp::Write, "link/new.txt")
            .unwrap();
        assert!(through.outside_workspace);
        assert_eq!(through.path, outside.path().join("new.txt"));
    }
}
