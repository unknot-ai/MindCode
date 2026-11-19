use crate::state::{clean, App, Entry, Phase};
use serde_json::Value;
use std::collections::VecDeque;
use std::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum State {
    Started,
    Finished,
    Failed,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Status {
    pub id: String,
    pub state: State,
    pub before: u64,
    pub after: Option<u64>,
    pub reason: Option<String>,
    pub estimated: bool,
    pub revision: Option<u64>,
    pub elapsed_ms: Option<u64>,
}

impl Status {
    pub fn parse(value: &Value) -> Option<Self> {
        let id = value.get("id")?.as_str()?;
        if id.is_empty() || id.len() > 128 || id.chars().any(char::is_control) {
            return None;
        }
        if !matches!(value.get("trigger")?.as_str()?, "manual" | "automatic") {
            return None;
        }
        let state = match value.get("state")?.as_str()? {
            "started" => State::Started,
            "finished" => State::Finished,
            "failed" => State::Failed,
            "cancelled" => State::Cancelled,
            _ => return None,
        };
        let after = value.get("afterTokens").and_then(Value::as_u64);
        if state == State::Finished && after.is_none() {
            return None;
        }
        Some(Self {
            id: id.into(),
            state,
            before: value.get("beforeTokens")?.as_u64()?,
            after,
            reason: value
                .get("reason")
                .and_then(Value::as_str)
                .map(|s| clean(s).chars().take(1024).collect()),
            estimated: value.get("estimated")?.as_bool()?,
            revision: value.get("revision").and_then(Value::as_u64),
            elapsed_ms: value.get("elapsedMs").and_then(Value::as_u64),
        })
    }

    pub fn active(&self) -> bool {
        self.state == State::Started
    }

    pub fn failed(&self) -> bool {
        matches!(self.state, State::Failed | State::Cancelled)
    }
}

#[derive(Default)]
pub(crate) struct Tracker {
    pub latest: Option<Status>,
    retired: VecDeque<String>,
    revision: Option<u64>,
}

impl Tracker {
    pub fn active(&self) -> bool {
        self.latest.as_ref().is_some_and(Status::active)
    }

    pub fn apply(&mut self, status: Status) -> bool {
        // The owner snapshot can be newer than notifications buffered during loading.
        if let Some(revision) = status.revision {
            if self.revision.is_some_and(|seen| revision <= seen) {
                return false;
            }
            self.revision = Some(revision);
        }
        if self.retired.contains(&status.id) {
            return false;
        }
        if let Some(previous) = &self.latest {
            if previous.id == status.id {
                if !previous.active() || *previous == status {
                    return false;
                }
            } else {
                self.retired.push_back(previous.id.clone());
                if self.retired.len() > 64 {
                    self.retired.pop_front();
                }
            }
        }
        self.latest = Some(status);
        true
    }
}

impl App {
    pub fn compacting(&self) -> bool {
        self.compaction_pending || self.compaction.active()
    }

    pub fn compaction_activity(&self, width: u16) -> String {
        let waiting = self.compaction.latest.as_ref().is_some_and(|status| {
            !status.active() && self.compaction_request_id.as_deref() == Some(&status.id)
        });
        let verb = if waiting {
            "Finalizing"
        } else if self.compaction_cancelling {
            "Cancelling"
        } else if self.compaction.active() {
            "Compacting"
        } else {
            "Preparing"
        };
        let mut label = if width < 50 {
            format!("{verb}…")
        } else {
            format!("{verb} context…")
        };
        if width >= 64 && !waiting && !self.compaction_cancelling {
            label.push_str(if self.phase == Phase::Running {
                " · Ctrl+C options"
            } else {
                " · Ctrl+C cancel"
            });
        }
        label
    }

    pub fn compaction_status(&mut self, status: Status) {
        let new_operation = self
            .compaction
            .latest
            .as_ref()
            .is_none_or(|previous| previous.id != status.id);
        if !self.compaction.apply(status.clone()) {
            return;
        }
        if status.active() {
            if (new_operation && !self.compaction_pending) || self.compaction_started.is_none() {
                self.compaction_started = Some(Instant::now());
            }
        } else if !self.compaction_pending {
            self.compaction_started = None;
        }
        if self.compaction_pending && status.active() {
            self.compaction_request_id = Some(status.id.clone());
        }
        if !status.active() {
            self.compaction_cancelling = false;
        }
        if status.failed() {
            self.queue_paused = true;
        }
        self.hint = match status.state {
            State::Started => "Compacting context… · Ctrl+C to cancel".into(),
            State::Finished if self.phase == Phase::Running => "Working…".into(),
            State::Finished => "Ready".into(),
            State::Failed => format!(
                "Compaction failed; original context kept: {}",
                status.reason.as_deref().unwrap_or("unknown reason")
            ),
            State::Cancelled => "Compaction cancelled; original context kept".into(),
        };
        match status.state {
            State::Started => {}
            State::Failed => self.push(Entry::Notice(self.hint.clone())),
            State::Finished | State::Cancelled => self.push(Entry::Compaction(status)),
        }
        self.sync_slash();
    }

    pub fn compacted(&mut self, result: Result<Status, String>) {
        self.compaction_pending = false;
        self.compaction_cancelling = false;
        match result {
            Ok(status) => self.compaction_status(status),
            Err(error) => {
                self.queue_paused = true;
                let reported = self.compaction.latest.as_ref().is_some_and(|s| {
                    !s.active() && self.compaction_request_id.as_deref() == Some(&s.id)
                });
                if !reported {
                    self.hint = format!("Could not compact context: {}", clean(&error));
                    self.push(Entry::Notice(self.hint.clone()));
                }
            }
        }
        self.compaction_request_id = None;
        if !self.compacting() {
            self.compaction_started = None;
        }
        self.sync_slash();
        self.changed_from(self.entries.len());
    }

    pub fn compaction_command(&mut self, args: &str) -> crate::input::Action {
        if !args.is_empty() {
            self.hint = "Usage: /compact".into();
            return crate::input::Action::None;
        }
        if !self.compaction_supported || self.phase != Phase::Ready || self.compacting() {
            self.hint = "Wait for the session to become idle before compacting".into();
            return crate::input::Action::None;
        }
        self.clear_editor();
        self.compaction_pending = true;
        self.compaction_request_id = None;
        self.compaction_cancelling = false;
        self.compaction_started = Some(Instant::now());
        self.hint = "Requesting context compaction… · Ctrl+C to cancel".into();
        crate::input::Action::Compact
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::Action;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use serde_json::json;

    fn status(id: &str, state: &str) -> Status {
        Status::parse(&json!({"id":id,"trigger":"manual","state":state,
            "beforeTokens":1000,"afterTokens":100,"estimated":true}))
        .unwrap()
    }

    #[test]
    fn terminal_states_do_not_regress_or_replace_a_newer_operation() {
        let mut tracker = Tracker::default();
        assert!(tracker.apply(status("a", "finished")));
        assert!(!tracker.apply(status("a", "started")));
        assert!(!tracker.apply(status("a", "finished")));
        assert!(tracker.apply(status("b", "started")));
        assert!(!tracker.apply(status("a", "failed")));
        assert!(tracker.active());
        assert!(tracker.apply(status("b", "cancelled")));
        assert!(!tracker.active());
    }

    #[test]
    fn completion_reply_and_notification_show_one_result_and_keep_draft() {
        for reply_first in [false, true] {
            let mut app = App::new("/workspace".into());
            app.new_session("s".into(), "m".into());
            app.compaction_supported = true;
            app.editor.set_text("/compact");
            assert_eq!(app.compaction_command(""), crate::input::Action::Compact);
            app.compaction_status(status("a", "started"));
            assert!(app.entries.is_empty());
            assert!(app.compaction_started.is_some());
            app.editor.set_text("keep this draft");
            let done = status("a", "finished");
            if reply_first {
                app.compacted(Ok(done.clone()));
            }
            app.compaction_status(done.clone());
            if !reply_first {
                app.compacted(Ok(done));
            }
            assert_eq!(app.entries.len(), 1);
            assert!(matches!(app.entries[0], Entry::Compaction(_)));
            assert!(app.compaction_started.is_none());
            assert_eq!(app.editor.text(), "keep this draft");
            assert!(!app.compacting());
            assert_eq!(app.phase, Phase::Ready);
        }
    }

    #[test]
    fn compaction_is_idle_only_and_cancel_preserves_the_draft_and_queue() {
        let mut app = App::new("/workspace".into());
        app.new_session("s".into(), "m".into());
        assert_eq!(app.compaction_command(""), Action::None);
        app.compaction_supported = true;
        app.editor.set_text("/compact extra");
        assert_eq!(app.compaction_command("extra"), Action::None);
        assert_eq!(app.editor.text(), "/compact extra");
        app.phase = Phase::Running;
        assert_eq!(app.compaction_command(""), Action::None);
        app.phase = Phase::Ready;
        assert_eq!(app.compaction_command(""), Action::Compact);
        app.editor.set_text("keep this draft");
        assert_eq!(
            app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Action::None
        );
        assert_eq!(app.editor.text(), "keep this draft");
        let cancel = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(app.key(cancel), Action::Cancel);
        assert_eq!(app.key(cancel), Action::None);
        assert!(app.queue_paused);
        assert_eq!(app.phase, Phase::Ready);
        assert_eq!(app.editor.text(), "keep this draft");
        app.compaction_status(status("a", "started"));
        app.compaction_status(status("a", "cancelled"));
        app.compacted(Err("cancelled".into()));
        assert!(!app.compacting());
        assert!(app.queue_paused);
        assert_eq!(app.entries.len(), 1);
    }

    #[test]
    fn automatic_compaction_keeps_the_existing_turn_active() {
        let mut app = App::new("/workspace".into());
        app.new_session("s".into(), "m".into());
        app.phase = Phase::Running;
        app.compaction_status(status("a", "started"));
        assert!(app.busy());
        app.compaction_status(status("a", "finished"));
        assert_eq!(app.phase, Phase::Running);
        assert!(app.busy());
    }

    #[test]
    fn terminal_notification_disables_cancel_while_the_rpc_is_still_pending() {
        let mut app = App::new("/workspace".into());
        app.new_session("s".into(), "m".into());
        app.compaction_supported = true;
        assert_eq!(app.compaction_command(""), Action::Compact);
        app.compaction_status(status("a", "started"));
        app.compaction_status(status("a", "finished"));
        assert!(app.compacting());
        assert_eq!(
            app.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Action::None
        );
    }
    #[test]
    fn compaction_activity_fits_small_windows_and_keeps_cancellation_states_clear() {
        use unicode_width::UnicodeWidthStr;
        let mut app = App::new("/workspace".into());
        app.new_session("s".into(), "m".into());
        app.compaction_supported = true;
        assert_eq!(app.compaction_command(""), Action::Compact);
        assert!(app.compaction_started.is_some());
        assert!(app.compaction_activity(80).starts_with("Preparing"));
        let started = app.compaction_started;
        app.compaction_status(status("a", "started"));
        assert_eq!(app.compaction_started, started);
        for width in [22, 38, 58, 76, 116] {
            assert!(app.compaction_activity(width).width() <= usize::from(width - 5));
        }
        assert!(app.compaction_activity(80).contains("Ctrl+C cancel"));
        app.phase = Phase::Running;
        assert!(app.compaction_activity(80).contains("Ctrl+C options"));
        app.compaction_cancelling = true;
        assert!(app.compaction_activity(80).starts_with("Cancelling"));
        app.compaction_status(status("a", "finished"));
        assert!(app.compaction_activity(80).starts_with("Finalizing"));
        assert_eq!(app.compaction_started, started);
        app.compacted(Ok(status("a", "finished")));
        assert!(!app.compacting());
        assert!(app.compaction_started.is_none());
    }

    #[test]
    fn failure_disconnect_and_session_changes_clear_the_animation_without_claiming_success() {
        let mut app = App::new("/workspace".into());
        app.new_session("s".into(), "m".into());
        app.compaction_supported = true;
        app.compaction_command("");
        app.compacted(Err("request rejected".into()));
        assert!(!app.compacting() && app.compaction_started.is_none());
        assert!(
            matches!(&app.entries[0], Entry::Notice(text) if text.contains("request rejected"))
        );
        app.compaction_status(status("a", "started"));
        app.compaction_status(status("a", "failed"));
        assert!(!app.compacting() && app.compaction_started.is_none());
        assert!(app
            .entries
            .iter()
            .all(|entry| !matches!(entry, Entry::Compaction(_))));
        app.compaction_status(status("b", "started"));
        app.disconnect("connection lost".into());
        assert!(!app.compacting() && app.compaction_started.is_none());
        assert!(app
            .entries
            .iter()
            .any(|entry| matches!(entry, Entry::Notice(text) if text.contains("outcome unknown"))));
        app.compaction_status(status("c", "started"));
        app.new_session("next".into(), "m".into());
        assert!(!app.compacting() && app.compaction_started.is_none());
    }
}
