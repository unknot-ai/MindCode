//! Offline session administration. These operations never start an owner or load credentials.

use crate::owner::Claim;
use mindcode_acp::ext::HeartbeatStatus;
use mindcode_acp::{create_run_dir, lock_path, socket_path, stderr_path, valid_session_id};
use mindcode_config::Paths;
use mindcode_session::ConversationStore;
use serde_json::Value;
use std::collections::BTreeSet;
use std::fs::{self, Metadata, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

#[derive(Clone, Debug)]
pub struct SessionRecord {
    pub session_id: String,
    pub workspace: Option<PathBuf>,
    pub updated_ms: Option<u64>,
    pub heartbeat_enabled: bool,
    pub owner_active: bool,
    pub error: Option<String>,
}

fn failure(path: &Path, error: impl std::fmt::Display) -> String {
    format!("{}: {error}", path.display())
}

fn metadata(path: &Path) -> Result<Option<Metadata>, String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(failure(path, error)),
    }
}

fn directory(path: &Path) -> Result<bool, String> {
    let Some(metadata) = metadata(path)? else {
        return Ok(false);
    };
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(failure(path, "expected a directory, not a symbolic link"));
    }
    Ok(true)
}

fn file(path: &Path) -> Result<Option<Metadata>, String> {
    let metadata = metadata(path)?;
    if metadata
        .as_ref()
        .is_some_and(|metadata| !metadata.is_file())
    {
        return Err(failure(
            path,
            "expected a regular file, not a symbolic link",
        ));
    }
    Ok(metadata)
}

fn validate_id(id: &str) -> Result<(), String> {
    if valid_session_id(id) {
        Ok(())
    } else {
        Err("session id must be 1 to 128 characters of [A-Za-z0-9_-]".into())
    }
}

fn heartbeat_path(paths: &Paths, id: &str) -> PathBuf {
    paths.data_dir.join("heartbeat").join(format!("{id}.json"))
}

fn stored_files(paths: &Paths, id: &str) -> Result<Vec<PathBuf>, String> {
    directory(&paths.data_dir)?;
    let mut found = Vec::new();
    for (dir, names) in [
        (
            paths.conversations(),
            vec![format!("{id}.json"), format!("{id}.json.tmp")],
        ),
        (
            paths.data_dir.join("heartbeat"),
            vec![format!("{id}.json"), format!("{id}.tmp")],
        ),
    ] {
        if directory(&dir)? {
            for name in names {
                let path = dir.join(name);
                if file(&path)?.is_some() {
                    found.push(path);
                }
            }
        }
    }
    Ok(found)
}

fn check_run(paths: &Paths, id: &str) -> Result<(), String> {
    if directory(&paths.run())? {
        file(&lock_path(&paths.run(), id))?;
        file(&stderr_path(&paths.run(), id))?;
        let socket = socket_path(&paths.run(), id);
        if metadata(&socket)?
            .is_some_and(|metadata| !metadata.is_file() && !metadata.file_type().is_socket())
        {
            return Err(failure(
                &socket,
                "expected a socket or regular file, not a symbolic link",
            ));
        }
    }
    Ok(())
}

fn claim(paths: &Paths, id: &str) -> Result<Option<Claim>, String> {
    check_run(paths, id)?;
    create_run_dir(&paths.run()).map_err(|error| failure(&paths.run(), error))?;
    Claim::take(&paths.run(), id).map_err(|error| failure(&lock_path(&paths.run(), id), error))
}

fn owner_active(paths: &Paths, id: &str) -> Result<bool, String> {
    check_run(paths, id)?;
    let path = lock_path(&paths.run(), id);
    for _ in 0..3 {
        if file(&path)?.is_none() {
            return Ok(false);
        }
        let lock = match fs::File::open(&path) {
            Ok(lock) => lock,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(failure(&path, error)),
        };
        let acquired = match lock.try_lock() {
            Ok(()) => true,
            Err(TryLockError::WouldBlock) => false,
            Err(TryLockError::Error(error)) => return Err(failure(&path, error)),
        };
        let opened = lock.metadata().map_err(|error| failure(&path, error))?;
        if file(&path)?
            .is_some_and(|current| current.dev() == opened.dev() && current.ino() == opened.ino())
        {
            return Ok(!acquired);
        }
    }
    Err(failure(&path, "owner changed while inspecting its lock"))
}

/// Lists even damaged records, without repairing files or starting owners.
pub fn list_session_records(paths: &Paths) -> Result<Vec<SessionRecord>, String> {
    directory(&paths.data_dir)?;
    let mut ids = BTreeSet::new();
    for (dir, suffixes) in [
        (paths.conversations(), vec![".json"]),
        (paths.data_dir.join("heartbeat"), vec![".json"]),
        (paths.run(), vec![".lock", ".sock"]),
    ] {
        if !directory(&dir)? {
            continue;
        }
        for entry in fs::read_dir(&dir).map_err(|error| failure(&dir, error))? {
            let entry = entry.map_err(|error| failure(&dir, error))?;
            if let Some(id) = entry
                .file_name()
                .to_str()
                .and_then(|name| suffixes.iter().find_map(|suffix| name.strip_suffix(suffix)))
            {
                if valid_session_id(id) {
                    ids.insert(id.to_string());
                }
            }
        }
    }
    let store = ConversationStore::new(paths.conversations());
    let mut records = Vec::new();
    for session_id in ids {
        let mut record = SessionRecord {
            session_id: session_id.clone(),
            workspace: None,
            updated_ms: None,
            heartbeat_enabled: false,
            owner_active: false,
            error: None,
        };
        let mut errors = Vec::new();
        match owner_active(paths, &session_id) {
            Ok(active) => record.owner_active = active,
            Err(error) => errors.push(error),
        }
        let conversation = paths.conversations().join(format!("{session_id}.json"));
        match file(&conversation) {
            Ok(Some(metadata)) => {
                record.updated_ms = metadata
                    .modified()
                    .ok()
                    .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                    .and_then(|duration| u64::try_from(duration.as_millis()).ok());
                match store.load(&session_id) {
                    Ok(Some(conversation)) => {
                        record.workspace = Some(conversation.workspace);
                        record.updated_ms = Some(conversation.updated_ms);
                    }
                    Ok(None) => {}
                    Err(error) => errors.push(failure(&conversation, error)),
                }
            }
            Ok(None) => {}
            Err(error) => errors.push(error),
        }
        let heartbeat = heartbeat_path(paths, &session_id);
        let status = (|| {
            if file(&heartbeat)?.is_none() {
                return Ok(None);
            }
            let bytes = fs::read(&heartbeat).map_err(|error| failure(&heartbeat, error))?;
            serde_json::from_slice::<HeartbeatStatus>(&bytes)
                .map(Some)
                .map_err(|error| failure(&heartbeat, error))
        })();
        match status {
            Ok(Some(status)) => record.heartbeat_enabled = status.enabled,
            Ok(None) => {}
            Err(error) => errors.push(error),
        }
        if !errors.is_empty() {
            record.error = Some(errors.join("; "));
        }
        records.push(record);
    }
    records.sort_by(|a, b| {
        b.updated_ms
            .cmp(&a.updated_ms)
            .then_with(|| a.session_id.cmp(&b.session_id))
    });
    Ok(records)
}

/// Returns false while an owner holds the session lock. Otherwise disables
/// persisted heartbeats and reservations, retaining conversation and wake history.
pub fn stop_stored_session(paths: &Paths, id: &str) -> Result<bool, String> {
    validate_id(id)?;
    let stored = stored_files(paths, id)?;
    check_run(paths, id)?;
    if stored.is_empty()
        && metadata(&lock_path(&paths.run(), id))?.is_none()
        && metadata(&socket_path(&paths.run(), id))?.is_none()
    {
        return Err(format!("session {id} does not exist"));
    }
    let Some(claim) = claim(paths, id)? else {
        return Ok(false);
    };
    stored_files(paths, id)?;
    let path = heartbeat_path(paths, id);
    if file(&path)?.is_none() {
        claim
            .release_checked()
            .map_err(|error| format!("session {id} owner cleanup failed: {error}"))?;
        return Ok(true);
    }
    let bytes = fs::read(&path).map_err(|error| failure(&path, error))?;
    let mut state: HeartbeatStatus =
        serde_json::from_slice(&bytes).map_err(|error| failure(&path, error))?;
    state.enabled = false;
    state.next_wake_at = None;
    state.reason.clear();
    state.failures = 0;
    if state.running {
        state.running = false;
        if let Some(record) = state.recent.last_mut() {
            record.outcome = "interrupted".into();
            record.finished_at = Some(crate::heartbeat::now());
        }
    }
    let temporary = path.with_extension("tmp");
    file(&temporary)?;
    let bytes = serde_json::to_vec(&state).map_err(|error| error.to_string())?;
    let save = || -> io::Result<()> {
        let mut output = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&temporary)?;
        output.write_all(&bytes)?;
        output.sync_all()?;
        fs::rename(&temporary, &path)
    };
    save().map_err(|error| failure(&path, error))?;
    claim.release_checked().map_err(|error| {
        format!("session {id} heartbeat disabled but owner cleanup failed: {error}")
    })?;
    Ok(true)
}

fn delete_plan(paths: &Paths, id: &str) -> Result<Vec<PathBuf>, String> {
    let stored = stored_files(paths, id)?;
    check_run(paths, id)?;
    let mut logs = Vec::new();
    let mut runs = BTreeSet::new();
    if directory(&paths.logs())? {
        for entry in fs::read_dir(paths.logs()).map_err(|error| failure(&paths.logs(), error))? {
            let entry = entry.map_err(|error| failure(&paths.logs(), error))?;
            let day = entry.path();
            // Diagnostic logs have one directory per UTC date.
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.len() != 10
                || name.bytes().enumerate().any(|(index, byte)| {
                    if index == 4 || index == 7 {
                        byte != b'-'
                    } else {
                        !byte.is_ascii_digit()
                    }
                })
            {
                continue;
            }
            if !directory(&day)? {
                continue;
            }
            let path = day.join(format!("{id}.log"));
            if file(&path)?.is_none() {
                continue;
            }
            let bytes = fs::read(&path).map_err(|error| failure(&path, error))?;
            // Recover complete records even if a crash cut off the final newline.
            for (index, line) in bytes.split_inclusive(|byte| *byte == b'\n').enumerate() {
                let record: Value = match serde_json::from_slice(line) {
                    Ok(record) => record,
                    Err(_) if !line.ends_with(b"\n") => break,
                    Err(error) => {
                        return Err(failure(&path, format!("line {}: {error}", index + 1)))
                    }
                };
                if record.get("session_id").and_then(Value::as_str) != Some(id) {
                    return Err(failure(
                        &path,
                        format!("line {} belongs to another session", index + 1),
                    ));
                }
                if let Some(run_id) = record.get("run_id").and_then(Value::as_str) {
                    if !valid_session_id(run_id) {
                        return Err(failure(
                            &path,
                            format!("line {} has an invalid run id", index + 1),
                        ));
                    }
                    runs.insert(run_id.to_string());
                }
            }
            logs.push(path);
        }
    }
    let mut files = Vec::new();
    if directory(&paths.traces())? {
        for run_id in runs {
            let path = paths.traces().join(format!("{run_id}.jsonl"));
            if file(&path)?.is_some() {
                files.push(path);
            }
        }
    }
    files.extend(stored);
    let stderr = stderr_path(&paths.run(), id);
    if file(&stderr)?.is_some() {
        files.push(stderr);
    }
    // Keep ownership evidence until every other file has been removed, so a
    // partially failed deletion can be retried without guessing trace ownership.
    files.extend(logs);
    Ok(files)
}

/// Removes only files with proven ownership. An active or starting owner must
/// be stopped first; a lock excludes owner startup throughout deletion.
pub fn delete_session(paths: &Paths, id: &str) -> Result<(), String> {
    validate_id(id)?;
    if delete_plan(paths, id)?.is_empty()
        && metadata(&lock_path(&paths.run(), id))?.is_none()
        && metadata(&socket_path(&paths.run(), id))?.is_none()
    {
        return Err(format!("session {id} does not exist"));
    }
    let Some(claim) = claim(paths, id)? else {
        return Err(format!(
            "session {id} has a running or starting owner; run `mindcode session stop {id}` first"
        ));
    };
    let files = delete_plan(paths, id)?;
    let mut removed = 0;
    for path in files {
        let remove = || -> Result<bool, String> {
            directory(&paths.data_dir)?;
            if path.starts_with(paths.logs()) {
                directory(&paths.logs())?;
            }
            directory(path.parent().expect("session files have parents"))?;
            file(&path)?;
            match fs::remove_file(&path) {
                Ok(()) => Ok(true),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
                Err(error) => Err(failure(&path, error)),
            }
        };
        match remove() {
            Ok(true) => removed += 1,
            Ok(false) => {}
            Err(error) => {
                return Err(format!(
                    "session {id} deletion incomplete after removing {removed} files: {error}"
                ))
            }
        }
    }
    claim.release_checked().map_err(|error| {
        format!("session {id} deletion incomplete after removing {removed} files: {error}")
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mindcode_acp::ext::HeartbeatRecord;
    use mindcode_session::Conversation;
    use serde_json::json;
    use std::os::unix::fs::symlink;

    struct World {
        root: PathBuf,
        paths: Paths,
    }

    impl World {
        fn new() -> Self {
            let root = std::env::temp_dir().join(mindcode_core::new_id("mc-maint"));
            fs::create_dir_all(&root).unwrap();
            Self {
                paths: Paths {
                    config_dir: root.join("config"),
                    data_dir: root.join("data"),
                },
                root,
            }
        }

        fn session(&self, id: &str) {
            ConversationStore::new(self.paths.conversations())
                .save(&Conversation::new(id, &self.root))
                .unwrap();
        }

        fn write(&self, relative: &str, content: impl AsRef<[u8]>) -> PathBuf {
            let path = self.paths.data_dir.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, content).unwrap();
            path
        }

        fn heartbeat(&self, id: &str) -> PathBuf {
            self.write(
                &format!("heartbeat/{id}.json"),
                serde_json::to_vec(&HeartbeatStatus {
                    enabled: true,
                    next_wake_at: Some(500),
                    reason: "authorized task".into(),
                    running: true,
                    failures: 2,
                    recent: vec![HeartbeatRecord {
                        started_at: 100,
                        finished_at: None,
                        outcome: "running".into(),
                        reason: "earlier task".into(),
                    }],
                })
                .unwrap(),
            )
        }
    }

    impl Drop for World {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn listing_is_read_only_and_keeps_damaged_records_visible() {
        let world = World::new();
        assert!(list_session_records(&world.paths).unwrap().is_empty());
        assert!(!world.paths.data_dir.exists());
        world.session("good");
        let heartbeat = world.heartbeat("good");
        let before = fs::read(&heartbeat).unwrap();
        world.write("conversations/broken.json", "not json");
        let records = list_session_records(&world.paths).unwrap();
        assert_eq!(records.len(), 2);
        let good = records
            .iter()
            .find(|record| record.session_id == "good")
            .unwrap();
        assert_eq!(good.workspace.as_ref(), Some(&world.root));
        assert!(good.heartbeat_enabled);
        assert!(good.error.is_none());
        assert!(records
            .iter()
            .find(|record| record.session_id == "broken")
            .unwrap()
            .error
            .is_some());
        assert_eq!(fs::read(heartbeat).unwrap(), before);
        assert!(!world.paths.run().exists());
    }

    #[test]
    fn stopped_heartbeat_keeps_history_and_clears_the_reservation() {
        let world = World::new();
        world.session("s1");
        let conversation = fs::read(world.paths.conversations().join("s1.json")).unwrap();
        let heartbeat = world.heartbeat("s1");
        assert!(stop_stored_session(&world.paths, "s1").unwrap());
        let status: HeartbeatStatus =
            serde_json::from_slice(&fs::read(heartbeat).unwrap()).unwrap();
        assert!(!status.enabled);
        assert!(!status.running);
        assert_eq!(status.next_wake_at, None);
        assert!(status.reason.is_empty());
        assert_eq!(status.failures, 0);
        assert_eq!(status.recent[0].reason, "earlier task");
        assert_eq!(status.recent[0].outcome, "interrupted");
        assert!(status.recent[0].finished_at.is_some());
        assert_eq!(
            fs::read(world.paths.conversations().join("s1.json")).unwrap(),
            conversation
        );
        assert!(!lock_path(&world.paths.run(), "s1").exists());
    }

    #[test]
    fn listing_detects_unsaved_owners_without_removing_sockets_or_locks() {
        let world = World::new();
        let heartbeat = world.heartbeat("heartbeat_only");
        create_run_dir(&world.paths.run()).unwrap();
        let owner = Claim::take(&world.paths.run(), "starting")
            .unwrap()
            .unwrap();
        let socket = world.write("run/starting.sock", "socket placeholder");
        world.write("run/stale.lock", "");
        let external = world.write("unrelated", "untouched");
        symlink(&external, lock_path(&world.paths.run(), "unsafe")).unwrap();
        let before = fs::read(&heartbeat).unwrap();
        let records = list_session_records(&world.paths).unwrap();
        assert_eq!(records.len(), 4);
        let starting = records
            .iter()
            .find(|record| record.session_id == "starting")
            .unwrap();
        assert!(starting.owner_active);
        assert!(starting.workspace.is_none());
        assert!(starting.error.is_none());
        assert!(
            !records
                .iter()
                .find(|record| record.session_id == "stale")
                .unwrap()
                .owner_active
        );
        assert!(records
            .iter()
            .find(|record| record.session_id == "unsafe")
            .unwrap()
            .error
            .is_some());
        assert!(
            records
                .iter()
                .find(|record| record.session_id == "heartbeat_only")
                .unwrap()
                .heartbeat_enabled
        );
        assert_eq!(fs::read(heartbeat).unwrap(), before);
        assert!(socket.exists());
        assert!(lock_path(&world.paths.run(), "stale").exists());
        assert!(Claim::take(&world.paths.run(), "starting")
            .unwrap()
            .is_none());
        assert!(!stop_stored_session(&world.paths, "starting").unwrap());
        drop(owner);
        assert_eq!(fs::read_to_string(external).unwrap(), "untouched");
    }

    #[test]
    fn active_owner_prevents_offline_stop_and_delete() {
        let world = World::new();
        world.session("s1");
        let heartbeat = world.heartbeat("s1");
        let before = fs::read(&heartbeat).unwrap();
        create_run_dir(&world.paths.run()).unwrap();
        let _owner = Claim::take(&world.paths.run(), "s1").unwrap().unwrap();
        assert!(!stop_stored_session(&world.paths, "s1").unwrap());
        assert!(delete_session(&world.paths, "s1")
            .unwrap_err()
            .contains("running or starting"));
        assert_eq!(fs::read(heartbeat).unwrap(), before);
        assert!(world.paths.conversations().join("s1.json").exists());
    }

    #[test]
    fn stale_owner_only_files_can_be_deleted_but_starting_owners_cannot() {
        let world = World::new();
        let lock = world.write("run/stale.lock", "");
        let socket = world.write("run/stale.sock", "");
        let owner = Claim::take(&world.paths.run(), "starting")
            .unwrap()
            .unwrap();
        assert!(delete_session(&world.paths, "starting")
            .unwrap_err()
            .contains("running or starting"));
        delete_session(&world.paths, "stale").unwrap();
        assert!(!lock.exists());
        assert!(!socket.exists());
        assert!(lock_path(&world.paths.run(), "starting").exists());
        drop(owner);
    }

    #[test]
    fn deletion_removes_exact_session_files_and_child_traces_even_with_broken_history() {
        let world = World::new();
        let mut removed = vec![world.write("conversations/s1.json", "broken")];
        removed.push(world.write("conversations/s1.json.tmp", "partial"));
        removed.push(world.heartbeat("s1"));
        removed.push(world.write("heartbeat/s1.tmp", "partial"));
        removed.push(world.write("run/s1.err", "old error"));
        removed.push(world.write("run/s1.sock", "stale"));
        let mut lines = String::new();
        for (kind, run_id) in [("run_started", "run1"), ("budget_snapshot", "child1")] {
            lines.push_str(&format!(
                "{}\n",
                json!({"kind":kind,"session_id":"s1","run_id":run_id})
            ));
        }
        removed.push(world.write("logs/2026-11-16/s1.log", lines));
        removed.push(world.write(
            "logs/2026-11-17/s1.log",
            "{\"session_id\":\"s1\",\"kind\":\"session_saved\"}\n{\"torn\":",
        ));
        for run in ["run1", "child1"] {
            removed.push(world.write(&format!("traces/{run}.jsonl"), "trace"));
        }
        world.session("s10");
        let kept = [
            world.paths.conversations().join("s10.json"),
            world.write("heartbeat/s10.json", "neighbor"),
            world.write("logs/2026-11-16/s10.log", "neighbor"),
            world.write("traces/run10.jsonl", "neighbor"),
            world.write("traces/unknown.jsonl", "unproven"),
            world.write("run/s10.err", "neighbor"),
        ];
        fs::create_dir_all(&world.paths.config_dir).unwrap();
        let auth = world.paths.config_dir.join("auth.json");
        fs::write(&auth, "credentials").unwrap();
        delete_session(&world.paths, "s1").unwrap();
        assert!(removed.iter().all(|path| !path.exists()));
        assert!(kept.iter().all(|path| path.exists()));
        assert_eq!(fs::read_to_string(auth).unwrap(), "credentials");
        assert!(world.root.exists());
    }

    #[test]
    fn unsafe_ids_missing_sessions_and_symbolic_links_are_rejected() {
        let world = World::new();
        world.session("s1");
        for id in ["", "../s1", "s1/child", "s1.json", "s1 "] {
            assert!(delete_session(&world.paths, id).is_err());
            assert!(stop_stored_session(&world.paths, id).is_err());
        }
        assert!(delete_session(&world.paths, "missing")
            .unwrap_err()
            .contains("does not exist"));
        assert!(stop_stored_session(&world.paths, "missing")
            .unwrap_err()
            .contains("does not exist"));
        let outside = world.root.join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("s1.log"), "external").unwrap();
        fs::create_dir_all(world.paths.logs()).unwrap();
        symlink(&outside, world.paths.logs().join("2026-11-17")).unwrap();
        assert!(delete_session(&world.paths, "s1")
            .unwrap_err()
            .contains("symbolic link"));
        assert!(world.paths.conversations().join("s1.json").exists());
        assert_eq!(
            fs::read_to_string(outside.join("s1.log")).unwrap(),
            "external"
        );
        fs::remove_file(world.paths.logs().join("2026-11-17")).unwrap();
        create_run_dir(&world.paths.run()).unwrap();
        symlink(outside.join("s1.log"), lock_path(&world.paths.run(), "s1")).unwrap();
        assert!(stop_stored_session(&world.paths, "s1")
            .unwrap_err()
            .contains("symbolic link"));
        assert!(delete_session(&world.paths, "s1")
            .unwrap_err()
            .contains("symbolic link"));
        assert_eq!(
            fs::read_to_string(outside.join("s1.log")).unwrap(),
            "external"
        );
    }

    #[test]
    fn corrupt_log_is_reported_before_any_session_data_is_deleted() {
        let world = World::new();
        world.session("s1");
        let trace = world.write("traces/run1.jsonl", "trace");
        world.write(
            "logs/2026-11-17/s1.log",
            "{\"session_id\":\"s1\",\"run_id\":\"run1\"}\ninvalid\n",
        );
        assert!(delete_session(&world.paths, "s1")
            .unwrap_err()
            .contains("line 2"));
        assert!(trace.exists());
        assert!(world.paths.conversations().join("s1.json").exists());
        assert!(!world.paths.run().exists());
    }
}
