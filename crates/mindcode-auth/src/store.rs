use crate::{random_value, AuthError, Credential};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct State {
    #[serde(default)]
    pub login_generation: u64,
    #[serde(default)]
    pub profiles: BTreeMap<String, Profile>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Profile {
    pub subject: String,
    pub account_id: String,
    #[serde(default)]
    pub access_subject: Option<String>,
    pub email: Option<String>,
    pub id_token: Option<String>,
    pub access_token: Option<String>,
    pub refresh_token: Option<String>,
    pub expires_at: u64,
}

impl Profile {
    pub fn clear_tokens(&mut self) {
        self.id_token = None;
        self.access_token = None;
        self.refresh_token = None;
        self.expires_at = 0;
    }

    pub fn usable_token(&self, now: u64) -> Option<&str> {
        (self.expires_at > now.saturating_add(60))
            .then_some(self.access_token.as_deref())
            .flatten()
            .filter(|token| !token.is_empty())
    }
}

pub(crate) fn read_json<T: serde::de::DeserializeOwned + Default>(
    path: &Path,
) -> Result<T, AuthError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(T::default()),
        Err(_) => return Err(AuthError::local("Cannot read the credential file")),
    };
    if !metadata.is_file() || metadata.len() > MAX_FILE_BYTES {
        return Err(AuthError::local(
            "The credential file is not a regular file or is too large",
        ));
    }
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|_| AuthError::local("Cannot read the credential file"))?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(AuthError::local("The credential file is too large"));
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| AuthError::local("The credential file is not valid JSON"))
}

pub(crate) fn read_state(directory: &Path) -> Result<State, AuthError> {
    read_json(&directory.join("auth-openai-codex.json"))
}

pub(crate) fn write_state(directory: &Path, state: &State) -> Result<(), AuthError> {
    write_json(&directory.join("auth-openai-codex.json"), state)
}

pub(crate) fn write_json(path: &Path, value: &impl Serialize) -> Result<(), AuthError> {
    let directory = path
        .parent()
        .ok_or_else(|| AuthError::local("Invalid credential path"))?;
    if let Ok(metadata) = fs::symlink_metadata(path) {
        if !metadata.is_file() {
            return Err(AuthError::local(
                "Refusing to replace a non-regular credential file",
            ));
        }
    }
    let temporary = directory.join(format!(".auth-{}.tmp", random_value()?));
    let result = (|| {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&temporary)
            .map_err(|_| AuthError::local("Cannot create a private credential file"))?;
        serde_json::to_writer_pretty(&mut file, value)
            .map_err(|_| AuthError::local("Cannot encode credentials"))?;
        file.write_all(b"\n")
            .and_then(|()| file.sync_all())
            .map_err(|_| AuthError::local("Cannot save credentials"))?;
        fs::rename(&temporary, path)
            .map_err(|_| AuthError::local("Cannot replace the credential file"))?;
        File::open(directory)
            .and_then(|file| file.sync_all())
            .map_err(|_| AuthError::local("Cannot synchronize the credential directory"))
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

pub(crate) fn prepare_directory(directory: &Path) -> Result<PathBuf, AuthError> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)
        .map_err(|_| AuthError::local("Cannot create the configuration directory"))?;
    directory
        .canonicalize()
        .map_err(|_| AuthError::local("Cannot resolve the configuration directory"))
}

/// The lock has its own inode: replacing a credential file cannot release it.
pub(crate) async fn lock(directory: &Path) -> Result<File, AuthError> {
    let directory = prepare_directory(directory)?;
    let path = directory.join("auth.lock");
    if let Ok(metadata) = fs::symlink_metadata(&path) {
        if !metadata.is_file() {
            return Err(AuthError::local(
                "The credential lock is not a regular file",
            ));
        }
    }
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .map_err(|_| AuthError::local("Cannot open the credential lock"))?;
    file.set_permissions(fs::Permissions::from_mode(0o600))
        .map_err(|_| AuthError::local("Cannot protect the credential lock"))?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(TryLockError::WouldBlock) => {
                return Err(AuthError::temporary(
                    "Another process is updating credentials; try again",
                ))
            }
            Err(TryLockError::Error(_)) => return Err(AuthError::local("Cannot lock credentials")),
        }
    }
}

pub fn load_auth(directory: &Path) -> Result<BTreeMap<String, Credential>, AuthError> {
    let entries: BTreeMap<String, Value> = read_json(&directory.join("auth.json"))?;
    let mut credentials = BTreeMap::new();
    for (provider, entry) in entries {
        if !entry.is_object() {
            return Err(AuthError::local(
                "Each auth.json provider entry must be an object",
            ));
        }
        if entry.get("key").is_some_and(|key| !key.is_string()) {
            return Err(AuthError::local("An auth.json key must be a string"));
        }
        if entry.get("codex").is_some_and(|codex| {
            !codex.is_object()
                || !codex.get("profile_id").is_some_and(|id| {
                    id.as_str().is_some_and(|id| {
                        (1..=128).contains(&id.len())
                            && id.bytes().all(|byte| {
                                byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')
                            })
                    })
                })
        }) {
            return Err(AuthError::local(
                "An auth.json Codex entry needs a valid profile_id",
            ));
        }
        let key = entry
            .get("key")
            .and_then(Value::as_str)
            .filter(|key| !key.is_empty());
        let profile = entry
            .get("codex")
            .and_then(|codex| codex.get("profile_id"))
            .and_then(Value::as_str);
        match (key, profile) {
            (Some(_), Some(_)) => {
                return Err(AuthError::local(
                    "An auth.json entry cannot contain both an API key and Codex OAuth",
                ))
            }
            (Some(key), None) => {
                credentials.insert(provider, Credential::ApiKey(key.to_string()));
            }
            (None, Some(profile_id)) if provider == "openai" => {
                let directory = directory
                    .canonicalize()
                    .map_err(|_| AuthError::local("Cannot resolve the credential directory"))?;
                credentials.insert(
                    provider,
                    Credential::ChatGpt {
                        directory,
                        profile_id: profile_id.to_string(),
                    },
                );
            }
            (None, Some(_)) => {
                return Err(AuthError::local("Codex OAuth is only supported for OpenAI"))
            }
            // Earlier SIWC OAuth references use a different token audience and
            // must never be resolved as Codex subscription credentials.
            (None, None) => {}
        }
    }
    Ok(credentials)
}

pub(crate) fn activate(directory: &Path, provider: &str, value: Value) -> Result<(), AuthError> {
    let path = directory.join("auth.json");
    let mut entries: BTreeMap<String, Value> = read_json(&path)?;
    entries.insert(provider.to_string(), value);
    write_json(&path, &entries)
}
