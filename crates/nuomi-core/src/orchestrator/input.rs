//! Shared inputs for orchestrator executors: team run input + provider resolution.

use std::collections::HashMap;
use std::sync::Arc;

use crate::domain::{Role, Team};
use crate::providers::{ChatResponse, LlmProvider};
use crate::services::role_binding::{self, BindingCatalog, BindingError, ProviderSkipReason};

/// A CLI Agent session handle observed during a team run (ADR 0012 D8): the
/// member role that spoke, the agent profile it was bound to, and the CLI
/// session id its client reported. team_runner upserts these into
/// `session_cli_handles` at run settlement so later runs resume each
/// member's own CLI session.
#[derive(Debug, Clone)]
pub struct RecordedCliHandle {
    pub role_id: String,
    pub agent_profile_id: String,
    pub cli_session_id: String,
}

/// Extracts a [`RecordedCliHandle`] from one member's response when the
/// response carries a CLI session id AND the role is bound to an agent
/// profile (the two always co-occur — only `CliAgentClient` reports one).
/// Shared by all three topology executors.
pub fn recorded_cli_handle(role: &Role, response: &ChatResponse) -> Option<RecordedCliHandle> {
    let cli_session_id = response.cli_session_id.clone()?;
    let agent_profile_id = role
        .params
        .get("agent_profile_id")
        .and_then(serde_json::Value::as_str)?
        .to_string();
    Some(RecordedCliHandle {
        role_id: role.id.clone(),
        agent_profile_id,
        cli_session_id,
    })
}

/// Everything an executor needs to drive one team run over one session.
#[derive(Debug, Clone)]
pub struct TeamRunInput {
    pub session_id: String,
    pub task: String,
    pub roles: Vec<Role>,
    pub team: Team,
    /// Run-level fallback model id (the default endpoint's resolved model).
    /// Used only for roles that bind nothing at all (`NotBound`) — bound
    /// roles resolve their model through [`ProviderResolver::model_for`]
    /// (ADR-0049 D1). Empty when the default endpoint has no configured
    /// model: an unbound role then fails fast instead of sending a
    /// placeholder id to the wire.
    pub model: String,
    /// The workspace this run belongs to (for parallel-run isolation).
    /// `None` means the run is not bound to any workspace (legacy/CLI path).
    pub workspace_id: Option<String>,
    /// Resume handles for CLI-Agent members (ADR 0012 D8): role_id → the
    /// CLI session id persisted from that member's previous run. Loaded by
    /// team_runner before dispatch; non-CLI providers ignore the field.
    pub cli_handles: HashMap<String, String>,
}

impl TeamRunInput {
    /// Looks up a member role by id.
    pub fn role(&self, role_id: &str) -> Option<&Role> {
        self.roles.iter().find(|r| r.id == role_id)
    }

    /// Resolves a member role by id or fails with [`super::OrchestratorError::MemberNotFound`].
    pub fn require_role(&self, role_id: &str) -> Result<&Role, super::OrchestratorError> {
        self.role(role_id)
            .ok_or_else(|| super::OrchestratorError::MemberNotFound {
                team: self.team.name.clone(),
                member: role_id.to_string(),
            })
    }
}

/// `provider_id → client` map plus the catalog metadata needed to resolve a
/// role's binding (ADR-0049 D1). Executors never see concrete vendor clients.
pub struct ProviderResolver {
    providers: HashMap<String, Arc<dyn LlmProvider>>,
    default: Arc<dyn LlmProvider>,
    skipped: HashMap<String, ProviderSkipReason>,
    models: HashMap<String, String>,
    model_entries: HashMap<String, Vec<crate::domain::ModelEntry>>,
    default_model: Option<String>,
}

impl ProviderResolver {
    pub fn new(default: Arc<dyn LlmProvider>) -> Self {
        Self {
            providers: HashMap::new(),
            default,
            skipped: HashMap::new(),
            models: HashMap::new(),
            model_entries: HashMap::new(),
            default_model: None,
        }
    }

    /// Builder-style registration of a named provider client.
    pub fn with(mut self, provider_id: impl Into<String>, provider: Arc<dyn LlmProvider>) -> Self {
        self.providers.insert(provider_id.into(), provider);
        self
    }

    /// Registers the resolved default model id for one binding key.
    pub fn with_model(mut self, provider_id: impl Into<String>, model: impl Into<String>) -> Self {
        self.models.insert(provider_id.into(), model.into());
        self
    }

    /// Registers the catalog's per-key model map (usually materialized).
    pub fn with_models(mut self, models: HashMap<String, String>) -> Self {
        self.models = models;
        self
    }

    /// Registers why configured providers were skipped at materialization.
    pub fn with_skipped(mut self, skipped: HashMap<String, ProviderSkipReason>) -> Self {
        self.skipped = skipped;
        self
    }

    /// Registers per-provider declared model entries (ADR-0049 D8).
    pub fn with_model_entries(
        mut self,
        model_entries: HashMap<String, Vec<crate::domain::ModelEntry>>,
    ) -> Self {
        self.model_entries = model_entries;
        self
    }

    /// Registers the default endpoint's resolved model id.
    pub fn with_default_model(mut self, model: Option<String>) -> Self {
        self.default_model = model;
        self
    }

    /// The client a role should talk to (ADR-0049 D1/D2).
    ///
    /// - resolvable binding → that provider (first available candidate);
    /// - `NotBound` (role binds nothing) → the default provider;
    /// - anything else → a hard [`OrchestratorError::Binding`] with the exact
    ///   reason — never a silent switch to another vendor.
    pub fn resolve(&self, role: &Role) -> Result<Arc<dyn LlmProvider>, super::OrchestratorError> {
        match role_binding::resolve(role, self) {
            Ok(binding) => {
                self.providers
                    .get(&binding.key)
                    .cloned()
                    .ok_or(super::OrchestratorError::Binding(
                        BindingError::TargetMissing(binding.key),
                    ))
            }
            Err(BindingError::NotBound) => Ok(self.default.clone()),
            Err(error) => Err(super::OrchestratorError::Binding(error)),
        }
    }

    /// The wire model id for a role's outbound request (ADR-0049 D1/D2/D3).
    ///
    /// `fallback` is the run-level model (the default endpoint's resolved
    /// model) and applies only to `NotBound` roles. An unbound role with no
    /// default model is a hard error rather than a protocol-tag placeholder.
    pub fn model_for(
        &self,
        fallback: &str,
        role: &Role,
    ) -> Result<String, super::OrchestratorError> {
        match role_binding::resolve(role, self) {
            Ok(binding) => Ok(binding.model),
            Err(BindingError::NotBound) => {
                if let Some(model) = self.default_model.as_deref().filter(|m| !m.is_empty()) {
                    return Ok(model.to_string());
                }
                if fallback.is_empty() {
                    return Err(super::OrchestratorError::Binding(BindingError::NoModel(
                        "default".to_string(),
                    )));
                }
                Ok(fallback.to_string())
            }
            Err(error) => Err(super::OrchestratorError::Binding(error)),
        }
    }
}

impl BindingCatalog for ProviderResolver {
    fn client(&self, key: &str) -> Option<&dyn LlmProvider> {
        self.providers.get(key).map(|provider| provider.as_ref())
    }

    fn skip_reason(&self, key: &str) -> Option<&ProviderSkipReason> {
        self.skipped.get(key)
    }

    fn model_id(&self, key: &str) -> Option<&str> {
        self.models.get(key).map(String::as_str)
    }

    fn model_entries(&self, key: &str) -> Option<&[crate::domain::ModelEntry]> {
        self.model_entries.get(key).map(Vec::as_slice)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::new_id;
    use crate::providers::FakeLlm;

    fn role(
        provider_id: Option<String>,
        provider_ids: Vec<String>,
        params: serde_json::Value,
    ) -> Role {
        Role {
            id: new_id(),
            name: "r".into(),
            provider_id,
            provider_ids,
            system_prompt_override: None,
            tool_allowlist: vec![],
            required_capabilities: vec![],
            temperature: None,
            max_tokens: None,
            params,
            builtin: false,
            generated: false,
            ephemeral: false,
            source: None,
            created_at: 0,
            updated_at: 0,
        }
    }

    fn resolver() -> ProviderResolver {
        let pinned = Arc::new(FakeLlm::new("pinned", vec![])) as Arc<dyn LlmProvider>;
        let fallback = Arc::new(FakeLlm::new("default", vec![])) as Arc<dyn LlmProvider>;
        ProviderResolver::new(fallback)
            .with("p1", pinned)
            .with_model("p1", "m1")
            .with_default_model(Some("default-model".into()))
    }

    #[test]
    fn resolve_prefers_pinned_provider_and_unbound_falls_back_to_default() {
        let resolver = resolver();
        assert_eq!(
            resolver
                .resolve(&role(Some("p1".into()), vec![], serde_json::json!({})))
                .expect("pinned")
                .id(),
            "pinned"
        );
        assert_eq!(
            resolver
                .resolve(&role(None, vec![], serde_json::json!({})))
                .expect("default")
                .id(),
            "default"
        );
    }

    #[test]
    fn unknown_pinned_provider_is_a_hard_binding_error() {
        let resolver = resolver();
        let err =
            match resolver.resolve(&role(Some("missing".into()), vec![], serde_json::json!({}))) {
                Err(error) => error,
                Ok(_) => panic!("must not silently switch vendor"),
            };
        assert!(matches!(err, super::super::OrchestratorError::Binding(_)));
    }

    #[test]
    fn model_for_reads_pinned_model_and_default_for_unbound() {
        let resolver = resolver();
        let bound = role(Some("p1".into()), vec![], serde_json::json!({}));
        assert_eq!(resolver.model_for("run-model", &bound).expect("ok"), "m1");
        let unbound = role(None, vec![], serde_json::json!({}));
        assert_eq!(
            resolver.model_for("run-model", &unbound).expect("ok"),
            "default-model"
        );
    }

    #[test]
    fn provider_ids_multi_binding_falls_through_first_available() {
        let resolver = resolver();
        let r = role(
            None,
            vec!["missing".into(), "p1".into()],
            serde_json::json!({}),
        );
        assert_eq!(resolver.resolve(&r).expect("p1").id(), "pinned");
    }
}
