use crate::{failure, Plan, Tool, Workspace};
use async_trait::async_trait;
use mindcode_core::{new_id, ActionContext, ExecOutcome, FileOp, PreparedAction, Risk, ToolSpec};
use serde_json::{json, Value};
use std::fs;
use std::io;
use std::path::Path;

const MAX_FILE_BYTES: u64 = 1_000_000;
/// Lines returned by one `read` call at most.
const MAX_READ_LINES: usize = 2_000;

fn file_plan(workspace: &Workspace, operation: FileOp, arguments: &Value) -> Result<Plan, String> {
    let raw = arguments["path"].as_str().unwrap_or_default();
    let risk = match operation {
        FileOp::Read => Risk::ReadOnly,
        FileOp::Write | FileOp::Edit => Risk::Write,
    };
    Ok(Plan {
        file_intent: Some(workspace.file_intent(operation, raw)?),
        ..Plan::new(risk)
    })
}

fn target(prepared: &PreparedAction) -> &Path {
    // The plan of every file tool carries a file intent.
    &prepared
        .file_intent
        .as_ref()
        .expect("file tools are planned with a file intent")
        .path
}

fn io_failure(action: &str, error: io::Error) -> ExecOutcome {
    let reason = match error.kind() {
        io::ErrorKind::NotFound => "not_found",
        io::ErrorKind::PermissionDenied => "permission_denied",
        _ => "io_error",
    };
    failure(reason, format!("cannot {action}: {error}"))
}

fn read_text(path: &Path) -> Result<String, ExecOutcome> {
    let metadata = fs::metadata(path).map_err(|e| io_failure("read the file", e))?;
    if !metadata.is_file() {
        return Err(failure("not_a_file", "the path is not a regular file"));
    }
    if metadata.len() > MAX_FILE_BYTES {
        return Err(failure(
            "too_large",
            format!(
                "the file has {} bytes, more than the limit of {MAX_FILE_BYTES}; \
                 inspect it in parts with a command instead",
                metadata.len()
            ),
        ));
    }
    let bytes = fs::read(path).map_err(|e| io_failure("read the file", e))?;
    String::from_utf8(bytes)
        .map_err(|_| failure("invalid_encoding", "only UTF-8 text files are supported"))
}

/// Replaces the file in one step so that readers never see half of it.
fn write_atomically(path: &Path, content: &str) -> io::Result<()> {
    let directory = path.parent().unwrap_or(Path::new("/"));
    fs::create_dir_all(directory)?;
    let temporary = directory.join(format!(".{}.tmp", new_id("mindcode")));
    let written = fs::write(&temporary, content).and_then(|()| {
        if let Ok(existing) = fs::metadata(path) {
            fs::set_permissions(&temporary, existing.permissions())?;
        }
        fs::rename(&temporary, path)
    });
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

pub struct ReadTool {
    workspace: Workspace,
}

impl ReadTool {
    pub fn new(workspace: Workspace) -> Self {
        Self { workspace }
    }
}

#[async_trait]
impl Tool for ReadTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read".into(),
            description: format!(
                "Read a UTF-8 text file by line range or extract a snippet around an exact \
                 anchor. A nonempty anchor takes precedence over the line range. One call \
                 returns at most {MAX_READ_LINES} lines; continue from end_line + 1."
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "start_line": {"type": "integer"},
                    "end_line": {"type": "integer"},
                    "anchor": {
                        "type": "string",
                        "description": "Literal substring, including whitespace. A nonempty \
                            anchor overrides start_line/end_line; empty or omitted uses the \
                            line range and ignores before/after/occurrence.",
                    },
                    "before": {"type": "integer"},
                    "after": {"type": "integer"},
                    "occurrence": {"type": "integer"},
                },
                "required": ["path"],
                "additionalProperties": false,
            }),
        }
    }

    fn plan(&self, _: &ActionContext, arguments: &Value) -> Result<Plan, String> {
        file_plan(&self.workspace, FileOp::Read, arguments)
    }

    async fn call(&self, _: &ActionContext, prepared: &PreparedAction) -> ExecOutcome {
        let path = target(prepared);
        let text = match read_text(path) {
            Ok(text) => text,
            Err(outcome) => return outcome,
        };
        let lines: Vec<&str> = text.lines().collect();
        let total = lines.len();
        let arguments = &prepared.action.arguments;
        let number = |key: &str, default: i64| arguments[key].as_i64().unwrap_or(default);

        let mut result = json!({"path": self.workspace.display(path), "total_lines": total});
        let anchor = arguments["anchor"].as_str().unwrap_or_default();
        let (start, mut end) = if !anchor.is_empty() {
            let matches: Vec<usize> = (1..=total)
                .filter(|line| lines[line - 1].contains(anchor))
                .collect();
            let occurrence = number("occurrence", 1);
            if occurrence < 1 || occurrence as usize > matches.len() {
                return failure(
                    "anchor_not_found",
                    format!(
                        "the anchor matches {} lines; occurrence {occurrence} does not exist",
                        matches.len()
                    ),
                );
            }
            let line = matches[occurrence as usize - 1];
            result["match_line"] = json!(line);
            result["total_matches"] = json!(matches.len());
            (
                line.saturating_sub(number("before", 5).max(0) as usize)
                    .max(1),
                (line + number("after", 10).max(0) as usize).min(total),
            )
        } else if total == 0 {
            (0, 0)
        } else {
            let start = number("start_line", 1).max(1) as usize;
            let end = (number("end_line", total as i64).max(0) as usize).min(total);
            if start > total || end < start {
                return failure(
                    "invalid_range",
                    format!("lines {start}..{end} do not exist; the file has {total} lines"),
                );
            }
            (start, end)
        };
        end = end.min(start + MAX_READ_LINES - 1);

        let content = if start == 0 {
            String::new()
        } else {
            lines[start - 1..end].join("\n")
        };
        result["start_line"] = json!(start);
        result["end_line"] = json!(end);
        result["content"] = json!(content);
        result["truncated"] = json!(start > 1 || end < total);
        ExecOutcome::ok(result)
    }
}

pub struct WriteTool {
    workspace: Workspace,
}

impl WriteTool {
    pub fn new(workspace: Workspace) -> Self {
        Self { workspace }
    }
}

#[async_trait]
impl Tool for WriteTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "write".into(),
            description: "Create or overwrite a UTF-8 file with full content.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "content": {"type": "string"},
                },
                "required": ["path", "content"],
                "additionalProperties": false,
            }),
        }
    }

    fn plan(&self, _: &ActionContext, arguments: &Value) -> Result<Plan, String> {
        file_plan(&self.workspace, FileOp::Write, arguments)
    }

    async fn call(&self, _: &ActionContext, prepared: &PreparedAction) -> ExecOutcome {
        let path = target(prepared);
        let content = prepared.action.arguments["content"]
            .as_str()
            .unwrap_or_default();
        if path.is_dir() {
            return failure("not_a_file", "the path is a directory");
        }
        let created = !path.exists();
        match write_atomically(path, content) {
            Ok(()) => ExecOutcome::ok(json!({
                "path": self.workspace.display(path),
                "bytes_written": content.len(),
                "created": created,
            })),
            Err(error) => io_failure("write the file", error),
        }
    }
}

pub struct EditTool {
    workspace: Workspace,
}

impl EditTool {
    pub fn new(workspace: Workspace) -> Self {
        Self { workspace }
    }
}

#[async_trait]
impl Tool for EditTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "edit".into(),
            description: "Make one exact text replacement in a UTF-8 file. old_text must \
                          match exactly once."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "old_text": {"type": "string"},
                    "new_text": {"type": "string"},
                },
                "required": ["path", "old_text", "new_text"],
                "additionalProperties": false,
            }),
        }
    }

    fn plan(&self, _: &ActionContext, arguments: &Value) -> Result<Plan, String> {
        if arguments["old_text"]
            .as_str()
            .unwrap_or_default()
            .is_empty()
        {
            return Err("old_text must not be empty".into());
        }
        file_plan(&self.workspace, FileOp::Edit, arguments)
    }

    async fn call(&self, _: &ActionContext, prepared: &PreparedAction) -> ExecOutcome {
        let path = target(prepared);
        let arguments = &prepared.action.arguments;
        let old_text = arguments["old_text"].as_str().unwrap_or_default();
        let new_text = arguments["new_text"].as_str().unwrap_or_default();
        let text = match read_text(path) {
            Ok(text) => text,
            Err(outcome) => return outcome,
        };
        let matches = text.matches(old_text).count();
        if matches != 1 {
            return failure(
                "no_unique_match",
                format!("old_text matches {matches} times; it must match exactly once"),
            );
        }
        let updated = text.replacen(old_text, new_text, 1);
        match write_atomically(path, &updated) {
            Ok(()) => ExecOutcome::ok(json!({
                "path": self.workspace.display(path),
                "bytes_written": updated.len(),
            })),
            Err(error) => io_failure("write the file", error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;
    use mindcode_core::ActionRequest;
    use std::os::unix::fs::PermissionsExt;

    async fn call(tool: &dyn Tool, arguments: Value) -> ExecOutcome {
        let ctx = ActionContext::default();
        let plan = tool.plan(&ctx, &arguments).unwrap();
        let prepared = PreparedAction {
            action: ActionRequest {
                id: "a1".into(),
                name: tool.spec().name,
                arguments,
                concurrency_key: None,
            },
            risk: plan.risk,
            file_intent: plan.file_intent,
            requires_confirmation: plan.requires_confirmation,
            timeout: plan.timeout,
        };
        tool.call(&ctx, &prepared).await
    }

    fn reason(outcome: &ExecOutcome) -> &str {
        assert!(!outcome.ok && !outcome.evidence_valid);
        outcome.error.as_ref().unwrap().reason.as_deref().unwrap()
    }

    #[tokio::test]
    async fn read_by_range_and_anchor() {
        let dir = TempDir::new();
        let workspace = Workspace::new(dir.path()).unwrap();
        let text: String = (1..=30).map(|n| format!("line {n}\n")).collect();
        fs::write(dir.path().join("a.txt"), text).unwrap();
        let tool = ReadTool::new(workspace);

        let whole = call(&tool, json!({"path": "a.txt"})).await.result;
        assert_eq!(whole["path"], "a.txt");
        assert_eq!(
            (whole["start_line"].as_u64(), whole["end_line"].as_u64()),
            (Some(1), Some(30))
        );
        assert_eq!(whole["truncated"], false);
        assert_eq!(whole["total_lines"], 30);

        let range = call(
            &tool,
            json!({"path": "a.txt", "start_line": 2, "end_line": 3}),
        )
        .await;
        assert_eq!(range.result["content"], "line 2\nline 3");
        assert_eq!(range.result["truncated"], true);

        let clamped = call(
            &tool,
            json!({"path": "a.txt", "start_line": 29, "end_line": 99}),
        )
        .await;
        assert_eq!(clamped.result["content"], "line 29\nline 30");

        let anchored = call(
            &tool,
            json!({"path": "a.txt", "anchor": "line 2", "occurrence": 2, "before": 1, "after": 1}),
        )
        .await
        .result;
        // "line 2" matches lines 2 and 20..=29; the second match is line 20.
        assert_eq!(anchored["match_line"], 20);
        assert_eq!(anchored["total_matches"], 11);
        assert_eq!(anchored["content"], "line 19\nline 20\nline 21");

        let missing_anchor = call(&tool, json!({"path": "a.txt", "anchor": "nope"})).await;
        assert_eq!(reason(&missing_anchor), "anchor_not_found");
        let bad_range = call(&tool, json!({"path": "a.txt", "start_line": 40})).await;
        assert_eq!(reason(&bad_range), "invalid_range");
    }

    #[tokio::test]
    async fn read_limits_and_failures() {
        let dir = TempDir::new();
        let workspace = Workspace::new(dir.path()).unwrap();
        let tool = ReadTool::new(workspace);

        fs::write(dir.path().join("empty"), "").unwrap();
        let empty = call(&tool, json!({"path": "empty"})).await.result;
        assert_eq!(
            (empty["start_line"].as_u64(), empty["end_line"].as_u64()),
            (Some(0), Some(0))
        );
        assert_eq!(empty["content"], "");

        let long: String = (0..MAX_READ_LINES + 10).map(|n| format!("{n}\n")).collect();
        fs::write(dir.path().join("long"), long).unwrap();
        let capped = call(&tool, json!({"path": "long"})).await.result;
        assert_eq!(capped["end_line"], MAX_READ_LINES);
        assert_eq!(capped["truncated"], true);

        fs::write(dir.path().join("binary"), [0xff, 0xfe, 0x00]).unwrap();
        assert_eq!(
            reason(&call(&tool, json!({"path": "binary"})).await),
            "invalid_encoding"
        );
        assert_eq!(
            reason(&call(&tool, json!({"path": "missing"})).await),
            "not_found"
        );
        assert_eq!(
            reason(&call(&tool, json!({"path": "."})).await),
            "not_a_file"
        );

        fs::write(
            dir.path().join("huge"),
            vec![b'a'; MAX_FILE_BYTES as usize + 1],
        )
        .unwrap();
        assert_eq!(
            reason(&call(&tool, json!({"path": "huge"})).await),
            "too_large"
        );
    }

    #[tokio::test]
    async fn write_creates_overwrites_and_keeps_permissions() {
        let dir = TempDir::new();
        let workspace = Workspace::new(dir.path()).unwrap();
        let tool = WriteTool::new(workspace);

        let created = call(
            &tool,
            json!({"path": "sub/dir/a.sh", "content": "echo 1\n"}),
        )
        .await;
        assert_eq!(
            created.result,
            json!({"path": "sub/dir/a.sh", "bytes_written": 7, "created": true})
        );
        let file = dir.path().join("sub/dir/a.sh");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();

        let replaced = call(
            &tool,
            json!({"path": "sub/dir/a.sh", "content": "echo 2\n"}),
        )
        .await;
        assert_eq!(replaced.result["created"], false);
        assert_eq!(fs::read_to_string(&file).unwrap(), "echo 2\n");
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o755
        );
        // No temporary files are left behind.
        assert_eq!(fs::read_dir(file.parent().unwrap()).unwrap().count(), 1);

        let onto_dir = call(&tool, json!({"path": "sub", "content": ""})).await;
        assert_eq!(reason(&onto_dir), "not_a_file");
    }

    #[tokio::test]
    async fn edit_requires_exactly_one_match() {
        let dir = TempDir::new();
        let workspace = Workspace::new(dir.path()).unwrap();
        let file = dir.path().join("a.txt");
        fs::write(&file, "alpha beta\nalpha gamma\n").unwrap();
        let tool = EditTool::new(workspace);

        let edited = call(
            &tool,
            json!({"path": "a.txt", "old_text": "beta", "new_text": "delta"}),
        )
        .await;
        assert!(edited.ok);
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "alpha delta\nalpha gamma\n"
        );

        let ambiguous = call(
            &tool,
            json!({"path": "a.txt", "old_text": "alpha", "new_text": "x"}),
        )
        .await;
        assert_eq!(reason(&ambiguous), "no_unique_match");
        let absent = call(
            &tool,
            json!({"path": "a.txt", "old_text": "omega", "new_text": "x"}),
        )
        .await;
        assert_eq!(reason(&absent), "no_unique_match");
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "alpha delta\nalpha gamma\n"
        );

        let ctx = ActionContext::default();
        let empty = json!({"path": "a.txt", "old_text": "", "new_text": "x"});
        assert!(tool.plan(&ctx, &empty).is_err());
    }

    #[test]
    fn plans_carry_risk_and_location() {
        let dir = TempDir::new();
        let workspace = Workspace::new(dir.path()).unwrap();
        let ctx = ActionContext::default();

        let read = ReadTool::new(workspace.clone())
            .plan(&ctx, &json!({"path": "/etc/hosts"}))
            .unwrap();
        assert_eq!(read.risk, Risk::ReadOnly);
        assert!(read.file_intent.unwrap().outside_workspace);

        let write = WriteTool::new(workspace)
            .plan(&ctx, &json!({"path": "a", "content": ""}))
            .unwrap();
        assert_eq!(write.risk, Risk::Write);
        assert!(!write.file_intent.unwrap().outside_workspace);
    }
}
