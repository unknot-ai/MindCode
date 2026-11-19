//! The user's configuration: where files live, how a model is chosen and
//! which limits apply to a kind of work. Catalog and default updates stay
//! local; nothing here talks to a provider or starts a session.

mod settings;
mod write;

pub use mindcode_auth::Credential;
pub use settings::{ContextSettings, Profile, ProviderTimeouts, RunLimits, Settings, TaskBudget};
pub use write::{save_default_model, save_provider};

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigError(pub String);

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConfigError {}

pub(crate) fn error<T>(message: impl Into<String>) -> Result<T, ConfigError> {
    Err(ConfigError(message.into()))
}

/// Configuration is read from one directory, data is written to another.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paths {
    /// `~/.mindcode`, or `MINDCODE_CONFIG_DIR`.
    pub config_dir: PathBuf,
    /// `~/.cache/mindcode`, or `MINDCODE_DATA_DIR`.
    pub data_dir: PathBuf,
}

impl Paths {
    pub fn from_env() -> Result<Self, ConfigError> {
        let dir = |variable: &str, default: &str| match std::env::var_os(variable) {
            Some(dir) if !dir.is_empty() => Ok(PathBuf::from(dir)),
            _ => match std::env::var_os("HOME") {
                Some(home) if !home.is_empty() => Ok(PathBuf::from(home).join(default)),
                _ => error(format!("neither {variable} nor HOME is set")),
            },
        };
        Ok(Self {
            config_dir: dir("MINDCODE_CONFIG_DIR", ".mindcode")?,
            data_dir: dir("MINDCODE_DATA_DIR", ".cache/mindcode")?,
        })
    }

    pub fn conversations(&self) -> PathBuf {
        self.data_dir.join("conversations")
    }

    pub fn logs(&self) -> PathBuf {
        self.data_dir.join("logs")
    }

    pub fn traces(&self) -> PathBuf {
        self.data_dir.join("traces")
    }

    /// Sockets and locks of running session owners.
    pub fn run(&self) -> PathBuf {
        self.data_dir.join("run")
    }

    pub fn mcp(&self) -> PathBuf {
        self.config_dir.join("mcp.json")
    }

    pub fn skills(&self) -> PathBuf {
        self.config_dir.join("skills")
    }
}

/// How much the agent may do without asking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Approval {
    /// Ask before anything that writes, is dangerous or leaves the workspace.
    AskUser,
    FullAccept,
    /// Never modify anything.
    ReadOnly,
}

impl Approval {
    pub const ALL: [Self; 3] = [Self::AskUser, Self::FullAccept, Self::ReadOnly];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::AskUser => "ask_user",
            Self::FullAccept => "full_accept",
            Self::ReadOnly => "read_only",
        }
    }

    pub fn parse(value: &str) -> Result<Self, ConfigError> {
        match Self::ALL.into_iter().find(|mode| mode.as_str() == value) {
            Some(mode) => Ok(mode),
            None => error(format!(
                "approval mode must be ask_user, full_accept or read_only, got {value:?}"
            )),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct ModelSpec {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub reasoning: bool,
    /// Size of the model's context window in tokens, when known.
    #[serde(default)]
    pub context_window: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct ProviderSpec {
    /// `openai-chat` or `openai-responses`.
    pub protocol: String,
    pub base_url: String,
    /// Request headers that carry the session id, for services that route by it.
    #[serde(default)]
    pub session_headers: Vec<String>,
    /// Request body field that carries the session id, such as `prompt_cache_key`.
    #[serde(default)]
    pub session_field: Option<String>,
    #[serde(default)]
    pub models: Vec<ModelSpec>,
}

impl ProviderSpec {
    fn supported(&self) -> bool {
        matches!(self.protocol.as_str(), "openai-chat" | "openai-responses")
    }
}

/// Everything needed to talk to one model.
#[derive(Clone, PartialEq, Eq)]
pub struct ModelChoice {
    pub provider: String,
    pub protocol: String,
    pub base_url: String,
    pub session_headers: Vec<String>,
    pub session_field: Option<String>,
    pub credential: Credential,
    pub model: ModelSpec,
}

impl fmt::Debug for ModelChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModelChoice")
            .field("provider", &self.provider)
            .field("protocol", &self.protocol)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ConfigFile {
    default_provider: Option<String>,
    default_model: Option<String>,
    approval_mode: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ModelsFile {
    providers: BTreeMap<String, ProviderSpec>,
}

/// A snapshot of the configuration directory.
#[derive(Clone, PartialEq)]
pub struct Config {
    pub default_provider: Option<String>,
    pub default_model: Option<String>,
    pub approval: Approval,
    pub settings: Settings,
    pub providers: BTreeMap<String, ProviderSpec>,
    credentials: BTreeMap<String, Credential>,
    directory: PathBuf,
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("default_provider", &self.default_provider)
            .field("default_model", &self.default_model)
            .field("approval", &self.approval)
            .field("settings", &self.settings)
            .field("providers", &self.providers)
            .finish_non_exhaustive()
    }
}

/// A missing file reads as `None`; any other failure names the file.
pub(crate) fn read(path: &Path) -> Result<Option<String>, ConfigError> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(cause) if cause.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(cause) => error(format!("cannot read {}: {cause}", path.display())),
    }
}

fn read_json<T: Default + for<'de> Deserialize<'de>>(path: &Path) -> Result<T, ConfigError> {
    match read(path)? {
        Some(text) => serde_json::from_str(&text)
            .map_err(|cause| ConfigError(format!("{}: {cause}", path.display()))),
        None => Ok(T::default()),
    }
}

fn read_toml<T: Default + for<'de> Deserialize<'de>>(path: &Path) -> Result<T, ConfigError> {
    match read(path)? {
        Some(text) => toml::from_str(&text)
            .map_err(|cause| ConfigError(format!("{}: {cause}", path.display()))),
        None => Ok(T::default()),
    }
}

impl Config {
    /// Reads `config.toml`, `settings.toml`, `models.json` and `auth.json`.
    /// Missing files mean defaults; unknown keys are ignored.
    pub fn load(dir: &Path) -> Result<Self, ConfigError> {
        let file: ConfigFile = read_toml(&dir.join("config.toml"))?;
        let (settings, settings_approval) = settings::load(&dir.join("settings.toml"))?;
        let models: ModelsFile = read_json(&dir.join("models.json"))?;
        let credentials =
            mindcode_auth::load_auth(dir).map_err(|cause| ConfigError(cause.to_string()))?;
        let approval = match file.approval_mode.or(settings_approval) {
            Some(mode) => Approval::parse(&mode)?,
            None => Approval::AskUser,
        };
        for (name, provider) in &models.providers {
            let mut ids: Vec<&str> = provider.models.iter().map(|m| m.id.as_str()).collect();
            ids.sort_unstable();
            if ids.windows(2).any(|pair| pair[0] == pair[1]) || ids.first() == Some(&"") {
                return error(format!(
                    "models.json: provider {name} needs distinct, non-empty model ids"
                ));
            }
        }
        Ok(Self {
            default_provider: file.default_provider.filter(|name| !name.is_empty()),
            default_model: file.default_model.filter(|id| !id.is_empty()),
            approval,
            settings,
            providers: models.providers,
            credentials,
            directory: dir.to_path_buf(),
        })
    }

    fn usable(&self, name: &str, provider: &ProviderSpec) -> bool {
        provider.supported() && !provider.models.is_empty() && self.credentials.contains_key(name)
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// Every model that could be used right now, by provider name.
    pub fn catalog(&self) -> Vec<(&str, &ModelSpec)> {
        self.providers
            .iter()
            .filter(|(name, provider)| self.usable(name, provider))
            .flat_map(|(name, provider)| provider.models.iter().map(move |m| (name.as_str(), m)))
            .collect()
    }

    /// Picks the provider and model to use.
    ///
    /// An explicit choice wins over the configured default. Without either,
    /// the first usable provider by name is taken; without a model, the
    /// provider's first one.
    pub fn resolve(
        &self,
        provider: Option<&str>,
        model: Option<&str>,
    ) -> Result<ModelChoice, ConfigError> {
        let named = provider.or(self.default_provider.as_deref());
        // The default model belongs to the default provider only.
        let model = model.or(match (provider, self.default_provider.as_deref()) {
            (_, None) => None,
            (Some(chosen), Some(default)) if chosen != default => None,
            _ => self.default_model.as_deref(),
        });
        let name = match named {
            Some(name) => name,
            None => match self.providers.iter().find(|(n, p)| self.usable(n, p)) {
                Some((name, _)) => name.as_str(),
                None => {
                    return error(
                        "no usable model: list an openai-chat or openai-responses provider in \
                         models.json and credentials in auth.json, or use /login",
                    )
                }
            },
        };
        let Some(spec) = self.providers.get(name) else {
            let known: Vec<&str> = self.providers.keys().map(String::as_str).collect();
            return error(format!(
                "unknown provider {name}; available: {}",
                known.join(", ")
            ));
        };
        if !spec.supported() {
            return error(format!(
                "provider {name} uses protocol {:?}; supported are openai-chat and \
                 openai-responses",
                spec.protocol
            ));
        }
        let token = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
        for carrier in spec.session_headers.iter().chain(&spec.session_field) {
            if carrier.is_empty() || !carrier.chars().all(token) {
                return error(format!(
                    "provider {name} sends the session id as {carrier:?}; session_headers and \
                     session_field take names made of letters, digits, - and _"
                ));
            }
        }
        let chosen = match model {
            Some(id) => spec.models.iter().find(|candidate| candidate.id == id),
            None => spec.models.first(),
        };
        let Some(chosen) = chosen else {
            let known: Vec<&str> = spec.models.iter().map(|m| m.id.as_str()).collect();
            return error(format!(
                "provider {name} has no model {}; available: {}",
                model.unwrap_or("at all"),
                known.join(", ")
            ));
        };
        let Some(credential) = self.credentials.get(name) else {
            return error(format!(
                "provider {name} has no credentials in auth.json; use /login"
            ));
        };
        if matches!(credential, Credential::ChatGpt { .. })
            && (spec.protocol != "openai-responses"
                || spec.base_url.trim_end_matches('/') != "https://chatgpt.com/backend-api/codex")
        {
            return error("ChatGPT Codex OAuth requires openai-responses at https://chatgpt.com/backend-api/codex");
        }
        if matches!(credential, Credential::ApiKey(_))
            && spec.base_url.trim_end_matches('/') == "https://chatgpt.com/backend-api/codex"
        {
            return error("The Codex endpoint requires ChatGPT OAuth; use /login to reload the API Key model catalog");
        }
        Ok(ModelChoice {
            provider: name.to_string(),
            protocol: spec.protocol.clone(),
            base_url: spec.base_url.clone(),
            session_headers: spec.session_headers.clone(),
            session_field: spec.session_field.clone(),
            credential: credential.clone(),
            model: chosen.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) struct Dir(pub(super) PathBuf);

    impl Dir {
        pub(super) fn new(files: &[(&str, &str)]) -> Self {
            static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let unique = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("mindcode-config-{}-{unique}", std::process::id()));
            fs::create_dir_all(&path).unwrap();
            for (name, content) in files {
                fs::write(path.join(name), content).unwrap();
            }
            Self(path)
        }

        pub(super) fn load(&self) -> Result<Config, ConfigError> {
            Config::load(&self.0)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    pub(super) const MODELS: &str = r#"{"providers": {
        "beta": {"protocol": "openai-chat", "base_url": "https://beta.example/v1", "models": [
            {"id": "b1", "name": "B One", "reasoning": true},
            {"id": "b2", "name": "B Two", "reasoning": false, "context_window": 200000}]},
        "alpha": {"protocol": "openai-responses", "base_url": "https://alpha.example/v1",
            "models": [{"id": "a1", "name": "A One", "reasoning": false}]},
        "claude": {"protocol": "anthropic", "base_url": "https://c.example", "models": [
            {"id": "c1", "name": "C", "reasoning": true}]},
        "nokey": {"protocol": "openai-chat", "base_url": "https://n.example/v1", "models": [
            {"id": "n1", "name": "N", "reasoning": false}]}
    }}"#;
    pub(super) const AUTH: &str = r#"{
        "alpha": {"type": "api", "key": "ka"},
        "beta": {"type": "api", "key": "kb"},
        "claude": {"type": "api", "key": "kc"},
        "nokey": {"type": "oauth", "access_token": "t"}
    }"#;

    #[test]
    fn an_empty_directory_gives_defaults_and_no_model() {
        let config = Dir::new(&[]).load().unwrap();
        assert_eq!(config.approval, Approval::AskUser);
        assert_eq!(config.settings, Settings::default());
        assert!(config.catalog().is_empty());
        assert!(config
            .resolve(None, None)
            .unwrap_err()
            .0
            .contains("no usable model"));
    }

    #[test]
    fn resolution_prefers_explicit_then_default_then_first_usable() {
        let dir = Dir::new(&[("models.json", MODELS), ("auth.json", AUTH)]);
        let config = dir.load().unwrap();
        let catalog: Vec<(&str, &str)> = config
            .catalog()
            .into_iter()
            .map(|(provider, model)| (provider, model.id.as_str()))
            .collect();
        assert_eq!(catalog, [("alpha", "a1"), ("beta", "b1"), ("beta", "b2")]);

        let first = config.resolve(None, None).unwrap();
        assert_eq!(
            (first.provider.as_str(), first.model.id.as_str()),
            ("alpha", "a1")
        );
        assert_eq!(first.protocol, "openai-responses");
        assert_eq!(first.credential, Credential::ApiKey("ka".into()));
        assert!(!format!("{first:?}").contains("ka"));

        let explicit = config.resolve(Some("beta"), Some("b2")).unwrap();
        assert_eq!(explicit.model.context_window, Some(200_000));
        assert_eq!(explicit.base_url, "https://beta.example/v1");
        assert_eq!(config.resolve(Some("beta"), None).unwrap().model.id, "b1");

        let dir = Dir::new(&[
            ("models.json", MODELS),
            ("auth.json", AUTH),
            (
                "config.toml",
                "default_provider = \"beta\"\ndefault_model = \"b2\"\n",
            ),
        ]);
        let config = dir.load().unwrap();
        assert_eq!(config.resolve(None, None).unwrap().model.id, "b2");
        assert_eq!(config.resolve(None, Some("b1")).unwrap().model.id, "b1");
        // Another provider does not inherit the default provider's model.
        assert_eq!(config.resolve(Some("alpha"), None).unwrap().model.id, "a1");
    }

    #[test]
    fn resolution_failures_say_what_is_available() {
        let dir = Dir::new(&[("models.json", MODELS), ("auth.json", AUTH)]);
        let config = dir.load().unwrap();
        let failure = |provider, model| config.resolve(provider, model).unwrap_err().0;
        assert!(failure(Some("gamma"), None).contains("available: alpha, beta, claude, nokey"));
        assert!(failure(Some("beta"), Some("zz")).contains("available: b1, b2"));
        assert!(failure(Some("claude"), None).contains("anthropic"));
        assert!(failure(Some("nokey"), None).contains("no credentials"));
    }

    #[test]
    fn oauth_references_are_bound_to_the_codex_responses_endpoint() {
        let models = r#"{"providers":{"openai":{"protocol":"openai-responses","base_url":"https://chatgpt.com/backend-api/codex","models":[{"id":"test-model"}]}}}"#;
        let auth = r#"{"openai":{"codex":{"profile_id":"test-profile"}}}"#;
        let dir = Dir::new(&[("models.json", models), ("auth.json", auth)]);
        let config = dir.load().unwrap();
        assert!(
            matches!(config.resolve(None,None).unwrap().credential, Credential::ChatGpt { profile_id, .. } if profile_id == "test-profile")
        );
        for (protocol, base_url) in [
            ("openai-chat", "https://chatgpt.com/backend-api/codex"),
            ("openai-responses", "https://api.openai.com/v1"),
            ("openai-responses", "https://example.com/v1"),
        ] {
            let mut config = config.clone();
            let provider = config.providers.get_mut("openai").unwrap();
            provider.protocol = protocol.into();
            provider.base_url = base_url.into();
            assert!(config
                .resolve(None, None)
                .unwrap_err()
                .0
                .contains("ChatGPT Codex OAuth requires"));
        }
        let dir = Dir::new(&[
            ("models.json", models),
            ("auth.json", r#"{"openai":{"key":"new-api-key"}}"#),
        ]);
        assert!(dir
            .load()
            .unwrap()
            .resolve(None, None)
            .unwrap_err()
            .0
            .contains("Codex endpoint requires ChatGPT OAuth"));
    }

    #[test]
    fn session_id_carriers_are_optional_and_must_be_plain_names() {
        let models = |carriers: &str| {
            format!(
                r#"{{"providers": {{
                    "plain": {{"protocol": "openai-chat", "base_url": "u", "models": [{{"id": "m"}}]}},
                    "routed": {{"protocol": "openai-chat", "base_url": "u", {carriers},
                        "models": [{{"id": "m"}}]}}
                }}}}"#
            )
        };
        let auth = r#"{"plain": {"key": "k"}, "routed": {"key": "k"}}"#;
        let carriers = r#""session_headers": ["x-session-id", "session-id"],
            "session_field": "prompt_cache_key""#;
        let dir = Dir::new(&[("models.json", &models(carriers)), ("auth.json", auth)]);
        let config = dir.load().unwrap();
        let plain = config.resolve(Some("plain"), None).unwrap();
        assert!(plain.session_headers.is_empty());
        assert_eq!(plain.session_field, None);
        let routed = config.resolve(Some("routed"), None).unwrap();
        assert_eq!(routed.session_headers, ["x-session-id", "session-id"]);
        assert_eq!(routed.session_field.as_deref(), Some("prompt_cache_key"));

        for broken in [
            r#""session_headers": ["x-session-id", ""]"#,
            r#""session_headers": ["x session"]"#,
            r#""session_field": "cache.key""#,
        ] {
            let dir = Dir::new(&[("models.json", &models(broken)), ("auth.json", auth)]);
            let config = dir.load().unwrap();
            let failure = config.resolve(Some("routed"), None).unwrap_err().0;
            assert!(failure.contains("session_headers"), "{failure}");
            assert!(config.resolve(Some("plain"), None).is_ok());
        }
    }

    #[test]
    fn approval_comes_from_config_then_settings() {
        let settings = "[approval]\nmode = \"full_accept\"\n";
        let dir = Dir::new(&[("settings.toml", settings)]);
        assert_eq!(dir.load().unwrap().approval, Approval::FullAccept);
        let dir = Dir::new(&[
            ("settings.toml", settings),
            (
                "config.toml",
                "approval_mode = \"read_only\"\nrotor_url = \"ignored\"\n",
            ),
        ]);
        assert_eq!(dir.load().unwrap().approval, Approval::ReadOnly);
        let dir = Dir::new(&[("config.toml", "approval_mode = \"sometimes\"\n")]);
        assert!(dir.load().unwrap_err().0.contains("approval mode"));
    }

    #[test]
    fn broken_files_are_reported_by_name() {
        let dir = Dir::new(&[("models.json", "{")]);
        assert!(dir.load().unwrap_err().0.contains("models.json"));
        let dir = Dir::new(&[("config.toml", "default_model = ")]);
        assert!(dir.load().unwrap_err().0.contains("config.toml"));
        let duplicate = r#"{"providers": {"p": {"protocol": "openai-chat", "base_url": "u",
            "models": [{"id": "m"}, {"id": "m"}]}}}"#;
        let dir = Dir::new(&[("models.json", duplicate)]);
        assert!(dir.load().unwrap_err().0.contains("distinct"));
    }

    #[test]
    fn paths_follow_the_environment() {
        // The only test that touches these variables.
        std::env::set_var("MINDCODE_CONFIG_DIR", "/tmp/mc-config");
        std::env::set_var("MINDCODE_DATA_DIR", "/tmp/mc-data");
        let paths = Paths::from_env().unwrap();
        std::env::remove_var("MINDCODE_CONFIG_DIR");
        std::env::remove_var("MINDCODE_DATA_DIR");
        assert_eq!(paths.mcp(), PathBuf::from("/tmp/mc-config/mcp.json"));
        assert_eq!(paths.skills(), PathBuf::from("/tmp/mc-config/skills"));
        assert_eq!(
            paths.conversations(),
            PathBuf::from("/tmp/mc-data/conversations")
        );
        assert_eq!(paths.logs(), PathBuf::from("/tmp/mc-data/logs"));
        assert_eq!(paths.traces(), PathBuf::from("/tmp/mc-data/traces"));
        assert_eq!(paths.run(), PathBuf::from("/tmp/mc-data/run"));
    }
}
