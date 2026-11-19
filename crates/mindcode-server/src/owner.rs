//! The process side of a session owner: it holds the session's lock and
//! listens on its socket for as long as it lives.

use mindcode_acp::{lock_path, socket_path, stderr_path};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use tokio::net::UnixListener;

/// Proof of being the only owner of a session. Dropping it removes the
/// socket and the lock.
pub(crate) struct Claim {
    run_dir: PathBuf,
    session_id: String,
    _lock: File,
    released: bool,
}

impl Claim {
    /// `None` when another process owns the session.
    pub fn take(run_dir: &Path, session_id: &str) -> io::Result<Option<Self>> {
        let path = lock_path(run_dir, session_id);
        let lock = loop {
            let file = OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .mode(0o600)
                .open(&path)?;
            match file.try_lock() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => return Ok(None),
                Err(TryLockError::Error(cause)) => return Err(cause),
            }
            // A previous owner may have removed the file after it was opened
            // here; a lock on that one would exclude nobody.
            let current = fs::metadata(&path).map(|metadata| metadata.ino()).ok();
            if current == Some(file.metadata()?.ino()) {
                break file;
            }
        };
        // Left behind by an owner that did not exit cleanly.
        let _ = fs::remove_file(socket_path(run_dir, session_id));
        Ok(Some(Self {
            run_dir: run_dir.to_path_buf(),
            session_id: session_id.to_string(),
            _lock: lock,
            released: false,
        }))
    }

    pub fn listen(&self) -> io::Result<UnixListener> {
        UnixListener::bind(socket_path(&self.run_dir, &self.session_id))
    }

    /// Ends a clean run. What a failed owner wrote to its standard error
    /// stays for whoever started it.
    pub fn release(self) {
        let _ = self.release_checked();
    }

    /// Reports leftover owner files to explicit session maintenance callers.
    pub fn release_checked(mut self) -> io::Result<()> {
        remove(&stderr_path(&self.run_dir, &self.session_id))?;
        self.cleanup()
    }

    fn cleanup(&mut self) -> io::Result<()> {
        remove(&socket_path(&self.run_dir, &self.session_id))?;
        // Once the lock path is gone, a successor can start immediately.
        // Drop must never remove that successor's files.
        remove(&lock_path(&self.run_dir, &self.session_id))?;
        self.released = true;
        Ok(())
    }
}

fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io::Error::new(
            error.kind(),
            format!("{}: {error}", path.display()),
        )),
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        let _ = fs::remove_file(socket_path(&self.run_dir, &self.session_id));
        // Last, while the lock is still held.
        let _ = fs::remove_file(lock_path(&self.run_dir, &self.session_id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_has_one_owner_at_a_time() {
        let dir = std::env::temp_dir().join(mindcode_core::new_id("mc"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(socket_path(&dir, "s1"), "stale").unwrap();

        let first = Claim::take(&dir, "s1").unwrap().unwrap();
        assert!(!socket_path(&dir, "s1").exists());
        assert!(Claim::take(&dir, "s1").unwrap().is_none());
        let other = Claim::take(&dir, "s2").unwrap().unwrap();

        fs::write(stderr_path(&dir, "s1"), "").unwrap();
        drop(first);
        assert!(!lock_path(&dir, "s1").exists());
        assert!(stderr_path(&dir, "s1").exists());
        let again = Claim::take(&dir, "s1").unwrap().unwrap();
        again.release();
        drop(other);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn checked_release_reports_cleanup_errors_without_requiring_permission_failures() {
        for suffix in ["err", "sock", "lock"] {
            let dir = std::env::temp_dir().join(mindcode_core::new_id("mc"));
            fs::create_dir_all(&dir).unwrap();
            let claim = Claim::take(&dir, "s1").unwrap().unwrap();
            let blocked = dir.join(format!("s1.{suffix}"));
            if blocked.exists() {
                fs::remove_file(&blocked).unwrap();
            }
            fs::create_dir(&blocked).unwrap();
            let error = claim.release_checked().unwrap_err();
            assert!(error.to_string().contains(&format!("s1.{suffix}")));
            assert!(blocked.is_dir());
            if suffix != "lock" {
                assert!(!lock_path(&dir, "s1").exists());
            }
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn dropping_a_released_claim_preserves_the_next_owners_files() {
        let dir = std::env::temp_dir().join(mindcode_core::new_id("mc"));
        fs::create_dir_all(&dir).unwrap();
        let mut first = Claim::take(&dir, "s1").unwrap().unwrap();
        first.cleanup().unwrap();
        let next = Claim::take(&dir, "s1").unwrap().unwrap();
        fs::write(socket_path(&dir, "s1"), "new socket").unwrap();
        drop(first);
        assert!(lock_path(&dir, "s1").exists());
        assert_eq!(
            fs::read_to_string(socket_path(&dir, "s1")).unwrap(),
            "new socket"
        );
        assert!(Claim::take(&dir, "s1").unwrap().is_none());
        next.release_checked().unwrap();
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        fs::remove_dir_all(dir).unwrap();
    }
}
