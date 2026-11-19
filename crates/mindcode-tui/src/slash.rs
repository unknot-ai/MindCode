use crate::state::clean;
use agent_client_protocol as acp;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Command {
    Help,
    New,
    Status,
    Cancel,
    Exit,
    Approval,
    Remote,
    Resume,
    Model,
    Permissions,
    Compact,
    Heartbeat,
    Login,
    Answer,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Support {
    pub login: bool,
    pub answer: bool,
    pub resume: bool,
    pub model: bool,
    pub permissions: bool,
    pub compact: bool,
    pub heartbeat: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct Item {
    pub name: String,
    pub description: String,
    pub input_hint: Option<String>,
    pub command: Command,
}

pub(crate) fn catalog(
    demo: bool,
    remote: &[acp::AvailableCommand],
    aliases: bool,
    support: Support,
) -> Vec<Item> {
    let mut items: Vec<_> = [
        ("help", "Show commands and keys", Command::Help),
        ("new", "Start a new session", Command::New),
        ("status", "Show session and model", Command::Status),
        ("cancel", "Cancel this turn", Command::Cancel),
        ("exit", "Close agent and quit", Command::Exit),
    ]
    .into_iter()
    .map(|(name, description, command)| Item {
        name: name.into(),
        description: description.into(),
        input_hint: None,
        command,
    })
    .collect();
    if support.login {
        items.push(Item {
            name: "login".into(),
            description: "Connect a model provider".into(),
            input_hint: None,
            command: Command::Login,
        });
    }
    if support.answer {
        items.push(Item {
            name: "answer".into(),
            description: "Answer the pending question".into(),
            input_hint: None,
            command: Command::Answer,
        });
    }
    if support.resume {
        items.push(Item {
            name: "resume".into(),
            description: "Resume a saved session".into(),
            input_hint: Some("/resume opens the session list".into()),
            command: Command::Resume,
        });
    }
    if support.heartbeat {
        items.push(Item {
            name: "heartbeat".into(),
            description: "Turn heartbeat on or off".into(),
            input_hint: None,
            command: Command::Heartbeat,
        });
    }
    if support.compact {
        items.push(Item {
            name: "compact".into(),
            description: "Compact conversation context".into(),
            input_hint: None,
            command: Command::Compact,
        });
    }
    for (enabled, name, description, command) in [
        (
            support.model,
            "model",
            "Show or switch model",
            Command::Model,
        ),
        (
            support.permissions,
            "permissions",
            "Change permissions",
            Command::Permissions,
        ),
    ] {
        if enabled {
            items.push(Item {
                name: name.into(),
                description: description.into(),
                input_hint: None,
                command,
            });
        }
    }
    if aliases {
        for (name, command, description) in [
            ("clear", Command::New, "New session (/new)"),
            ("quit", Command::Exit, "Quit (/exit)"),
            ("stats", Command::Status, "Status (/status)"),
        ] {
            items.push(Item {
                name: name.into(),
                description: description.into(),
                input_hint: None,
                command,
            });
        }
    }
    if demo {
        items.push(Item {
            name: "approval".into(),
            description: "Preview an approval".into(),
            input_hint: None,
            command: Command::Approval,
        });
    }
    for command in remote.iter().take(128) {
        if !valid_name(&command.name)
            || items.iter().any(|item| item.name == command.name)
            || [
                "clear",
                "quit",
                "stats",
                "approval",
                "steer",
                "resume",
                "model",
                "permissions",
                "compact",
                "heartbeat",
                "login",
                "answer",
            ]
            .contains(&command.name.as_str())
        {
            continue;
        }
        let hint = match &command.input {
            Some(acp::AvailableCommandInput::Unstructured(input)) => {
                Some(clean(&input.hint).chars().take(256).collect())
            }
            _ => None,
        };
        items.push(Item {
            name: command.name.clone(),
            description: clean(&command.description)
                .replace('\n', " ")
                .chars()
                .take(512)
                .collect(),
            input_hint: hint,
            command: Command::Remote,
        });
    }
    items
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-'))
}

#[derive(Default)]
pub(crate) struct Slash {
    pub open: bool,
    pub selected: usize,
    pub matches: Vec<Item>,
    query: String,
    dismissed: Option<String>,
}

impl Slash {
    pub fn sync(
        &mut self,
        text: &str,
        cursor: usize,
        enabled: bool,
        demo: bool,
        remote: &[acp::AvailableCommand],
        support: Support,
    ) {
        if self
            .dismissed
            .as_deref()
            .is_some_and(|dismissed| dismissed != text)
        {
            self.dismissed = None;
        }
        let query = text
            .strip_prefix('/')
            .filter(|query| !query.chars().any(char::is_whitespace));
        let Some(query) = query.filter(|_| enabled && cursor == text.len()) else {
            self.open = false;
            return;
        };
        if self.dismissed.as_deref() == Some(text) {
            self.open = false;
            return;
        }
        if self.query != query {
            self.selected = 0;
            self.query = query.into();
            self.dismissed = None;
        }
        self.matches = catalog(demo, remote, !query.is_empty(), support)
            .into_iter()
            .filter(|item| item.name.starts_with(query))
            .collect();
        self.selected = self.selected.min(self.matches.len().saturating_sub(1));
        self.open = true;
    }

    pub fn dismiss(&mut self, text: &str) {
        self.dismissed = Some(text.into());
        self.open = false;
    }

    pub fn move_selection(&mut self, down: bool) {
        let len = self.matches.len();
        if len == 0 {
            return;
        }
        self.selected = if down {
            (self.selected + 1) % len
        } else {
            (self.selected + len - 1) % len
        };
    }

    pub fn invocation(
        text: &str,
        demo: bool,
        remote: &[acp::AvailableCommand],
        support: Support,
    ) -> Option<(Item, String)> {
        let input = text.strip_prefix('/')?;
        let (name, args) = input.split_once(char::is_whitespace).unwrap_or((input, ""));
        catalog(demo, remote, true, support)
            .into_iter()
            .find(|item| item.name == name)
            .map(|item| (item, args.trim().into()))
    }
}
