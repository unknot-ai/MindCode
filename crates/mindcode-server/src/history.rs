use agent_client_protocol as acp;
use mindcode_core::Role;
use mindcode_session::ConversationStore;
use std::path::{Path, PathBuf};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

/// Lists stored sessions without starting their owners or running a model.
pub async fn list_sessions(
    directory: PathBuf,
    request: acp::ListSessionsRequest,
) -> acp::Result<acp::ListSessionsResponse> {
    tokio::task::spawn_blocking(move || list(&directory, request))
        .await
        .map_err(|error| acp::Error::new(-32603, error.to_string()))?
}

fn list(
    directory: &Path,
    request: acp::ListSessionsRequest,
) -> acp::Result<acp::ListSessionsResponse> {
    if request.cursor.is_some() {
        return Err(acp::Error::new(-32602, "session list has no further pages"));
    }
    let failed = |error: std::io::Error| acp::Error::new(-32603, error.to_string());
    let filter = request
        .cwd
        .map(|cwd| {
            if !cwd.is_absolute() {
                return Err(acp::Error::new(-32602, "cwd must be absolute"));
            }
            cwd.canonicalize().map_err(failed)
        })
        .transpose()?;
    let store = ConversationStore::new(directory);
    let mut sessions = Vec::new();
    for id in store.list().map_err(failed)? {
        let conversation = match store.load(&id) {
            Ok(Some(conversation)) => conversation,
            Ok(None) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => continue,
            Err(error) => return Err(failed(error)),
        };
        let cwd = conversation.workspace;
        if filter.as_ref().is_some_and(|filter| filter != &cwd) {
            continue;
        }
        let title: String = conversation
            .rollout
            .iter()
            .find(|message| {
                message.role == Role::User
                    && message.control.is_none()
                    && !message.content.trim().is_empty()
            })
            .map_or("未命名会话", |message| message.content.trim())
            .chars()
            .take(120)
            .map(|character| {
                if character.is_control() {
                    ' '
                } else {
                    character
                }
            })
            .collect();
        let updated = OffsetDateTime::from_unix_timestamp_nanos(
            i128::from(conversation.updated_ms) * 1_000_000,
        )
        .ok()
        .and_then(|date| date.format(&Rfc3339).ok());
        let info = acp::SessionInfo::new(id, cwd)
            .title(title)
            .updated_at(updated);
        sessions.push((conversation.updated_ms, info));
    }
    sessions.sort_by(|(a_time, a), (b_time, b)| {
        b_time
            .cmp(a_time)
            .then_with(|| a.session_id.to_string().cmp(&b.session_id.to_string()))
    });
    Ok(acp::ListSessionsResponse::new(
        sessions.into_iter().map(|(_, info)| info).collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mindcode_core::{new_id, ControlKind, Message};
    use mindcode_session::Conversation;
    use std::fs;

    #[test]
    fn history_is_ordered_and_filtered_by_workspace() {
        let root = std::env::temp_dir().join(new_id("history"));
        fs::create_dir_all(root.join("workspace")).unwrap();
        fs::create_dir_all(root.join("other")).unwrap();
        let workspace = root.join("workspace").canonicalize().unwrap();
        let other = root.join("other").canonicalize().unwrap();
        let directory = root.join("conversations");
        let store = ConversationStore::new(&directory);
        for (id, cwd, updated) in [
            ("old", workspace.clone(), 1000),
            ("new", workspace.clone(), 2000),
            ("foreign", other, 4000),
        ] {
            let mut conversation = Conversation::new(id, cwd);
            conversation.updated_ms = updated;
            conversation.rollout.extend([
                Message::control(ControlKind::Environment, "legacy environment"),
                Message::control(ControlKind::Skills, "available skills"),
                Message::user(format!("任务 {id}\n详情")),
            ]);
            store.save(&conversation).unwrap();
        }
        fs::write(directory.join("broken.json"), b"broken JSON").unwrap();
        let response = list(
            &directory,
            acp::ListSessionsRequest::new().cwd(workspace.clone()),
        )
        .unwrap();
        let ids: Vec<_> = response
            .sessions
            .iter()
            .map(|info| info.session_id.to_string())
            .collect();
        assert_eq!(ids, ["new", "old"]);
        assert!(response.sessions.iter().all(|info| info.cwd == workspace));
        assert_eq!(response.sessions[1].title.as_deref(), Some("任务 old 详情"));
        assert_eq!(
            response.sessions[1].updated_at.as_deref(),
            Some("1970-01-01T00:00:01Z")
        );
        assert_eq!(
            list(&directory, acp::ListSessionsRequest::new())
                .unwrap()
                .sessions
                .len(),
            3
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn empty_history_is_valid_and_invalid_filters_are_rejected() {
        let root = std::env::temp_dir().join(mindcode_core::new_id("absent-history"));
        assert!(list(&root, acp::ListSessionsRequest::new())
            .unwrap()
            .sessions
            .is_empty());
        assert!(list(&root, acp::ListSessionsRequest::new().cwd("relative")).is_err());
        let mut request = acp::ListSessionsRequest::new();
        request.cursor = Some("unknown".into());
        assert!(list(&root, request).is_err());
    }
}
