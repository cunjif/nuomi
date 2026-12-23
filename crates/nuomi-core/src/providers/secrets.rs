//! Secret storage: API keys live in the OS keyring, referenced by name.

use async_trait::async_trait;

use super::ProviderError;

/// Abstraction so tests can avoid touching the real OS keyring.
#[async_trait]
pub trait SecretStore: Send + Sync {
    async fn set(&self, reference: &str, secret: &str) -> Result<(), ProviderError>;
    async fn get(&self, reference: &str) -> Result<String, ProviderError>;
    async fn delete(&self, reference: &str) -> Result<(), ProviderError>;
}

/// OS keyring backed store. `reference` is used as the keyring account;
/// service name is fixed to `nuomi`.
pub struct OsKeyring;

const SERVICE: &str = "nuomi";

fn entry(reference: &str) -> Result<keyring::Entry, ProviderError> {
    keyring::Entry::new(SERVICE, reference).map_err(|e| ProviderError::Keyring(e.to_string()))
}

#[async_trait]
impl SecretStore for OsKeyring {
    async fn set(&self, reference: &str, secret: &str) -> Result<(), ProviderError> {
        let entry = entry(reference)?;
        let secret = secret.to_string();
        tokio::task::spawn_blocking(move || entry.set_password(&secret))
            .await
            .map_err(|e| ProviderError::Keyring(e.to_string()))?
            .map_err(|e| ProviderError::Keyring(e.to_string()))
    }

    async fn get(&self, reference: &str) -> Result<String, ProviderError> {
        let entry = entry(reference)?;
        tokio::task::spawn_blocking(move || entry.get_password())
            .await
            .map_err(|e| ProviderError::Keyring(e.to_string()))?
            .map_err(|e| ProviderError::Keyring(e.to_string()))
    }

    async fn delete(&self, reference: &str) -> Result<(), ProviderError> {
        let entry = entry(reference)?;
        tokio::task::spawn_blocking(move || entry.delete_credential())
            .await
            .map_err(|e| ProviderError::Keyring(e.to_string()))?
            .map_err(|e| ProviderError::Keyring(e.to_string()))
    }
}

/// In-memory store for tests and demo mode (never persisted).
#[derive(Default)]
pub struct MemorySecretStore {
    map: tokio::sync::RwLock<std::collections::HashMap<String, String>>,
}

#[async_trait]
impl SecretStore for MemorySecretStore {
    async fn set(&self, reference: &str, secret: &str) -> Result<(), ProviderError> {
        self.map
            .write()
            .await
            .insert(reference.to_string(), secret.to_string());
        Ok(())
    }

    async fn get(&self, reference: &str) -> Result<String, ProviderError> {
        self.map
            .read()
            .await
            .get(reference)
            .cloned()
            .ok_or_else(|| ProviderError::Keyring(format!("no secret for '{reference}'")))
    }

    async fn delete(&self, reference: &str) -> Result<(), ProviderError> {
        self.map.write().await.remove(reference);
        Ok(())
    }
}
/// Resolves a provider's API key: the OS-keyring reference first, then the
/// `NUOMI_PROVIDER_<ID>_API_KEY` environment fallback. A provider whose key
/// cannot be found is unusable and the caller skips it with a warning.
///
/// Keyless endpoints (`settings.auth_mode = none`, ADR-0049 D4) resolve to an
/// empty key so local Ollama / vLLM / LM Studio endpoints still materialize.
///
/// Shared by provider materialization (team runs, steward) and memory
/// embedding resolution (ADR-0044) so the naming convention lives once.
pub(crate) async fn resolve_api_key(
    secrets: &std::sync::Arc<dyn SecretStore>,
    config: &crate::domain::ProviderConfig,
) -> Option<String> {
    if crate::domain::entities::ProviderSettings::from_params(&config.params).auth_mode
        == crate::domain::entities::AuthMode::None
    {
        return Some(String::new());
    }
    if let Some(reference) = config.keyring_ref.as_deref() {
        if let Ok(key) = secrets.get(reference).await {
            return Some(key);
        }
    }
    let name = env_key_name(&config.id);
    std::env::var(&name).ok().filter(|value| !value.is_empty())
}

/// Environment-variable fallback name for provider keys (naming convention
/// frozen by SPEC team-shell-m1 D2a/§5): `NUOMI_PROVIDER_<ID>_API_KEY` with
/// `<ID>` uppercased and non-alphanumeric runs mapped to `_`.
pub(crate) fn env_key_name(provider_id: &str) -> String {
    let sanitized: String = provider_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    format!("NUOMI_PROVIDER_{sanitized}_API_KEY")
}
