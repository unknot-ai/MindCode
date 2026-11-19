use mindcode_auth::{AuthManager, Credential};
use mindcode_config::{Config, ModelSpec, ProviderSpec};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::{watch, Mutex};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Request {
    action: String,
    provider: Option<String>,
    key: Option<String>,
    attempt_id: Option<String>,
    model: Option<String>,
    #[serde(skip)]
    epoch: u64,
}

#[derive(Clone)]
struct Catalog {
    credential: Credential,
    models: Vec<String>,
}

struct Attempt {
    id: String,
    result: watch::Receiver<Option<Result<(), String>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Attempt {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// One local client's login attempt. Tokens never enter ACP results or history.
pub(crate) struct AuthService {
    directory: PathBuf,
    manager: AuthManager,
    attempt: Mutex<Option<Attempt>>,
    epoch: AtomicU64,
    catalog: Mutex<Option<Catalog>>,
    selection: Mutex<Option<crate::ext::LoginSelection>>,
}

impl AuthService {
    pub fn new(directory: PathBuf) -> Result<Self, String> {
        let manager = AuthManager::new(directory.clone()).map_err(|cause| cause.to_string())?;
        Ok(Self {
            directory,
            manager,
            attempt: Mutex::new(None),
            epoch: AtomicU64::new(0),
            catalog: Mutex::new(None),
            selection: Mutex::new(None),
        })
    }

    fn credential(&self) -> Result<Credential, String> {
        mindcode_auth::load_auth(&self.directory)
            .map_err(|cause| cause.to_string())?
            .remove("openai")
            .ok_or_else(|| "Sign in to OpenAI first".into())
    }

    /// Reserve mutations in wire order, before the bridge spawns their futures.
    pub fn prepare(&self, params: Value) -> Result<Request, String> {
        // Do not return serde errors, which can include secret-bearing input values.
        let mut request: Request = serde_json::from_value(params)
            .map_err(|_| "Invalid authentication request".to_string())?;
        if request
            .provider
            .as_deref()
            .is_some_and(|provider| provider != "openai")
        {
            return Err("Unsupported login provider".into());
        }
        request.epoch = if matches!(
            request.action.as_str(),
            "api_key" | "oauth_start" | "cancel"
        ) {
            self.epoch.fetch_add(1, Ordering::SeqCst) + 1
        } else {
            self.epoch.load(Ordering::SeqCst)
        };
        Ok(request)
    }

    fn current(&self, epoch: u64) -> Result<(), String> {
        if epoch == self.epoch.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err("This login operation was replaced or cancelled".into())
        }
    }

    pub async fn take_selection(
        &self,
        method: &str,
        params: &Value,
    ) -> Option<crate::ext::LoginSelection> {
        let mut selection = self.selection.lock().await;
        let selected = selection.as_ref()?;
        let applies = matches!(method, "session/new" | "session/load")
            || method == "session/set_config_option"
                && params["configId"] == "model"
                && params["value"].as_str()
                    == Some(format!("{}/{}", selected.provider, selected.model).as_str());
        if applies {
            selection.take()
        } else {
            None
        }
    }

    pub async fn handle(&self, request: Request) -> Result<Value, String> {
        match request.action.as_str() {
            "status" => {
                let config = Config::load(&self.directory).map_err(|cause| cause.to_string())?;
                Ok(json!({"ready": config.resolve(None, None).is_ok()}))
            }
            "methods" => Ok(
                json!({"providers": [{"id":"openai", "name":"OpenAI", "methods":[
                    {"id":"api_key", "name":"API Key"}, {"id":"oauth", "name":"OAuth (ChatGPT / Codex)"}
                ]}]}),
            ),
            "api_key" => {
                let key = request.key.ok_or("An API key is required")?;
                let mut attempt = self.attempt.lock().await;
                self.current(request.epoch)?;
                attempt.take();
                *self.catalog.lock().await = None;
                *self.selection.lock().await = None;
                self.manager
                    .save_api_key("openai", &key)
                    .await
                    .map_err(|cause| cause.to_string())?;
                Ok(json!({}))
            }
            "oauth_start" => {
                let mut attempt = self.attempt.lock().await;
                self.current(request.epoch)?;
                attempt.take();
                *self.catalog.lock().await = None;
                *self.selection.lock().await = None;
                let pending = self
                    .manager
                    .begin_oauth()
                    .await
                    .map_err(|cause| cause.to_string())?;
                self.current(request.epoch)?;
                let url = pending.url().to_string();
                let id = mindcode_core::new_id("login");
                let (done, result) = watch::channel(None);
                let task =
                    tokio::spawn(async move {
                        let result =
                            match tokio::time::timeout(Duration::from_secs(300), pending.finish())
                                .await
                            {
                                Ok(result) => result.map(|_| ()).map_err(|cause| cause.to_string()),
                                Err(_) => Err("ChatGPT sign-in timed out; start it again".into()),
                            };
                        done.send_replace(Some(result));
                    });
                *attempt = Some(Attempt {
                    id: id.clone(),
                    result,
                    task,
                });
                Ok(json!({"attemptId":id,"url":url}))
            }
            "oauth_wait" => {
                let mut result = {
                    let current = self.attempt.lock().await;
                    let attempt = current.as_ref().ok_or("No sign-in is in progress")?;
                    if request.attempt_id.as_deref() != Some(&attempt.id) {
                        return Err("This sign-in attempt is no longer active".into());
                    }
                    attempt.result.clone()
                };
                loop {
                    let completed = result.borrow().clone();
                    if let Some(completed) = completed {
                        return completed.map(|()| json!({}));
                    }
                    result
                        .changed()
                        .await
                        .map_err(|_| "Sign-in cancelled".to_string())?;
                }
            }
            "cancel" => {
                let mut attempt = self.attempt.lock().await;
                self.current(request.epoch)?;
                if request.attempt_id.is_none()
                    || attempt
                        .as_ref()
                        .is_some_and(|attempt| Some(&attempt.id) == request.attempt_id.as_ref())
                {
                    attempt.take();
                }
                *self.catalog.lock().await = None;
                *self.selection.lock().await = None;
                Ok(json!({}))
            }
            "models" => {
                self.current(request.epoch)?;
                let credential = self.credential()?;
                let models = mindcode_auth::models(&credential)
                    .await
                    .map_err(|cause| cause.to_string())?;
                if models.is_empty() {
                    return Err("No supported models are available for this account".into());
                }
                let models: Vec<_> = models
                    .into_iter()
                    .map(|model| ModelSpec {
                        id: model.id,
                        name: model.name,
                        context_window: model.context_window,
                        reasoning: model.reasoning,
                    })
                    .collect();
                let spec = ProviderSpec {
                    protocol: "openai-responses".into(),
                    base_url: match &credential {
                        Credential::ApiKey(_) => "https://api.openai.com/v1",
                        Credential::ChatGpt { .. } => "https://chatgpt.com/backend-api/codex",
                    }
                    .into(),
                    session_headers: Vec::new(),
                    session_field: None,
                    models: models.clone(),
                };
                let directory = self.directory.clone();
                let guard = self
                    .manager
                    .lock_credentials()
                    .await
                    .map_err(|cause| cause.to_string())?;
                self.current(request.epoch)?;
                let expected = credential.clone();
                tokio::task::spawn_blocking(move || {
                    let _guard = guard;
                    let current =
                        mindcode_auth::load_auth(&directory).map_err(|cause| cause.to_string())?;
                    if current.get("openai") != Some(&expected) {
                        return Err("The OpenAI login changed; reload the model list".to_string());
                    }
                    mindcode_config::save_provider(&directory, "openai", &spec)
                        .map_err(|cause| cause.to_string())
                })
                .await
                .map_err(|_| "Could not save the model catalog".to_string())??;
                self.current(request.epoch)?;
                *self.catalog.lock().await = Some(Catalog {
                    credential,
                    models: models.iter().map(|model| model.id.clone()).collect(),
                });
                Ok(json!({"provider":"openai","models":models}))
            }
            "select" => {
                self.current(request.epoch)?;
                let model = request.model.ok_or("Choose a model")?;
                let catalog = self
                    .catalog
                    .lock()
                    .await
                    .clone()
                    .ok_or("Load the model list before selecting a model")?;
                if !catalog.models.contains(&model) {
                    return Err("This model is not in the loaded catalog".into());
                }
                let guard = self
                    .manager
                    .lock_credentials()
                    .await
                    .map_err(|cause| cause.to_string())?;
                self.current(request.epoch)?;
                let directory = self.directory.clone();
                let selected = crate::ext::LoginSelection {
                    provider: "openai".into(),
                    model: model.clone(),
                    credential_id: catalog.credential.identity(),
                };
                tokio::task::spawn_blocking(move || {
                    let _guard = guard;
                    let current =
                        mindcode_auth::load_auth(&directory).map_err(|cause| cause.to_string())?;
                    if current.get("openai") != Some(&catalog.credential) {
                        return Err("The OpenAI login changed; reload the model list".to_string());
                    }
                    mindcode_config::save_default_model(&directory, "openai", &model)
                        .map_err(|cause| cause.to_string())
                })
                .await
                .map_err(|_| "Could not save the selected model".to_string())??;
                self.current(request.epoch)?;
                *self.selection.lock().await = Some(selected);
                Ok(json!({}))
            }
            _ => Err("Unknown authentication operation".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    struct Directory(PathBuf);

    impl Directory {
        fn new() -> Self {
            let path = std::env::temp_dir().join(mindcode_core::new_id("mindcode-auth-service"));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        async fn configured(&self) -> (AuthService, Credential) {
            let manager = AuthManager::new(self.0.clone()).unwrap();
            let credential = manager
                .save_api_key("openai", "fixture-account-a-key")
                .await
                .unwrap();
            mindcode_config::save_provider(
                &self.0,
                "openai",
                &ProviderSpec {
                    protocol: "openai-responses".into(),
                    base_url: "https://api.openai.com/v1".into(),
                    session_headers: vec![],
                    session_field: None,
                    models: ["previous-model", "selected-model"]
                        .into_iter()
                        .map(|id| ModelSpec {
                            id: id.into(),
                            name: id.into(),
                            context_window: Some(256000),
                            reasoning: false,
                        })
                        .collect(),
                },
            )
            .unwrap();
            mindcode_config::save_default_model(&self.0, "openai", "previous-model").unwrap();
            let service = AuthService::new(self.0.clone()).unwrap();
            *service.catalog.lock().await = Some(Catalog {
                credential: credential.clone(),
                models: vec!["selected-model".into()],
            });
            (service, credential)
        }
    }

    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn cancellation_prepared_after_oauth_start_invalidates_a_late_start() {
        let directory = Directory::new();
        let service = AuthService::new(directory.0.clone()).unwrap();
        let start = service
            .prepare(json!({"action":"oauth_start","provider":"openai"}))
            .unwrap();
        let cancel = service.prepare(json!({"action":"cancel"})).unwrap();
        assert_eq!(service.handle(cancel).await.unwrap(), json!({}));
        let failure = service.handle(start).await.unwrap_err();
        assert!(failure.contains("replaced or cancelled"));
        assert!(service.attempt.lock().await.is_none());
        assert!(service.catalog.lock().await.is_none());
        assert!(service.selection.lock().await.is_none());
        assert!(!directory.0.join("auth-openai-codex.json").exists());
        assert!(!directory.0.join("auth.json").exists());
    }

    #[tokio::test]
    async fn selecting_a_catalog_from_another_credential_keeps_the_previous_default() {
        let directory = Directory::new();
        let (service, _) = directory.configured().await;
        let previous = fs::read(directory.0.join("config.toml")).unwrap();
        let selection = service
            .prepare(json!({"action":"select","provider":"openai","model":"selected-model"}))
            .unwrap();
        let other_window = AuthManager::new(directory.0.clone()).unwrap();
        other_window
            .save_api_key("openai", "fixture-account-b-key")
            .await
            .unwrap();
        let failure = service.handle(selection).await.unwrap_err();
        assert!(failure.contains("login changed"));
        assert!(!failure.contains("fixture-account"));
        assert_eq!(fs::read(directory.0.join("config.toml")).unwrap(), previous);
        assert_eq!(
            Config::load(&directory.0).unwrap().default_model.as_deref(),
            Some("previous-model")
        );
        assert!(service.selection.lock().await.is_none());
    }

    #[tokio::test]
    async fn successful_selection_is_bound_to_credentials_and_consumed_only_by_matching_operations()
    {
        let directory = Directory::new();
        let (service, credential) = directory.configured().await;
        let expected = crate::ext::LoginSelection {
            provider: "openai".into(),
            model: "selected-model".into(),
            credential_id: credential.identity(),
        };
        for (method, params) in [
            ("session/new", json!({"cwd":"/fixture"})),
            (
                "session/load",
                json!({"sessionId":"fixture-session","cwd":"/fixture"}),
            ),
            (
                "session/set_config_option",
                json!({"configId":"model","value":"openai/selected-model"}),
            ),
        ] {
            let selection = service
                .prepare(json!({"action":"select","provider":"openai","model":"selected-model"}))
                .unwrap();
            assert_eq!(service.handle(selection).await.unwrap(), json!({}));
            assert_eq!(
                Config::load(&directory.0)
                    .unwrap()
                    .resolve(None, None)
                    .unwrap()
                    .model
                    .id,
                "selected-model"
            );
            assert!(service
                .take_selection("session/prompt", &json!({}))
                .await
                .is_none());
            assert!(service
                .take_selection(
                    "session/set_config_option",
                    &json!({"configId":"model","value":"openai/previous-model"})
                )
                .await
                .is_none());
            assert!(service
                .take_selection(
                    "session/set_config_option",
                    &json!({"configId":"permissions","value":"openai/selected-model"})
                )
                .await
                .is_none());
            let selected = service.take_selection(method, &params).await.unwrap();
            assert_eq!(selected, expected);
            assert!(!serde_json::to_string(&selected)
                .unwrap()
                .contains("fixture-account-a-key"));
            assert!(service.take_selection(method, &params).await.is_none());
        }
    }
}
