//! Single Role/Provider execution context materialization (module B).
//!
//! Bridges `resolve_agent` + `team_runner::materialize` into facade
//! `run_turn` consumable parameters.
//! SPEC: docs/specs/settings-integration/spec.md (AC1, AC3)
//! ADR-0049: binding resolution goes through `services::role_binding`.

use std::path::PathBuf;
use std::sync::Arc;

use crate::domain::AgentRefKind;
use crate::providers::{LlmProvider, SecretStore};
use crate::services::role_binding::{self, BindingError, BindingSource, ResolvedBinding};
use crate::services::{MaterializedProviders, ResolvedAgent};

use super::team_runner::materialize_with_mode;
use crate::{CoreError, CoreResult};

/// Role overlay parameters extracted from a [`crate::domain::Role`] and
/// applied before constructing the `LoopEngine` — system prompt 拼接 /
/// temperature 覆盖 / tool allowlist 过滤.  `None` field = no override.
#[derive(Debug, Clone)]
pub struct RoleOverlay {
    pub system_prompt: Option<String>,
    pub temperature: Option<f64>,
    /// Role-level output cap, applied through the same turn override as
    /// temperature so single-role chat matches the orchestrator topologies
    /// (ADR-0049 D6).
    pub max_tokens: Option<i64>,
    pub tool_allowlist: Vec<String>,
    pub role_id: Option<String>,
    pub memory_config: Option<crate::domain::RoleMemoryConfig>,
}

/// The execution context for a single-role turn: either a materialized
/// DB provider + optional role overlay, or env fallback (no DB config).
pub enum SingleRoleContext {
    Materialized {
        provider: Arc<dyn LlmProvider>,
        /// Catalog key actually used (ProviderConfig id or AgentProfile id).
        /// Diagnostics only — `provider.id()` is the protocol tag (ADR-0049 D13).
        provider_key: String,
        /// How the binding was resolved (diagnostics; ADR-0049 D13).
        binding_source: BindingSource,
        model: String,
        /// Role temperature suppressed the model-level reasoning level
        /// (ADR-0049 D7/Q2 observability).
        param_conflict: bool,
        /// Boxed to keep the enum compact (clippy::large_enum_variant).
        overlay: Option<Box<RoleOverlay>>,
        /// Non-fatal skip warnings collected during materialization.
        warnings: Vec<String>,
    },
    /// No DB provider could be used (DB has no provider config at all, or the
    /// role binds nothing and no default materialized). `warnings` carries
    /// any skip reasons so the caller can surface why DB config was ignored.
    EnvFallback { warnings: Vec<String> },
}

/// Materializes a single-role execution context from DB configuration.
///
/// Calls the existing team_runner::materialize (unchanged) to get all providers,
/// then resolves the binding for the resolved agent through `role_binding`.
/// Returns [`SingleRoleContext::EnvFallback`] when the DB has no provider
/// configs at all, or when the role binds nothing and no default exists.
/// An unresolvable binding is a hard [`CoreError::Binding`] (ADR-0049 D2) —
/// never a silent switch to another provider.
pub async fn materialize_single_role(
    db_path: Arc<str>,
    secrets: Arc<dyn SecretStore>,
    cwd: Option<PathBuf>,
    resolved: Option<&ResolvedAgent>,
) -> CoreResult<SingleRoleContext> {
    materialize_single_role_with_mode(db_path, secrets, cwd, resolved, false).await
}

/// Like materialize_single_role(), but builds CLI clients in one-shot
/// read-only mode. Used by AI commit generation so a coding agent cannot
/// modify the repository while producing a commit message.
pub async fn materialize_single_role_read_only(
    db_path: Arc<str>,
    secrets: Arc<dyn SecretStore>,
    cwd: Option<PathBuf>,
    resolved: Option<&ResolvedAgent>,
) -> CoreResult<SingleRoleContext> {
    materialize_single_role_with_mode(db_path, secrets, cwd, resolved, true).await
}

async fn materialize_single_role_with_mode(
    db_path: Arc<str>,
    secrets: Arc<dyn SecretStore>,
    cwd: Option<PathBuf>,
    resolved: Option<&ResolvedAgent>,
    read_only_cli: bool,
) -> CoreResult<SingleRoleContext> {
    tracing::info!(
        resolved_kind = ?resolved.map(|r| &r.kind),
        resolved_id = ?resolved.map(|r| r.id.as_str()),
        read_only_cli,
        "materialize_single_role: start",
    );
    let materialized = materialize_with_mode(db_path.clone(), secrets, cwd, read_only_cli).await?;

    // Env fallback is only for a DB with no provider configuration at all
    // (ADR-0011). When configs exist but were all skipped (no key / disabled),
    // fall through to the resolver so the caller gets the precise reason
    // instead of silently landing on the env provider (ADR-0049 D2).
    if materialized.default.is_none()
        && materialized.providers.is_empty()
        && materialized.skipped.is_empty()
    {
        tracing::warn!("materialize_single_role: EnvFallback (no providers, no default)");
        return Ok(SingleRoleContext::EnvFallback {
            warnings: Vec::new(),
        });
    }

    let warnings = materialized.warnings.clone();
    let selected = select_provider(&materialized, resolved, &db_path).await?;

    let Some(provider) = selected.provider else {
        tracing::warn!(
            has_default = materialized.default.is_some(),
            provider_count = materialized.providers.len(),
            skipped_count = materialized.skipped.len(),
            "materialize_single_role: EnvFallback (select_provider returned None)",
        );
        // Surface why DB providers were ignored (e.g. all disabled / missing
        // keys) so the silent switch to the env provider is observable.
        let mut fallback_warnings = warnings;
        if !materialized.skipped.is_empty() {
            let skipped: Vec<String> = materialized
                .skipped
                .iter()
                .map(|(id, reason)| format!("'{}': {:?}", id, reason))
                .collect();
            fallback_warnings.push(format!(
                "env fallback: configured providers were skipped ({})",
                skipped.join(", ")
            ));
        }
        return Ok(SingleRoleContext::EnvFallback {
            warnings: fallback_warnings,
        });
    };

    // The wire model id comes from the shared binding resolver (ADR-0049
    // D1/D3). An unbound role uses the default endpoint's resolved model; when
    // that is unknown too we fail loudly instead of sending the protocol tag
    // (`openai_compatible`) to the wire.
    let model = match selected.model {
        Some(model) if !model.is_empty() => model,
        _ => {
            tracing::warn!(
                provider_key = ?selected.key,
                "materialize_single_role: no model configured for the binding",
            );
            return Err(CoreError::Binding(BindingError::NoModel(
                selected.key.unwrap_or_else(|| "default".to_string()),
            )));
        }
    };
    // A catalog key is always present for resolver hits and for the default
    // fallback; the static label is a defensive last resort so a protocol tag
    // (`openai_compatible`) never leaks into diagnostics (ADR-0049 D13).
    let provider_key = selected.key.unwrap_or_else(|| "default".to_string());
    tracing::info!(
        provider_key = %provider_key,
        binding_source = selected.source.as_str(),
        wire_model = %model,
        has_overlay = selected.overlay.is_some(),
        warning_count = warnings.len(),
        "materialize_single_role: Materialized",
    );
    Ok(SingleRoleContext::Materialized {
        provider,
        provider_key,
        binding_source: selected.source,
        model,
        param_conflict: selected.param_conflict,
        overlay: selected.overlay.map(Box::new),
        warnings,
    })
}

/// Outcome of provider selection for one resolved agent.
struct Selected {
    provider: Option<Arc<dyn LlmProvider>>,
    overlay: Option<RoleOverlay>,
    /// Catalog key the provider was found under; `None` for the default fallback.
    key: Option<String>,
    source: BindingSource,
    /// Wire model id, already resolved by the shared binding resolver.
    model: Option<String>,
    /// Role temperature suppressed a model-level reasoning level.
    param_conflict: bool,
}

impl Selected {
    /// The role binds nothing (or no agent was resolved): the default
    /// endpoint applies (ADR-0011 fallback semantics, kept by ADR-0049 D2).
    fn default_fallback(
        materialized: &MaterializedProviders,
        overlay: Option<RoleOverlay>,
    ) -> Self {
        Self {
            provider: materialized.default.clone(),
            overlay,
            key: materialized.default_key.clone(),
            source: BindingSource::Default,
            model: materialized.default_model.clone(),
            param_conflict: false,
        }
    }

    fn from_binding(
        materialized: &MaterializedProviders,
        binding: ResolvedBinding,
        overlay: Option<RoleOverlay>,
        param_conflict: bool,
    ) -> Self {
        Self {
            provider: materialized.providers.get(&binding.key).cloned(),
            key: Some(binding.key),
            source: binding.source,
            model: Some(binding.model),
            param_conflict,
            overlay,
        }
    }
}

async fn select_provider(
    materialized: &MaterializedProviders,
    resolved: Option<&ResolvedAgent>,
    db_path: &Arc<str>,
) -> CoreResult<Selected> {
    match resolved {
        Some(r) => match r.kind {
            AgentRefKind::Role => select_for_role(materialized, &r.id, db_path).await,
            AgentRefKind::Cli => match role_binding::resolve_agent_profile(&r.id, materialized) {
                Ok(binding) => Ok(Selected::from_binding(materialized, binding, None, false)),
                Err(BindingError::NotBound) => Ok(Selected::default_fallback(materialized, None)),
                Err(error) => Err(CoreError::Binding(error)),
            },
        },
        None => Ok(Selected::default_fallback(materialized, None)),
    }
}

async fn select_for_role(
    materialized: &MaterializedProviders,
    role_id: &str,
    db_path: &Arc<str>,
) -> CoreResult<Selected> {
    let role = {
        let path = db_path.clone();
        let rid = role_id.to_string();
        tokio::task::spawn_blocking(move || -> Result<Option<crate::domain::Role>, CoreError> {
            let db = crate::store::Db::open(&path)?;
            Ok(crate::store::repos::roles::get(&db.0, &rid).ok())
        })
        .await
        .map_err(join_err)??
    };

    let Some(role) = role else {
        return Ok(Selected::default_fallback(materialized, None));
    };

    let memory_config = role
        .params
        .get("memory")
        .and_then(|v| serde_json::from_value::<crate::domain::RoleMemoryConfig>(v.clone()).ok());

    let overlay = RoleOverlay {
        system_prompt: role.system_prompt_override.clone(),
        temperature: role.temperature,
        max_tokens: role.max_tokens,
        tool_allowlist: role.tool_allowlist.clone(),
        role_id: Some(role_id.to_string()),
        memory_config,
    };

    match role_binding::resolve(&role, materialized) {
        Ok(binding) => {
            tracing::info!(
                role_id = %role_id,
                provider_key = %binding.key,
                binding_source = binding.source.as_str(),
                "select_for_role: resolved",
            );
            let param_conflict =
                role_binding::sampling_suppresses_model_reasoning(&role, &binding, materialized);
            Ok(Selected::from_binding(
                materialized,
                binding,
                Some(overlay),
                param_conflict,
            ))
        }
        Err(BindingError::NotBound) => {
            tracing::info!(
                role_id = %role_id,
                has_default = materialized.default.is_some(),
                "select_for_role: role binds nothing — default provider applies",
            );
            let mut selected = Selected::default_fallback(materialized, Some(overlay));
            if let (Some(key), Some(model)) = (
                materialized.default_key.as_deref(),
                materialized.default_model.as_deref(),
            ) {
                // ADR-0049 D7: the default binding can also suppress reasoning.
                selected.param_conflict = role_binding::sampling_suppresses_default_reasoning(
                    &role,
                    key,
                    model,
                    materialized,
                );
            }
            Ok(selected)
        }
        Err(error) => {
            tracing::warn!(role_id = %role_id, error = %error, "select_for_role: binding unresolved");
            Err(CoreError::Binding(error))
        }
    }
}

fn join_err(e: tokio::task::JoinError) -> CoreError {
    CoreError::Store(crate::store::StoreError::Sqlite(
        rusqlite::Error::ToSqlConversionFailure(Box::new(e)),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{ProviderConfig, ProviderProtocol, Role};
    use crate::providers::MemorySecretStore;
    use crate::store::migrations;
    use serde_json::json;

    fn provider_cfg(id: &str, keyring_ref: Option<&str>, master: bool) -> ProviderConfig {
        ProviderConfig {
            id: id.into(),
            name: id.into(),
            protocol: ProviderProtocol::OpenAiCompatible,
            base_url: "http://localhost:9/v1".into(),
            keyring_ref: keyring_ref.map(str::to_string),
            capabilities: vec![],
            is_master: master,
            params: json!({
                "settings": { "models": [
                    { "id": "test-model", "capabilities": ["reasoning"] }
                ] }
            }),
            created_at: 1,
            updated_at: 1,
        }
    }

    fn role(id: &str, provider_id: Option<&str>) -> Role {
        Role {
            id: id.into(),
            name: id.into(),
            provider_id: provider_id.map(str::to_string),
            provider_ids: vec![],
            system_prompt_override: Some("You are a coder.".into()),
            tool_allowlist: vec!["read".into(), "write".into()],
            required_capabilities: vec![],
            temperature: Some(0.1),
            max_tokens: None,
            params: json!({}),
            builtin: false,
            generated: false,
            ephemeral: false,
            source: None,
            created_at: 1,
            updated_at: 1,
        }
    }

    fn temp_db() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("s.db");
        let conn = rusqlite::Connection::open(&file).unwrap();
        migrations::run(&conn).unwrap();
        (dir, file)
    }

    #[tokio::test]
    async fn env_fallback_when_db_has_no_providers() {
        let (_dir, file) = temp_db();
        let secrets = Arc::new(MemorySecretStore::default());
        let db_path = Arc::from(file.to_string_lossy().to_string());
        let ctx = materialize_single_role(db_path, secrets, None, None)
            .await
            .unwrap();
        assert!(matches!(ctx, SingleRoleContext::EnvFallback { .. }));
    }

    #[tokio::test]
    async fn materialized_with_default_when_no_resolved_agent() {
        let (_dir, file) = temp_db();
        {
            let conn = rusqlite::Connection::open(&file).unwrap();
            crate::store::repos::providers::insert_provider(
                &conn,
                &provider_cfg("p1", Some("kr/p1"), true),
            )
            .unwrap();
        }
        let secrets = Arc::new(MemorySecretStore::default());
        secrets.set("kr/p1", "sk-test").await.unwrap();
        let db_path = Arc::from(file.to_string_lossy().to_string());
        let ctx = materialize_single_role(db_path, secrets, None, None)
            .await
            .unwrap();
        match ctx {
            SingleRoleContext::Materialized {
                provider,
                provider_key,
                binding_source,
                model,
                overlay,
                ..
            } => {
                assert_eq!(provider.id(), "openai_compatible");
                assert_eq!(provider_key, "p1");
                assert_eq!(binding_source, BindingSource::Default);
                assert_eq!(model, "test-model");
                assert!(overlay.is_none());
            }
            _ => panic!("expected Materialized"),
        }
    }

    #[tokio::test]
    async fn materialized_with_role_overlay() {
        let (_dir, file) = temp_db();
        {
            let conn = rusqlite::Connection::open(&file).unwrap();
            crate::store::repos::providers::insert_provider(
                &conn,
                &provider_cfg("p1", Some("kr/p1"), true),
            )
            .unwrap();
            crate::store::repos::roles::insert(&conn, &role("r1", Some("p1"))).unwrap();
        }
        let secrets = Arc::new(MemorySecretStore::default());
        secrets.set("kr/p1", "sk-test").await.unwrap();
        let db_path = Arc::from(file.to_string_lossy().to_string());
        let resolved = ResolvedAgent {
            kind: AgentRefKind::Role,
            id: "r1".into(),
            name: "r1".into(),
        };
        let ctx = materialize_single_role(db_path, secrets, None, Some(&resolved))
            .await
            .unwrap();
        match ctx {
            SingleRoleContext::Materialized {
                provider,
                provider_key,
                binding_source,
                model,
                overlay,
                ..
            } => {
                assert_eq!(provider.id(), "openai_compatible");
                assert_eq!(provider_key, "p1");
                assert_eq!(binding_source, BindingSource::RoleProviders);
                assert_eq!(model, "test-model");
                let ov = overlay.expect("should have overlay");
                assert_eq!(ov.system_prompt.as_deref(), Some("You are a coder."));
                assert_eq!(ov.temperature, Some(0.1));
                assert_eq!(
                    ov.tool_allowlist,
                    vec!["read".to_string(), "write".to_string()]
                );
            }
            _ => panic!("expected Materialized"),
        }
    }

    #[tokio::test]
    async fn role_resolves_provider_default_model_and_explicit_pin() {
        let (_dir, file) = temp_db();
        {
            let conn = rusqlite::Connection::open(&file).unwrap();
            let mut cfg = provider_cfg("p1", Some("kr/p1"), true);
            cfg.params = json!({
                "settings": { "default_model": "prov-default", "models": [
                    { "id": "prov-default", "capabilities": ["reasoning"] },
                    { "id": "prov-alt", "capabilities": ["reasoning"] }
                ] }
            });
            crate::store::repos::providers::insert_provider(&conn, &cfg).unwrap();
            let mut r = role("r1", Some("p1"));
            r.params = json!({});
            crate::store::repos::roles::insert(&conn, &r).unwrap();
            let mut pinned = role("r2", Some("p1"));
            pinned.params = json!({ "model_id": "prov-alt" });
            crate::store::repos::roles::insert(&conn, &pinned).unwrap();
        }
        let secrets = Arc::new(MemorySecretStore::default());
        secrets.set("kr/p1", "sk-test").await.unwrap();
        let db_path: Arc<str> = Arc::from(file.to_string_lossy().to_string());

        // Unpinned role → the provider's default_model.
        let ctx = materialize_single_role(
            db_path.clone(),
            secrets.clone(),
            None,
            Some(&ResolvedAgent {
                kind: AgentRefKind::Role,
                id: "r1".into(),
                name: "r1".into(),
            }),
        )
        .await
        .unwrap();
        match ctx {
            SingleRoleContext::Materialized { model, .. } => assert_eq!(model, "prov-default"),
            _ => panic!("expected Materialized"),
        }

        // Pinned role → params.model_id wins over the provider default.
        let ctx = materialize_single_role(
            db_path,
            secrets,
            None,
            Some(&ResolvedAgent {
                kind: AgentRefKind::Role,
                id: "r2".into(),
                name: "r2".into(),
            }),
        )
        .await
        .unwrap();
        match ctx {
            SingleRoleContext::Materialized { model, .. } => assert_eq!(model, "prov-alt"),
            _ => panic!("expected Materialized"),
        }
    }

    #[tokio::test]
    async fn role_not_found_degrades_to_no_overlay() {
        let (_dir, file) = temp_db();
        {
            let conn = rusqlite::Connection::open(&file).unwrap();
            crate::store::repos::providers::insert_provider(
                &conn,
                &provider_cfg("p1", Some("kr/p1"), true),
            )
            .unwrap();
        }
        let secrets = Arc::new(MemorySecretStore::default());
        secrets.set("kr/p1", "sk-test").await.unwrap();
        let db_path = Arc::from(file.to_string_lossy().to_string());
        let resolved = ResolvedAgent {
            kind: AgentRefKind::Role,
            id: "nonexistent".into(),
            name: "ghost".into(),
        };
        let ctx = materialize_single_role(db_path, secrets, None, Some(&resolved))
            .await
            .unwrap();
        match ctx {
            SingleRoleContext::Materialized { overlay, .. } => {
                assert!(overlay.is_none(), "Role not found → no overlay");
            }
            _ => panic!("expected Materialized"),
        }
    }

    #[tokio::test]
    async fn role_bound_to_keyless_provider_is_a_hard_binding_error() {
        let (_dir, file) = temp_db();
        {
            let conn = rusqlite::Connection::open(&file).unwrap();
            crate::store::repos::providers::insert_provider(
                &conn,
                &provider_cfg("p1", Some("kr/missing"), false),
            )
            .unwrap();
            crate::store::repos::roles::insert(&conn, &role("r1", Some("p1"))).unwrap();
        }
        let secrets = Arc::new(MemorySecretStore::default());
        let db_path = Arc::from(file.to_string_lossy().to_string());
        let resolved = ResolvedAgent {
            kind: AgentRefKind::Role,
            id: "r1".into(),
            name: "r1".into(),
        };
        let err = materialize_single_role(db_path, secrets, None, Some(&resolved))
            .await
            .err()
            .expect("must not silently fall back");
        assert!(
            matches!(
                &err,
                CoreError::Binding(BindingError::NoCredential(key)) if key == "p1"
            ),
            "unexpected: {err:?}"
        );
        assert!(err.to_string().contains("no API key"), "{err}");
    }
}
