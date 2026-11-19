use crate::{Config, ConfigError, ProviderSpec};
use serde_json::{json, Value};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

fn fail(cause: impl std::fmt::Display) -> ConfigError {
    ConfigError(format!("cannot save configuration: {cause}"))
}

fn lock(dir: &Path) -> Result<File, ConfigError> {
    fs::create_dir_all(dir).map_err(fail)?;
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(dir.join(".config.lock")).map_err(fail)?;
    file.lock().map_err(fail)?;
    Ok(file)
}

fn replace(path: &Path, contents: &[u8]) -> Result<(), ConfigError> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let temporary = path.with_extension(format!(
        "tmp-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| {
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(contents)?;
        file.sync_all()?;
        fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result.map_err(fail)
}

/// Replaces one provider's cached catalog without changing other providers.
pub fn save_provider(dir: &Path, provider: &str, spec: &ProviderSpec) -> Result<(), ConfigError> {
    let _lock = lock(dir)?;
    let path = dir.join("models.json");
    let mut document: Value = match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(fail)?,
        Err(cause) if cause.kind() == std::io::ErrorKind::NotFound => json!({"providers": {}}),
        Err(cause) => return Err(fail(cause)),
    };
    let object = document
        .as_object_mut()
        .ok_or_else(|| fail("models.json must be an object"))?;
    let providers = object.entry("providers").or_insert_with(|| json!({}));
    let providers = providers
        .as_object_mut()
        .ok_or_else(|| fail("providers must be an object"))?;
    providers.insert(provider.into(), serde_json::to_value(spec).map_err(fail)?);
    replace(&path, &serde_json::to_vec_pretty(&document).map_err(fail)?)
}

/// Saves the explicitly selected model; all other configuration values survive.
pub fn save_default_model(dir: &Path, provider: &str, model: &str) -> Result<(), ConfigError> {
    let _lock = lock(dir)?;
    Config::load(dir)?.resolve(Some(provider), Some(model))?;
    let path = dir.join("config.toml");
    let mut document: toml::Table = match fs::read_to_string(&path) {
        Ok(text) => toml::from_str(&text).map_err(fail)?,
        Err(cause) if cause.kind() == std::io::ErrorKind::NotFound => toml::Table::new(),
        Err(cause) => return Err(fail(cause)),
    };
    document.insert("default_provider".into(), provider.into());
    document.insert("default_model".into(), model.into());
    replace(
        &path,
        toml::to_string_pretty(&document).map_err(fail)?.as_bytes(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_and_default_updates_preserve_other_configuration() {
        let dir = crate::tests::Dir::new(&[
            ("models.json", crate::tests::MODELS),
            ("auth.json", crate::tests::AUTH),
            ("config.toml", "approval_mode = 'read_only'\ncustom = 42\n"),
        ]);
        let mut spec = dir.load().unwrap().providers["alpha"].clone();
        spec.models[0].name = "Updated model".into();
        save_provider(&dir.0, "alpha", &spec).unwrap();
        save_default_model(&dir.0, "alpha", "a1").unwrap();
        let config = dir.load().unwrap();
        assert_eq!(
            config.resolve(None, None).unwrap().model.name,
            "Updated model"
        );
        assert!(config.providers.contains_key("beta"));
        assert_eq!(config.approval, crate::Approval::ReadOnly);
        let saved: toml::Table =
            toml::from_str(&fs::read_to_string(dir.0.join("config.toml")).unwrap()).unwrap();
        assert_eq!(saved["custom"].as_integer(), Some(42));
        assert!(save_default_model(&dir.0, "alpha", "missing").is_err());
        assert_eq!(
            Config::load(&dir.0).unwrap().default_model.as_deref(),
            Some("a1")
        );
    }
}
