use crate::presentation::{text, theme::Theme};
use crate::state::{clean, content_diffs, input_diff, limited, preview, DiffPreview};
use agent_client_protocol as acp;
use ratatui::text::Line;
use tokio::sync::oneshot;

pub(crate) struct Permission {
    /// Names the request when the agent says it needs no answer any more.
    pub request_id: Option<String>,
    pub tool_call_id: String,
    pub title: String,
    pub options: Vec<acp::PermissionOption>,
    pub labels: Vec<String>,
    pub selected: usize,
    pub expanded: bool,
    pub scroll: usize,
    pub detail_height: usize,
    pub rendered: Vec<Line<'static>>,
    pub demo: bool,
    details: String,
    diff: Option<DiffPreview>,
    width: usize,
    prepared_selection: usize,
    response: Option<oneshot::Sender<acp::RequestPermissionOutcome>>,
}

impl Permission {
    pub fn new(
        request: acp::RequestPermissionRequest,
        response: oneshot::Sender<acp::RequestPermissionOutcome>,
    ) -> Self {
        let fields = request.tool_call.fields;
        let title = limited(&clean(
            fields.title.as_deref().unwrap_or("Tool permission request"),
        ))
        .replace('\n', " ");
        let diff = fields
            .content
            .as_deref()
            .and_then(|c| content_diffs(c).into_iter().next())
            .or_else(|| input_diff(fields.raw_input.as_ref()));
        let mut details = Vec::new();
        let mut parameters = fields.raw_input.clone();
        if let Some(command) = fields
            .raw_input
            .as_ref()
            .and_then(|v| v.get("command"))
            .and_then(|v| v.as_str())
        {
            details.push(limited(&clean(&format!("$ {command}"))));
            if let Some(parameters) = parameters.as_mut().and_then(|v| v.as_object_mut()) {
                parameters.remove("command");
            }
        }
        if let Some(content) = &fields.content {
            let reason = content
                .iter()
                .filter_map(|content| match content {
                    acp::ToolCallContent::Content(content) => match &content.content {
                        acp::ContentBlock::Text(text) => Some(text.text.as_str()),
                        _ => None,
                    },
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            if !reason.is_empty() {
                details.push(limited(&clean(&reason)));
            }
        }
        if let Some(diff) = diff.as_ref().filter(|diff| !diff.truncated) {
            if let Some(parameters) = parameters.as_mut().and_then(|v| v.as_object_mut()) {
                for (field, displayed) in [
                    ("path", &diff.path),
                    ("old_text", &diff.old),
                    ("new_text", &diff.new),
                ] {
                    if parameters.get(field).and_then(|value| value.as_str())
                        == Some(displayed.as_str())
                    {
                        parameters.remove(field);
                    }
                }
            }
        }
        if parameters
            .as_ref()
            .is_some_and(|value| !value.as_object().is_some_and(|object| object.is_empty()))
        {
            details.push(preview(parameters.as_ref()));
        }
        let details = details.join("\n\n");
        let selected = request
            .options
            .iter()
            .position(|o| o.kind == acp::PermissionOptionKind::AllowOnce)
            .unwrap_or(0);
        let labels = request
            .options
            .iter()
            .map(|o| limited(&clean(&o.name)).replace('\n', " "))
            .collect();
        let request_id = request
            .meta
            .as_ref()
            .and_then(|meta| meta.get("mindcode"))
            .and_then(|meta| meta.get("requestId"))
            .and_then(|id| id.as_str())
            .map(str::to_owned);
        Self {
            request_id,
            tool_call_id: request.tool_call.tool_call_id.to_string(),
            title,
            options: request.options,
            labels,
            selected,
            expanded: false,
            scroll: 0,
            detail_height: 1,
            rendered: vec![],
            demo: false,
            details,
            diff,
            width: 0,
            prepared_selection: usize::MAX,
            response: Some(response),
        }
    }

    pub fn is_closed(&self) -> bool {
        self.response.as_ref().is_some_and(|tx| tx.is_closed())
    }

    pub fn choose(&mut self, index: usize) -> Option<String> {
        let option = self.options.get(index)?;
        let label = self.labels[index].clone();
        if let Some(response) = self.response.take() {
            let _ = response.send(acp::RequestPermissionOutcome::Selected(
                acp::SelectedPermissionOutcome::new(option.option_id.clone()),
            ));
        }
        Some(label)
    }

    pub fn prepare(&mut self, width: usize) {
        if self.width == width
            && self.prepared_selection == self.selected
            && !self.rendered.is_empty()
        {
            return;
        }
        self.width = width;
        self.prepared_selection = self.selected;
        let theme = Theme::current();
        self.rendered = if let Some(diff) = &self.diff {
            let visible_title: String = text::plain(&self.title, width, theme.primary())
                .into_iter()
                .take(2)
                .map(|line| line.to_string())
                .collect();
            let mut lines: Vec<_> =
                crate::diff::rows(diff, "Proposed", !visible_title.contains(&diff.path), width)
                    .into_iter()
                    .map(|row| row.line)
                    .collect();
            if !self.details.is_empty() {
                lines.push(Line::default());
                lines.extend(text::plain(&self.details, width, theme.primary()));
            }
            lines
        } else {
            text::plain(&self.details, width, theme.primary())
        };
        if self.rendered.is_empty() {
            self.rendered.push(Line::from("No input provided"));
        }
        if let Some(label) = self.labels.get(self.selected) {
            if unicode_width::UnicodeWidthStr::width(label.as_str()) > width.saturating_sub(5) {
                self.rendered.push(Line::default());
                self.rendered.extend(text::plain(
                    &format!("Selected option (full scope): {label}"),
                    width,
                    theme.primary(),
                ));
            }
        }
    }

    pub fn demo() -> Self {
        let (tx, _) = oneshot::channel();
        let request = acp::RequestPermissionRequest::new("demo",
            acp::ToolCallUpdate::new("demo-approval", acp::ToolCallUpdateFields::new()
                .title("Edit src/example.rs")
                .raw_input(serde_json::json!({"path":"src/example.rs","old_text":"let parallel = 1;\n","new_text":"let parallel = 4;\n"}))),
            vec![
                acp::PermissionOption::new("once", "Allow once", acp::PermissionOptionKind::AllowOnce),
                acp::PermissionOption::new("session", "Allow edits for this session", acp::PermissionOptionKind::AllowAlways),
                acp::PermissionOption::new("reject", "Reject once", acp::PermissionOptionKind::RejectOnce),
            ]);
        let mut result = Self::new(request, tx);
        result.response = None;
        result.demo = true;
        result
    }
}

impl Drop for Permission {
    fn drop(&mut self) {
        if let Some(response) = self.response.take() {
            let _ = response.send(acp::RequestPermissionOutcome::Cancelled);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipped_title_keeps_the_full_path_in_scrollable_details() {
        let path = "src/组件目录/very_long_module/nested_configuration/target.rs";
        let (send, _receive) = oneshot::channel();
        let request = acp::RequestPermissionRequest::new(
            "session",
            acp::ToolCallUpdate::new(
                "edit",
                acp::ToolCallUpdateFields::new()
                    .title(format!("Edit {path}"))
                    .raw_input(serde_json::json!({
                        "path": path, "old_text": "before\n", "new_text": "after\n",
                    })),
            ),
            vec![acp::PermissionOption::new(
                "once",
                "Allow once",
                acp::PermissionOptionKind::AllowOnce,
            )],
        );
        let mut permission = Permission::new(request, send);
        assert!(!permission.details.contains(path));
        assert!(text::plain(&permission.title, 24, Theme::current().primary()).len() > 2);
        permission.prepare(24);
        let details: String = permission.rendered.iter().map(Line::to_string).collect();
        assert!(details.contains(path), "{details}");
        assert!(permission.rendered.iter().all(|line| line.width() <= 24));

        assert_eq!(
            text::plain(&permission.title, 40, Theme::current().primary()).len(),
            2
        );
        permission.prepare(40);
        let details: String = permission.rendered.iter().map(Line::to_string).collect();
        assert!(
            !details.contains(path),
            "the visible title already shows the path"
        );
    }
}
