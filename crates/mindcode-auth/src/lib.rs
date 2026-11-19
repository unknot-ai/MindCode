//! Local provider credentials and ChatGPT subscription sign-in.

mod oauth;
mod store;

pub use oauth::PendingLogin;
pub use store::load_auth;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use reqwest::Client;
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fmt;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub(crate) const ISSUER: &str = "https://auth.openai.com";
pub(crate) const RESOURCE: &str = "https://api.openai.com/v1";
pub(crate) const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub const CLIENT_USER_AGENT: &str = concat!("MindCode/", env!("CARGO_PKG_VERSION"));
// The Codex catalog gates schema fields by client compatibility version.
const CODEX_CATALOG_VERSION: &str = "0.166.0";

#[derive(Clone, PartialEq, Eq)]
pub enum Credential {
    ApiKey(String),
    ChatGpt {
        directory: PathBuf,
        profile_id: String,
    },
}

impl Credential {
    /// A stable, non-secret tag for checking whether the selected account changed.
    pub fn identity(&self) -> String {
        match self {
            Self::ApiKey(key) => {
                let digest = ring::digest::digest(&ring::digest::SHA256, key.as_bytes());
                format!("api-key:{}", URL_SAFE_NO_PAD.encode(digest))
            }
            Self::ChatGpt { profile_id, .. } => format!("chatgpt-codex:{profile_id}"),
        }
    }
}

impl fmt::Debug for Credential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ApiKey(_) => f.write_str("ApiKey([redacted])"),
            Self::ChatGpt { profile_id, .. } => f
                .debug_struct("ChatGpt")
                .field("profile_id", profile_id)
                .finish_non_exhaustive(),
        }
    }
}

/// One credential snapshot for the bearer token and workspace header.
#[derive(Clone)]
pub struct ResolvedAuthorization {
    pub access_token: String,
    pub account_id: Option<String>,
}
impl fmt::Debug for ResolvedAuthorization {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedAuthorization")
            .field("access_token", &"[redacted]")
            .field("account_id", &self.account_id)
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthError {
    pub message: String,
    pub retryable: bool,
    pub reauth_required: bool,
}

impl AuthError {
    pub(crate) fn local(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: false,
            reauth_required: false,
        }
    }
    pub(crate) fn temporary(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: true,
            reauth_required: false,
        }
    }
    pub(crate) fn reauth(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: false,
            reauth_required: true,
        }
    }
}
impl fmt::Display for AuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for AuthError {}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Model {
    pub id: String,
    pub name: String,
    pub context_window: Option<u64>,
    pub reasoning: bool,
}

#[derive(Clone)]
pub struct AuthManager {
    directory: PathBuf,
    client: Client,
    endpoints: Endpoints,
}

/// Holds the same cross-process lock used by login and token refresh.
#[must_use = "keep the guard alive until the credential-dependent write finishes"]
pub struct CredentialGuard {
    _lock: std::fs::File,
}

#[derive(Clone)]
struct Endpoints {
    authorize: String,
    token: String,
    api_models: String,
    codex_models: String,
}
impl Default for Endpoints {
    fn default() -> Self {
        Self {
            authorize: format!("{ISSUER}/oauth/authorize"),
            token: format!("{ISSUER}/oauth/token"),
            api_models: format!("{RESOURCE}/models"),
            codex_models: "https://chatgpt.com/backend-api/codex/models".to_string(),
        }
    }
}

pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub(crate) fn random_value() -> Result<String, AuthError> {
    let mut bytes = [0_u8; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| AuthError::local("Cannot generate secure login randomness"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

impl AuthManager {
    pub fn new(directory: PathBuf) -> Result<Self, AuthError> {
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(20))
            .user_agent(CLIENT_USER_AGENT)
            .build()
            .map_err(|_| AuthError::local("Cannot initialize the authentication HTTP client"))?;
        Ok(Self {
            directory,
            client,
            endpoints: Endpoints::default(),
        })
    }

    /// Locks local credential-dependent changes. Do not resolve tokens or fetch
    /// models while holding this guard: those operations may need the same lock.
    pub async fn lock_credentials(&self) -> Result<CredentialGuard, AuthError> {
        Ok(CredentialGuard {
            _lock: store::lock(&self.directory).await?,
        })
    }

    pub async fn save_api_key(&self, provider: &str, key: &str) -> Result<Credential, AuthError> {
        if provider != "openai" {
            return Err(AuthError::local("This login provider is not supported"));
        }
        let key = key.trim();
        if key.is_empty() || key.len() > 8192 || key.bytes().any(|byte| byte.is_ascii_control()) {
            return Err(AuthError::local(
                "Enter a non-empty API key without control characters",
            ));
        }
        let _lock = store::lock(&self.directory).await?;
        let mut state = store::read_state(&self.directory)?;
        state.login_generation = state.login_generation.saturating_add(1);
        store::write_state(&self.directory, &state)?;
        store::activate(&self.directory, provider, json!({"key": key}))?;
        Ok(Credential::ApiKey(key.to_string()))
    }

    /// Starts a standard Codex browser login. A completed login creates a new
    /// profile so sessions using a previous account remain bound to it.
    pub async fn begin_oauth(&self) -> Result<PendingLogin, AuthError> {
        let _lock = store::lock(&self.directory).await?;
        let mut state = store::read_state(&self.directory)?;
        state.login_generation = state.login_generation.saturating_add(1);
        store::write_state(&self.directory, &state)?;
        PendingLogin::new(self.clone(), state.login_generation).await
    }

    async fn resolve(&self, profile_id: &str) -> Result<ResolvedAuthorization, AuthError> {
        let state = store::read_state(&self.directory)?;
        let profile = state.profiles.get(profile_id).ok_or_else(|| {
            AuthError::reauth("The ChatGPT profile is unavailable; sign in again")
        })?;
        if let Some(token) = profile.usable_token(now()) {
            return Ok(authorization(profile, token));
        }
        let lock = store::lock(&self.directory).await?;
        let mut state = store::read_state(&self.directory)?;
        let profile = state.profiles.get(profile_id).ok_or_else(|| {
            AuthError::reauth("The ChatGPT profile is unavailable; sign in again")
        })?;
        if let Some(token) = profile.usable_token(now()) {
            return Ok(authorization(profile, token));
        }
        if profile.refresh_token.as_deref().is_none_or(str::is_empty) {
            return Err(AuthError::reauth(
                "ChatGPT authorization has expired; sign in again",
            ));
        }
        let manager = self.clone();
        let profile_id = profile_id.to_string();
        // Once rotation starts, complete the bounded request and persist its
        // result even when the originating model request is cancelled.
        tokio::spawn(async move {
            let _lock = lock;
            let profile = state
                .profiles
                .get(&profile_id)
                .expect("profile rechecked")
                .clone();
            let result = manager
                .token(
                    &[
                        ("grant_type", "refresh_token"),
                        ("client_id", CLIENT_ID),
                        (
                            "refresh_token",
                            profile.refresh_token.as_deref().unwrap_or_default(),
                        ),
                    ],
                    true,
                )
                .await;
            match result {
                Ok(tokens) => {
                    let replacement = tokens.refresh(profile)?;
                    state.profiles.insert(profile_id.clone(), replacement);
                    store::write_state(&manager.directory, &state)?;
                    let replacement = &state.profiles[&profile_id];
                    let access = replacement
                        .access_token
                        .as_deref()
                        .filter(|_| replacement.expires_at > now())
                        .ok_or_else(|| {
                            AuthError::temporary("OpenAI did not return a usable access token")
                        })?;
                    Ok(authorization(replacement, access))
                }
                Err(error) => {
                    if error.reauth_required {
                        state
                            .profiles
                            .get_mut(&profile_id)
                            .expect("profile rechecked")
                            .clear_tokens();
                        store::write_state(&manager.directory, &state)?;
                    }
                    Err(error)
                }
            }
        })
        .await
        .map_err(|_| AuthError::temporary("Credential refresh did not finish"))?
    }

    async fn token(
        &self,
        form: &[(&str, &str)],
        refreshing: bool,
    ) -> Result<oauth::TokenResponse, AuthError> {
        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(form.iter().copied())
            .finish();
        let response = self
            .client
            .post(&self.endpoints.token)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(body)
            .send()
            .await
            .map_err(|_| AuthError::temporary("Could not reach OpenAI authorization; try again"))?;
        let status = response.status();
        let value = match response_json(response).await {
            Ok(value) => value,
            Err(_) if !status.is_success() => {
                return Err(http_error(status.as_u16(), &Value::Null, refreshing))
            }
            Err(error) => return Err(error),
        };
        if !status.is_success() {
            return Err(http_error(status.as_u16(), &value, refreshing));
        }
        serde_json::from_value(value)
            .map_err(|_| AuthError::local("OpenAI returned an invalid token response"))
    }

    async fn fetch_models(&self, credential: &Credential) -> Result<Vec<Model>, AuthError> {
        let subscription = matches!(credential, Credential::ChatGpt { .. });
        let authorization = match credential {
            Credential::ApiKey(key) => ResolvedAuthorization {
                access_token: key.clone(),
                account_id: None,
            },
            Credential::ChatGpt { profile_id, .. } => self.resolve(profile_id).await?,
        };
        let mut endpoint = url::Url::parse(if subscription {
            &self.endpoints.codex_models
        } else {
            &self.endpoints.api_models
        })
        .map_err(|_| AuthError::local("Invalid model catalog endpoint"))?;
        if subscription {
            endpoint
                .query_pairs_mut()
                .append_pair("client_version", CODEX_CATALOG_VERSION);
        }
        let mut request = self
            .client
            .get(endpoint)
            .bearer_auth(&authorization.access_token);
        if let Some(account_id) = authorization.account_id {
            request = request
                .header("ChatGPT-Account-ID", account_id)
                .header("originator", "mindcode");
        }
        let response = request
            .send()
            .await
            .map_err(|_| AuthError::temporary("Could not load the OpenAI model list; try again"))?;
        let status = response.status();
        let value = match response_json(response).await {
            Ok(value) => value,
            Err(_) if !status.is_success() => {
                return Err(http_error(status.as_u16(), &Value::Null, false))
            }
            Err(error) => return Err(error),
        };
        if !status.is_success() {
            return Err(http_error(status.as_u16(), &value, false));
        }
        parse_models(&value, subscription)
    }
}

fn authorization(profile: &store::Profile, token: &str) -> ResolvedAuthorization {
    ResolvedAuthorization {
        access_token: token.to_string(),
        account_id: Some(profile.account_id.clone()),
    }
}

pub async fn resolve_authorization(
    credential: &Credential,
) -> Result<ResolvedAuthorization, AuthError> {
    match credential {
        Credential::ApiKey(key) => Ok(ResolvedAuthorization {
            access_token: key.clone(),
            account_id: None,
        }),
        Credential::ChatGpt {
            directory,
            profile_id,
        } => {
            AuthManager::new(directory.clone())?
                .resolve(profile_id)
                .await
        }
    }
}

pub async fn resolve_token(credential: &Credential) -> Result<String, AuthError> {
    Ok(resolve_authorization(credential).await?.access_token)
}

pub async fn models(credential: &Credential) -> Result<Vec<Model>, AuthError> {
    let directory = match credential {
        Credential::ApiKey(_) => PathBuf::new(),
        Credential::ChatGpt { directory, .. } => directory.clone(),
    };
    AuthManager::new(directory)?.fetch_models(credential).await
}

async fn response_json(mut response: reqwest::Response) -> Result<Value, AuthError> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| AuthError::temporary("OpenAI's response was interrupted"))?
    {
        if bytes.len().saturating_add(chunk.len()) > 2 * 1024 * 1024 {
            return Err(AuthError::local(
                "OpenAI's authorization response is too large",
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| AuthError::local("OpenAI returned an invalid JSON response"))
}

fn http_error(status: u16, value: &Value, refreshing: bool) -> AuthError {
    let code = value
        .get("error")
        .and_then(|error| {
            error
                .as_str()
                .or_else(|| error.get("code").and_then(Value::as_str))
        })
        .filter(|code| {
            matches!(
                *code,
                "invalid_request"
                    | "invalid_client"
                    | "invalid_grant"
                    | "invalid_scope"
                    | "unauthorized_client"
                    | "unsupported_grant_type"
                    | "access_denied"
                    | "server_error"
                    | "temporarily_unavailable"
                    | "invalid_refresh_token"
                    | "token_expired"
                    | "refresh_token_expired"
                    | "refresh_token_invalidated"
                    | "refresh_token_reused"
                    | "invalid_api_key"
                    | "insufficient_quota"
                    | "rate_limit_exceeded"
            )
        });
    if refreshing
        && (status == 401
            || matches!(
                code,
                Some(
                    "invalid_grant"
                        | "invalid_refresh_token"
                        | "token_expired"
                        | "refresh_token_expired"
                        | "refresh_token_invalidated"
                        | "refresh_token_reused"
                )
            ))
    {
        return AuthError::reauth(
            "ChatGPT authorization has expired or was revoked; sign in again",
        );
    }
    let description = match code {
        Some("invalid_client") => "OpenAI rejected this application's OAuth client",
        _ if status == 401 => "OpenAI rejected the credential; sign in again",
        _ if status == 403 => "OpenAI denied access to this account or operation",
        _ => "OpenAI could not complete the authentication request",
    };
    let message = match code {
        Some(code) => format!("{description} (HTTP {status}, {code})"),
        None => format!("{description} (HTTP {status})"),
    };
    AuthError {
        message,
        retryable: status == 429 || status >= 500,
        reauth_required: status == 401,
    }
}

fn parse_models(value: &Value, subscription: bool) -> Result<Vec<Model>, AuthError> {
    let entries = value
        .get(if subscription { "models" } else { "data" })
        .and_then(Value::as_array)
        .ok_or_else(|| AuthError::local("OpenAI returned an invalid model list"))?;
    let mut seen = BTreeSet::new();
    let mut models = Vec::new();
    for entry in entries {
        if subscription && entry["visibility"].as_str() != Some("list") {
            continue;
        }
        let Some(id) = entry[if subscription { "slug" } else { "id" }]
            .as_str()
            .filter(|id| !id.is_empty() && !id.chars().any(char::is_control))
        else {
            continue;
        };
        if !subscription && non_conversational_model(id) {
            continue;
        }
        if !seen.insert(id.to_string()) {
            continue;
        }
        models.push(Model {
            id: id.to_string(),
            name: entry["display_name"]
                .as_str()
                .filter(|name| !name.is_empty() && !name.chars().any(char::is_control))
                .unwrap_or(id)
                .to_string(),
            context_window: entry["context_window"]
                .as_u64()
                .filter(|window| *window > 0)
                .or_else(|| {
                    entry["max_context_window"]
                        .as_u64()
                        .filter(|window| *window > 0)
                }),
            reasoning: entry["supported_reasoning_levels"]
                .as_array()
                .is_some_and(|levels| !levels.is_empty()),
        });
    }
    if models.is_empty() {
        return Err(AuthError::local(
            "No models are available for this authorization",
        ));
    }
    Ok(models)
}

// The API-key catalog has no endpoint-capability metadata. Exclude known
// non-conversational families without freezing a list of allowed text models.
// A catalog entry is still not a guarantee of Responses/tool support.
fn non_conversational_model(id: &str) -> bool {
    let id = id
        .strip_prefix("ft:")
        .unwrap_or(id)
        .split(':')
        .next()
        .unwrap_or(id);
    [
        "text-embedding-",
        "omni-moderation-",
        "text-moderation-",
        "whisper-",
        "tts-",
        "dall-e-",
        "gpt-image-",
        "gpt-live-",
        "sora-",
    ]
    .iter()
    .any(|prefix| id.starts_with(prefix))
        || ["-realtime", "-audio", "-transcribe", "-tts"]
            .iter()
            .any(|part| id.contains(part))
}

#[cfg(test)]
mod tests;
