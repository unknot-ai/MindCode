//! Diagnostic log of a session: one JSON line per noteworthy fact, kept per
//! day and session. It records what happened, never what was said: no
//! prompts, answers, tool arguments or tool results, and anything that looks
//! like a credential is masked.

use mindcode_core::{now_ms, AgentError, AgentEvent, EventKind};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::LazyLock;

/// Longest string kept in a record.
const MAX_TEXT: usize = 1024;

static PATTERNS: LazyLock<[(Regex, &str); 4]> = LazyLock::new(|| {
    let pattern = |source: &str| Regex::new(source).expect("valid pattern");
    [
        (
            pattern(r#"(?i)(^|[^A-Za-z0-9_])(?:https?|wss?)://[^\s<>"'`]+"#),
            "${1}<redacted-url>",
        ),
        (
            pattern(r"(?i)(^|[^A-Za-z0-9_])(?:Bearer|Basic)\s+[A-Za-z0-9._~+/=-]+"),
            "${1}<redacted-authorization>",
        ),
        (
            pattern(r"(^|[^A-Za-z0-9_])(?:sk|rk|pk|ghp|github_pat)[-_][A-Za-z0-9_-]{8,}"),
            "${1}<redacted-key>",
        ),
        (
            pattern(concat!(
                r"(?i)((?:^|[^A-Za-z0-9_])(?:api[_-]?key|access[_-]?token|refresh[_-]?token|",
                r"id[_-]?token|client[_-]?secret|password|authorization|cookie|secret|token)\b",
                r#"["']?\s*[:=]\s*)"#,
                r#"(?:"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|[^\s,;}\]]+)"#,
            )),
            "${1}<redacted>",
        ),
    ]
});

/// Masks URLs, authorization headers, API keys and secret assignments.
pub fn redact(text: &str) -> String {
    let mut text = text.to_string();
    for (pattern, replacement) in PATTERNS.iter() {
        text = pattern.replace_all(&text, *replacement).into_owned();
    }
    text
}

fn safe_text(text: &str) -> String {
    let redacted = redact(text);
    match redacted.char_indices().nth(MAX_TEXT) {
        Some((end, _)) => redacted[..end].to_string(),
        None => redacted,
    }
}

/// Redacts and shortens every string of a record, keys excluded.
fn sanitized(value: Value) -> Value {
    match value {
        Value::String(text) => Value::String(safe_text(&text)),
        Value::Array(items) => Value::Array(items.into_iter().map(sanitized).collect()),
        Value::Object(fields) => Value::Object(
            fields
                .into_iter()
                .map(|(key, value)| (key, sanitized(value)))
                .collect(),
        ),
        other => other,
    }
}

fn error_fields(error: &AgentError) -> Value {
    json!({
        "code": error.code,
        "message": error.message,
        "recoverable": error.recoverable,
        "reason": error.reason,
    })
}

/// What is worth keeping of a Run event, without any content. `None` for
/// events that carry only content or happen too often to be useful.
pub fn event_fields(event: &AgentEvent) -> Option<Value> {
    let fields = match &event.kind {
        EventKind::StateChanged { .. }
        | EventKind::TextDelta { .. }
        | EventKind::MessageAppended { .. }
        | EventKind::ReasoningStarted { .. }
        | EventKind::ActionStarted { .. }
        | EventKind::FinalCreated { .. } => return None,
        EventKind::BudgetSnapshot {
            max_steps,
            max_tool_calls,
            total_timeout_ms,
        } => json!({
            "max_steps": max_steps,
            "max_tool_calls": max_tool_calls,
            "total_timeout_ms": total_timeout_ms,
        }),
        EventKind::InboxDelivered { message_ids } => json!({"messages": message_ids.len()}),
        EventKind::DecisionCreated {
            step,
            decision,
            batch_id,
            actions,
            usage,
        } => json!({
            "step": step,
            "decision": decision,
            "batch_id": batch_id,
            "actions": actions
                .iter()
                .map(|action| json!({"id": action.id, "name": action.name}))
                .collect::<Vec<_>>(),
            "usage": usage,
        }),
        EventKind::ActionValidated {
            action_id,
            allowed,
            risk,
            reason,
        } => json!({
            "action_id": action_id,
            "allowed": allowed,
            "risk": risk,
            "reason": reason,
        }),
        EventKind::ActionFinished {
            action_id,
            ok,
            elapsed_ms,
        } => json!({"action_id": action_id, "ok": ok, "elapsed_ms": elapsed_ms}),
        EventKind::ObservationCreated {
            batch_id,
            observation,
            ..
        } => json!({
            "batch_id": batch_id,
            "action_id": observation.action.id,
            "name": observation.action.name,
            "status": observation.status,
            "ok": observation.ok,
            "elapsed_ms": observation.elapsed_ms,
            "error": observation.error.as_ref().map(error_fields),
        }),
        EventKind::UserInputRequested { prompt_id, .. }
        | EventKind::UserInputReceived { prompt_id } => json!({"prompt_id": prompt_id}),
        EventKind::CompletionAccepted { .. } => json!({}),
        EventKind::CompletionRejected { reasons } => json!({"reasons": reasons.len()}),
        EventKind::ErrorCreated { error } => json!({"error": error_fields(error)}),
    };
    let Value::Object(mut fields) = fields else {
        return None;
    };
    fields.insert("run_id".into(), json!(event.run_id));
    fields.insert("seq".into(), json!(event.seq));
    fields.insert("state".into(), json!(event.state));
    Some(Value::Object(fields))
}

/// Days since 1970-01-01 as a proleptic Gregorian date.
fn date(days: u64) -> String {
    let shifted = days as i64 + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

/// Appends to `<dir>/<UTC date>/<session id>.log`.
#[derive(Clone, Debug)]
pub struct SessionLog {
    dir: PathBuf,
    session_id: String,
}

impl SessionLog {
    /// The session id becomes a file name, so it is limited to `[A-Za-z0-9_-]`.
    pub fn new(dir: impl Into<PathBuf>, session_id: &str) -> io::Result<Self> {
        let valid = (1..=128).contains(&session_id.len())
            && session_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        if !valid {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "session id must be 1 to 128 characters of [A-Za-z0-9_-]",
            ));
        }
        Ok(Self {
            dir: dir.into(),
            session_id: session_id.to_string(),
        })
    }

    /// Writes one record. `fields` must be a JSON object; its strings are
    /// redacted and shortened.
    pub fn record(&self, kind: &str, fields: Value) -> io::Result<()> {
        self.record_at(now_ms(), kind, fields)
    }

    /// Writes the metadata of a Run event, if it has any worth keeping.
    pub fn run_event(&self, event: &AgentEvent) -> io::Result<()> {
        match event_fields(event) {
            Some(fields) => self.record_at(event.timestamp_ms, event.kind.name(), fields),
            None => Ok(()),
        }
    }

    fn record_at(&self, timestamp_ms: u64, kind: &str, fields: Value) -> io::Result<()> {
        let mut record = Map::new();
        record.insert("ts".into(), json!(timestamp_ms));
        record.insert("session_id".into(), json!(self.session_id));
        record.insert("kind".into(), json!(kind));
        if let Value::Object(fields) = sanitized(fields) {
            for (key, value) in fields {
                record.entry(key).or_insert(value);
            }
        }
        let mut line = serde_json::to_vec(&record)?;
        line.push(b'\n');

        let day = self.dir.join(date(timestamp_ms / 86_400_000));
        fs::create_dir_all(&day)?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(day.join(format!("{}.log", self.session_id)))?;
        file.write_all(&line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mindcode_core::{
        ActionRequest, AgentState, ErrorCode, Evidence, Message, Observation, Usage,
    };

    #[test]
    fn credentials_are_masked() {
        for (text, expected) in [
            (
                "GET https://api.example.com/v1?key=abc failed",
                "GET <redacted-url> failed",
            ),
            (
                // A masked value is masked once, not twice.
                "header Authorization: Bearer abc.def-123",
                "header Authorization: <redacted>",
            ),
            (
                "sent Bearer abc.def-123 twice",
                "sent <redacted-authorization> twice",
            ),
            (
                "key sk-abcdefgh12345678 leaked",
                "key <redacted-key> leaked",
            ),
            (
                "task-abcdefgh12345678 is fine",
                "task-abcdefgh12345678 is fine",
            ),
            (
                r#"{"api_key": "secret value", "n": 1}"#,
                r#"{"api_key": <redacted>, "n": 1}"#,
            ),
            ("password=hunter2; retry", "password=<redacted>; retry"),
            ("nothing to hide", "nothing to hide"),
        ] {
            assert_eq!(redact(text), expected, "{text}");
        }
    }

    #[test]
    fn dates_are_civil() {
        assert_eq!(date(0), "1970-01-01");
        assert_eq!(date(59), "1970-03-01");
        assert_eq!(date(11_016), "2000-02-29");
        assert_eq!(date(19_723), "2024-01-01");
        assert_eq!(date(20_769), "2026-11-12");
    }

    fn event(kind: EventKind) -> AgentEvent {
        AgentEvent {
            seq: 4,
            run_id: "run-1".into(),
            timestamp_ms: 20_769 * 86_400_000 + 5,
            state: AgentState::Thinking,
            kind,
        }
    }

    fn action() -> ActionRequest {
        ActionRequest {
            id: "a1".into(),
            name: "command".into(),
            arguments: json!({"command": "cat secret.txt"}),
            concurrency_key: None,
        }
    }

    #[test]
    fn events_keep_metadata_and_drop_content() {
        for silent in [
            EventKind::TextDelta {
                delta: "private".into(),
            },
            EventKind::MessageAppended {
                message: Message::user("private"),
            },
            EventKind::FinalCreated {
                final_answer: "private".into(),
            },
        ] {
            assert_eq!(event_fields(&event(silent)), None);
        }

        let decision = event(EventKind::DecisionCreated {
            step: 2,
            decision: "actions".into(),
            batch_id: Some("b1".into()),
            actions: vec![action()],
            usage: Usage {
                input_tokens: 10,
                output_tokens: 3,
                cached_input_tokens: 0,
            },
        });
        let fields = event_fields(&decision).unwrap();
        assert_eq!(fields["actions"], json!([{"id": "a1", "name": "command"}]));
        assert_eq!(fields["usage"]["input_tokens"], 10);
        assert_eq!(
            (&fields["run_id"], &fields["seq"]),
            (&json!("run-1"), &json!(4))
        );
        assert!(!fields.to_string().contains("secret.txt"));

        let observation = Observation::executed(
            action(),
            mindcode_core::ExecOutcome::ok(json!({"output": "top secret"})),
            12,
        );
        let evidence = Evidence::from_observation("run-1", "b1", &observation);
        let observed = event(EventKind::ObservationCreated {
            batch_id: "b1".into(),
            observation,
            evidence,
        });
        let fields = event_fields(&observed).unwrap();
        assert_eq!(fields["status"], "executed");
        assert_eq!(fields["elapsed_ms"], 12);
        assert!(!fields.to_string().contains("top secret"));

        let question = event(EventKind::UserInputRequested {
            prompt_id: "p1".into(),
            question: "private".into(),
            options: vec![mindcode_core::QuestionOption {
                label: "private choice".into(),
                description: "private description".into(),
            }],
        });
        assert!(!event_fields(&question)
            .unwrap()
            .to_string()
            .contains("private"));
    }

    #[test]
    fn records_are_appended_per_day_and_session() {
        let dir = std::env::temp_dir().join(mindcode_core::new_id("mindcode-log"));
        let log = SessionLog::new(&dir, "s1").unwrap();
        let failure = AgentError::new(
            ErrorCode::ProviderError,
            format!("POST https://api.example.com failed {}", "x".repeat(2000)),
        );
        log.run_event(&event(EventKind::ErrorCreated { error: failure }))
            .unwrap();
        log.run_event(&event(EventKind::TextDelta { delta: "x".into() }))
            .unwrap();
        log.record_at(
            20_769 * 86_400_000 + 9,
            "task",
            json!({"status": "COMPLETED", "ts": 1}),
        )
        .unwrap();

        let text = fs::read_to_string(dir.join("2026-11-12").join("s1.log")).unwrap();
        let records: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["kind"], "error_created");
        assert_eq!(records[0]["session_id"], "s1");
        let message = records[0]["error"]["message"].as_str().unwrap();
        assert!(message.starts_with("POST <redacted-url> failed"));
        assert_eq!(message.chars().count(), MAX_TEXT);
        // Fields cannot overwrite what identifies the record.
        assert_eq!(records[1]["ts"], 20_769u64 * 86_400_000 + 9);
        assert_eq!(records[1]["status"], "COMPLETED");

        assert!(SessionLog::new(&dir, "../etc").is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}
