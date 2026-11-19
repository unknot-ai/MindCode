//! `settings.toml`: limits per kind of work and skill directories. Durations
//! are given in seconds and counts as integers; zero switches a limit off.

use crate::{error, read, ConfigError};
use serde::Deserialize;
use std::path::Path;
use std::time::Duration;

/// Limits of a single Run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunLimits {
    pub max_steps: u32,
    pub step_timeout: Option<Duration>,
    pub total_timeout: Option<Duration>,
}

/// Limits of a whole task across its Runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TaskBudget {
    pub max_total_steps: Option<u32>,
    pub max_total_tool_calls: Option<u32>,
    pub max_total_runtime: Option<Duration>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProviderTimeouts {
    /// How long a response stream may stay silent. From `minimum_timeout_s`.
    pub idle: Duration,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct ContextSettings {
    pub auto_compact: bool,
    pub trigger_percent: u8,
    pub summary_max_tokens: u64,
}

impl Default for ContextSettings {
    fn default() -> Self {
        Self {
            auto_compact: true,
            trigger_percent: 80,
            summary_max_tokens: 4096,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// Runs of a conversation in the TUI or an editor.
    pub interactive: RunLimits,
    /// The single Run of `mindcode "PROMPT"`.
    pub one_shot: RunLimits,
    /// Runs of `mindcode task run`.
    pub task: RunLimits,
    /// Shared by interactive and task work; a one-shot has no task budget.
    pub task_budget: TaskBudget,
    pub provider: ProviderTimeouts,
    pub context: ContextSettings,
    /// A permission prompt left unanswered this long counts as denied.
    pub permission_timeout: Duration,
    /// Skill roots in precedence order; paths are resolved by the workspace.
    pub skill_directories: Vec<String>,
}

/// The kind of work a session is started for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    Interactive,
    OneShot,
    Task,
}

impl Profile {
    pub const ALL: [Self; 3] = [Self::Interactive, Self::OneShot, Self::Task];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Interactive => "interactive",
            Self::OneShot => "one_shot",
            Self::Task => "task",
        }
    }

    pub fn parse(value: &str) -> Result<Self, ConfigError> {
        match Self::ALL.into_iter().find(|p| p.as_str() == value) {
            Some(profile) => Ok(profile),
            None => error(format!(
                "profile must be interactive, one_shot or task, got {value:?}"
            )),
        }
    }
}

impl Settings {
    pub fn limits(&self, profile: Profile) -> RunLimits {
        match profile {
            Profile::Interactive => self.interactive,
            Profile::OneShot => self.one_shot,
            Profile::Task => self.task,
        }
    }

    /// The budget of a task across its Runs; a one-shot is a single Run.
    pub fn budget(&self, profile: Profile) -> Option<TaskBudget> {
        (profile != Profile::OneShot).then_some(self.task_budget)
    }
}

impl Default for Settings {
    fn default() -> Self {
        let bounded = RunLimits {
            max_steps: 50,
            step_timeout: Some(Duration::from_secs(300)),
            total_timeout: Some(Duration::from_secs(1800)),
        };
        Self {
            interactive: RunLimits {
                step_timeout: None,
                total_timeout: None,
                ..bounded
            },
            one_shot: bounded,
            task: bounded,
            task_budget: TaskBudget {
                max_total_steps: Some(500),
                max_total_tool_calls: Some(500),
                max_total_runtime: Some(Duration::from_secs(7200)),
            },
            provider: ProviderTimeouts {
                idle: Duration::from_secs(120),
            },
            context: ContextSettings::default(),
            permission_timeout: Duration::from_secs(120),
            skill_directories: vec!["~/.agents/skills".into(), "~/.mindcode/skills".into()],
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Table {
    max_steps: Option<u32>,
    step_timeout_s: Option<f64>,
    total_timeout_s: Option<f64>,
    max_total_steps: Option<u32>,
    max_total_tool_calls: Option<u32>,
    max_total_runtime_s: Option<f64>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ProviderSection {
    minimum_timeout_s: Option<f64>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ApprovalSection {
    mode: Option<String>,
    permission_timeout_s: Option<f64>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct SkillsSection {
    directories: Option<Vec<String>>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct File {
    interactive: Table,
    one_shot: Table,
    task: Table,
    provider: ProviderSection,
    approval: ApprovalSection,
    skills: SkillsSection,
    context: ContextSettings,
}

/// Seconds as written in the file; zero means no limit.
fn seconds(value: Option<f64>, name: &str) -> Result<Option<Option<Duration>>, ConfigError> {
    let Some(seconds) = value else {
        return Ok(None);
    };
    if seconds == 0.0 {
        return Ok(Some(None));
    }
    match Duration::try_from_secs_f64(seconds) {
        Ok(duration) => Ok(Some(Some(duration))),
        Err(_) => error(format!("settings.toml: {name} must not be negative")),
    }
}

fn required(value: Option<f64>, default: Duration, name: &str) -> Result<Duration, ConfigError> {
    match seconds(value, name)? {
        None => Ok(default),
        Some(Some(duration)) => Ok(duration),
        Some(None) => error(format!("settings.toml: {name} must be positive")),
    }
}

fn limits(profile: &Table, default: RunLimits, name: &str) -> Result<RunLimits, ConfigError> {
    let max_steps = profile.max_steps.unwrap_or(default.max_steps);
    if max_steps == 0 {
        return error(format!("settings.toml: {name}.max_steps must be positive"));
    }
    let step = seconds(profile.step_timeout_s, &format!("{name}.step_timeout_s"))?;
    let total = seconds(profile.total_timeout_s, &format!("{name}.total_timeout_s"))?;
    Ok(RunLimits {
        max_steps,
        step_timeout: step.unwrap_or(default.step_timeout),
        total_timeout: total.unwrap_or(default.total_timeout),
    })
}

/// Reads the settings and the approval mode the file asks for, if any.
pub(crate) fn load(path: &Path) -> Result<(Settings, Option<String>), ConfigError> {
    let defaults = Settings::default();
    let Some(text) = read(path)? else {
        return Ok((defaults, None));
    };
    let file: File = toml::from_str(&text)
        .map_err(|cause| ConfigError(format!("{}: {cause}", path.display())))?;

    if !(1..=99).contains(&file.context.trigger_percent) {
        return error("settings.toml: context.trigger_percent must be between 1 and 99");
    }
    if file.context.summary_max_tokens == 0 {
        return error("settings.toml: context.summary_max_tokens must be positive");
    }

    let count = |value: Option<u32>, default| value.map_or(default, |n| (n > 0).then_some(n));
    let budget = defaults.task_budget;
    let runtime = seconds(file.task.max_total_runtime_s, "task.max_total_runtime_s")?;
    let task_budget = TaskBudget {
        max_total_steps: count(file.task.max_total_steps, budget.max_total_steps),
        max_total_tool_calls: count(file.task.max_total_tool_calls, budget.max_total_tool_calls),
        max_total_runtime: runtime.unwrap_or(budget.max_total_runtime),
    };
    if task_budget.max_total_steps.is_none()
        && task_budget.max_total_tool_calls.is_none()
        && task_budget.max_total_runtime.is_none()
    {
        return error("settings.toml: task needs at least one total budget above zero");
    }

    let skill_directories = file
        .skills
        .directories
        .unwrap_or(defaults.skill_directories);
    if skill_directories
        .iter()
        .any(|path| path.trim().is_empty() || path.chars().any(char::is_control))
    {
        return error("settings.toml: skills.directories entries must be non-empty and free of control characters");
    }

    let settings = Settings {
        interactive: limits(&file.interactive, defaults.interactive, "interactive")?,
        one_shot: limits(&file.one_shot, defaults.one_shot, "one_shot")?,
        task: limits(&file.task, defaults.task, "task")?,
        task_budget,
        context: file.context,
        provider: ProviderTimeouts {
            idle: required(
                file.provider.minimum_timeout_s,
                defaults.provider.idle,
                "provider.minimum_timeout_s",
            )?,
        },
        permission_timeout: required(
            file.approval.permission_timeout_s,
            defaults.permission_timeout,
            "approval.permission_timeout_s",
        )?,
        skill_directories,
    };
    Ok((settings, file.approval.mode))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<(Settings, Option<String>), ConfigError> {
        let path = std::env::temp_dir().join(format!(
            "mindcode-settings-{}-{:p}.toml",
            std::process::id(),
            text.as_ptr()
        ));
        std::fs::write(&path, text).unwrap();
        let result = load(&path);
        std::fs::remove_file(&path).unwrap();
        result
    }

    /// The file shipped with the Python implementation.
    const SHIPPED: &str = r#"
[run]
max_steps = 50
step_timeout_s = 300.0
total_timeout_s = 1800.0

[interactive]
max_steps = 50
step_timeout_s = 0.0
total_timeout_s = 0.0

[one_shot]
max_steps = 50
step_timeout_s = 300.0
total_timeout_s = 1800.0

[task]
max_steps = 50
step_timeout_s = 300.0
total_timeout_s = 1800.0
max_total_steps = 500
max_total_tool_calls = 500
max_total_runtime_s = 7200.0

[benchmark]
max_steps = 50
step_timeout_s = 300.0
total_timeout_s = 600.0

[provider]
request_timeout_s = 0.0
timeout_buffer_s = 30.0
minimum_timeout_s = 120.0

[approval]
mode = "full_accept"
permission_timeout_s = 120.0
"#;

    #[test]
    fn the_shipped_file_equals_the_defaults() {
        let (settings, approval) = parse(SHIPPED).unwrap();
        assert_eq!(settings, Settings::default());
        assert_eq!(approval.as_deref(), Some("full_accept"));
        assert_eq!(settings.interactive.step_timeout, None);
        assert_eq!(
            settings.one_shot.total_timeout,
            Some(Duration::from_secs(1800))
        );
    }

    #[test]
    fn single_values_override_and_zero_disables() {
        let text = "[interactive]\nmax_steps = 8\nstep_timeout_s = 90\n\
                    [task]\nmax_total_steps = 0\nmax_total_runtime_s = 60.5\n\
                    [approval]\npermission_timeout_s = 30\n";
        let (settings, approval) = parse(text).unwrap();
        assert_eq!(approval, None);
        assert_eq!(settings.interactive.max_steps, 8);
        assert_eq!(
            settings.interactive.step_timeout,
            Some(Duration::from_secs(90))
        );
        assert_eq!(settings.interactive.total_timeout, None);
        assert_eq!(settings.task_budget.max_total_steps, None);
        assert_eq!(settings.task_budget.max_total_tool_calls, Some(500));
        assert_eq!(
            settings.task_budget.max_total_runtime,
            Some(Duration::from_secs_f64(60.5))
        );
        assert_eq!(settings.permission_timeout, Duration::from_secs(30));
        assert_eq!(settings.one_shot, Settings::default().one_shot);
    }

    #[test]
    fn skill_directories_default_when_omitted_and_preserve_configured_order() {
        let defaults = vec!["~/.agents/skills", "~/.mindcode/skills"];
        assert_eq!(Settings::default().skill_directories, defaults);
        assert_eq!(parse("[skills]\n").unwrap().0.skill_directories, defaults);

        let text = "[skills]\ndirectories = [\"custom/skills\", \"/opt/shared/skills\", \"~/extra skills\"]\n";
        assert_eq!(
            parse(text).unwrap().0.skill_directories,
            ["custom/skills", "/opt/shared/skills", "~/extra skills"]
        );
    }

    #[test]
    fn an_empty_skill_directory_list_disables_discovery() {
        assert!(parse("[skills]\ndirectories = []\n")
            .unwrap()
            .0
            .skill_directories
            .is_empty());
    }

    #[test]
    fn invalid_skill_directories_are_rejected() {
        for directories in [r#"[""]"#, r#"["   "]"#, r#"["a\nb"]"#, r#"["a\tb"]"#] {
            let text = format!("[skills]\ndirectories = {directories}\n");
            let message = parse(&text).unwrap_err().0;
            assert!(message.contains("skills.directories"), "{message}");
        }
        assert!(parse("[skills]\ndirectories = \"~/skills\"\n").is_err());
    }

    #[test]
    fn context_settings_default_and_override_independently() {
        assert_eq!(
            parse("[context]\n").unwrap().0.context,
            ContextSettings::default()
        );
        let context = parse(
            "[context]\nauto_compact = false\ntrigger_percent = 65\nsummary_max_tokens = 2048\n",
        )
        .unwrap()
        .0
        .context;
        assert_eq!(
            context,
            ContextSettings {
                auto_compact: false,
                trigger_percent: 65,
                summary_max_tokens: 2048,
            }
        );
        let partial = parse("[context]\ntrigger_percent = 75\n")
            .unwrap()
            .0
            .context;
        assert_eq!(
            partial,
            ContextSettings {
                trigger_percent: 75,
                ..ContextSettings::default()
            }
        );
    }

    #[test]
    fn invalid_context_settings_are_rejected() {
        for entry in [
            "trigger_percent = 0",
            "trigger_percent = 100",
            "trigger_percent = -1",
            "trigger_percent = 256",
            "trigger_percent = 50.5",
            "summary_max_tokens = 0",
            "summary_max_tokens = -1",
            "auto_compact = 1",
        ] {
            assert!(parse(&format!("[context]\n{entry}\n")).is_err(), "{entry}");
        }
    }

    #[test]
    fn invalid_values_are_rejected() {
        for (text, expected) in [
            ("[task]\nmax_steps = 0\n", "task.max_steps"),
            (
                "[one_shot]\nstep_timeout_s = -1\n",
                "one_shot.step_timeout_s",
            ),
            (
                "[approval]\npermission_timeout_s = 0\n",
                "permission_timeout_s must be positive",
            ),
            (
                "[provider]\nminimum_timeout_s = 0\n",
                "minimum_timeout_s must be positive",
            ),
            (
                "[task]\nmax_total_steps = 0\nmax_total_tool_calls = 0\nmax_total_runtime_s = 0\n",
                "at least one total budget",
            ),
            ("[interactive]\nmax_steps = \"many\"\n", "settings"),
        ] {
            let message = parse(text).unwrap_err().0;
            assert!(message.contains(expected), "{text:?} gave {message:?}");
        }
    }
}
