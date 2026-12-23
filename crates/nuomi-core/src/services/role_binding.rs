//! Role → Provider / Agent Profile binding resolution (ADR-0049).
//!
//! Single choke point for the "which provider + model does this role talk to"
//! question. Every execution path (single-role chat, team pipelines/routers/
//! group chat, steward, capability router) resolves through here so the five
//! legacy readers of `provider_id` / `provider_ids` / `params.agent_profile_id`
//! / `params.model_id` cannot drift apart again.
//!
//! Pure functions over an already materialized catalog ([BindingCatalog]):
//! no DB, no keyring, no network. `NotBound` (the role binds nothing at all)
//! is the only error the caller may degrade to the default / env provider
//! (ADR-0011 fallback semantics); every other failure is a hard error that
//! names its exact reason.

use std::fmt;

use crate::domain::{Capability, Role};
use crate::providers::LlmProvider;

/// Why a provider id from the catalog could not be materialized.
///
/// Recorded by `team_runner::materialize` so the binding resolver can tell
/// "deleted" apart from "disabled" or "missing key" (ADR-0049 D2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderSkipReason {
    /// `settings.enabled = false` — the user switched the provider off.
    Disabled,
    /// `settings.auth_mode = bearer` and neither keyring nor env supplied a key.
    NoCredential,
    /// `settings.proxy` is unparseable (traffic must not silently go direct).
    BadProxy(String),
    /// A CLI agent profile could not be materialized (invalid command etc.).
    Unavailable(String),
}

/// Where the resolved binding came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingSource {
    /// A CLI Agent profile bound through `params.agent_profile_id`.
    RoleAgentProfile,
    /// A provider id from `provider_ids` (or the legacy `provider_id`).
    RoleProviders,
    /// The role binds nothing — the caller's default provider applies.
    Default,
}

impl BindingSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RoleAgentProfile => "role.agent_profile",
            Self::RoleProviders => "role.providers",
            Self::Default => "default",
        }
    }
}

/// Why a binding could not be resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BindingError {
    /// The role has no provider binding and no agent profile (degrade to default).
    NotBound,
    /// The bound id is not in the catalog at all (deleted / never existed).
    TargetMissing(String),
    /// The bound provider is disabled in Settings.
    Disabled(String),
    /// The bound provider needs a key (auth_mode = bearer) and has none.
    NoCredential(String),
    /// The bound provider exists but cannot be materialized (e.g. bad proxy).
    Unavailable { provider: String, detail: String },
    /// The bound provider has no configured model and the role pins none.
    NoModel(String),
    /// The role / steward pins a model the provider does not expose.
    ModelNotFound { provider: String, model: String },
    /// The resolved model does not cover the role's required capabilities.
    CapabilityMismatch {
        provider: String,
        model: String,
        missing: Vec<Capability>,
    },
    /// Multiple candidate bindings were tried and every one failed.
    CandidatesFailed(Vec<BindingError>),
}

impl BindingError {
    /// Stable IPC error code (frontend maps it to i18n).
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotBound => "role.binding_not_bound",
            Self::TargetMissing(_) => "role.binding_target_missing",
            Self::Disabled(_) => "role.binding_disabled",
            Self::NoCredential(_) => "role.binding_no_credential",
            Self::Unavailable { .. } => "role.binding_unavailable",
            Self::NoModel(_) => "role.binding_no_model",
            Self::ModelNotFound { .. } => "role.binding_model_not_found",
            Self::CapabilityMismatch { .. } => "role.binding_capability_mismatch",
            Self::CandidatesFailed(inner) => inner
                .first()
                .map(Self::code)
                .unwrap_or("role.binding_unavailable"),
        }
    }

    /// Structured payload for the IPC error details (best-effort, UI hints).
    pub fn details(&self) -> serde_json::Value {
        match self {
            Self::TargetMissing(provider)
            | Self::Disabled(provider)
            | Self::NoCredential(provider)
            | Self::NoModel(provider) => serde_json::json!({ "providerId": provider }),
            Self::Unavailable { provider, detail } => {
                serde_json::json!({ "providerId": provider, "detail": detail })
            }
            Self::ModelNotFound { provider, model } => {
                serde_json::json!({ "providerId": provider, "modelId": model })
            }
            Self::CapabilityMismatch {
                provider,
                model,
                missing,
            } => serde_json::json!({
                "providerId": provider,
                "modelId": model,
                "missingCapabilities": missing
                    .iter()
                    .map(|c| c.as_str())
                    .collect::<Vec<_>>(),
            }),
            Self::NotBound => serde_json::json!({}),
            Self::CandidatesFailed(inner) => {
                // Keep the first failure's fields at the top level for
                // compatibility, and expose every candidate's reason so the
                // UI is not misled by whichever candidate happened to be first.
                let mut map = serde_json::Map::new();
                if let Some(first) = inner.first() {
                    if let serde_json::Value::Object(obj) = first.details() {
                        map.extend(obj);
                    }
                }
                map.insert(
                    "candidates".into(),
                    serde_json::Value::Array(
                        inner
                            .iter()
                            .map(|error| {
                                serde_json::json!({
                                    "code": error.code(),
                                    "message": error.to_string(),
                                    "details": error.details(),
                                })
                            })
                            .collect(),
                    ),
                );
                serde_json::Value::Object(map)
            }
        }
    }
}

impl fmt::Display for BindingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotBound => write!(f, "role has no provider or agent profile bound"),
            Self::TargetMissing(key) => write!(f, "binding target '{key}' not found"),
            Self::Disabled(key) => write!(f, "binding target '{key}' is disabled in Settings"),
            Self::NoCredential(key) => {
                write!(f, "binding target '{key}' has no API key configured")
            }
            Self::Unavailable { provider, detail } => {
                write!(f, "binding target '{provider}' is unavailable: {detail}")
            }
            Self::NoModel(key) => write!(f, "binding target '{key}' has no model configured"),
            Self::ModelNotFound { provider, model } => write!(
                f,
                "model '{model}' is not configured on provider '{provider}'"
            ),
            Self::CapabilityMismatch {
                provider,
                model,
                missing,
            } => {
                let missing = missing
                    .iter()
                    .map(|c| c.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(
                    f,
                    "model '{model}' on provider '{provider}' does not cover required capabilities: {missing}"
                )
            }
            Self::CandidatesFailed(inner) => {
                let joined = inner
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("; ");
                write!(f, "{joined}")
            }
        }
    }
}

impl std::error::Error for BindingError {}

/// A successful binding: which catalog key to call and the wire model id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedBinding {
    pub source: BindingSource,
    /// Catalog key: ProviderConfig id or AgentProfile id.
    pub key: String,
    /// Wire model id. CLI agents ignore `ChatRequest.model`, so their value is
    /// the profile's `model_id` (or the profile id) for display only.
    pub model: String,
}

/// Read-only view of a materialized catalog (implemented by
/// [`crate::services::team_runner::MaterializedProviders`] and by the
/// orchestrator's `ProviderResolver`).
pub trait BindingCatalog {
    /// The callable client for `key`, when it was materialized.
    fn client(&self, key: &str) -> Option<&dyn LlmProvider>;
    /// Why a configured provider was skipped at materialization, if it was.
    fn skip_reason(&self, key: &str) -> Option<&ProviderSkipReason>;
    /// The resolved default model id for a materialized binding.
    fn model_id(&self, key: &str) -> Option<&str>;
    /// Configured model entries for a provider (ADR-0049 D8). `None` when the
    /// key is a CLI profile or the catalog carries no per-model metadata.
    fn model_entries(&self, key: &str) -> Option<&[crate::domain::ModelEntry]>;
}

impl BindingCatalog for crate::services::team_runner::MaterializedProviders {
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

/// Ordered candidate provider ids for a role: `provider_ids` in declared
/// order, then the legacy `provider_id` if it is not already in the list.
/// `agent_profile_id` (when present) is handled before this list.
pub fn candidate_provider_ids(role: &Role) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for id in &role.provider_ids {
        if !ids.contains(id) {
            ids.push(id.clone());
        }
    }
    if let Some(legacy) = role.provider_id.as_ref() {
        if !ids.contains(legacy) {
            ids.push(legacy.clone());
        }
    }
    ids
}

/// Reads `agent_profile_id` from a Role's params JSON.
pub fn read_agent_profile_id(role: &Role) -> Option<String> {
    read_agent_profile_id_value(&role.params)
}

/// Reads `agent_profile_id` from a raw params object.
pub fn read_agent_profile_id_value(params: &serde_json::Value) -> Option<String> {
    params
        .get("agent_profile_id")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
}

/// Reads the explicit `model_id` pin from a Role's params JSON.
pub fn read_model_id(role: &Role) -> Option<String> {
    read_model_id_value(&role.params)
}

/// Reads the explicit `model_id` pin from a raw params object.
pub fn read_model_id_value(params: &serde_json::Value) -> Option<String> {
    params
        .get("model_id")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
}

/// Resolves a role's binding against the materialized catalog.
///
/// Precedence (ADR-0049 D1):
/// 1. `params.agent_profile_id` — CLI Agent binding is an explicit choice and
///    wins over provider ids;
/// 2. `provider_ids` in order, then the legacy `provider_id`;
/// 3. nothing bound → [`BindingError::NotBound`] (caller may use default/env).
///
/// A present `agent_profile_id` short-circuits (CLI binding is an explicit
/// choice; its failure is reported as-is instead of trying providers). For
/// provider candidates every id is tried in order; the first one that
/// resolves wins, and when all fail the error carries each candidate's reason.
pub fn resolve<C: BindingCatalog + ?Sized>(
    role: &Role,
    catalog: &C,
) -> Result<ResolvedBinding, BindingError> {
    if let Some(profile_id) = read_agent_profile_id(role) {
        return resolve_agent_profile(&profile_id, catalog);
    }
    let ids = candidate_provider_ids(role);
    if ids.is_empty() {
        return Err(BindingError::NotBound);
    }
    let mut failures: Vec<BindingError> = Vec::new();
    for id in ids {
        match resolve_provider(&id, role, catalog) {
            Ok(binding) => return Ok(binding),
            Err(error) => failures.push(error),
        }
    }
    if failures.len() == 1 {
        match failures.into_iter().next() {
            Some(error) => Err(error),
            None => Err(BindingError::NotBound),
        }
    } else {
        Err(BindingError::CandidatesFailed(failures))
    }
}

/// True when a role's explicit sampling override (temperature) coexists with
/// a model-level reasoning level — the request decorator keeps the sampling
/// and drops the reasoning level (ADR-0049 D7/Q2: keep priority, but make the
/// suppression observable). Callers surface `provider.param_conflict`.
pub fn sampling_suppresses_model_reasoning<C: BindingCatalog + ?Sized>(
    role: &Role,
    binding: &ResolvedBinding,
    catalog: &C,
) -> bool {
    role.temperature.is_some()
        && catalog
            .model_entries(&binding.key)
            .and_then(|entries| entries.iter().find(|m| m.id == binding.model))
            .is_some_and(|m| m.reasoning_effort.is_some())
}

/// Same D7 conflict check for a role that binds nothing (`NotBound`) and
/// therefore runs on the default provider/model binding.
pub fn sampling_suppresses_default_reasoning<C: BindingCatalog + ?Sized>(
    role: &Role,
    default_key: &str,
    default_model: &str,
    catalog: &C,
) -> bool {
    role.temperature.is_some()
        && catalog
            .model_entries(default_key)
            .and_then(|entries| entries.iter().find(|m| m.id == default_model))
            .is_some_and(|m| m.reasoning_effort.is_some())
}

/// Resolves a CLI Agent profile id directly (for participants whose ref is a
/// CLI profile rather than a role).
pub fn resolve_agent_profile<C: BindingCatalog + ?Sized>(
    profile_id: &str,
    catalog: &C,
) -> Result<ResolvedBinding, BindingError> {
    if catalog.client(profile_id).is_none() {
        return Err(missing_reason(profile_id, catalog));
    }
    let model = catalog
        .model_id(profile_id)
        .map(str::to_string)
        .unwrap_or_else(|| profile_id.to_string());
    Ok(ResolvedBinding {
        source: BindingSource::RoleAgentProfile,
        key: profile_id.to_string(),
        model,
    })
}

fn resolve_provider<C: BindingCatalog + ?Sized>(
    provider_id: &str,
    role: &Role,
    catalog: &C,
) -> Result<ResolvedBinding, BindingError> {
    let Some(client) = catalog.client(provider_id) else {
        return Err(missing_reason(provider_id, catalog));
    };
    if client.is_cli_agent() {
        let model = catalog
            .model_id(provider_id)
            .map(str::to_string)
            .unwrap_or_else(|| provider_id.to_string());
        return Ok(ResolvedBinding {
            source: BindingSource::RoleProviders,
            key: provider_id.to_string(),
            model,
        });
    }
    let entries = catalog.model_entries(provider_id).unwrap_or(&[]);
    // ADR-0049 D8/D9: a pin is checked against the provider's declared model
    // list (when it declares one); a stale pin never reaches the wire.
    let (model, entry) = match read_model_id(role) {
        Some(pin) => {
            if entries.is_empty() {
                (pin, None)
            } else {
                let Some(entry) = entries.iter().find(|m| m.id == pin) else {
                    return Err(BindingError::ModelNotFound {
                        provider: provider_id.to_string(),
                        model: pin,
                    });
                };
                (pin, Some(entry))
            }
        }
        None => {
            let model = catalog
                .model_id(provider_id)
                .map(str::to_string)
                .filter(|m| !m.trim().is_empty())
                .ok_or_else(|| BindingError::NoModel(provider_id.to_string()))?;
            let entry = entries.iter().find(|m| m.id == model);
            (model, entry)
        }
    };
    // ADR-0049 D8: capability coverage is judged on the resolved model's own
    // capabilities, not the provider-wide union.
    if let Some(entry) = entry {
        let missing: Vec<Capability> = role
            .required_capabilities
            .iter()
            .filter(|required| !entry.capabilities.contains(required))
            .copied()
            .collect();
        if !missing.is_empty() {
            return Err(BindingError::CapabilityMismatch {
                provider: provider_id.to_string(),
                model,
                missing,
            });
        }
    }
    Ok(ResolvedBinding {
        source: BindingSource::RoleProviders,
        key: provider_id.to_string(),
        model,
    })
}

fn missing_reason<C: BindingCatalog + ?Sized>(key: &str, catalog: &C) -> BindingError {
    match catalog.skip_reason(key) {
        Some(ProviderSkipReason::Disabled) => BindingError::Disabled(key.to_string()),
        Some(ProviderSkipReason::NoCredential) => BindingError::NoCredential(key.to_string()),
        Some(ProviderSkipReason::BadProxy(detail))
        | Some(ProviderSkipReason::Unavailable(detail)) => BindingError::Unavailable {
            provider: key.to_string(),
            detail: detail.clone(),
        },
        None => BindingError::TargetMissing(key.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Arc;

    use crate::providers::FakeLlm;

    struct Catalog {
        clients: HashMap<String, Arc<dyn LlmProvider>>,
        skipped: HashMap<String, ProviderSkipReason>,
        models: HashMap<String, String>,
        entries: HashMap<String, Vec<crate::domain::ModelEntry>>,
    }

    impl Catalog {
        fn new() -> Self {
            Self {
                clients: HashMap::new(),
                skipped: HashMap::new(),
                models: HashMap::new(),
                entries: HashMap::new(),
            }
        }
        fn with_entries(mut self, id: &str, entries: Vec<crate::domain::ModelEntry>) -> Self {
            self.entries.insert(id.into(), entries);
            self
        }
        fn with(mut self, id: &str, model: Option<&str>) -> Self {
            self.clients
                .insert(id.into(), Arc::new(FakeLlm::new(id, vec![])));
            if let Some(m) = model {
                self.models.insert(id.into(), m.into());
            }
            self
        }
        fn skipped(mut self, id: &str, reason: ProviderSkipReason) -> Self {
            self.skipped.insert(id.into(), reason);
            self
        }
    }

    impl BindingCatalog for Catalog {
        fn client(&self, key: &str) -> Option<&dyn LlmProvider> {
            self.clients.get(key).map(|c| c.as_ref())
        }
        fn skip_reason(&self, key: &str) -> Option<&ProviderSkipReason> {
            self.skipped.get(key)
        }
        fn model_id(&self, key: &str) -> Option<&str> {
            self.models.get(key).map(String::as_str)
        }
        fn model_entries(&self, key: &str) -> Option<&[crate::domain::ModelEntry]> {
            self.entries.get(key).map(Vec::as_slice)
        }
    }

    fn role(providers: &[&str], legacy: Option<&str>, params: serde_json::Value) -> Role {
        Role {
            id: "r1".into(),
            name: "r1".into(),
            provider_id: legacy.map(str::to_string),
            provider_ids: providers.iter().map(|s| s.to_string()).collect(),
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

    #[test]
    fn unbound_role_is_not_bound() {
        let catalog = Catalog::new().with("p1", Some("m1"));
        assert_eq!(
            resolve(&role(&[], None, serde_json::json!({})), &catalog),
            Err(BindingError::NotBound)
        );
    }

    #[test]
    fn provider_ids_order_wins_and_legacy_is_appended() {
        let catalog = Catalog::new().with("p1", Some("m1")).with("p2", Some("m2"));
        let r = role(&["p2"], Some("p1"), serde_json::json!({}));
        let got = resolve(&r, &catalog).expect("resolves");
        assert_eq!(got.key, "p2");
        assert_eq!(got.model, "m2");
        assert_eq!(got.source, BindingSource::RoleProviders);
    }

    #[test]
    fn first_available_candidate_wins_and_reasons_are_collected() {
        let catalog = Catalog::new()
            .with("p2", Some("m2"))
            .skipped("p1", ProviderSkipReason::NoCredential)
            .skipped("p3", ProviderSkipReason::Disabled);
        let r = role(&["p1", "p2", "p3"], None, serde_json::json!({}));
        let got = resolve(&r, &catalog).expect("p2 available");
        assert_eq!(got.key, "p2");

        let only_bad = Catalog::new()
            .skipped("p1", ProviderSkipReason::NoCredential)
            .skipped("p3", ProviderSkipReason::Disabled);
        let err = resolve(&role(&["p1", "p3"], None, serde_json::json!({})), &only_bad)
            .expect_err("both fail");
        match err {
            BindingError::CandidatesFailed(inner) => {
                assert_eq!(inner.len(), 2);
                assert_eq!(inner[0].code(), "role.binding_no_credential");
                assert_eq!(inner[1].code(), "role.binding_disabled");
            }
            other => panic!("expected CandidatesFailed, got {other:?}"),
        }
    }

    #[test]
    fn pin_overrides_provider_default_and_unknown_pin_is_model_not_found_later() {
        let catalog = Catalog::new().with("p1", Some("m1"));
        let r = role(&["p1"], None, serde_json::json!({ "model_id": "pinned" }));
        assert_eq!(resolve(&r, &catalog).expect("ok").model, "pinned");
    }

    #[test]
    fn missing_provider_without_model_is_no_model() {
        let catalog = Catalog::new().with("p1", None);
        assert_eq!(
            resolve(&role(&["p1"], None, serde_json::json!({})), &catalog),
            Err(BindingError::NoModel("p1".into()))
        );
    }

    #[test]
    fn agent_profile_wins_over_provider_ids() {
        let catalog = Catalog::new().with("cli-1", None).with("p1", Some("m1"));
        let r = role(
            &["p1"],
            None,
            serde_json::json!({ "agent_profile_id": "cli-1" }),
        );
        let got = resolve(&r, &catalog).expect("cli wins");
        assert_eq!(got.key, "cli-1");
        assert_eq!(got.source, BindingSource::RoleAgentProfile);
    }

    #[test]
    fn deleted_target_is_target_missing() {
        let catalog = Catalog::new().with("p1", Some("m1"));
        let err =
            resolve(&role(&["ghost"], None, serde_json::json!({})), &catalog).expect_err("missing");
        assert_eq!(err, BindingError::TargetMissing("ghost".into()));
        assert_eq!(err.code(), "role.binding_target_missing");
    }

    #[test]
    fn bad_proxy_surfaces_as_unavailable() {
        let catalog = Catalog::new().skipped("p1", ProviderSkipReason::BadProxy("bad url".into()));
        let err = resolve(&role(&["p1"], None, serde_json::json!({})), &catalog)
            .expect_err("unavailable");
        assert_eq!(err.code(), "role.binding_unavailable");
        assert!(err.to_string().contains("bad url"));
    }

    fn entry(id: &str, caps: &[Capability]) -> crate::domain::ModelEntry {
        crate::domain::ModelEntry::with_caps(id, caps)
    }

    #[test]
    fn pinned_model_not_on_provider_is_model_not_found() {
        let catalog = Catalog::new()
            .with("p1", Some("m1"))
            .with_entries("p1", vec![entry("m1", &[Capability::Reasoning])]);
        let r = role(&["p1"], None, serde_json::json!({ "model_id": "ghost" }));
        let err = resolve(&r, &catalog).expect_err("stale pin");
        assert_eq!(err.code(), "role.binding_model_not_found");
        assert_eq!(
            err,
            BindingError::ModelNotFound {
                provider: "p1".into(),
                model: "ghost".into()
            }
        );
    }

    #[test]
    fn capability_is_checked_on_the_resolved_model_not_the_provider_union() {
        let catalog = Catalog::new().with("p1", Some("text")).with_entries(
            "p1",
            vec![
                entry("text", &[Capability::Reasoning]),
                entry("vision", &[Capability::Reasoning, Capability::Image]),
            ],
        );
        let mut r = role(&["p1"], None, serde_json::json!({ "model_id": "text" }));
        r.required_capabilities = vec![Capability::Reasoning, Capability::Image];
        let err = resolve(&r, &catalog).expect_err("text model lacks image");
        match err {
            BindingError::CapabilityMismatch { model, missing, .. } => {
                assert_eq!(model, "text");
                assert_eq!(missing, vec![Capability::Image]);
            }
            other => panic!("expected CapabilityMismatch, got {other:?}"),
        }
        r.params = serde_json::json!({ "model_id": "vision" });
        assert!(
            resolve(&r, &catalog).is_ok(),
            "vision model satisfies the role"
        );
    }

    #[test]
    fn candidate_provider_ids_dedups_and_appends_legacy() {
        let r = role(&["p1", "p1"], Some("p2"), serde_json::json!({}));
        assert_eq!(
            candidate_provider_ids(&r),
            vec!["p1".to_string(), "p2".to_string()]
        );
        let legacy_only = role(&[], Some("p9"), serde_json::json!({}));
        assert_eq!(candidate_provider_ids(&legacy_only), vec!["p9".to_string()]);
    }
}
