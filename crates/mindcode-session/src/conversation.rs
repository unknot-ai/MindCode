//! What a session remembers: the full rollout for people, and a compacted
//! stand-in for its older part for the model.

use mindcode_core::{now_ms, ControlKind, Message, Role, Usage};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::PathBuf;

const VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationNotice {
    pub after: usize,
    pub text: String,
}

/// Stands in for the first `covered` rollout messages in the model context.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Replacement {
    pub messages: Vec<Message>,
    pub covered: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Conversation {
    version: u32,
    pub session_id: String,
    pub created_ms: u64,
    pub updated_ms: u64,
    pub workspace: PathBuf,
    /// Every message of the conversation, append-only. This is what clients replay.
    pub rollout: Vec<Message>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notices: Vec<ConversationNotice>,
    /// Set by compaction; the rollout itself is never rewritten.
    pub replacement: Option<Replacement>,
    pub usage: Usage,
}

impl Conversation {
    pub fn new(session_id: impl Into<String>, workspace: impl Into<PathBuf>) -> Self {
        let now = now_ms();
        Self {
            version: VERSION,
            session_id: session_id.into(),
            created_ms: now,
            updated_ms: now,
            workspace: workspace.into(),
            rollout: Vec::new(),
            notices: Vec::new(),
            replacement: None,
            usage: Usage::default(),
        }
    }

    /// The messages the model sees: the replacement, then everything after it.
    pub fn context(&self) -> Vec<Message> {
        let mut context = match &self.replacement {
            Some(replacement) => {
                let mut context = replacement.messages.clone();
                context.extend_from_slice(&self.rollout[replacement.covered..]);
                context
            }
            None => self.rollout.clone(),
        };
        // Keep legacy environment entries in storage without sending them again.
        context.retain(|message| message.control != Some(ControlKind::Environment));
        context
    }

    /// Appends a message and returns its rollout index.
    pub(crate) fn append(&mut self, message: Message) -> usize {
        self.rollout.push(message);
        self.updated_ms = now_ms();
        self.rollout.len() - 1
    }

    /// Replaces only the prefix captured when compaction started.
    pub(crate) fn replace(&mut self, messages: Vec<Message>, covered: usize) {
        assert!(covered <= self.rollout.len());
        self.replacement = Some(Replacement { messages, covered });
        self.updated_ms = now_ms();
    }

    /// True when only reproducible context has been added since compaction.
    pub(crate) fn fully_compacted(&self) -> bool {
        self.replacement.as_ref().is_some_and(|replacement| {
            self.rollout[replacement.covered..].iter().all(|message| {
                matches!(
                    message.control,
                    Some(ControlKind::Skills | ControlKind::Environment)
                )
            })
        })
    }

    /// Repairs a rollout whose last write was interrupted between the messages
    /// of one tool batch.
    fn repair(&mut self) -> Result<(), String> {
        let covered = self.replacement.as_ref().map_or(0, |r| r.covered);
        if covered > self.rollout.len() {
            return Err("replacement covers more than the rollout holds".into());
        }
        let original = &self.rollout[covered..];
        let tail = paired(original);
        for notice in &mut self.notices {
            let end = notice.after.min(self.rollout.len());
            if end > covered {
                notice.after = covered + paired(&original[..end - covered]).len();
            } else {
                notice.after = end;
            }
        }
        self.rollout.truncate(covered);
        self.rollout.extend(tail);
        Ok(())
    }
}

/// Keeps a tool-calling assistant message only together with all of its
/// results, and a result only together with its call.
fn paired(messages: &[Message]) -> Vec<Message> {
    let mut kept = Vec::with_capacity(messages.len());
    let mut index = 0;
    while index < messages.len() {
        let message = &messages[index];
        index += 1;
        if message.role == Role::Tool {
            continue;
        }
        if message.tool_calls.is_empty() {
            kept.push(message.clone());
            continue;
        }
        let results = messages.get(index..index + message.tool_calls.len());
        let complete = results.is_some_and(|results| {
            message
                .tool_calls
                .iter()
                .zip(results)
                .all(|(call, result)| {
                    result.role == Role::Tool && result.tool_call_id.as_deref() == Some(&call.id)
                })
        });
        if complete {
            kept.push(message.clone());
            kept.extend_from_slice(&messages[index..index + message.tool_calls.len()]);
            index += message.tool_calls.len();
        }
    }
    kept
}

fn valid_id(session_id: &str) -> bool {
    (1..=128).contains(&session_id.len())
        && session_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// One JSON file per conversation, replaced atomically on every save.
#[derive(Clone, Debug)]
pub struct ConversationStore {
    dir: PathBuf,
}

impl ConversationStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    fn path(&self, session_id: &str) -> io::Result<PathBuf> {
        if !valid_id(session_id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "session id must be 1 to 128 characters of [A-Za-z0-9_-]",
            ));
        }
        Ok(self.dir.join(format!("{session_id}.json")))
    }

    /// `Ok(None)` when no conversation with this id was ever saved.
    pub fn load(&self, session_id: &str) -> io::Result<Option<Conversation>> {
        let bytes = match fs::read(self.path(session_id)?) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let invalid = |reason: String| io::Error::new(io::ErrorKind::InvalidData, reason);
        let mut conversation: Conversation =
            serde_json::from_slice(&bytes).map_err(|error| invalid(error.to_string()))?;
        if conversation.version != VERSION {
            return Err(invalid(format!(
                "unsupported conversation version {}",
                conversation.version
            )));
        }
        if conversation.session_id != session_id {
            return Err(invalid("conversation belongs to another session".into()));
        }
        if !conversation.workspace.is_absolute() {
            return Err(invalid("conversation workspace must be absolute".into()));
        }
        conversation.repair().map_err(invalid)?;
        Ok(Some(conversation))
    }

    pub fn save(&self, conversation: &Conversation) -> io::Result<()> {
        let path = self.path(&conversation.session_id)?;
        fs::create_dir_all(&self.dir)?;
        let temporary = path.with_extension("json.tmp");
        let mut file = File::create(&temporary)?;
        file.write_all(&serde_json::to_vec(conversation)?)?;
        file.sync_all()?;
        fs::rename(&temporary, &path)
    }

    /// Ids of all saved conversations, most recently written first.
    pub fn list(&self) -> io::Result<Vec<String>> {
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut found = Vec::new();
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let Some(id) = name.to_str().and_then(|name| name.strip_suffix(".json")) else {
                continue;
            };
            if valid_id(id) {
                found.push((entry.metadata()?.modified()?, id.to_string()));
            }
        }
        found.sort_by(|a, b| b.cmp(a));
        Ok(found.into_iter().map(|(_, id)| id).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;
    use mindcode_core::ToolCall;
    use serde_json::json;

    fn call(id: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: "read".into(),
            arguments: json!({"path": "a"}),
        }
    }

    #[test]
    fn context_is_the_replacement_followed_by_newer_messages() {
        let mut conversation = Conversation::new("s1", "/workspace");
        assert_eq!(conversation.append(Message::user("one")), 0);
        assert_eq!(conversation.append(Message::assistant("two")), 1);
        assert_eq!(conversation.context(), conversation.rollout);
        assert!(!conversation.fully_compacted());

        conversation.replace(vec![Message::user("summary")], conversation.rollout.len());
        assert!(conversation.fully_compacted());
        conversation.append(Message::user("three"));
        assert_eq!(
            conversation.context(),
            [Message::user("summary"), Message::user("three")]
        );
        assert_eq!(conversation.rollout.len(), 3);
        assert!(!conversation.fully_compacted());
    }

    #[test]
    fn legacy_environment_is_excluded_from_uncompacted_context() {
        let mut conversation = Conversation::new("s1", "/workspace");
        let content = r#"{"type":"environment","workspace_root":"/old"}"#;
        let user = Message::user(content);
        let skills = Message::control(ControlKind::Skills, "available skills");
        conversation.append(Message::control(ControlKind::Environment, content));
        conversation.append(user.clone());
        conversation.append(skills.clone());
        conversation.append(Message::assistant("recorded"));
        let stored = conversation.clone();

        assert_eq!(
            conversation.context(),
            [user, skills, Message::assistant("recorded")]
        );
        assert_eq!(conversation, stored);
    }

    #[test]
    fn restoring_legacy_environment_keeps_storage_and_replacement_boundary() {
        let dir = TempDir::new();
        let store = ConversationStore::new(dir.path().join("conversations"));
        let mut conversation = Conversation::new("s1", dir.path());
        let content = r#"{"type":"environment","workspace_root":"/old"}"#;
        let environment = Message::control(ControlKind::Environment, content);
        let summary = Message::control(ControlKind::Summary, "previous work");
        let user = Message::user(content);
        conversation.append(Message::user("old task"));
        conversation.append(environment.clone());
        conversation.replacement = Some(Replacement {
            messages: vec![environment.clone(), summary.clone()],
            covered: 2,
        });
        conversation.append(environment);
        conversation.append(user.clone());
        conversation.append(Message::assistant("continued"));
        store.save(&conversation).unwrap();

        let restored = store.load("s1").unwrap().unwrap();
        assert_eq!(restored, conversation);
        assert_eq!(restored.replacement.as_ref().unwrap().covered, 2);
        assert_eq!(
            restored.context(),
            [summary, user, Message::assistant("continued")]
        );
        assert_eq!(restored, conversation);
    }

    #[test]
    fn old_histories_load_and_notice_positions_follow_repaired_messages() {
        let dir = TempDir::new();
        let store = ConversationStore::new(dir.path());
        let mut conversation = Conversation::new("s1", dir.path());
        conversation.rollout = vec![
            Message::user("first"),
            Message::assistant_tool_calls("", vec![call("missing")]),
            Message::user("second"),
        ];
        conversation.notices.push(ConversationNotice {
            after: 3,
            text: "error".into(),
        });
        store.save(&conversation).unwrap();
        let restored = store.load("s1").unwrap().unwrap();
        assert_eq!(restored.rollout.len(), 2);
        assert_eq!(restored.notices[0].after, 2);
        let mut legacy = serde_json::to_value(conversation).unwrap();
        legacy.as_object_mut().unwrap().remove("notices");
        let legacy: Conversation = serde_json::from_value(legacy).unwrap();
        assert!(legacy.notices.is_empty());
    }

    #[test]
    fn unpaired_tool_messages_are_dropped() {
        let complete = [
            Message::user("go"),
            Message::assistant_tool_calls("", vec![call("a"), call("b")]),
            Message::tool("a", "1"),
            Message::tool("b", "2"),
            Message::assistant("done"),
        ];
        assert_eq!(paired(&complete), complete);

        let torn = [
            Message::user("go"),
            Message::assistant_tool_calls("", vec![call("a"), call("b")]),
            Message::tool("a", "1"),
        ];
        assert_eq!(paired(&torn), [Message::user("go")]);

        let orphan = [Message::tool("x", "1"), Message::user("go")];
        assert_eq!(paired(&orphan), [Message::user("go")]);
    }

    #[test]
    fn store_round_trips_and_repairs_the_tail() {
        let dir = TempDir::new();
        let store = ConversationStore::new(dir.path().join("conversations"));
        assert_eq!(store.load("s1").unwrap(), None);
        assert!(store.list().unwrap().is_empty());

        let mut conversation = Conversation::new("s1", dir.path());
        conversation.append(Message::user("go"));
        conversation.replace(vec![Message::user("summary")], conversation.rollout.len());
        conversation.append(Message::assistant("ok"));
        conversation.usage.input_tokens = 7;
        store.save(&conversation).unwrap();
        assert_eq!(store.load("s1").unwrap(), Some(conversation.clone()));
        assert_eq!(store.list().unwrap(), ["s1"]);

        conversation.append(Message::assistant_tool_calls("", vec![call("a")]));
        store.save(&conversation).unwrap();
        let loaded = store.load("s1").unwrap().unwrap();
        assert_eq!(loaded.rollout.len(), 2);
        assert_eq!(loaded.replacement.unwrap().covered, 1);
    }

    #[test]
    fn store_rejects_unsafe_ids_and_foreign_files() {
        let dir = TempDir::new();
        let store = ConversationStore::new(dir.path());
        for id in ["", "../x", "a/b", "a.b", &"x".repeat(129)] {
            assert_eq!(
                store.load(id).unwrap_err().kind(),
                io::ErrorKind::InvalidInput,
                "{id}"
            );
        }
        store.save(&Conversation::new("s1", dir.path())).unwrap();
        fs::copy(dir.path().join("s1.json"), dir.path().join("s2.json")).unwrap();
        assert_eq!(
            store.load("s2").unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        fs::write(dir.path().join("s3.json"), "{").unwrap();
        assert_eq!(
            store.load("s3").unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
}
