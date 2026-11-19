use crate::{now, random_value, store, AuthError, AuthManager, Credential, CLIENT_ID};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use reqwest::Url;
use ring::digest::{digest, SHA256};
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);
const SCOPE: &str = "openid profile email offline_access";
const AUTH_CLAIM: &str = "https://api.openai.com/auth";

pub struct PendingLogin {
    manager: AuthManager,
    listener: TcpListener,
    url: String,
    redirect_uri: String,
    state: String,
    verifier: String,
    generation: u64,
}

#[derive(Deserialize)]
pub(crate) struct TokenResponse {
    access_token: Option<String>,
    refresh_token: Option<String>,
    id_token: Option<String>,
    token_type: Option<String>,
    expires_in: Option<u64>,
}

fn token_field(value: Option<&str>) -> Result<Option<&str>, AuthError> {
    match value {
        Some(value) if value.is_empty() || value.bytes().any(|byte| byte.is_ascii_control()) => {
            Err(AuthError::local("OpenAI returned an invalid token field"))
        }
        value => Ok(value),
    }
}

// As in the Codex login client, claims are decoded only from tokens returned by
// the fixed HTTPS token endpoint. This parses identity metadata; it does not
// verify JWT signatures or accept browser-supplied tokens.
fn token_claims(token: &str) -> Result<Value, AuthError> {
    let invalid = || AuthError::local("OpenAI returned an invalid token payload");
    let parts: Vec<_> = token.split('.').collect();
    if parts.len() != 3 || parts.iter().any(|part| part.is_empty()) {
        return Err(invalid());
    }
    let bytes = URL_SAFE_NO_PAD.decode(parts[1]).map_err(|_| invalid())?;
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    if !value.is_object() {
        return Err(invalid());
    }
    Ok(value)
}

fn identifier(value: &Value) -> Option<&str> {
    value.as_str().filter(|value| {
        !value.is_empty() && value.len() <= 1024 && !value.chars().any(char::is_control)
    })
}

fn account_id(claims: &Value) -> Option<&str> {
    identifier(&claims[AUTH_CLAIM]["chatgpt_account_id"])
}

impl TokenResponse {
    fn check(&self) -> Result<(), AuthError> {
        token_field(self.access_token.as_deref())?;
        token_field(self.refresh_token.as_deref())?;
        token_field(self.id_token.as_deref())?;
        if self
            .token_type
            .as_ref()
            .is_some_and(|kind| !kind.eq_ignore_ascii_case("bearer"))
        {
            return Err(AuthError::local(
                "OpenAI returned an unsupported token type",
            ));
        }
        Ok(())
    }

    fn expiry(&self, claims: &Value) -> Result<u64, AuthError> {
        let expiry = claims["exp"]
            .as_u64()
            .or_else(|| {
                self.expires_in
                    .filter(|seconds| *seconds > 0)
                    .and_then(|seconds| now().checked_add(seconds))
            })
            .ok_or_else(|| AuthError::local("OpenAI did not return an access token expiry"))?;
        if expiry <= now() {
            return Err(AuthError::local("OpenAI returned an expired access token"));
        }
        Ok(expiry)
    }

    pub fn initial(self) -> Result<store::Profile, AuthError> {
        self.check()?;
        let id_token = self
            .id_token
            .as_deref()
            .ok_or_else(|| AuthError::local("OpenAI did not return an ID token"))?;
        let access_token = self
            .access_token
            .as_deref()
            .ok_or_else(|| AuthError::local("OpenAI did not return an access token"))?;
        if self.refresh_token.is_none() {
            return Err(AuthError::local("OpenAI did not return a refresh token"));
        }
        let identity = token_claims(id_token)?;
        let access = token_claims(access_token)?;
        let subject = identifier(&identity["sub"])
            .ok_or_else(|| AuthError::local("OpenAI did not return an account subject"))?;
        let account = account_id(&access)
            .or_else(|| account_id(&identity))
            .ok_or_else(|| AuthError::local("OpenAI did not return a ChatGPT account ID"))?;
        if account_id(&identity).is_some_and(|id| id != account) {
            return Err(AuthError::local(
                "OpenAI returned inconsistent ChatGPT accounts",
            ));
        }
        let expires_at = self.expiry(&access)?;
        let email = identifier(&identity["email"])
            .or_else(|| identifier(&identity["https://api.openai.com/profile"]["email"]))
            .map(str::to_string);
        Ok(store::Profile {
            subject: subject.to_string(),
            account_id: account.to_string(),
            access_subject: identifier(&access["sub"]).map(str::to_string),
            email,
            id_token: self.id_token,
            access_token: self.access_token,
            refresh_token: self.refresh_token,
            expires_at,
        })
    }

    pub fn refresh(self, mut profile: store::Profile) -> Result<store::Profile, AuthError> {
        self.check()?;
        let refreshed_identity = self.id_token.as_deref().map(token_claims).transpose()?;
        if let Some(identity) = &refreshed_identity {
            if identifier(&identity["sub"]) != Some(profile.subject.as_str())
                || account_id(identity).is_some_and(|id| id != profile.account_id)
            {
                return Err(AuthError::local(
                    "OpenAI returned a different account during refresh",
                ));
            }
        }
        if let Some(access_token) = self.access_token.as_deref() {
            let access = token_claims(access_token)?;
            let account =
                account_id(&access).or_else(|| refreshed_identity.as_ref().and_then(account_id));
            if account != Some(profile.account_id.as_str())
                || profile
                    .access_subject
                    .as_deref()
                    .is_some_and(|subject| identifier(&access["sub"]) != Some(subject))
            {
                return Err(AuthError::local(
                    "OpenAI returned a different account during refresh",
                ));
            }
            profile.expires_at = self.expiry(&access)?;
            profile.access_subject = identifier(&access["sub"]).map(str::to_string);
            profile.access_token = self.access_token;
        }
        if self.refresh_token.is_some() {
            profile.refresh_token = self.refresh_token;
        }
        if self.id_token.is_some() {
            profile.id_token = self.id_token;
        }
        Ok(profile)
    }
}

impl PendingLogin {
    pub(crate) async fn new(manager: AuthManager, generation: u64) -> Result<Self, AuthError> {
        #[cfg(test)]
        let listener = TcpListener::bind(("127.0.0.1", 0)).await;
        #[cfg(not(test))]
        let listener = match TcpListener::bind(("127.0.0.1", 1455)).await {
            Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
                TcpListener::bind(("127.0.0.1", 1457)).await
            }
            result => result,
        };
        let listener = listener.map_err(|_| AuthError::local(
            "Cannot listen for browser login on ports 1455 or 1457; close another pending login and retry",
        ))?;
        let port = listener
            .local_addr()
            .map_err(|_| AuthError::local("Cannot read the login callback address"))?
            .port();
        let redirect_uri = format!("http://127.0.0.1:{port}/auth/callback");
        let state = random_value()?;
        let verifier = random_value()?;
        let challenge = URL_SAFE_NO_PAD.encode(digest(&SHA256, verifier.as_bytes()));
        let mut url = Url::parse(&manager.endpoints.authorize)
            .map_err(|_| AuthError::local("Invalid authorization endpoint"))?;
        url.query_pairs_mut().extend_pairs([
            ("client_id", CLIENT_ID),
            ("response_type", "code"),
            ("redirect_uri", redirect_uri.as_str()),
            ("scope", SCOPE),
            ("state", state.as_str()),
            ("code_challenge_method", "S256"),
            ("code_challenge", challenge.as_str()),
            ("id_token_add_organizations", "true"),
            ("codex_cli_simplified_flow", "true"),
            ("originator", "mindcode"),
        ]);
        Ok(Self {
            manager,
            listener,
            url: url.to_string(),
            redirect_uri,
            state,
            verifier,
            generation,
        })
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub async fn finish(self) -> Result<Credential, AuthError> {
        tokio::time::timeout(LOGIN_TIMEOUT, self.receive())
            .await
            .map_err(|_| AuthError::local("Browser sign-in timed out; start /login again"))?
    }

    async fn receive(self) -> Result<Credential, AuthError> {
        loop {
            let (mut stream, address) = self
                .listener
                .accept()
                .await
                .map_err(|_| AuthError::local("The login callback listener stopped"))?;
            if !address.ip().is_loopback() {
                continue;
            }
            let callback = match tokio::time::timeout(
                Duration::from_secs(5),
                read_callback(&mut stream, &self.redirect_uri),
            )
            .await
            {
                Ok(Ok(callback)) => callback,
                _ => {
                    let _ = respond(&mut stream, false).await;
                    continue;
                }
            };
            let query: std::collections::BTreeMap<_, _> =
                callback.query_pairs().into_owned().collect();
            if query.get("state") != Some(&self.state) {
                let _ = respond(&mut stream, false).await;
                continue;
            }
            if query.contains_key("error") {
                let _ = respond(&mut stream, false).await;
                return Err(AuthError::local(
                    "ChatGPT authorization was declined or could not be completed",
                ));
            }
            let result = self.complete(&query).await;
            let _ = respond(&mut stream, result.is_ok()).await;
            return result;
        }
    }

    async fn complete(
        &self,
        query: &std::collections::BTreeMap<String, String>,
    ) -> Result<Credential, AuthError> {
        let code = query
            .get("code")
            .filter(|code| !code.is_empty() && code.len() <= 8192)
            .ok_or_else(|| AuthError::local("The authorization callback has no valid code"))?;
        let profile = self
            .manager
            .token(
                &[
                    ("grant_type", "authorization_code"),
                    ("client_id", CLIENT_ID),
                    ("code", code),
                    ("code_verifier", &self.verifier),
                    ("redirect_uri", &self.redirect_uri),
                ],
                false,
            )
            .await?
            .initial()?;
        let profile_id = random_value()?;
        let _lock = store::lock(&self.manager.directory).await?;
        let mut state = store::read_state(&self.manager.directory)?;
        if state.login_generation != self.generation {
            return Err(AuthError::local(
                "A newer login replaced this attempt; its credentials were kept",
            ));
        }
        state.profiles.insert(profile_id.clone(), profile);
        store::write_state(&self.manager.directory, &state)?;
        store::activate(
            &self.manager.directory,
            "openai",
            json!({"codex":{"profile_id":profile_id}}),
        )?;
        Ok(Credential::ChatGpt {
            directory: self
                .manager
                .directory
                .canonicalize()
                .map_err(|_| AuthError::local("Cannot resolve the credential directory"))?,
            profile_id,
        })
    }
}

async fn read_callback(stream: &mut TcpStream, redirect_uri: &str) -> Result<Url, AuthError> {
    let mut bytes = Vec::new();
    let mut chunk = [0_u8; 1024];
    loop {
        let read = stream
            .read(&mut chunk)
            .await
            .map_err(|_| AuthError::local("Invalid login callback"))?;
        if read == 0 {
            return Err(AuthError::local("Empty login callback"));
        }
        bytes.extend_from_slice(&chunk[..read]);
        if bytes.len() > 16 * 1024 {
            return Err(AuthError::local("Login callback is too large"));
        }
        if bytes.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
    }
    let request =
        std::str::from_utf8(&bytes).map_err(|_| AuthError::local("Invalid login callback"))?;
    let mut parts = request
        .lines()
        .next()
        .unwrap_or_default()
        .split_whitespace();
    if parts.next() != Some("GET") {
        return Err(AuthError::local("Invalid login callback method"));
    }
    let target = parts
        .next()
        .filter(|target| target.starts_with('/'))
        .ok_or_else(|| AuthError::local("Invalid callback path"))?;
    let expected =
        Url::parse(redirect_uri).map_err(|_| AuthError::local("Invalid callback address"))?;
    let callback = expected
        .join(target)
        .map_err(|_| AuthError::local("Invalid callback address"))?;
    if callback.origin() != expected.origin() || callback.path() != "/auth/callback" {
        return Err(AuthError::local("Unknown login callback path"));
    }
    Ok(callback)
}

fn callback_page(success: bool) -> String {
    let (heading, message) = if success {
        (
            "You're connected.",
            "You can close this window and return to MindCode to choose a model.",
        )
    } else {
        (
            "Sign-in wasn't completed.",
            "Return to MindCode for details and try /login again.",
        )
    };
    let svg = |bytes: &[u8]| {
        format!(
            "data:image/svg+xml;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(bytes)
        )
    };
    include_str!("../assets/login-result.html")
        .replace("{{heading}}", heading)
        .replace("{{message}}", message)
        .replace(
            "{{icon}}",
            &svg(include_bytes!("../../../assets/brand/mindcode-icon.svg")),
        )
        .replace(
            "{{wordmark_dark}}",
            &svg(include_bytes!(
                "../../../assets/brand/mindcode-wordmark-dark.svg"
            )),
        )
        .replace(
            "{{wordmark_light}}",
            &svg(include_bytes!(
                "../../../assets/brand/mindcode-wordmark-light.svg"
            )),
        )
}

async fn respond(stream: &mut TcpStream, success: bool) -> std::io::Result<()> {
    let status = if success { "200 OK" } else { "400 Bad Request" };
    let body = callback_page(success);
    let response = format!("HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\nContent-Security-Policy: default-src 'none'; img-src data:; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len());
    tokio::time::timeout(
        Duration::from_secs(5),
        stream.write_all(response.as_bytes()),
    )
    .await
    .map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::TimedOut, "callback response timed out")
    })??;
    stream.shutdown().await
}
