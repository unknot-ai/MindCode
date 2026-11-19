//! Complete record of a Run: every event, with all content, one JSON line
//! each in `<dir>/<run id>.jsonl`. Unlike the diagnostic log this is meant
//! for reproducing what a Run saw and did.

use mindcode_core::AgentEvent;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

fn invalid(reason: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason.into())
}

#[derive(Clone, Debug)]
pub struct TraceWriter {
    dir: PathBuf,
}

impl TraceWriter {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// The file a Run is recorded in. Run ids become file names, so they are
    /// limited to `[A-Za-z0-9_-]`.
    pub fn path(&self, run_id: &str) -> io::Result<PathBuf> {
        let valid = (1..=128).contains(&run_id.len())
            && run_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        if !valid {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "run id must be 1 to 128 characters of [A-Za-z0-9_-]",
            ));
        }
        Ok(self.dir.join(format!("{run_id}.jsonl")))
    }

    pub fn append(&self, event: &AgentEvent) -> io::Result<()> {
        let path = self.path(&event.run_id)?;
        fs::create_dir_all(&self.dir)?;
        let mut line = serde_json::to_vec(event)?;
        line.push(b'\n');
        OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)?
            .write_all(&line)
    }
}

/// Reads a trace back as the events that were written, in order.
///
/// A last line cut short by a crash is dropped. Anything else that does not
/// parse, belongs to another Run or is out of sequence is an error.
pub fn replay(path: &Path) -> io::Result<Vec<AgentEvent>> {
    let text = fs::read_to_string(path)?;
    let complete = match text.rfind('\n') {
        Some(end) => &text[..end],
        None => "",
    };
    let mut events: Vec<AgentEvent> = Vec::new();
    for (index, line) in complete.lines().enumerate() {
        let number = index + 1;
        let event: AgentEvent = serde_json::from_str(line)
            .map_err(|cause| invalid(format!("line {number}: {cause}")))?;
        if event.seq != number as u64 {
            return Err(invalid(format!(
                "line {number}: expected event {number}, found {}",
                event.seq
            )));
        }
        if events
            .first()
            .is_some_and(|first| first.run_id != event.run_id)
        {
            return Err(invalid(format!("line {number}: event of another run")));
        }
        events.push(event);
    }
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mindcode_core::{AgentState, EventKind, Message};

    fn events(run_id: &str) -> Vec<AgentEvent> {
        let kinds = [
            EventKind::StateChanged {
                from: AgentState::Idle,
                to: AgentState::ContextBuilding,
            },
            EventKind::TextDelta {
                delta: "line one\nline two".into(),
            },
            EventKind::MessageAppended {
                message: Message::assistant("done"),
            },
        ];
        kinds
            .into_iter()
            .enumerate()
            .map(|(index, kind)| AgentEvent {
                seq: index as u64 + 1,
                run_id: run_id.into(),
                timestamp_ms: 1000 + index as u64,
                state: AgentState::Thinking,
                kind,
            })
            .collect()
    }

    fn writer() -> (PathBuf, TraceWriter) {
        let dir = std::env::temp_dir().join(mindcode_core::new_id("mindcode-trace"));
        (dir.clone(), TraceWriter::new(dir))
    }

    #[test]
    fn a_trace_replays_as_written() {
        let (dir, writer) = writer();
        let (first, second) = (events("run-1"), events("run-2"));
        for (a, b) in first.iter().zip(&second) {
            writer.append(a).unwrap();
            writer.append(b).unwrap();
        }
        assert_eq!(replay(&writer.path("run-1").unwrap()).unwrap(), first);
        assert_eq!(replay(&writer.path("run-2").unwrap()).unwrap(), second);
        assert!(writer.path("../run").is_err());
        assert!(replay(&dir.join("missing.jsonl")).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_torn_tail_is_dropped_and_corruption_is_reported() {
        let (dir, writer) = writer();
        let events = events("run-1");
        for event in &events {
            writer.append(event).unwrap();
        }
        let path = writer.path("run-1").unwrap();
        let intact = fs::read_to_string(&path).unwrap();

        fs::write(&path, format!("{intact}{{\"seq\": 4, \"run")).unwrap();
        assert_eq!(replay(&path).unwrap(), events);

        let lines: Vec<&str> = intact.lines().collect();
        fs::write(&path, format!("{}\n{}\n", lines[0], lines[2])).unwrap();
        assert!(replay(&path)
            .unwrap_err()
            .to_string()
            .contains("expected event 2"));

        fs::write(&path, format!("{}\nnot json\n", lines[0])).unwrap();
        assert!(replay(&path).unwrap_err().to_string().contains("line 2"));

        let foreign = lines[1].replace("run-1", "run-9");
        fs::write(&path, format!("{}\n{foreign}\n", lines[0])).unwrap();
        assert!(replay(&path)
            .unwrap_err()
            .to_string()
            .contains("another run"));
        fs::remove_dir_all(dir).unwrap();
    }
}
