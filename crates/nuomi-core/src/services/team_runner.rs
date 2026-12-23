//! TeamRunner service (M-TEAM1 Wave2): the DB-backed execution surface for
//! Teams.
//!
//! [`materialize`] turns persisted configuration into live clients —
//! `provider_configs` rows become OpenAI-/Anthropic-compatible HTTP clients
//! (API keys fetched from the given [`SecretStore`] via `keyring_ref`) and
//! enabled `agent_profiles` rows become [`CliAgentClient`]s. [`run_team`]
//! then loads a team plus its member roles from SQLite, wires a
//! [`ProviderResolver`] and dispatches to the topology's orchestrator
//! executor (pipeline / router / group chat). All SQLite access runs inside
//! `spawn_blocking`, mirroring `orchestrator::whiteboard`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::Value;

use super::role_binding::{BindingError, ProviderSkipReason};
use crate::adapters::CliAgentClient;
use crate::domain::{AgentProfile, ProviderConfig, ProviderProtocol, Role, Team, TeamTopology};
use crate::harness::EventBus;
use crate::orchestrator::{
    GroupChatExecutor, LlmSelector, OrchestratorError, PipelineExecutor, ProviderResolver,
    RoundRobinSelector, RouterExecutor, SpeakerSelector, TeamRunInput, WhiteBoardService,
};
use crate::plugins::MemoryService;
use crate::providers::secrets::{env_key_name, resolve_api_key};
use crate::providers::{
    sensenova_base_url, AnthropicCompatibleClient, LlmProvider, OpenAiCompatibleClient, SecretStore,
};
use crate::store::{migrations, repos, Db, StoreError};
use crate::{CoreError, CoreResult};

/// Every client materialized from the database for one run.
pub struct MaterializedProviders {
    /// Keyed by provider id (LLM endpoints) or agent-profile id (CLI agents);
    /// `Role.provider_id` may point at either kind of key.
    pub providers: HashMap<String, Arc<dyn LlmProvider>>,
    /// Keyed like `providers`: the model id an outbound request should carry
    /// for that binding. HTTP providers resolve `settings.default_model`
    /// then the first configured model; CLI profiles carry their own
    /// `model_id` (informational — the CLI client ignores `ChatRequest.model`).
    /// Entries are omitted when no model id is knowable.
    pub models: HashMap<String, String>,
    /// Master provider if any config is flagged master, else the first
    /// provider in list order; `None` when no provider config exists at all
    /// (the caller decides what that means).
    pub default: Option<Arc<dyn LlmProvider>>,
    /// The resolved model id for [`MaterializedProviders::default`], when the
    /// default is an HTTP provider with at least one configured model.
    pub default_model: Option<String>,
    /// Catalog key of [`MaterializedProviders::default`] (ProviderConfig id or
    /// AgentProfile id); `None` when no default exists. Diagnostics only
    /// (ADR-0049 D13) — `LlmProvider::id()` returns the protocol tag.
    pub default_key: Option<String>,
    /// Non-fatal skip reasons collected while materializing.
    pub warnings: Vec<String>,
    /// Configured providers / agent profiles that were not materialized and
    /// why (ADR-0049 D2/D5): keys are ProviderConfig ids or AgentProfile ids.
    pub skipped: HashMap<String, ProviderSkipReason>,
    /// Per-provider declared model entries (cloned from `settings.models`) so
    /// the binding resolver can validate pins and per-model capabilities
    /// without touching the DB (ADR-0049 D8/D9). CLI profiles are absent.
    pub model_entries: HashMap<String, Vec<crate::domain::ModelEntry>>,
}

/// End state of one team run.
#[derive(Debug, Clone)]
pub struct TeamRunOutcome {
    /// Pipeline: last member's output; router: the routed member's output;
    /// group chat: the last utterance (empty when none happened).
    pub final_output: String,
    /// True when the run finished deterministically (pipeline/router) or the
    /// group chat ended via its convergence signal rather than the round cap.
    pub converged: bool,
    /// Executed turns: pipeline stages / 1 for router / discussion rounds.
    pub rounds: usize,
    /// CLI Agent session handles observed during the run (ADR 0012 D8) —
    /// upserted into `session_cli_handles` at run settlement so later runs
    /// resume each member's own CLI session.
    pub cli_handles: Vec<crate::orchestrator::RecordedCliHandle>,
}

/// Builds every usable client from `provider_configs` + enabled
/// `agent_profiles`.
///
/// - Provider configs become protocol-specific HTTP clients; the API key is
///   fetched from `secrets` via `keyring_ref`. A missing reference or an
///   unreachable secret skips the entry with a collected warning instead of
///   failing the whole materialization.
/// - Enabled CLI profiles become [`CliAgentClient`]s whose allowlist is their
///   own command basename (explicit user configuration = self authorization).
///   `cwd` seeds each client's default working directory.
pub async fn materialize(
    db_path: Arc<str>,
    secrets: Arc<dyn SecretStore>,
    cwd: Option<PathBuf>,
) -> Result<MaterializedProviders, CoreError> {
    materialize_with_mode(db_path, secrets, cwd, false).await
}

/// Like materialize(), but builds every CLI client in one-shot read-only
/// mode. Used by non-interactive surfaces (AI commit generation) that must
/// not let a coding agent write to the repository.
pub async fn materialize_with_mode(
    db_path: Arc<str>,
    secrets: Arc<dyn SecretStore>,
    cwd: Option<PathBuf>,
    read_only_cli: bool,
) -> Result<MaterializedProviders, CoreError> {
    let (configs, profiles) = read_catalog(db_path).await?;

    let mut providers: HashMap<String, Arc<dyn LlmProvider>> = HashMap::new();
    let mut models: HashMap<String, String> = HashMap::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut skipped: HashMap<String, ProviderSkipReason> = HashMap::new();
    let mut model_entries: HashMap<String, Vec<crate::domain::ModelEntry>> = HashMap::new();
    let mut default: Option<Arc<dyn LlmProvider>> = None;
    let mut default_model: Option<String> = None;
    let mut default_key: Option<String> = None;

    for config in &configs {
        let settings = crate::domain::entities::ProviderSettings::from_params(&config.params);
        // ADR-0049 D5: a disabled provider is not materialized — the same
        // semantics as pool::warm and capability_router::pick_provider.
        if !settings.enabled {
            skipped.insert(config.id.clone(), ProviderSkipReason::Disabled);
            continue;
        }
        let Some(api_key) = resolve_api_key(&secrets, config).await else {
            skipped.insert(config.id.clone(), ProviderSkipReason::NoCredential);
            warnings.push(format!(
                "provider '{}' skipped: no api key via keyring_ref {:?} or env {}",
                config.name,
                config.keyring_ref,
                env_key_name(&config.id)
            ));
            continue;
        };
        // Per-provider proxy (settings.proxy): a dedicated pool routed through
        // it. An unparseable proxy skips the provider — silently falling back
        // to a direct connection would leak traffic the user wanted proxied.
        let http = match crate::providers::pool::client_for_endpoint(settings.proxy.as_deref()) {
            Ok(http) => http,
            Err(e) => {
                skipped.insert(
                    config.id.clone(),
                    ProviderSkipReason::BadProxy(e.to_string()),
                );
                warnings.push(format!("provider '{}' skipped: {e}", config.name));
                continue;
            }
        };
        // The wire model id for this endpoint: default_model > models[0].
        // A provider without any configured model stays usable for
        // capability routing but carries no model id — callers fall back
        // (steward treats it as unbound).
        let resolved_model = settings.resolve_model();
        if resolved_model.is_none() {
            warnings.push(format!(
                "provider '{}' has no model configured (settings.default_model / settings.models are empty); requests cannot carry a model id",
                config.name
            ));
        }
        let client: Arc<dyn LlmProvider> = match config.protocol {
            ProviderProtocol::OpenAiCompatible => Arc::new(
                OpenAiCompatibleClient::new(config.base_url.clone(), api_key)
                    .with_http_client(http),
            ),
            ProviderProtocol::AnthropicCompatible => Arc::new(
                AnthropicCompatibleClient::new(config.base_url.clone(), api_key)
                    .with_http_client(http),
            ),
            ProviderProtocol::SenseNova => Arc::new(
                OpenAiCompatibleClient::new(sensenova_base_url(&config.base_url), api_key)
                    .with_http_client(http),
            ),
        };
        // Apply per-model hyperparams/reasoning level at the request boundary
        // (explicit Role/caller values still take precedence; unsupported
        // reasoning levels are filtered against this provider's capability set).
        let supported_efforts = settings.effective_reasoning_efforts(config.protocol);
        let client =
            crate::providers::wrap_with_model_defaults(client, &settings, &supported_efforts);
        // Master wins over list order; otherwise the first entry sticks.
        if config.is_master || default.is_none() {
            default = Some(client.clone());
            default_model = resolved_model.clone();
            default_key = Some(config.id.clone());
        }
        if !settings.models.is_empty() {
            // ADR-0049 D8 + back-compat: provider-level capability tags still
            // apply to every model of the endpoint (they were the only
            // capability source before per-model entries).
            let legacy_caps: Vec<crate::domain::Capability> = config
                .capabilities
                .iter()
                .filter_map(|tag| crate::domain::Capability::parse(tag))
                .collect();
            let entries: Vec<_> = settings
                .models
                .iter()
                .cloned()
                .map(|mut entry| {
                    // Legacy plain-string entries carry no per-model tags; give
                    // them the provider-level tags. Explicit entries stay
                    // strictly per-model (ADR-0049 D8).
                    if crate::domain::entities::is_legacy_model_id(&config.params, &entry.id) {
                        for cap in &legacy_caps {
                            if !entry.capabilities.contains(cap) {
                                entry.capabilities.push(*cap);
                            }
                        }
                    }
                    entry
                })
                .collect();
            model_entries.insert(config.id.clone(), entries);
        }
        if let Some(model) = resolved_model {
            models.insert(config.id.clone(), model);
        }
        providers.insert(config.id.clone(), client);
    }

    for profile in profiles {
        if !profile.enabled {
            skipped.insert(profile.id.clone(), ProviderSkipReason::Disabled);
            continue;
        }
        let allowlist = vec![command_base_name(&profile.command)];
        let mut client = match CliAgentClient::new(profile.clone(), allowlist) {
            Ok(client) => client,
            Err(error) => {
                skipped.insert(
                    profile.id.clone(),
                    ProviderSkipReason::Unavailable(error.to_string()),
                );
                warnings.push(format!("agent profile '{}' skipped: {error}", profile.name));
                continue;
            }
        };
        if let Some(dir) = &cwd {
            client = client.with_default_cwd(dir.clone());
        }
        if read_only_cli {
            client = client.with_read_only(true);
        }
        // Informational only — the CLI client composes its own prompt and
        // ignores ChatRequest.model; the entry lets callers surface the
        // profile's pinned model alongside provider models.
        if let Some(model_id) = &profile.model_id {
            models.insert(profile.id.clone(), model_id.clone());
        }
        providers.insert(profile.id.clone(), Arc::new(client));
    }

    Ok(MaterializedProviders {
        providers,
        models,
        default,
        default_model,
        default_key,
        warnings,
        skipped,
        model_entries,
    })
}

/// Runs one team end-to-end over the shared database:
///
/// 1. loads the team and its member roles (`member_role_ids` are resolved in
///    order; a missing role fails with [`OrchestratorError::MemberNotFound`]),
/// 2. materializes all clients,
/// 3. dispatches by topology onto pipeline / router / group-chat executors,
///    recording every turn on the session whiteboard (and mirroring to `bus`
///    when given).
#[allow(clippy::too_many_arguments)]
pub async fn run_team(
    db_path: Arc<str>,
    bus: Option<EventBus>,
    team_id: &str,
    session_id: &str,
    task: &str,
    secrets: Arc<dyn SecretStore>,
    cwd: Option<PathBuf>,
    workspace_id: Option<String>,
) -> Result<TeamRunOutcome, OrchestratorError> {
    // Whole-body async block so every arm-level AND setup-level `?` (team
    // load, materialize, member lookup) returns from the block, not the
    // function: the run-end GC below then covers BOTH exit paths — success
    // and failure. A failed run is exactly what leaves ephemeral temp roles
    // behind, so setup failures must sweep too.
    let result: Result<TeamRunOutcome, OrchestratorError> = async {
        let (team, roles) = load_team(db_path.clone(), team_id).await?;
        let materialized = materialize(db_path.clone(), secrets, cwd)
            .await
            .map_err(|error| OrchestratorError::Store(error.to_string()))?;

        // ADR-0049 D2: fail fast on unresolvable bindings BEFORE any LLM call
        // or whiteboard write. `NotBound` is the only benign case (the role
        // binds nothing → default / env fallback keeps working).
        for role in &roles {
            if let Err(error) = super::role_binding::resolve(role, &materialized) {
                if !matches!(error, BindingError::NotBound) {
                    return Err(OrchestratorError::Binding(error));
                }
            }
        }

        let has_default = materialized.default.is_some();
        let (default_provider, model) = match materialized.default.clone() {
            Some(provider) => (
                provider,
                materialized.default_model.clone().unwrap_or_default(),
            ),
            None => {
                // No single default endpoint: fall back to any materialized
                // client so roles that pin their own provider still resolve.
                let fallback =
                    materialized
                        .providers
                        .values()
                        .next()
                        .cloned()
                        .ok_or_else(|| {
                            OrchestratorError::InvalidTeam(
                                "no provider config or enabled agent profile".to_string(),
                            )
                        })?;
                (fallback, String::new())
            }
        };

        let mut resolver = ProviderResolver::new(default_provider.clone());
        for (id, provider) in &materialized.providers {
            resolver = resolver.with(id.clone(), provider.clone());
        }
        resolver = resolver
            .with_skipped(materialized.skipped.clone())
            .with_models(materialized.models.clone())
            .with_model_entries(materialized.model_entries.clone())
            .with_default_model(materialized.default_model.clone());

        // ADR-0049 D7: surface the "role temperature suppresses model
        // reasoning" conflict before the first call.
        if let Some(ref bus) = bus {
            for role in &roles {
                // ADR-0049 D7: check both the resolved role binding and the
                // default binding an unbound (`NotBound`) role runs on.
                let (key, model, conflict) = match super::role_binding::resolve(role, &materialized)
                {
                    Ok(binding) => {
                        let conflict = super::role_binding::sampling_suppresses_model_reasoning(
                            role,
                            &binding,
                            &materialized,
                        );
                        (binding.key, binding.model, conflict)
                    }
                    Err(super::role_binding::BindingError::NotBound) => {
                        match (
                            materialized.default_key.as_deref(),
                            materialized.default_model.as_deref(),
                        ) {
                            (Some(key), Some(model)) => {
                                let conflict =
                                    super::role_binding::sampling_suppresses_default_reasoning(
                                        role,
                                        key,
                                        model,
                                        &materialized,
                                    );
                                (key.to_string(), model.to_string(), conflict)
                            }
                            _ => continue,
                        }
                    }
                    Err(_) => continue,
                };
                if conflict {
                    // Persist + publish like the single-role and steward paths
                    // so the team Run timeline shows it.
                    crate::services::debug_event_publisher::emit_param_conflict(
                        bus,
                        &db_path,
                        session_id,
                        &key,
                        &model,
                        "role temperature suppresses the model-level reasoning level",
                    )
                    .await
                    .ok();
                }
            }
        }

        let mut wb = WhiteBoardService::new(db_path.clone());
        if let Some(ref bus) = bus {
            wb = wb.with_bus(bus.clone());
        }

        // CLI Agent resume handles (ADR 0012 D8) for members bound to an
        // agent profile: role_id → that member's persisted CLI session id.
        // Binding-change detection is simplified vs the single-chat path: a
        // handle bound to a different profile is cleared (fresh start); the
        // group's shared whiteboard context makes history truncation moot.
        // Best-effort — a lookup failure just runs without resume.
        let cli_handles = load_member_cli_handles(&db_path, session_id, &roles).await;

        let input = TeamRunInput {
            session_id: session_id.to_string(),
            task: task.to_string(),
            roles,
            team: team.clone(),
            model,
            workspace_id,
            cli_handles,
        };

        match team.topology {
            TeamTopology::Pipeline => {
                let outcome = PipelineExecutor::run(&input, &resolver, &wb).await?;
                Ok(TeamRunOutcome {
                    final_output: outcome.final_output,
                    converged: true,
                    rounds: outcome.steps.len(),
                    cli_handles: outcome.cli_handles,
                })
            }
            TeamTopology::Router => {
                let required: Vec<String> = team
                    .config
                    .get("required")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                // Capability-router fallback: when no member role matches the
                // required capabilities, the DB-backed router may resolve (or
                // ephemeral-create + auto-GC) a role from the provider catalog.
                let fallback = super::capability_router::DbCapabilityFallback::new(db_path.clone());
                let outcome = RouterExecutor::run_with_fallback(
                    &input,
                    &resolver,
                    &wb,
                    &required,
                    Some(&fallback),
                )
                .await?;
                Ok(TeamRunOutcome {
                    final_output: outcome.output,
                    converged: true,
                    rounds: 1,
                    cli_handles: outcome.cli_handles,
                })
            }
            TeamTopology::GroupChat => {
                let selector: Arc<dyn SpeakerSelector> = if !has_default
                    || input.model.is_empty()
                    || wants_round_robin(team.config.get("selector"))
                {
                    Arc::new(RoundRobinSelector)
                } else {
                    Arc::new(LlmSelector::new(default_provider, input.model.clone()))
                };
                // Live-stream bridge (SPEC 5.8.1-4): publish every speaker delta
                // as a `session.delta` event carrying the speaking agent's
                // identity so group-chat views can render per-agent streaming.
                let delta_bridge: crate::orchestrator::GroupDeltaBridge = if let Some(ref bus) = bus
                {
                    let bus = bus.clone();
                    let sid = session_id.to_string();
                    let counter = std::sync::Arc::new(std::sync::atomic::AtomicI64::new(0));
                    Arc::new(move |role_id: &str, role_name: &str, delta: &str| {
                        let seq = counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                        bus.publish(crate::harness::Event::new(
                            "session.delta",
                            serde_json::json!({
                                "sessionId": sid,
                                "text": delta,
                                "seq": seq,
                                "roleId": role_id,
                                "roleName": role_name,
                            }),
                        ));
                    })
                } else {
                    Arc::new(|_role_id: &str, _role_name: &str, _delta: &str| {})
                };
                let outcome = GroupChatExecutor::new(selector)
                    .with_memory(MemoryService::new(db_path.clone()))
                    .with_delta_bridge(delta_bridge)
                    .run(&input, &resolver, &wb)
                    .await?;
                Ok(TeamRunOutcome {
                    final_output: outcome
                        .transcript
                        .last()
                        .map(|turn| turn.text.clone())
                        .unwrap_or_default(),
                    converged: outcome.converged,
                    rounds: outcome.rounds,
                    cli_handles: outcome.cli_handles,
                })
            }
        }
    }
    .await;

    // CLI handle persistence (ADR 0012 D8, team path): upsert each member
    // agent's latest CLI session id so the next run resumes it. Success path
    // only — a failed run's outcome carries no handles (fresh restart on the
    // next attempt). Best-effort: a persistence failure never masks the run's
    // own outcome, it only logs.
    if let Ok(outcome) = &result {
        if !outcome.cli_handles.is_empty() {
            let handles = outcome.cli_handles.clone();
            let sid = session_id.to_string();
            let hs_path = db_path.clone();
            let persisted = tokio::task::spawn_blocking(
                move || -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
                    let conn = Db::open(&hs_path)?;
                    migrations::run(&conn.0)?;
                    for h in handles {
                        repos::session_cli_handles::upsert(
                            &conn.0,
                            &crate::domain::SessionCliHandle {
                                session_id: sid.clone(),
                                role_agent_id: h.role_id,
                                agent_profile_id: h.agent_profile_id,
                                cli_session_id: Some(h.cli_session_id),
                                updated_at: crate::domain::now_ms(),
                            },
                        )?;
                    }
                    Ok(())
                },
            )
            .await;
            match persisted {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    tracing::warn!(error = %e, "failed to persist team cli handles; run output is already saved")
                }
                Err(e) => tracing::warn!(error = %e, "team cli handle persist join failed"),
            }
        }
    }

    // Run-end GC — the SINGLE wiring point for ephemeral temp-role cleanup
    // (services::capability_router docs). Every run_team caller (task runs,
    // session team turns, any future CLI team path) inherits it without
    // per-entry wiring. Best-effort: a GC failure never masks the run's own
    // outcome, it only logs.
    {
        let gc_path = db_path.clone();
        let gc = tokio::task::spawn_blocking(
            move || -> Result<usize, Box<dyn std::error::Error + Send + Sync>> {
                let conn = Db::open(&gc_path)?;
                migrations::run(&conn.0)?;
                Ok(super::capability_router::cleanup_expired_temps(&conn.0)?)
            },
        )
        .await;
        match gc {
            Ok(Ok(removed)) if removed > 0 => tracing::info!(removed, "ephemeral role GC"),
            Ok(Ok(_)) => {}
            Ok(Err(e)) => tracing::warn!(error = %e, "ephemeral role GC failed"),
            Err(e) => tracing::warn!(error = %e, "ephemeral role GC join failed"),
        }
    }

    result
}

// ---------------------------------------------------------------- helpers

/// Loads persisted CLI Agent resume handles for team members bound to an
/// agent profile (ADR 0012 D8): role_id → CLI session id. A handle bound to
/// a different profile than the role's current binding is cleared (fresh
/// start). Best-effort: any failure yields an empty map — the run just
/// proceeds without resume.
async fn load_member_cli_handles(
    db_path: &Arc<str>,
    session_id: &str,
    roles: &[Role],
) -> HashMap<String, String> {
    let members: Vec<(String, String)> = roles
        .iter()
        .filter_map(|r| {
            r.params
                .get("agent_profile_id")
                .and_then(Value::as_str)
                .map(|p| (r.id.clone(), p.to_string()))
        })
        .collect();
    if members.is_empty() {
        return HashMap::new();
    }
    let db_path = db_path.clone();
    let sid = session_id.to_string();
    let loaded = tokio::task::spawn_blocking(move || -> CoreResult<HashMap<String, String>> {
        let conn = Db::open(&db_path)?;
        migrations::run(&conn.0)?;
        let mut map = HashMap::new();
        for (role_id, profile_id) in members {
            match repos::session_cli_handles::get(&conn.0, &sid, &role_id) {
                Ok(Some(h)) if h.agent_profile_id == profile_id => {
                    if let Some(cli_session_id) = h.cli_session_id {
                        map.insert(role_id, cli_session_id);
                    }
                }
                // Binding changed since the handle was written: drop it so
                // the member starts a fresh CLI session.
                Ok(Some(_)) => {
                    let _ = repos::session_cli_handles::clear(&conn.0, &sid, &role_id);
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(error = %e, "cli handle lookup failed; member will start fresh")
                }
            }
        }
        Ok(map)
    })
    .await;
    match loaded {
        Ok(Ok(map)) => map,
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "cli handle lookup failed; members start fresh");
            HashMap::new()
        }
        Err(e) => {
            tracing::warn!(error = %e, "cli handle lookup join failed; members start fresh");
            HashMap::new()
        }
    }
}

/// Reads provider configs + agent profiles with one short-lived connection.
async fn read_catalog(db_path: Arc<str>) -> CoreResult<(Vec<ProviderConfig>, Vec<AgentProfile>)> {
    tokio::task::spawn_blocking(
        move || -> CoreResult<(Vec<ProviderConfig>, Vec<AgentProfile>)> {
            let conn = Db::open(&db_path)?;
            migrations::run(&conn.0)?;
            let configs = repos::providers::list_providers(&conn.0)?;
            let profiles = repos::agent_profiles::list(&conn.0)?;
            Ok((configs, profiles))
        },
    )
    .await
    .map_err(join_err)?
}

/// Loads one team plus its member roles; missing rows map onto orchestrator
/// errors (`InvalidTeam("not found")` / `MemberNotFound`).
async fn load_team(
    db_path: Arc<str>,
    team_id: &str,
) -> Result<(Team, Vec<Role>), OrchestratorError> {
    let team_id = team_id.to_string();
    tokio::task::spawn_blocking(move || -> Result<(Team, Vec<Role>), OrchestratorError> {
        let conn = Db::open(&db_path).map_err(to_store_error)?;
        migrations::run(&conn.0).map_err(to_store_error)?;
        let team = match repos::teams::get(&conn.0, &team_id) {
            Ok(team) => team,
            Err(StoreError::NotFound { .. }) => {
                return Err(OrchestratorError::InvalidTeam("not found".to_string()));
            }
            Err(error) => return Err(OrchestratorError::Store(error.to_string())),
        };
        let roles = team
            .member_role_ids
            .iter()
            .map(|role_id| load_member(&conn.0, &team, role_id))
            .collect::<Result<Vec<_>, _>>()?;
        Ok((team, roles))
    })
    .await
    .map_err(|error| OrchestratorError::Store(error.to_string()))?
}

fn load_member(
    conn: &rusqlite::Connection,
    team: &Team,
    role_id: &str,
) -> Result<Role, OrchestratorError> {
    repos::roles::get(conn, role_id).map_err(|error| match error {
        StoreError::NotFound { .. } => OrchestratorError::MemberNotFound {
            team: team.name.clone(),
            member: role_id.to_string(),
        },
        other => OrchestratorError::Store(other.to_string()),
    })
}

/// True when the team's selector config explicitly asks for round-robin
/// (`"round_robin"` string, or an object carrying `"kind"`/`"type"`).
fn wants_round_robin(selector_config: Option<&Value>) -> bool {
    match selector_config {
        Some(Value::String(kind)) => kind == "round_robin",
        Some(Value::Object(map)) => {
            map.get("kind")
                .or_else(|| map.get("type"))
                .and_then(Value::as_str)
                == Some("round_robin")
        }
        _ => false,
    }
}

/// Basename of an executable path, handling both Windows `\` and Unix `/`
/// separators (comparison itself happens case-insensitively inside
/// [`CliAgentClient`]).
fn command_base_name(command: &str) -> String {
    command
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(command)
        .trim()
        .to_string()
}

fn to_store_error(error: StoreError) -> OrchestratorError {
    OrchestratorError::Store(error.to_string())
}

fn join_err(error: tokio::task::JoinError) -> CoreError {
    CoreError::Store(StoreError::Sqlite(rusqlite::Error::ToSqlConversionFailure(
        Box::new(error),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{now_ms, CliFlavor};
    use crate::providers::MemorySecretStore;
    use serde_json::json;

    fn cfg(
        id: &str,
        name: &str,
        keyring_ref: Option<&str>,
        master: bool,
        at: i64,
    ) -> ProviderConfig {
        ProviderConfig {
            id: id.into(),
            name: name.into(),
            protocol: ProviderProtocol::OpenAiCompatible,
            base_url: "http://localhost:9/v1".into(),
            keyring_ref: keyring_ref.map(str::to_string),
            capabilities: vec![],
            is_master: master,
            params: json!({}),
            created_at: at,
            updated_at: at,
        }
    }

    /// Creates the database file with migrations applied; the returned guard
    /// must outlive every later connection.
    fn temp_db() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("t.db");
        let conn = rusqlite::Connection::open(&file).unwrap();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        migrations::run(&conn).unwrap();
        (dir, file)
    }

    #[tokio::test]
    async fn materializes_keyed_providers_and_skips_unreachable_keys() {
        let (_dir, file) = temp_db();
        {
            let conn = rusqlite::Connection::open(&file).unwrap();
            let mut p1 = cfg("p1", "primary", Some("kr/p1"), false, 1);
            p1.params = json!({
                "settings": { "models": [
                    { "id": "gpt-4o-mini", "capabilities": ["reasoning"] }
                ] }
            });
            repos::providers::insert_provider(&conn, &p1).unwrap();
            repos::providers::insert_provider(&conn, &cfg("p2", "keyless", None, false, 2))
                .unwrap();
        }
        let secrets = Arc::new(MemorySecretStore::default());
        secrets.set("kr/p1", "sk-test").await.unwrap();

        let result = materialize(Arc::from(file.to_string_lossy().to_string()), secrets, None)
            .await
            .unwrap();

        assert!(result.providers.contains_key("p1"));
        assert!(!result.providers.contains_key("p2"));
        // The configured model rides along under the provider key and as
        // the default model (default_model unset → first model wins).
        assert_eq!(
            result.models.get("p1").map(String::as_str),
            Some("gpt-4o-mini")
        );
        assert_eq!(result.default_model.as_deref(), Some("gpt-4o-mini"));
        assert_eq!(result.warnings.len(), 1, "{:?}", result.warnings);
        assert!(
            result.warnings[0].contains("keyless"),
            "{:?}",
            result.warnings
        );
        let default = result
            .default
            .expect("first keyed provider becomes default");
        assert_eq!(default.id(), "openai_compatible");
    }

    #[tokio::test]
    async fn provider_without_models_warns_and_carries_no_model_id() {
        let (_dir, file) = temp_db();
        {
            let conn = rusqlite::Connection::open(&file).unwrap();
            repos::providers::insert_provider(&conn, &cfg("p1", "bare", Some("kr/p1"), true, 1))
                .unwrap();
        }
        let secrets = Arc::new(MemorySecretStore::default());
        secrets.set("kr/p1", "sk-test").await.unwrap();

        let result = materialize(Arc::from(file.to_string_lossy().to_string()), secrets, None)
            .await
            .unwrap();

        assert!(result.providers.contains_key("p1"));
        assert!(result.default.is_some());
        // No models configured → no model id anywhere, plus a warning so
        // callers can surface the incomplete configuration.
        assert!(result.models.is_empty());
        assert_eq!(result.default_model, None);
        assert!(
            result
                .warnings
                .iter()
                .any(|w| w.contains("has no model configured")),
            "{:?}",
            result.warnings
        );
    }

    #[tokio::test]
    async fn master_flag_beats_list_order_for_default() {
        let (_dir, file) = temp_db();
        {
            let conn = rusqlite::Connection::open(&file).unwrap();
            repos::providers::insert_provider(&conn, &cfg("early", "e", Some("k/e"), false, 1))
                .unwrap();
            let mut late_master = cfg("late", "l", Some("k/l"), true, 2);
            late_master.protocol = ProviderProtocol::AnthropicCompatible;
            repos::providers::insert_provider(&conn, &late_master).unwrap();
        }
        let secrets = Arc::new(MemorySecretStore::default());
        secrets.set("k/e", "a").await.unwrap();
        secrets.set("k/l", "b").await.unwrap();

        let result = materialize(Arc::from(file.to_string_lossy().to_string()), secrets, None)
            .await
            .unwrap();
        assert_eq!(result.default.expect("master").id(), "anthropic_compatible");
    }

    #[tokio::test]
    async fn registers_enabled_cli_profiles_under_their_profile_id() {
        let (_dir, file) = temp_db();
        let profile = AgentProfile {
            id: "cli-fix-1".into(),
            name: "fixture agent".into(),
            adapter: "cli".into(),
            flavor: CliFlavor::Plain,
            command: r"C:\Tools\Node\node.exe".into(),
            args: json!(["ignored"]),
            env: json!({}),
            working_dir: None,
            enabled: true,
            model_id: None,
            resume_args: None,
            resume_prefix_args: None,
            btw_args: None,
            btw_env: None,
            created_at: now_ms(),
            updated_at: now_ms(),
        };
        let disabled = AgentProfile {
            id: "cli-off".into(),
            name: "disabled agent".into(),
            enabled: false,
            ..profile.clone()
        };
        {
            let conn = rusqlite::Connection::open(&file).unwrap();
            repos::agent_profiles::insert(&conn, &profile).unwrap();
            repos::agent_profiles::insert(&conn, &disabled).unwrap();
        }

        let result = materialize(
            Arc::from(file.to_string_lossy().to_string()),
            Arc::new(MemorySecretStore::default()),
            None,
        )
        .await
        .unwrap();

        assert!(result.warnings.is_empty(), "{:?}", result.warnings);
        assert!(!result.providers.contains_key("cli-off"));
        let client = result
            .providers
            .get("cli-fix-1")
            .expect("enabled profile registered under its profile id");
        assert_eq!(client.id(), "cli-fix-1");
    }

    #[tokio::test]
    async fn empty_catalog_yields_no_providers_and_no_default() {
        let (_dir, file) = temp_db();
        let result = materialize(
            Arc::from(file.to_string_lossy().to_string()),
            Arc::new(MemorySecretStore::default()),
            None,
        )
        .await
        .unwrap();
        assert!(result.providers.is_empty());
        assert!(result.default.is_none());
        assert!(result.warnings.is_empty());
    }

    #[tokio::test]
    async fn environment_variable_fallback_supplies_missing_key() {
        // Unique provider id ⇒ unique env name; no interference between
        // parallel tests. "env.p1" sanitizes to ENV_P1.
        std::env::set_var("NUOMI_PROVIDER_ENV_P1_API_KEY", "sk-from-env");
        let (_dir, file) = temp_db();
        {
            let conn = rusqlite::Connection::open(&file).unwrap();
            repos::providers::insert_provider(&conn, &cfg("env.p1", "env keyed", None, false, 1))
                .unwrap();
        }
        let result = materialize(
            Arc::from(file.to_string_lossy().to_string()),
            Arc::new(MemorySecretStore::default()),
            None,
        )
        .await
        .unwrap();
        assert!(
            result.providers.contains_key("env.p1"),
            "{:?}",
            result.warnings
        );
        assert_eq!(
            result.default.expect("env fallback becomes default").id(),
            "openai_compatible"
        );
    }

    /// Guards the basename helper against path-separator drift.
    #[test]
    fn command_base_name_handles_windows_and_unix_separators() {
        assert_eq!(command_base_name(r"C:\Tools\Node.EXE"), "Node.EXE");
        assert_eq!(command_base_name("/usr/local/bin/node"), "node");
        assert_eq!(command_base_name("python"), "python");
    }
}
