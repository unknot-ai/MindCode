use crate::presentation::{TextArea, TextAreaState};
use crate::state::clean;
use tokio::sync::oneshot;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RunIdentity {
    pub task_id: String,
    pub run_number: u64,
}

impl RunIdentity {
    pub fn parse(value: &serde_json::Value) -> Option<Self> {
        let task_id = value.get("taskId")?.as_str()?;
        let run_number = value.get("runNumber")?.as_u64()?;
        if task_id.is_empty() || task_id.len() > 1024 || run_number == 0 {
            return None;
        }
        Some(Self {
            task_id: task_id.into(),
            run_number,
        })
    }
}

pub(crate) struct Question {
    pub run: RunIdentity,
    pub text: String,
    pub editor: TextArea,
    pub editor_state: TextAreaState,
    pub scroll: usize,
    pub visible: bool,
    pub hidden: bool,
    pub transcript_recorded: bool,
    pub options: Vec<QuestionOption>,
    pub selected: usize,
    pub focus: QuestionFocus,
    pub reveal_selection: bool,
    pub error: Option<String>,
    response: Option<oneshot::Sender<Option<String>>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct QuestionOption {
    pub label: String,
    pub description: String,
}

impl QuestionOption {
    pub fn parse(options: Option<&serde_json::Value>) -> Option<Vec<Self>> {
        let Some(options) = options else {
            return Some(Vec::new());
        };
        let options = options.as_array().filter(|options| options.len() <= 8)?;
        options
            .iter()
            .map(|option| {
                let label = option.get("label")?.as_str()?;
                let description = match option.get("description") {
                    Some(description) => description.as_str()?,
                    None => "",
                };
                if clean(label).trim().is_empty() || label.len() > 256 || description.len() > 2048 {
                    return None;
                }
                Some(Self {
                    label: clean(label),
                    description: clean(description),
                })
            })
            .collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum QuestionFocus {
    Options,
    Answer,
}

impl Question {
    pub fn new(run: RunIdentity, text: String, response: oneshot::Sender<Option<String>>) -> Self {
        let editor = TextArea::new();
        Self {
            run,
            text: clean(&text),
            editor,
            editor_state: TextAreaState::default(),
            scroll: 0,
            visible: false,
            hidden: false,
            transcript_recorded: false,
            options: Vec::new(),
            selected: 0,
            focus: QuestionFocus::Answer,
            reveal_selection: false,
            error: None,
            response: Some(response),
        }
    }

    pub fn is_closed(&self) -> bool {
        self.response
            .as_ref()
            .is_none_or(|sender| sender.is_closed())
    }

    pub fn with_options(mut self, options: Vec<QuestionOption>) -> Self {
        if !options.is_empty() {
            self.focus = QuestionFocus::Options;
        }
        self.options = options;
        self
    }

    pub fn transcript(&self) -> String {
        if self.options.is_empty() {
            return self.text.clone();
        }
        let mut text = format!("{}\n", self.text);
        for (index, option) in self.options.iter().enumerate() {
            text.push_str(&format!(
                "\n{}. {}",
                index + 1,
                option.label.trim().replace('\n', "\n   ")
            ));
            if !option.description.trim().is_empty() {
                text.push_str(" — ");
                text.push_str(&option.description.trim().replace('\n', "\n   "));
            }
        }
        text
    }

    pub fn answer_text(&self) -> Option<String> {
        let details = self.editor.text();
        let answer = match self.options.get(self.selected) {
            Some(option) if details.trim().is_empty() => option.label.trim().to_string(),
            Some(option) => format!("{}\n\n{details}", option.label.trim()),
            None => details.to_owned(),
        };
        (!answer.trim().is_empty() && answer.len() <= 64 * 1024).then_some(answer)
    }

    pub fn answer(&mut self) -> bool {
        let Some(text) = self.answer_text() else {
            return false;
        };
        self.response
            .take()
            .is_some_and(|sender| sender.send(Some(text)).is_ok())
    }
}

impl Drop for Question {
    fn drop(&mut self) {
        if let Some(sender) = self.response.take() {
            let _ = sender.send(None);
        }
    }
}
