use super::*;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

struct Directory(PathBuf);
impl Directory {
    fn new() -> Self {
        let directory =
            Self(std::env::temp_dir().join(format!("mindcode-auth-{}", random_value().unwrap())));
        fs::create_dir(&directory.0).unwrap();
        directory
    }
    fn manager(&self) -> AuthManager {
        AuthManager::new(self.0.clone()).unwrap()
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Request {
    path: String,
    authorization: Option<String>,
    account_id: Option<String>,
    body: String,
}
struct Response {
    status: u16,
    body: Value,
    delay: Duration,
}
impl Response {
    fn json(body: Value) -> Self {
        Self {
            status: 200,
            body,
            delay: Duration::ZERO,
        }
    }
}
struct Server {
    base: String,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl Server {
    async fn new(handler: impl Fn(Request) -> Response + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let handler = Arc::new(handler);
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let handler = handler.clone();
                tokio::spawn(async move {
                    let mut bytes = Vec::new();
                    let mut chunk = [0_u8; 4096];
                    let (header_end, length) = loop {
                        let count = stream.read(&mut chunk).await.unwrap();
                        if count == 0 {
                            return;
                        }
                        bytes.extend_from_slice(&chunk[..count]);
                        if let Some(end) = bytes.windows(4).position(|window| window == b"\r\n\r\n")
                        {
                            let headers = String::from_utf8_lossy(&bytes[..end]);
                            let length = headers
                                .lines()
                                .find_map(|line| {
                                    let (name, value) = line.split_once(':')?;
                                    name.eq_ignore_ascii_case("content-length")
                                        .then(|| value.trim().parse::<usize>().unwrap())
                                })
                                .unwrap_or(0);
                            break (end + 4, length);
                        }
                    };
                    while bytes.len() < header_end + length {
                        let count = stream.read(&mut chunk).await.unwrap();
                        if count == 0 {
                            return;
                        }
                        bytes.extend_from_slice(&chunk[..count]);
                    }
                    let headers = String::from_utf8_lossy(&bytes[..header_end]);
                    let request = Request {
                        path: headers
                            .lines()
                            .next()
                            .unwrap()
                            .split_whitespace()
                            .nth(1)
                            .unwrap()
                            .to_string(),
                        authorization: headers.lines().find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("authorization")
                                .then(|| value.trim().to_string())
                        }),
                        account_id: headers.lines().find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("chatgpt-account-id")
                                .then(|| value.trim().to_string())
                        }),
                        body: String::from_utf8(bytes[header_end..header_end + length].to_vec())
                            .unwrap(),
                    };
                    let response = handler(request);
                    tokio::time::sleep(response.delay).await;
                    let body = response.body.to_string();
                    let response = format!("HTTP/1.1 {} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", response.status, body.len(), body);
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });
        Self { base, task }
    }
    fn configure(&self, manager: &mut AuthManager) {
        manager.endpoints.token = format!("{}/token", self.base);
        manager.endpoints.api_models = format!("{}/api-models", self.base);
        manager.endpoints.codex_models = format!("{}/codex-models", self.base);
    }
}

// Synthetic token endpoint payloads. Their signatures grant no access and are
// intentionally unused: the client parses metadata from its HTTPS exchange.
fn jwt(claims: Value) -> String {
    format!("e30.{}.fixture", URL_SAFE_NO_PAD.encode(claims.to_string()))
}
fn identity(subject: &str, account: &str) -> Value {
    json!({"sub":subject,"email":"fixture@example.test","https://api.openai.com/auth":{"chatgpt_account_id":account}})
}
fn access(subject: &str, account: &str, expiry: u64) -> String {
    let mut value = identity(subject, account);
    value["exp"] = json!(expiry);
    jwt(value)
}
fn token_response(subject: &str, account: &str) -> Value {
    json!({"access_token":access(subject,account,now()+3600),"refresh_token":"new-refresh","id_token":jwt(identity(subject,account))})
}
fn query(url: &str) -> BTreeMap<String, String> {
    reqwest::Url::parse(url)
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect()
}
fn profile() -> store::Profile {
    store::Profile {
        subject: "fixture-subject".into(),
        account_id: "fixture-workspace".into(),
        access_subject: Some("fixture-subject".into()),
        email: None,
        id_token: None,
        access_token: Some("old-access".into()),
        refresh_token: Some("old-refresh".into()),
        expires_at: now() - 1,
    }
}
fn save_profile(directory: &Path, profile: store::Profile) {
    let mut state = store::State::default();
    state.profiles.insert("p1".into(), profile);
    store::write_state(directory, &state).unwrap();
}
fn credential(directory: &Path, profile_id: &str) -> Credential {
    Credential::ChatGpt {
        directory: directory.canonicalize().unwrap(),
        profile_id: profile_id.into(),
    }
}
async fn callback(
    client: &Client,
    query: &BTreeMap<String, String>,
    state: &str,
) -> reqwest::Response {
    let mut url = reqwest::Url::parse(&query["redirect_uri"]).unwrap();
    url.query_pairs_mut()
        .extend_pairs([("state", state), ("code", "fixture-code")]);
    client.get(url).send().await.unwrap()
}

#[tokio::test]
async fn api_key_storage_preserves_other_providers_and_is_private() {
    let directory = Directory::new();
    fs::write(
        directory.0.join("auth.json"),
        r#"{"other":{"key":"other-key","extra":true}}"#,
    )
    .unwrap();
    let credential = directory
        .manager()
        .save_api_key("openai", " fixture-secret ")
        .await
        .unwrap();
    let authorization = resolve_authorization(&credential).await.unwrap();
    assert_eq!(authorization.access_token, "fixture-secret");
    assert_eq!(authorization.account_id, None);
    assert!(!format!("{authorization:?} {credential:?}").contains("fixture-secret"));
    let loaded = load_auth(&directory.0).unwrap();
    assert_eq!(loaded["openai"], credential);
    assert_eq!(loaded["other"], Credential::ApiKey("other-key".into()));
    let raw: Value =
        serde_json::from_slice(&fs::read(directory.0.join("auth.json")).unwrap()).unwrap();
    assert_eq!(raw["other"]["extra"], true);
    for file in ["auth.json", "auth-openai-codex.json", "auth.lock"] {
        assert_eq!(
            fs::metadata(directory.0.join(file))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
}

#[tokio::test]
async fn browser_login_uses_codex_pkce_and_retains_logo_page() {
    let directory = Directory::new();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let captured = requests.clone();
    let server = Server::new(move |request| {
        assert_eq!(request.path, "/token");
        captured.lock().unwrap().push(request.body);
        Response::json(token_response("fixture-subject", "fixture-workspace"))
    })
    .await;
    let mut manager = directory.manager();
    server.configure(&mut manager);
    let pending = manager.begin_oauth().await.unwrap();
    let params = query(pending.url());
    assert_eq!(params["client_id"], CLIENT_ID);
    assert_eq!(params["scope"], "openid profile email offline_access");
    assert_eq!(params["originator"], "mindcode");
    assert_eq!(params["codex_cli_simplified_flow"], "true");
    for removed in ["resource", "nonce", "agent_name_hint", "ext_agent_host_id"] {
        assert!(!params.contains_key(removed));
    }
    assert!(pending
        .url()
        .starts_with("https://auth.openai.com/oauth/authorize?"));
    let finish = tokio::spawn(pending.finish());
    let client = Client::new();
    assert_eq!(
        callback(&client, &params, "wrong-state").await.status(),
        400
    );
    assert!(requests.lock().unwrap().is_empty());
    let response = callback(&client, &params, &params["state"]).await;
    assert_eq!(response.status(), 200);
    let html = response.text().await.unwrap();
    assert!(html.contains("You're connected."));
    assert!(html.contains("data:image/svg+xml;base64,"));
    assert!(!html.contains("fixture-code"));
    let credential = finish.await.unwrap().unwrap();
    assert_eq!(load_auth(&directory.0).unwrap()["openai"], credential);
    let authorization = resolve_authorization(&credential).await.unwrap();
    assert_eq!(
        authorization.account_id.as_deref(),
        Some("fixture-workspace")
    );
    let body: BTreeMap<String, String> =
        url::form_urlencoded::parse(requests.lock().unwrap()[0].as_bytes())
            .into_owned()
            .collect();
    assert_eq!(body["client_id"], CLIENT_ID);
    assert_eq!(body["grant_type"], "authorization_code");
    assert_eq!(body["redirect_uri"], params["redirect_uri"]);
    assert_eq!(
        params["code_challenge"],
        URL_SAFE_NO_PAD.encode(ring::digest::digest(
            &ring::digest::SHA256,
            body["code_verifier"].as_bytes()
        ))
    );
    assert!(!body.contains_key("resource"));
}

#[tokio::test]
async fn dropping_pending_login_releases_callback() {
    let directory = Directory::new();
    let pending = directory.manager().begin_oauth().await.unwrap();
    let uri = reqwest::Url::parse(&query(pending.url())["redirect_uri"]).unwrap();
    let port = uri.port().unwrap();
    drop(pending);
    let listener = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
    drop(listener);
}

#[tokio::test]
async fn new_login_keeps_old_sessions_bound_even_in_same_workspace() {
    let directory = Directory::new();
    let count = Arc::new(AtomicUsize::new(0));
    let counter = count.clone();
    let server = Server::new(move |_| {
        let subject = if counter.fetch_add(1, Ordering::SeqCst) == 0 {
            "user-a"
        } else {
            "user-b"
        };
        Response::json(token_response(subject, "shared-workspace"))
    })
    .await;
    let mut manager = directory.manager();
    server.configure(&mut manager);
    let mut credentials = Vec::new();
    for _ in 0..2 {
        let pending = manager.begin_oauth().await.unwrap();
        let params = query(pending.url());
        let task = tokio::spawn(pending.finish());
        assert_eq!(
            callback(&Client::new(), &params, &params["state"])
                .await
                .status(),
            200
        );
        credentials.push(task.await.unwrap().unwrap());
    }
    assert_ne!(credentials[0].identity(), credentials[1].identity());
    assert_eq!(load_auth(&directory.0).unwrap()["openai"], credentials[1]);
    let old = resolve_authorization(&credentials[0]).await.unwrap();
    let new = resolve_authorization(&credentials[1]).await.unwrap();
    assert_ne!(old.access_token, new.access_token);
    assert_eq!(old.account_id, new.account_id);
    assert_eq!(store::read_state(&directory.0).unwrap().profiles.len(), 2);
}

#[tokio::test]
async fn late_oauth_cannot_overwrite_newer_api_key() {
    let directory = Directory::new();
    let server =
        Server::new(|_| Response::json(token_response("fixture-subject", "fixture-workspace")))
            .await;
    let mut manager = directory.manager();
    server.configure(&mut manager);
    let pending = manager.begin_oauth().await.unwrap();
    let params = query(pending.url());
    manager.save_api_key("openai", "new-api-key").await.unwrap();
    let task = tokio::spawn(pending.finish());
    assert_eq!(
        callback(&Client::new(), &params, &params["state"])
            .await
            .status(),
        400
    );
    assert!(task
        .await
        .unwrap()
        .unwrap_err()
        .message
        .contains("newer login"));
    assert_eq!(
        load_auth(&directory.0).unwrap()["openai"],
        Credential::ApiKey("new-api-key".into())
    );
    assert!(store::read_state(&directory.0).unwrap().profiles.is_empty());
}

#[tokio::test]
async fn concurrent_and_cancelled_refresh_rotates_once_without_changing_active_account() {
    let directory = Directory::new();
    save_profile(&directory.0, profile());
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let server = Server::new(move |request| {
        assert!(request
            .body
            .contains("client_id=app_EMoamEEZ73f0CkXaXp7hrann"));
        assert!(request.body.contains("refresh_token=old-refresh"));
        assert!(!request.body.contains("resource"));
        counter.fetch_add(1, Ordering::SeqCst);
        let mut response = Response::json(token_response("fixture-subject", "fixture-workspace"));
        response.delay = Duration::from_millis(120);
        response
    })
    .await;
    let mut manager = directory.manager();
    server.configure(&mut manager);
    manager.save_api_key("openai", "active-key").await.unwrap();
    let first_manager = manager.clone();
    let first = tokio::spawn(async move { first_manager.resolve("p1").await });
    tokio::time::timeout(Duration::from_secs(2), async {
        while calls.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    first.abort();
    let (second, third) = tokio::join!(manager.resolve("p1"), manager.resolve("p1"));
    assert_eq!(second.unwrap().access_token, third.unwrap().access_token);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        store::read_state(&directory.0).unwrap().profiles["p1"]
            .refresh_token
            .as_deref(),
        Some("new-refresh")
    );
    assert_eq!(
        load_auth(&directory.0).unwrap()["openai"],
        Credential::ApiKey("active-key".into())
    );
}

#[tokio::test]
async fn temporary_refresh_keeps_tokens_and_revocation_requires_login() {
    let directory = Directory::new();
    save_profile(&directory.0, profile());
    let count = Arc::new(AtomicUsize::new(0));
    let counter = count.clone();
    let server = Server::new(move |_| {
        let first = counter.fetch_add(1, Ordering::SeqCst) == 0;
        Response {
            status: if first { 503 } else { 400 },
            body: json!({"error":if first {"server_error"} else {"invalid_grant"}}),
            delay: Duration::ZERO,
        }
    })
    .await;
    let mut manager = directory.manager();
    server.configure(&mut manager);
    assert!(manager.resolve("p1").await.unwrap_err().retryable);
    assert_eq!(
        store::read_state(&directory.0).unwrap().profiles["p1"]
            .refresh_token
            .as_deref(),
        Some("old-refresh")
    );
    assert!(manager.resolve("p1").await.unwrap_err().reauth_required);
    let state = store::read_state(&directory.0).unwrap();
    assert!(state.profiles["p1"].refresh_token.is_none());
    assert_eq!(state.profiles["p1"].subject, "fixture-subject");
}

#[test]
fn codex_token_fields_are_optional_on_refresh_and_expiry_comes_from_access_token() {
    let initial: oauth::TokenResponse =
        serde_json::from_value(token_response("fixture-subject", "fixture-workspace")).unwrap();
    let original = initial.initial().unwrap();
    assert!(original.expires_at > now());
    let response: oauth::TokenResponse = serde_json::from_value(
        json!({"access_token":access("fixture-subject","fixture-workspace",now()+7200)}),
    )
    .unwrap();
    let refreshed = response.refresh(original.clone()).unwrap();
    assert_eq!(refreshed.refresh_token, original.refresh_token);
    assert_eq!(refreshed.id_token, original.id_token);
    assert!(refreshed.expires_at > original.expires_at);
    let mut access_without_account = identity("fixture-subject", "fixture-workspace");
    access_without_account
        .as_object_mut()
        .unwrap()
        .remove("https://api.openai.com/auth");
    access_without_account["exp"] = json!(now() + 3600);
    let mut fallback_identity = token_response("fixture-subject", "fixture-workspace");
    fallback_identity["access_token"] = json!(jwt(access_without_account));
    assert!(
        serde_json::from_value::<oauth::TokenResponse>(fallback_identity.clone())
            .unwrap()
            .initial()
            .is_ok()
    );
    assert!(
        serde_json::from_value::<oauth::TokenResponse>(fallback_identity.clone())
            .unwrap()
            .refresh(original.clone())
            .is_ok()
    );
    fallback_identity
        .as_object_mut()
        .unwrap()
        .remove("id_token");
    assert!(
        serde_json::from_value::<oauth::TokenResponse>(fallback_identity)
            .unwrap()
            .refresh(original.clone())
            .is_err()
    );
    let response: oauth::TokenResponse =
        serde_json::from_value(json!({"refresh_token":"rotated-only"})).unwrap();
    let refreshed = response.refresh(original.clone()).unwrap();
    assert_eq!(refreshed.access_token, original.access_token);
    assert_eq!(refreshed.refresh_token.as_deref(), Some("rotated-only"));
    let mut fallback = token_response("fixture-subject", "fixture-workspace");
    fallback["access_token"] = json!(jwt(identity("fixture-subject", "fixture-workspace")));
    fallback["expires_in"] = json!(3600);
    fallback["token_type"] = json!("Bearer");
    assert!(
        serde_json::from_value::<oauth::TokenResponse>(fallback.clone())
            .unwrap()
            .initial()
            .is_ok()
    );
    fallback.as_object_mut().unwrap().remove("expires_in");
    assert!(serde_json::from_value::<oauth::TokenResponse>(fallback)
        .unwrap()
        .initial()
        .is_err());
}

#[test]
fn token_identity_changes_and_malformed_payloads_are_rejected() {
    for response in [
        token_response("different-user", "fixture-workspace"),
        token_response("fixture-subject", "other-workspace"),
    ] {
        let response: oauth::TokenResponse = serde_json::from_value(response).unwrap();
        assert!(response.refresh(profile()).is_err());
    }
    let response: oauth::TokenResponse = serde_json::from_value(
        json!({"access_token":access("different-user","fixture-workspace",now()+3600)}),
    )
    .unwrap();
    assert!(response.refresh(profile()).is_err());
    for token in ["onepart", "e30.invalid.fixture", "e30.e30.fixture"] {
        let mut response = token_response("fixture-subject", "fixture-workspace");
        response["id_token"] = json!(token);
        assert!(serde_json::from_value::<oauth::TokenResponse>(response)
            .unwrap()
            .initial()
            .is_err());
    }
}

#[tokio::test]
async fn partial_rotation_is_persisted_even_when_no_usable_access_token_is_returned() {
    let directory = Directory::new();
    save_profile(&directory.0, profile());
    let server = Server::new(|_| Response::json(json!({"refresh_token":"rotated-only"}))).await;
    let mut manager = directory.manager();
    server.configure(&mut manager);
    assert!(manager.resolve("p1").await.unwrap_err().retryable);
    assert_eq!(
        store::read_state(&directory.0).unwrap().profiles["p1"]
            .refresh_token
            .as_deref(),
        Some("rotated-only")
    );
}

#[tokio::test]
async fn model_catalog_routes_and_headers_follow_authentication_mode() {
    let directory = Directory::new();
    let mut saved = profile();
    saved.expires_at = now() + 3600;
    save_profile(&directory.0, saved);
    let server = Server::new(|request| {
        if request.path=="/api-models" {
            assert_eq!(request.authorization.as_deref(),Some("Bearer fixture-key"));
            assert_eq!(request.account_id,None);
            Response::json(json!({"data":[{"id":"text-embedding-3-small"},{"id":"gpt-text-fixture"}]}))
        } else {
            assert_eq!(request.path,format!("/codex-models?client_version={CODEX_CATALOG_VERSION}"));
            assert_eq!(request.authorization.as_deref(),Some("Bearer old-access"));
            assert_eq!(request.account_id.as_deref(),Some("fixture-workspace"));
            Response::json(json!({"models":[
                {"slug":"subscription-only","display_name":"Subscription","visibility":"list","supported_in_api":false,"context_window":null,"max_context_window":200000,"supported_reasoning_levels":[{"effort":"high"}]},
                {"slug":"hidden","visibility":"hide"},
                {"slug":"subscription-only","visibility":"list"},
                {"slug":"later-model","visibility":"list"}
            ]}))
        }
    }).await;
    let mut manager = directory.manager();
    server.configure(&mut manager);
    let api = manager
        .fetch_models(&Credential::ApiKey("fixture-key".into()))
        .await
        .unwrap();
    assert_eq!(api[0].id, "gpt-text-fixture");
    assert_eq!(api.len(), 1);
    let subscription = manager
        .fetch_models(&credential(&directory.0, "p1"))
        .await
        .unwrap();
    assert_eq!(
        subscription
            .iter()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>(),
        ["subscription-only", "later-model"]
    );
    assert_eq!(subscription[0].context_window, Some(200000));
    assert!(subscription[0].reasoning);
}

#[test]
fn stored_refs_separate_codex_from_legacy_siwc_and_validate_types() {
    let directory = Directory::new();
    fs::write(
        directory.0.join("auth.json"),
        r#"{"openai":{"oauth":{"registration_id":"old"}},"other":{"key":"keep"}}"#,
    )
    .unwrap();
    let loaded = load_auth(&directory.0).unwrap();
    assert!(!loaded.contains_key("openai"));
    assert!(loaded.contains_key("other"));
    for value in [
        json!({"key":7}),
        json!({"codex":{"profile_id":"../bad"}}),
        json!({"key":"x","codex":{"profile_id":"p1"}}),
        json!("secret"),
    ] {
        fs::write(
            directory.0.join("auth.json"),
            json!({"openai":value}).to_string(),
        )
        .unwrap();
        let error = load_auth(&directory.0).unwrap_err();
        assert!(!error.message.contains("secret"));
    }
    store::activate(&directory.0, "openai", json!({"codex":{"profile_id":"p1"}})).unwrap();
    assert_eq!(
        load_auth(&directory.0).unwrap()["openai"],
        credential(&directory.0, "p1")
    );
}

#[tokio::test]
async fn credential_guard_blocks_changes_and_identities_do_not_expose_secrets() {
    let directory = Directory::new();
    let manager = directory.manager();
    let guard = manager.lock_credentials().await.unwrap();
    let task = tokio::spawn(async move { manager.save_api_key("openai", "a-secret").await });
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(!task.is_finished());
    drop(guard);
    let first = task.await.unwrap().unwrap();
    assert!(!first.identity().contains("a-secret"));
    assert_eq!(
        first.identity(),
        Credential::ApiKey("a-secret".into()).identity()
    );
    assert_ne!(
        first.identity(),
        Credential::ApiKey("b-secret".into()).identity()
    );
    assert_eq!(
        credential(&directory.0, "p1").identity(),
        "chatgpt-codex:p1"
    );
}

#[test]
fn unknown_http_error_codes_and_messages_cannot_echo_tokens() {
    for body in [
        json!({"error":"secretToken123"}),
        json!({"error":{"code":"secretToken123","message":"secretToken123"}}),
    ] {
        let error = http_error(400, &body, true);
        assert!(!error.message.contains("secretToken123"));
        assert!(!error.reauth_required);
    }
    assert!(http_error(401, &Value::Null, true).reauth_required);
    assert!(http_error(429, &Value::Null, false).retryable);
    assert!(http_error(400, &json!({"error":"invalid_grant"}), true).reauth_required);
}
