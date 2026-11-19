//! Skills: folders of instructions for particular kinds of work. The catalog
//! discloses descriptions; the model reads what it needs with `skill_read`.

mod catalog;
mod front_matter;

pub use catalog::SkillCatalog;

use async_trait::async_trait;
use mindcode_core::{ActionContext, ExecOutcome, PreparedAction, Risk, ToolSpec};
use mindcode_tools::{failure, Plan, Tool};
use serde_json::{json, Value};
use std::fs;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

const ENTRY: &str = "SKILL.md";
/// The front matter has to end within this many bytes.
const MAX_HEADER_BYTES: u64 = 64 * 1024;
const MAX_FILE_BYTES: u64 = 1_000_000;
/// Characters of a description that go into the context.
const MAX_DESCRIPTION_CHARS: usize = 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    /// When to use the skill, on one line.
    pub description: String,
    /// The skill's directory. `skill_read` does not leave it.
    pub root: PathBuf,
}

enum LoadError {
    Io(io::Error),
    Invalid(String),
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => error.fmt(f),
            Self::Invalid(error) => error.fmt(f),
        }
    }
}

fn load(directory: &Path) -> Result<Skill, LoadError> {
    let mut header = Vec::new();
    fs::File::open(directory.join(ENTRY))
        .and_then(|file| file.take(MAX_HEADER_BYTES).read_to_end(&mut header))
        .map_err(LoadError::Io)?;
    let fields =
        front_matter::parse(&String::from_utf8_lossy(&header)).map_err(LoadError::Invalid)?;
    let field = |key: &str| {
        let value = fields.get(key).map(|value| value.split_whitespace());
        value.map(|words| words.collect::<Vec<_>>().join(" "))
    };
    let name = match field("name") {
        Some(name) if !name.is_empty() => name,
        Some(_) => return Err(LoadError::Invalid("name is empty".into())),
        None => directory
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
    };
    let description = match field("description") {
        Some(description) if !description.is_empty() => description,
        _ => return Err(LoadError::Invalid("description is missing".into())),
    };
    Ok(Skill {
        name,
        description: description.chars().take(MAX_DESCRIPTION_CHARS).collect(),
        root: directory.canonicalize().map_err(LoadError::Io)?,
    })
}

/// The skills of one session, by name.
#[derive(Debug, Default)]
pub struct Skills {
    skills: Vec<Skill>,
}

impl Skills {
    /// Finds `<root>/<name>/SKILL.md` under every root. Of two skills with
    /// the same name the one found first wins, so roots are given in order
    /// of precedence. What cannot be used is reported and left out.
    pub fn discover(roots: &[PathBuf]) -> (Self, Vec<String>) {
        let mut skills: Vec<Skill> = Vec::new();
        let mut problems = Vec::new();
        for root in roots {
            // A root that does not exist holds no skills.
            let Ok(entries) = fs::read_dir(root) else {
                continue;
            };
            let mut directories: Vec<PathBuf> = entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.join(ENTRY).is_file())
                .collect();
            directories.sort();
            for directory in directories {
                let source = directory.join(ENTRY);
                match load(&directory) {
                    Ok(skill) => match skills.iter().find(|known| known.name == skill.name) {
                        Some(known) => problems.push(format!(
                            "skill {} in {} is hidden by the one in {}",
                            skill.name,
                            directory.display(),
                            known.root.display()
                        )),
                        None => skills.push(skill),
                    },
                    Err(reason) => problems.push(format!("skipped {}: {reason}", source.display())),
                }
            }
        }
        skills.sort_by(|a, b| a.name.cmp(&b.name));
        (Self { skills }, problems)
    }

    pub fn is_empty(&self) -> bool {
        self.skills.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &Skill> {
        self.skills.iter()
    }

    /// A plain-text index of skill descriptions and sources; empty without any.
    pub fn index(&self) -> String {
        if self.skills.is_empty() {
            return String::new();
        }
        let mut index = String::from(
            "Skills hold instructions for particular kinds of work. When a task matches \
             one, read its SKILL.md with skill_read before you start and follow it. A \
             skill's other files are read the same way, by their path inside the skill.\n",
        );
        for skill in &self.skills {
            index.push_str(&format!(
                "\n- {}: {}\n  Source: {}",
                skill.name,
                skill.description,
                skill.root.join("SKILL.md").display()
            ));
        }
        index
    }

    /// A text file of a skill. The error is a stable code and an explanation.
    pub fn read(&self, skill: &str, path: &str) -> Result<String, (&'static str, String)> {
        let Some(skill) = self.skills.iter().find(|known| known.name == skill) else {
            let known: Vec<&str> = self.skills.iter().map(|s| s.name.as_str()).collect();
            let message = format!("no skill named {skill}; there are: {}", known.join(", "));
            return Err(("unknown_skill", message));
        };
        let inside = !path.is_empty()
            && Path::new(path)
                .components()
                .all(|part| matches!(part, Component::Normal(_) | Component::CurDir));
        if !inside {
            let message = "the path has to be relative to the skill and must not contain `..`";
            return Err(("outside_skill", message.into()));
        }
        let not_found = |_| ("not_found", format!("the skill has no file {path}"));
        // Links are followed first, so that none of them leads out.
        let file = skill.root.join(path).canonicalize().map_err(not_found)?;
        if !file.starts_with(&skill.root) {
            return Err(("outside_skill", "the path leads out of the skill".into()));
        }
        let metadata = fs::metadata(&file).map_err(not_found)?;
        if !metadata.is_file() {
            return Err(("not_a_file", format!("{path} is not a regular file")));
        }
        if metadata.len() > MAX_FILE_BYTES {
            let message = format!(
                "{path} has {} bytes, more than the limit of {MAX_FILE_BYTES}",
                metadata.len()
            );
            return Err(("too_large", message));
        }
        let bytes = fs::read(&file).map_err(|cause| ("io_error", cause.to_string()))?;
        String::from_utf8(bytes).map_err(|_| {
            (
                "invalid_encoding",
                "only UTF-8 text files are supported".into(),
            )
        })
    }
}

/// `skill_read`: reads a file of one of the session's skills.
pub struct SkillReadTool {
    skills: Arc<SkillCatalog>,
}

impl SkillReadTool {
    pub fn new(skills: Arc<SkillCatalog>) -> Self {
        Self { skills }
    }
}

#[async_trait]
impl Tool for SkillReadTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "skill_read".into(),
            description: "Read a UTF-8 text file of a skill. Start with SKILL.md; it names \
                          the skill's other files."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "skill": {"type": "string", "description": "Name of the skill."},
                    "path": {
                        "type": "string",
                        "description": "Path inside the skill's directory, e.g. SKILL.md.",
                    },
                },
                "required": ["skill", "path"],
                "additionalProperties": false,
            }),
        }
    }

    fn plan(&self, _: &ActionContext, _: &Value) -> Result<Plan, String> {
        Ok(Plan::new(Risk::ReadOnly))
    }

    async fn call(&self, _: &ActionContext, prepared: &PreparedAction) -> ExecOutcome {
        let arguments = &prepared.action.arguments;
        let skill = arguments["skill"].as_str().unwrap_or_default();
        let path = arguments["path"].as_str().unwrap_or_default();
        match self.skills.read(skill, path) {
            Ok(content) => {
                ExecOutcome::ok(json!({"skill": skill, "path": path, "content": content}))
            }
            Err((reason, message)) => failure(reason, message),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mindcode_core::ActionRequest;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(mindcode_core::new_id("mindcode-skill"));
            fs::create_dir_all(&path).unwrap();
            Self(path.canonicalize().unwrap())
        }

        fn skill(&self, root: &str, directory: &str, entry: &str) -> PathBuf {
            let directory = self.0.join(root).join(directory);
            fs::create_dir_all(&directory).unwrap();
            fs::write(directory.join(ENTRY), entry).unwrap();
            directory
        }

        fn roots(&self) -> Vec<PathBuf> {
            vec![self.0.join("workspace"), self.0.join("global")]
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn skills_are_found_by_precedence_and_bad_ones_are_reported() {
        let dir = TempDir::new();
        dir.skill(
            "workspace",
            "review",
            "---\ndescription: Review a change.\n---\nWorkspace body\n",
        );
        dir.skill(
            "global",
            "review",
            "---\ndescription: Global review.\n---\n",
        );
        dir.skill(
            "global",
            "release-notes",
            "---\nname: notes\ndescription: >\n  Write release notes\n  from the git log.\n---\n",
        );
        dir.skill("global", "broken", "No front matter here.\n");
        dir.skill("global", "nameless", "---\nname: x\n---\n");
        // Neither a file in a root nor a directory without an entry is a skill.
        fs::write(
            dir.0.join("global").join(ENTRY),
            "---\ndescription: x\n---\n",
        )
        .unwrap();
        fs::create_dir_all(dir.0.join("global/empty")).unwrap();

        let (skills, problems) = Skills::discover(&dir.roots());
        let found: Vec<(&str, &str)> = skills
            .iter()
            .map(|skill| (skill.name.as_str(), skill.description.as_str()))
            .collect();
        assert_eq!(
            found,
            [
                ("notes", "Write release notes from the git log."),
                ("review", "Review a change."),
            ]
        );
        assert_eq!(
            skills.iter().nth(1).unwrap().root,
            dir.0.join("workspace/review")
        );
        assert_eq!(problems.len(), 3, "{problems:?}");
        assert!(problems[0].contains("broken") && problems[0].contains("front matter"));
        assert!(problems[1].contains("nameless") && problems[1].contains("description"));
        assert!(problems[2].contains("is hidden by"), "{}", problems[2]);

        let index = skills.index();
        assert!(index.contains("\n- notes: Write release notes from the git log."));
        assert!(index.contains("\n- review: Review a change.\n  Source: "));
        assert!(index.contains(&format!(
            "Source: {}",
            dir.roots()[0]
                .join("review/SKILL.md")
                .canonicalize()
                .unwrap()
                .display()
        )));
        assert!(!index.contains("Workspace body"));

        let (none, problems) = Skills::discover(&[dir.0.join("missing")]);
        assert!(none.is_empty() && problems.is_empty());
        assert_eq!(none.index(), "");
    }

    #[test]
    fn reading_stays_inside_the_skill() {
        let dir = TempDir::new();
        let review = dir.skill(
            "workspace",
            "review",
            "---\ndescription: Review a change.\n---\nRead checklist.md first.\n",
        );
        fs::create_dir_all(review.join("docs")).unwrap();
        fs::write(review.join("docs/checklist.md"), "- tests\n").unwrap();
        fs::write(review.join("binary"), [0xff, 0xfe]).unwrap();
        fs::write(dir.0.join("secret"), "secret").unwrap();
        std::os::unix::fs::symlink(dir.0.join("secret"), review.join("link")).unwrap();
        std::os::unix::fs::symlink(review.join("docs"), review.join("inner")).unwrap();
        let (skills, _) = Skills::discover(&dir.roots());

        let entry = skills.read("review", "SKILL.md").unwrap();
        assert!(entry.ends_with("Read checklist.md first.\n"));
        assert_eq!(
            skills.read("review", "docs/checklist.md").unwrap(),
            "- tests\n"
        );
        assert_eq!(
            skills.read("review", "./inner/checklist.md").unwrap(),
            "- tests\n"
        );

        let refused = |skill: &str, path: &str| skills.read(skill, path).unwrap_err().0;
        assert_eq!(refused("review", "../../secret"), "outside_skill");
        assert_eq!(refused("review", "docs/../../../secret"), "outside_skill");
        assert_eq!(
            refused("review", dir.0.join("secret").to_str().unwrap()),
            "outside_skill"
        );
        assert_eq!(refused("review", "link"), "outside_skill");
        assert_eq!(refused("review", ""), "outside_skill");
        assert_eq!(refused("review", "missing.md"), "not_found");
        assert_eq!(refused("review", "docs"), "not_a_file");
        assert_eq!(refused("review", "binary"), "invalid_encoding");
        let (reason, message) = skills.read("deploy", "SKILL.md").unwrap_err();
        assert_eq!(reason, "unknown_skill");
        assert!(message.ends_with("there are: review"), "{message}");
    }

    #[tokio::test]
    async fn the_tool_reads_without_asking() {
        let dir = TempDir::new();
        dir.skill(
            "workspace",
            "review",
            "---\ndescription: Review.\n---\nBody\n",
        );
        let skills = Arc::new(SkillCatalog::new(dir.roots()));
        let mut messages = skills.updates(&[]);
        let tool = SkillReadTool::new(skills.clone());
        let ctx = ActionContext {
            session_id: None,
            task_id: None,
            run_id: "run".into(),
            agent_id: "main".into(),
            step: 1,
        };
        let call = |path: &str| PreparedAction {
            action: ActionRequest {
                id: "c1".into(),
                name: "skill_read".into(),
                arguments: json!({"skill": "review", "path": path}),
                concurrency_key: None,
            },
            risk: Risk::ReadOnly,
            file_intent: None,
            requires_confirmation: false,
            timeout: Default::default(),
        };

        assert_eq!(tool.spec().name, "skill_read");
        let plan = tool.plan(&ctx, &json!({})).unwrap();
        assert_eq!(
            (plan.risk, plan.requires_confirmation),
            (Risk::ReadOnly, false)
        );
        let read = tool.call(&ctx, &call("SKILL.md")).await;
        assert!(read.ok);
        assert_eq!(
            read.result["content"],
            "---\ndescription: Review.\n---\nBody\n"
        );
        let refused = tool.call(&ctx, &call("../x")).await;
        assert!(!refused.ok);
        assert_eq!(
            refused.error.unwrap().reason.as_deref(),
            Some("outside_skill")
        );

        fs::remove_dir_all(dir.0.join("workspace/review")).unwrap();
        messages.extend(skills.updates(&messages));
        let removed = tool.call(&ctx, &call("SKILL.md")).await;
        assert_eq!(
            removed.error.unwrap().reason.as_deref(),
            Some("unknown_skill")
        );
        dir.skill(
            "global",
            "review",
            "---\ndescription: New review.\n---\nNew body\n",
        );
        messages.extend(skills.updates(&messages));
        let added = tool.call(&ctx, &call("SKILL.md")).await;
        assert!(added.ok);
        assert!(added.result["content"]
            .as_str()
            .unwrap()
            .ends_with("New body\n"));
    }
}
