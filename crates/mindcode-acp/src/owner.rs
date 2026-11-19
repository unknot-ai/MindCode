//! Finding and starting session owners. Every session is served by one
//! background process that listens on a Unix socket named after the session.

use mindcode_config::Profile;
use serde_json::{json, Value};
use std::fs;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::time::{sleep, timeout, Instant};

const START_TIMEOUT: Duration = Duration::from_secs(10);
const CALL_TIMEOUT: Duration = Duration::from_secs(5);

/// IDs double as file names.
pub fn valid_session_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

pub fn new_session_id() -> String {
    mindcode_core::new_id("ses")
}

pub fn socket_path(run_dir: &Path, session_id: &str) -> PathBuf {
    run_dir.join(format!("{session_id}.sock"))
}

pub fn lock_path(run_dir: &Path, session_id: &str) -> PathBuf {
    run_dir.join(format!("{session_id}.lock"))
}

/// Where an owner's standard error goes; it explains a failed start.
pub fn stderr_path(run_dir: &Path, session_id: &str) -> PathBuf {
    run_dir.join(format!("{session_id}.err"))
}

/// Creates the directory that holds sockets and locks, private to the user.
pub fn create_run_dir(run_dir: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(run_dir)
}

/// Starts owners and connects to them. A new session's owner is started as
/// `<program> serve --session-id ID --workspace DIR --profile NAME`, a stored
/// session's with `--resume ID` in place of `--session-id ID`.
#[derive(Clone, Debug)]
pub struct Owners {
    pub run_dir: PathBuf,
    pub program: PathBuf,
    pub profile: Profile,
}

impl Owners {
    /// Connects to the session's owner if one is running.
    pub async fn connect(&self, session_id: &str) -> Option<UnixStream> {
        if !valid_session_id(session_id) {
            return None;
        }
        UnixStream::connect(socket_path(&self.run_dir, session_id))
            .await
            .ok()
    }

    /// Sessions that have a running owner.
    pub async fn running(&self) -> Vec<String> {
        let Ok(entries) = fs::read_dir(&self.run_dir) else {
            return Vec::new();
        };
        let mut ids: Vec<String> = entries
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                name.strip_suffix(".sock").map(str::to_owned)
            })
            .collect();
        ids.sort();
        let mut running = Vec::new();
        for id in ids {
            if self.connect(&id).await.is_some() {
                running.push(id);
            }
        }
        running
    }

    /// Connects to the session's owner, starting one if there is none. With
    /// `resume` the session has to exist already.
    pub async fn open(
        &self,
        session_id: &str,
        workspace: &Path,
        resume: bool,
    ) -> Result<UnixStream, String> {
        if !valid_session_id(session_id) {
            return Err(format!("invalid session id {session_id:?}"));
        }
        if let Some(stream) = self.connect(session_id).await {
            return Ok(stream);
        }
        let failed = |cause: io::Error| format!("cannot start the session owner: {cause}");
        create_run_dir(&self.run_dir).map_err(failed)?;
        let errors = stderr_path(&self.run_dir, session_id);
        let stderr = fs::File::create(&errors).map_err(failed)?;
        let mut command = tokio::process::Command::new(&self.program);
        command
            .arg("serve")
            .args([if resume { "--resume" } else { "--session-id" }, session_id])
            .arg("--workspace")
            .arg(workspace)
            .args(["--profile", self.profile.as_str()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(stderr)
            // Outlives the terminal's foreground job, so Ctrl-C does not reach it.
            .process_group(0);
        let mut child = command.spawn().map_err(failed)?;
        let deadline = Instant::now() + START_TIMEOUT;
        let mut exited = false;
        loop {
            if let Some(stream) = self.connect(session_id).await {
                return Ok(stream);
            }
            if !exited {
                if let Some(status) = child.try_wait().map_err(failed)? {
                    // An owner that lost the race for the session exits
                    // cleanly; the winner is about to listen.
                    if !status.success() {
                        let detail = fs::read_to_string(&errors).unwrap_or_default();
                        let _ = fs::remove_file(&errors);
                        return Err(match detail.trim() {
                            "" => format!("the session owner exited: {status}"),
                            detail => detail.to_string(),
                        });
                    }
                    exited = true;
                }
            }
            if Instant::now() >= deadline {
                return Err("the session owner did not start in time".into());
            }
            sleep(Duration::from_millis(20)).await;
        }
    }
}

/// One request on a connection of its own. Anything else the peer sends
/// meanwhile is skipped.
pub async fn call(stream: UnixStream, method: &str, params: Value) -> Result<Value, String> {
    call_with_timeout(stream, method, params, CALL_TIMEOUT).await
}

/// A maintenance request can wait for process cleanup longer than a status query.
pub async fn call_with_timeout(
    stream: UnixStream,
    method: &str,
    params: Value,
    limit: Duration,
) -> Result<Value, String> {
    let exchange = async {
        let (read, mut write) = stream.into_split();
        let request = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        write
            .write_all(format!("{request}\n").as_bytes())
            .await
            .map_err(|cause| cause.to_string())?;
        let mut lines = BufReader::new(read).lines();
        while let Some(line) = lines.next_line().await.map_err(|cause| cause.to_string())? {
            let Ok(message) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if message.get("method").is_some() || message["id"] != 1 {
                continue;
            }
            return match message.get("error") {
                Some(error) => Err(error["message"].as_str().unwrap_or("request failed").into()),
                None => Ok(message["result"].clone()),
            };
        }
        Err("the session owner closed the connection".to_string())
    };
    match timeout(limit, exchange).await {
        Ok(result) => result,
        Err(_) => Err("the session owner did not answer".into()),
    }
}

/// One notification on a connection of its own.
pub async fn notify(mut stream: UnixStream, method: &str, params: Value) -> io::Result<()> {
    let notification = json!({"jsonrpc": "2.0", "method": method, "params": params});
    stream
        .write_all(format!("{notification}\n").as_bytes())
        .await?;
    stream.shutdown().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_ids_are_safe_file_names() {
        assert!(valid_session_id(&new_session_id()));
        assert!(valid_session_id("a_B-9"));
        for bad in ["", "a/b", "a.b", "..", "a b", &"x".repeat(129)] {
            assert!(!valid_session_id(bad), "{bad:?}");
        }
        assert_eq!(
            socket_path(Path::new("/run"), "s1"),
            Path::new("/run/s1.sock")
        );
    }

    #[tokio::test]
    async fn a_failed_start_reports_what_the_owner_said() {
        let dir = std::env::temp_dir().join(mindcode_core::new_id("mc"));
        let script = dir.join("owner.sh");
        fs::create_dir_all(&dir).unwrap();
        fs::write(&script, "#!/bin/sh\necho 'no usable model' >&2\nexit 1\n").unwrap();
        fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let owners = Owners {
            run_dir: dir.join("run"),
            program: script,
            profile: Profile::Interactive,
        };

        assert!(owners.connect("s1").await.is_none());
        assert!(owners.running().await.is_empty());
        let error = owners.open("s1", &dir, false).await.unwrap_err();
        assert_eq!(error, "no usable model");
        assert!(!stderr_path(&owners.run_dir, "s1").exists());
        let error = owners.open("../s1", &dir, false).await.unwrap_err();
        assert!(error.contains("invalid session id"), "{error}");
        fs::remove_dir_all(&dir).unwrap();
    }
}
