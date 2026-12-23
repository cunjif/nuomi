//! Core domain entities. Mirrored 1:1 onto SQLite schema in `migrations/`.
//!
//! Conventions: uuid-v7 string ids, unix-ms i64 `*At` timestamps,
//! JSON payloads as `serde_json::Value`.

use serde::{Deserialize, Serialize};

/// Discriminant for the conversation model: determines UI view and execution path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConversationKind {
    Chat,
    Group,
    Background,
    Scheduled,
}

impl ConversationKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ConversationKind::Chat => "chat",
            ConversationKind::Group => "group",
            ConversationKind::Background => "background",
            ConversationKind::Scheduled => "scheduled",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "chat" => Some(ConversationKind::Chat),
            "group" => Some(ConversationKind::Group),
            "background" => Some(ConversationKind::Background),
            "scheduled" => Some(ConversationKind::Scheduled),
            _ => None,
        }
    }
}

/// Whether an agent binding points to a CLI agent profile or a role.
///
/// `Cli` is deprecated as a conversation agent (ADR 0012): CLI agents must
/// be bound through a Role to be used in conversations. The variant is
/// retained for backward compatibility with existing sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentRefKind {
    Cli,
    Role,
}

impl AgentRefKind {
    pub fn as_str(self) -> &'static str {
        match self {
            AgentRefKind::Cli => "cli",
            AgentRefKind::Role => "role",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "cli" => Some(AgentRefKind::Cli),
            "role" => Some(AgentRefKind::Role),
            _ => None,
        }
    }
}

/// A resumable conversation / transcript.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    pub title: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub kind: ConversationKind,
    pub team_id: Option<String>,
    pub task_id: Option<String>,
    pub schedule_id: Option<String>,
    /// Conversation goal (agent-summarized, user-editable).
    pub goal: Option<String>,
    /// Main agent identifier (e.g. "cli:agent-1" or "role:role-1").
    pub main_agent_id: Option<String>,
    /// Message route mode: "orchestrator_worker" or "master_slave".
    pub route_mode: Option<String>,
    /// Whiteboard route mode: "preemptive" or "concurrent".
    pub whiteboard_route_mode: Option<String>,
    /// ADR 0014: 软删除时间戳（unix-ms）。NULL = 未删除；非 NULL = 已软删除。
    pub deleted_at: Option<i64>,
    /// 会话归档时间戳（unix-ms，migration 0047）。删除工作区时其会话被归档：
    /// NULL = 未归档；非 NULL = 已归档（从正常列表隐藏，在归档入口可见）。
    pub archived_at: Option<i64>,
    /// 归档时原工作区 root_path 快照（恢复时按路径匹配现有工作区）。
    pub archived_workspace_path: Option<String>,
    /// 归档时原工作目录 abs_path 快照（恢复时按路径匹配现有挂载目录）。
    pub archived_directory_path: Option<String>,
}

impl Session {
    /// Convenience constructor for a plain chat session with defaults.
    pub fn new_chat(id: String, title: String, now: i64) -> Self {
        Self {
            id,
            title,
            created_at: now,
            updated_at: now,
            kind: ConversationKind::Chat,
            team_id: None,
            task_id: None,
            schedule_id: None,
            goal: None,
            main_agent_id: None,
            route_mode: None,
            whiteboard_route_mode: None,
            deleted_at: None,
            archived_at: None,
            archived_workspace_path: None,
            archived_directory_path: None,
        }
    }
}

/// A todo item belonging to a conversation (agent-summarized, user-editable).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TodoItem {
    pub id: String,
    pub session_id: String,
    pub description: String,
    pub completed: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Message route mode for multi-agent conversations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteMode {
    OrchestratorWorker,
    MasterSlave,
}

impl RouteMode {
    pub fn as_str(self) -> &'static str {
        match self {
            RouteMode::OrchestratorWorker => "orchestrator_worker",
            RouteMode::MasterSlave => "master_slave",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "orchestrator_worker" => Some(RouteMode::OrchestratorWorker),
            "master_slave" => Some(RouteMode::MasterSlave),
            _ => None,
        }
    }
}

/// Whiteboard route mode for group conversations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WhiteboardRouteMode {
    Preemptive,
    Concurrent,
}

impl WhiteboardRouteMode {
    pub fn as_str(self) -> &'static str {
        match self {
            WhiteboardRouteMode::Preemptive => "preemptive",
            WhiteboardRouteMode::Concurrent => "concurrent",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "preemptive" => Some(WhiteboardRouteMode::Preemptive),
            "concurrent" => Some(WhiteboardRouteMode::Concurrent),
            _ => None,
        }
    }
}

/// A participant agent in a conversation (conversation_participants table).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConversationParticipant {
    pub session_id: String,
    pub agent_kind: AgentRefKind,
    pub agent_ref_id: String,
    pub joined_at: i64,
}

/// Append-only event log record (`events` table).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventRecord {
    /// Database-assigned monotonic row id.
    pub id: i64,
    pub aggregate_type: String,
    pub aggregate_id: String,
    /// e.g. `thought`, `tool_call`, `tool_result`, `message`, `state_changed`, `usage`.
    pub kind: String,
    pub payload: serde_json::Value,
    /// Monotonic within `(aggregate_type, aggregate_id)` — used for gap recovery.
    pub seq: i64,
    pub created_at: i64,
}

/// Soft-hide marker for rolled-back events (`event_rollbacks` table).
/// Events remain physically in `events` (append-only); this record marks a
/// `[from_seq, to_seq]` range as rolled back so `list_by_aggregate` filters them.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventRollback {
    /// Database-assigned monotonic row id.
    pub id: i64,
    pub aggregate_type: String,
    pub aggregate_id: String,
    /// First seq in the rolled-back range (inclusive).
    pub from_seq: i64,
    /// Last seq in the rolled-back range (inclusive).
    pub to_seq: i64,
    pub rolled_back_at: i64,
    /// Optional human-readable reason for the rollback.
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderProtocol {
    OpenAiCompatible,
    AnthropicCompatible,
    /// SenseNova gateway — OpenAI-compatible protocol but with `/api/v1`
    /// path prefix instead of the canonical `/v1`.
    SenseNova,
}

impl ProviderProtocol {
    /// Reasoning levels assumed when a provider has no explicit
    /// `supported_reasoning_efforts` list. Per-provider overrides win.
    pub fn default_reasoning_efforts(self) -> &'static [ReasoningEffort] {
        match self {
            ProviderProtocol::OpenAiCompatible => &ReasoningEffort::ALL,
            ProviderProtocol::AnthropicCompatible | ProviderProtocol::SenseNova => {
                &ReasoningEffort::STANDARD
            }
        }
    }
}

/// How requests authenticate against the endpoint (ADR-0049 D4).
///
/// `Bearer` (default) requires an API key (OS keyring or env fallback) — a
/// missing key skips the provider at materialization. `None` marks a local /
/// keyless endpoint (Ollama, vLLM, LM Studio): it materializes with an empty
/// key instead of being skipped.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AuthMode {
    #[default]
    Bearer,
    None,
}

/// Provider-level model/routing settings, persisted under the `"settings"`
/// key inside `ProviderConfig::params` (JSON params extension — no schema
/// change; unknown params keys are preserved).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderSettings {
    /// Model ids exposed by this endpoint, each with per-model capabilities.
    /// Legacy string entries deserialize into `ModelEntry { capabilities:
    /// [reasoning] }` (see [`deserialize_models`]).
    #[serde(default, deserialize_with = "deserialize_models")]
    pub models: Vec<ModelEntry>,
    #[serde(default)]
    pub default_model: Option<String>,
    #[serde(default)]
    pub temperature: Option<f64>,
    #[serde(default)]
    pub top_p: Option<f64>,
    #[serde(default)]
    pub max_tokens: Option<i64>,
    /// Routing weight (0-10); higher wins when the router picks a master.
    #[serde(default)]
    pub priority: Option<f64>,
    /// Per-provider local network proxy for ALL endpoint traffic, e.g.
    /// `http://127.0.0.1:7890` (http/https; socks needs the reqwest `socks`
    /// feature). `None`/empty = direct connection via the shared pool.
    #[serde(default)]
    pub proxy: Option<String>,
    /// Per-provider reasoning levels offered in the settings UI and accepted
    /// on outbound requests. Empty = fall back to the protocol default.
    #[serde(default)]
    pub supported_reasoning_efforts: Vec<ReasoningEffort>,
    #[serde(default = "crate::domain::entities::provider_enabled_default")]
    pub enabled: bool,
    /// Keyless endpoint support (ADR-0049 D4). Missing field → `Bearer`.
    #[serde(default)]
    pub auth_mode: AuthMode,
}

fn provider_enabled_default() -> bool {
    true
}

/// A system-level modality capability a model (and transitively a Role)
/// may require. Serialized lowercase (`reasoning`, `image`, `voice`, `video`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Capability {
    Reasoning,
    Image,
    Voice,
    Video,
    /// Text-embedding endpoint (ADR-0044). Marking a model with this
    /// capability only advertises it — using an endpoint for memory
    /// embeddings still requires choosing it explicitly in the memory policy.
    Embedding,
}

impl Capability {
    pub const ALL: [Capability; 5] = [
        Capability::Reasoning,
        Capability::Image,
        Capability::Voice,
        Capability::Video,
        Capability::Embedding,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Capability::Reasoning => "reasoning",
            Capability::Image => "image",
            Capability::Voice => "voice",
            Capability::Video => "video",
            Capability::Embedding => "embedding",
        }
    }

    pub fn parse(s: &str) -> Option<Capability> {
        match s {
            "reasoning" => Some(Capability::Reasoning),
            "image" => Some(Capability::Image),
            "voice" => Some(Capability::Voice),
            "video" => Some(Capability::Video),
            "embedding" => Some(Capability::Embedding),
            _ => None,
        }
    }
}

/// Per-model reasoning level. Serialized lowercase (`low`, `medium`, `high`).
///
/// Transport mapping lives in the provider clients: OpenAI-compatible sends
/// `reasoning_effort`, Anthropic-compatible enables extended thinking with a
/// matching token budget. `None` = protocol default (field omitted).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    Low,
    Medium,
    High,
    XHigh,
    Max,
    Ultra,
}

impl ReasoningEffort {
    pub const STANDARD: [ReasoningEffort; 3] = [
        ReasoningEffort::Low,
        ReasoningEffort::Medium,
        ReasoningEffort::High,
    ];

    pub const ALL: [ReasoningEffort; 6] = [
        ReasoningEffort::Low,
        ReasoningEffort::Medium,
        ReasoningEffort::High,
        ReasoningEffort::XHigh,
        ReasoningEffort::Max,
        ReasoningEffort::Ultra,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ReasoningEffort::Low => "low",
            ReasoningEffort::Medium => "medium",
            ReasoningEffort::High => "high",
            ReasoningEffort::XHigh => "xhigh",
            ReasoningEffort::Max => "max",
            ReasoningEffort::Ultra => "ultra",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "low" => Some(ReasoningEffort::Low),
            "medium" => Some(ReasoningEffort::Medium),
            "high" => Some(ReasoningEffort::High),
            "xhigh" => Some(ReasoningEffort::XHigh),
            "max" => Some(ReasoningEffort::Max),
            "ultra" => Some(ReasoningEffort::Ultra),
            _ => None,
        }
    }
}

/// One model exposed by a provider endpoint plus its per-model capabilities
/// (KiloCode-style: each model is individually tagged) and per-model hyperparams.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelEntry {
    pub id: String,
    #[serde(default)]
    pub capabilities: Vec<Capability>,
    #[serde(default)]
    pub temperature: Option<f64>,
    #[serde(default)]
    pub top_p: Option<f64>,
    #[serde(default)]
    pub max_tokens: Option<i64>,
    #[serde(default)]
    pub reasoning_effort: Option<ReasoningEffort>,
}

impl ModelEntry {
    pub fn with_caps(id: &str, caps: &[Capability]) -> Self {
        Self {
            id: id.to_string(),
            capabilities: caps.to_vec(),
            temperature: None,
            top_p: None,
            max_tokens: None,
            reasoning_effort: None,
        }
    }
}

/// True when `model_id` is still persisted in the legacy plain-string form
/// inside `params.settings.models` (pre-model-entries rows).
pub(crate) fn is_legacy_model_id(params: &serde_json::Value, model_id: &str) -> bool {
    params
        .get("settings")
        .and_then(|s| s.get("models"))
        .and_then(|m| m.as_array())
        .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(model_id)))
}

/// Back-compat wire form: old persisted settings stored models as plain id
/// strings. New shape is the [`ModelEntry`] object; unknown string ids map to
/// `ModelEntry { capabilities: [reasoning] }` (documented normalization).
#[derive(Deserialize)]
#[serde(untagged)]
enum ModelEntryRaw {
    Entry(ModelEntry),
    Id(String),
}

fn deserialize_models<'de, D>(deserializer: D) -> Result<Vec<ModelEntry>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Vec::<ModelEntryRaw>::deserialize(deserializer)?;
    Ok(raw
        .into_iter()
        .map(|entry| match entry {
            ModelEntryRaw::Entry(entry) => entry,
            ModelEntryRaw::Id(id) => ModelEntry {
                id,
                capabilities: vec![Capability::Reasoning],
                temperature: None,
                top_p: None,
                max_tokens: None,
                reasoning_effort: None,
            },
        })
        .collect())
}

impl Default for ProviderSettings {
    fn default() -> Self {
        Self {
            models: Vec::new(),
            default_model: None,
            temperature: None,
            top_p: None,
            max_tokens: None,
            priority: None,
            proxy: None,
            supported_reasoning_efforts: Vec::new(),
            enabled: true,
            auth_mode: AuthMode::Bearer,
        }
    }
}

impl ProviderSettings {
    /// Plain model ids in list order (display + default-model pickers).
    pub fn model_ids(&self) -> Vec<String> {
        self.models.iter().map(|m| m.id.clone()).collect()
    }

    /// Configured model entry by id (for per-model hyperparams).
    pub fn model(&self, id: &str) -> Option<&ModelEntry> {
        self.models.iter().find(|m| m.id == id)
    }

    /// Explicit per-provider reasoning levels, or the protocol default when
    /// the provider predates per-provider capability metadata.
    pub fn effective_reasoning_efforts(&self, protocol: ProviderProtocol) -> Vec<ReasoningEffort> {
        if self.supported_reasoning_efforts.is_empty() {
            protocol.default_reasoning_efforts().to_vec()
        } else {
            self.supported_reasoning_efforts.clone()
        }
    }

    /// The model id an outbound `ChatRequest.model` should carry for this
    /// endpoint: `default_model` first, then the first configured model.
    /// `None` means the provider has no usable model id — callers treat
    /// that as "binding incomplete" (guide back to settings) rather than
    /// sending a placeholder model to the wire.
    /// ADR-0049 D9: a `default_model` that is not listed in `models` is
    /// treated as unconfigured (`None` → `NoModel` at binding time) — a stale
    /// id is never silently swapped for another model nor sent on the wire.
    pub fn resolve_model(&self) -> Option<String> {
        // ADR-0049 D9: an empty / whitespace-only default_model is unset, and a
        // non-empty default not listed in `models` is stale (→ None).
        if let Some(default) = self
            .default_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if self.models.is_empty() || self.models.iter().any(|m| m.id == default) {
                return Some(default.to_string());
            }
            return None;
        }
        self.models.first().map(|m| m.id.clone())
    }

    /// Extracts the `"settings"` key from a provider `params` object;
    /// missing/malformed payloads fall back to defaults.
    /// Post-processing applies legacy top-level hyperparams as per-model
    /// fallbacks (read-time compat, no DB write).
    pub fn from_params(params: &serde_json::Value) -> Self {
        let mut settings = params
            .get("settings")
            .and_then(|value| serde_json::from_value::<ProviderSettings>(value.clone()).ok())
            .unwrap_or_default();
        settings.apply_legacy_toplevel_fallback();
        settings
    }

    /// Read-time compat: if a model's per-model hyperparam is None but the
    /// provider top-level value is Some, back-fill the model. The top-level
    /// fields are preserved for backward reading but new writes set them null.
    fn apply_legacy_toplevel_fallback(&mut self) {
        if self.temperature.is_none() && self.top_p.is_none() && self.max_tokens.is_none() {
            return;
        }
        for m in &mut self.models {
            if m.temperature.is_none() {
                m.temperature = self.temperature;
            }
            if m.top_p.is_none() {
                m.top_p = self.top_p;
            }
            if m.max_tokens.is_none() {
                m.max_tokens = self.max_tokens;
            }
        }
    }

    /// Writes the settings back into a `params` object, preserving any
    /// pre-existing keys outside the `"settings"` namespace.
    pub fn into_params(self, mut params: serde_json::Value) -> serde_json::Value {
        if !params.is_object() {
            params = serde_json::json!({});
        }
        match serde_json::to_value(&self) {
            Ok(settings) => {
                if let Some(obj) = params.as_object_mut() {
                    obj.insert("settings".into(), settings);
                }
                params
            }
            // ProviderSettings serialization is infallible in practice; on
            // the impossible failure the original params pass through.
            Err(_) => params,
        }
    }
}

/// A model service endpoint (master or slave).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderConfig {
    pub id: String,
    pub name: String,
    pub protocol: ProviderProtocol,
    pub base_url: String,
    /// Reference into the OS keyring (never the key itself).
    pub keyring_ref: Option<String>,
    /// Capability tags used by master-slave routing, e.g. `["code","fast"]`.
    pub capabilities: Vec<String>,
    pub is_master: bool,
    /// Protocol-level params (temperature defaults etc.).
    pub params: serde_json::Value,
    pub created_at: i64,
    pub updated_at: i64,
}

impl ProviderConfig {
    /// System capability union of this endpoint: the union over every
    /// configured model's capabilities, plus any legacy free-form
    /// `capabilities` tag that names a system capability (back-compat with
    /// pre-model-entries rows).
    pub fn capability_union(&self) -> Vec<Capability> {
        let settings = ProviderSettings::from_params(&self.params);
        let mut caps: Vec<Capability> = settings
            .models
            .iter()
            .flat_map(|m| m.capabilities.iter().copied())
            .collect();
        for tag in &self.capabilities {
            if let Some(cap) = Capability::parse(tag) {
                if !caps.contains(&cap) {
                    caps.push(cap);
                }
            }
        }
        caps.sort();
        caps.dedup();
        caps
    }

    /// True when [`ProviderConfig::capability_union`] covers every requested
    /// capability.
    pub fn covers(&self, required: &[Capability]) -> bool {
        let caps = self.capability_union();
        required.iter().all(|c| caps.contains(c))
    }

    /// Capabilities of one configured model entry (`None` when this provider
    /// does not list that model / declares no models).
    ///
    /// ADR-0049 D8: binding checks must inspect the **resolved model**, not
    /// the provider-wide union — a provider with one vision model must not
    /// make a text-only pinned model look capable.
    pub fn model_capabilities(&self, model_id: &str) -> Option<Vec<Capability>> {
        let mut caps = ProviderSettings::from_params(&self.params)
            .models
            .into_iter()
            .find(|m| m.id == model_id)?
            .capabilities;
        // Back-compat, scoped to legacy rows only: a model still stored as a
        // plain id string (pre-model-entries) carries no per-model tags, so
        // the provider-level capability tags apply (union semantics). Models
        // with explicit entries keep their own tags strictly (ADR-0049 D8).
        if is_legacy_model_id(&self.params, model_id) {
            for tag in &self.capabilities {
                if let Some(cap) = Capability::parse(tag) {
                    if !caps.contains(&cap) {
                        caps.push(cap);
                    }
                }
            }
        }
        Some(caps)
    }

    /// True when `model_id` is listed on this provider and its per-model
    /// capabilities cover `required`. An unlisted model / empty model list
    /// covers nothing here.
    pub fn model_covers(&self, model_id: &str, required: &[Capability]) -> bool {
        match self.model_capabilities(model_id) {
            Some(caps) => required.iter().all(|c| caps.contains(c)),
            None => false,
        }
    }

    /// The `enabled` toggle from the persisted settings block.
    pub fn enabled_setting(&self) -> bool {
        ProviderSettings::from_params(&self.params).enabled
    }
}

/// Behavior overlay on top of one or more providers
/// (**Agent = Role + Provider**).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Role {
    pub id: String,
    pub name: String,
    /// Legacy single-provider pin; kept in sync with `provider_ids` (first
    /// entry wins) for pre-existing readers. `None` = unbound / CLI-bound.
    pub provider_id: Option<String>,
    /// Multi-provider bindings (Agent = Role + Provider, migration 0010).
    #[serde(default)]
    pub provider_ids: Vec<String>,
    pub system_prompt_override: Option<String>,
    /// Tool ids this role may call; empty list = unrestricted.
    pub tool_allowlist: Vec<String>,
    /// Modality capabilities this role requires from its bound providers;
    /// enforced at bind time (`role.capability_mismatch`) and used by the
    /// capability router (services/capability_router).
    #[serde(default)]
    pub required_capabilities: Vec<Capability>,
    pub temperature: Option<f64>,
    pub max_tokens: Option<i64>,
    pub params: serde_json::Value,
    /// Seeded from the built-in preset catalog (delete is refused).
    #[serde(default)]
    pub builtin: bool,
    /// Produced by the Role Director LLM service (`source` records how).
    #[serde(default)]
    pub generated: bool,
    /// Ephemeral temp role created by the capability router; GC'd after runs.
    #[serde(default)]
    pub ephemeral: bool,
    /// Generation provenance for `generated` roles (description, model, ...).
    #[serde(default)]
    pub source: Option<serde_json::Value>,
    pub created_at: i64,
    pub updated_at: i64,
}

impl Role {
    /// Effective capability tags for routing: the typed
    /// `required_capabilities` plus any legacy string tags stored under
    /// `params.capabilities` (pre-0010 router convention).
    pub fn capability_tags(&self) -> Vec<String> {
        let mut tags: Vec<String> = self
            .required_capabilities
            .iter()
            .map(|c| c.as_str().to_string())
            .collect();
        let legacy = self
            .params
            .get("capabilities")
            .and_then(serde_json::Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        for tag in legacy {
            if !tags.contains(&tag) {
                tags.push(tag);
            }
        }
        tags
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamTopology {
    Pipeline,
    Router,
    GroupChat,
}

/// A composition of roles plus collaboration topology.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Team {
    pub id: String,
    pub name: String,
    pub topology: TeamTopology,
    /// Member role ids in pipeline order / membership order.
    pub member_role_ids: Vec<String>,
    /// Topology-specific config (max_rounds, selector settings, ...).
    pub config: serde_json::Value,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Visibility scope of one memory entry (ADR-0048).
///
/// `Global` is readable by the steward only; `Project` by any agent bound to
/// the workspace; `Session` by agents inside that one session. Invariants are
/// enforced at the repo layer: global => no workspace/session id, project =>
/// workspace only, session => both. `Default` is `Global` on purpose — an
/// unparseable row must not widen a RoleAgent's view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MemoryScope {
    #[default]
    Global,
    Project,
    Session,
}

impl MemoryScope {
    pub fn as_str(self) -> &'static str {
        match self {
            MemoryScope::Global => "global",
            MemoryScope::Project => "project",
            MemoryScope::Session => "session",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "global" => Some(MemoryScope::Global),
            "project" => Some(MemoryScope::Project),
            "session" => Some(MemoryScope::Session),
            _ => None,
        }
    }

    /// Coarse rank: more specific scopes outrank broader ones when scores tie.
    pub fn specificity(self) -> u8 {
        match self {
            MemoryScope::Session => 0,
            MemoryScope::Project => 1,
            MemoryScope::Global => 2,
        }
    }
}

/// Who is reading memory (ADR-0048 §2). The audience — not the caller — owns
/// the visibility ladder, so a writer cannot widen its own view by passing
/// different arguments.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryAudience {
    /// Sees global + project + session; never another agent's private rows
    /// except its own steward role (D3).
    Steward,
    /// Sees project + session only; global memory is steward-only (D2).
    Role,
    /// Internal paths (cleanse / reflection / research / legacy compat): no
    /// scope filter at all.
    #[default]
    System,
}

/// The identity a memory read or write is performed as (ADR-0048 §2).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MemoryReader {
    #[serde(default)]
    pub audience: MemoryAudience,
    /// Workspace the agent is bound to; `None` for system-wide paths.
    #[serde(default)]
    pub workspace_id: Option<String>,
    /// Current session; the only session-scope namespace this reader sees.
    #[serde(default)]
    pub session_id: Option<String>,
    /// Role identity (per-agent private rows).
    #[serde(default)]
    pub role_id: Option<String>,
}

impl MemoryReader {
    /// Internal callers that must see everything (cleanse / reflection /
    /// research / pre-0048 compatibility).
    pub fn system() -> Self {
        Self::default()
    }

    /// Pre-0048 semantics: no scope filter, only the legacy `role_id` rule.
    /// Kept so P0 does not change behaviour before P1 rewires the callers.
    pub fn legacy(role_id: Option<String>) -> Self {
        Self {
            audience: MemoryAudience::System,
            role_id,
            ..Self::default()
        }
    }

    /// Steward chat: global + this workspace's project rows + its own session.
    /// `role_id` is the steward's own role: its private rows stay visible to
    /// the steward itself while disappearing from every RoleAgent's view.
    pub fn steward(
        workspace_id: impl Into<String>,
        session_id: impl Into<String>,
        role_id: impl Into<String>,
    ) -> Self {
        Self {
            audience: MemoryAudience::Steward,
            workspace_id: Some(workspace_id.into()),
            session_id: Some(session_id.into()),
            role_id: Some(role_id.into()),
        }
    }

    /// RoleAgent turn: this workspace's project rows + its own session rows.
    pub fn role(
        workspace_id: impl Into<String>,
        session_id: impl Into<String>,
        role_id: impl Into<String>,
    ) -> Self {
        Self {
            audience: MemoryAudience::Role,
            workspace_id: Some(workspace_id.into()),
            session_id: Some(session_id.into()),
            role_id: Some(role_id.into()),
        }
    }
}

/// Cross-session long-term memory entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryEntry {
    pub id: String,
    pub content: String,
    pub source_session_id: Option<String>,
    pub tags: Vec<String>,
    /// Free-form classification, e.g. `note`, `user_profile`, `preference`.
    pub kind: String,
    /// Marks user-profile facts that evolution must always consider.
    pub user_profile: bool,
    pub created_at: i64,
    pub updated_at: i64,
    /// Per-agent isolation: NULL = global memory, Some(id) = private to that role.
    pub role_id: Option<String>,
    /// Lifecycle tier (ADR-0043 P2): `working` | `episodic` | `semantic`.
    /// `working` is session-scoped scratch, `episodic` is a cross-session
    /// event record, `semantic` is a durable fact/preference.
    #[serde(default = "default_memory_layer")]
    pub layer: String,
    /// Bitemporal validity start (ms since epoch).
    #[serde(default)]
    pub valid_from: i64,
    /// Validity end (ms); `None` = currently valid. Invalidation writes this
    /// instead of deleting, so earlier states remain answerable.
    #[serde(default)]
    pub valid_to: Option<i64>,
    /// Visibility scope (ADR-0048). See [`MemoryScope`].
    #[serde(default)]
    pub scope: MemoryScope,
    /// Owning workspace; `None` only for `scope = Global`.
    #[serde(default)]
    pub workspace_id: Option<String>,
    /// Owning session; `Some` only for `scope = Session`.
    #[serde(default)]
    pub session_id: Option<String>,
    /// Source row when this entry is a grant-materialized copy (ADR-0048 §3).
    #[serde(default)]
    pub origin_memory_id: Option<String>,
    /// Grant that produced this copy, if any.
    #[serde(default)]
    pub grant_id: Option<String>,
    /// Last time this row was injected into a context; decay anchor (D12).
    #[serde(default)]
    pub last_recalled_at: Option<i64>,
    /// System time (T') at which the row was invalidated, distinct from the
    /// world-time `valid_to` (T). Written from P1 on; NULL before that.
    #[serde(default)]
    pub invalidated_at: Option<i64>,
}

fn default_memory_layer() -> String {
    "episodic".to_string()
}

/// What a memory grant authorises (ADR-0048 §3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantKind {
    /// Steward publishes a global fact down into one project.
    DispatchToProject,
    /// A RoleAgent asks to publish a fact as global; the human or the
    /// steward must confirm before the row is materialised.
    PublishGlobal,
}

impl GrantKind {
    pub fn as_str(self) -> &'static str {
        match self {
            GrantKind::DispatchToProject => "dispatch_to_project",
            GrantKind::PublishGlobal => "publish_global",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "dispatch_to_project" => Some(GrantKind::DispatchToProject),
            "publish_global" => Some(GrantKind::PublishGlobal),
            _ => None,
        }
    }
}

/// Lifecycle of a memory grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantStatus {
    Pending,
    Confirmed,
    Denied,
    Revoked,
}

impl GrantStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            GrantStatus::Pending => "pending",
            GrantStatus::Confirmed => "confirmed",
            GrantStatus::Denied => "denied",
            GrantStatus::Revoked => "revoked",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "pending" => Some(GrantStatus::Pending),
            "confirmed" => Some(GrantStatus::Confirmed),
            "denied" => Some(GrantStatus::Denied),
            "revoked" => Some(GrantStatus::Revoked),
            _ => None,
        }
    }
}

/// A scope grant (ADR-0048 §3). A grant never widens row visibility: confirming
/// it materialises a copy at the target scope with `origin_memory_id` and
/// `grant_id`, so revoking only has to invalidate that copy.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryGrant {
    pub id: String,
    pub kind: GrantKind,
    /// Source row the copy derives from (`None` for a brand-new fact).
    pub origin_memory_id: Option<String>,
    pub target_workspace_id: Option<String>,
    pub target_session_id: Option<String>,
    /// Content snapshot, so the copy stays valid if the source changes.
    pub content: String,
    /// `role:<id>` | `steward` | `user`.
    pub requested_by: String,
    pub decided_by: Option<String>,
    pub status: GrantStatus,
    pub source_session_id: Option<String>,
    pub created_at: i64,
    pub decided_at: Option<i64>,
}

/// Shared group-chat blackboard entry (append-only).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WhiteBoardNote {
    pub id: String,
    pub session_id: String,
    pub author_role_id: Option<String>,
    /// Structured note type, e.g. `finding`, `decision`, `question`, `artifact_ref`.
    pub note_type: String,
    pub body: String,
    pub refs: serde_json::Value,
    pub seq: i64,
    pub created_at: i64,
}

/// Board-level task status (kanban column). Distinct from [`RunState`]:
/// a Session spawns Tasks, each Task is executed by one or more Runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Backlog,
    Queued,
    Running,
    Done,
    Cancelled,
    Failed,
}

impl TaskStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            TaskStatus::Backlog => "backlog",
            TaskStatus::Queued => "queued",
            TaskStatus::Running => "running",
            TaskStatus::Done => "done",
            TaskStatus::Cancelled => "cancelled",
            TaskStatus::Failed => "failed",
        }
    }

    pub fn parse(s: &str) -> Option<TaskStatus> {
        match s {
            "backlog" => Some(TaskStatus::Backlog),
            "queued" => Some(TaskStatus::Queued),
            "running" => Some(TaskStatus::Running),
            "done" => Some(TaskStatus::Done),
            "cancelled" => Some(TaskStatus::Cancelled),
            "failed" => Some(TaskStatus::Failed),
            _ => None,
        }
    }
}

/// A unit of work created by a session (or the scheduler); executed by runs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Task {
    pub id: String,
    /// `None` when the task was created before any session was active
    /// (lazy session model). Dispatch/team-run falls back to the kernel's
    /// current session via `unwrap_or(fallback)`.
    pub session_id: Option<String>,
    pub title: String,
    pub description: String,
    pub status: TaskStatus,
    pub created_at: i64,
    pub updated_at: i64,
    pub workspace_id: String,
    /// Provenance of the card: 'manual' | 'schedule' | 'steward' (ADR 0029).
    #[serde(default = "default_task_source")]
    pub source: String,
    /// Team the task was dispatched to; backfilled once a dispatch is
    /// approved (proposal) or confirmed (direct dispatch).
    #[serde(default)]
    pub assignee_team_id: Option<String>,
    /// Creator reference: steward session id / schedule id / NULL.
    #[serde(default)]
    pub created_by: Option<String>,
}

fn default_task_source() -> String {
    "manual".to_string()
}

/// One execution attempt of a task; lifecycle governed by
/// [`crate::domain::run_state::RunState`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Run {
    pub id: String,
    pub task_id: String,
    pub session_id: String,
    pub status: crate::domain::run_state::RunState,
    /// Unix-ms of the last heartbeat (orphan detection compares against it).
    pub heartbeat_at: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    Pending,
    Approved,
    Denied,
}

impl ApprovalDecision {
    pub fn as_str(self) -> &'static str {
        match self {
            ApprovalDecision::Pending => "pending",
            ApprovalDecision::Approved => "approved",
            ApprovalDecision::Denied => "denied",
        }
    }

    pub fn parse(s: &str) -> Option<ApprovalDecision> {
        match s {
            "pending" => Some(ApprovalDecision::Pending),
            "approved" => Some(ApprovalDecision::Approved),
            "denied" => Some(ApprovalDecision::Denied),
            _ => None,
        }
    }
}

/// A sensitive-tool call awaiting a human decision.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Approval {
    pub id: String,
    pub run_id: String,
    pub tool_name: String,
    pub arguments_json: String,
    pub decision: ApprovalDecision,
    pub decided_at: Option<i64>,
    pub created_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalStatus {
    Pending,
    Approved,
    Denied,
}

impl ProposalStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            ProposalStatus::Pending => "pending",
            ProposalStatus::Approved => "approved",
            ProposalStatus::Denied => "denied",
        }
    }

    pub fn parse(s: &str) -> Option<ProposalStatus> {
        match s {
            "pending" => Some(ProposalStatus::Pending),
            "approved" => Some(ProposalStatus::Approved),
            "denied" => Some(ProposalStatus::Denied),
            _ => None,
        }
    }
}

/// An advisory team-formation plan awaiting a human decision (P2-F 组 2).
/// Producers (`scheduled` auto-formation, `idle` backlog scans, future
/// manual saves) record an LLM-planned draft here; approval materializes it
/// through `services::team_former::form_team_from_plan` — nothing is written
/// before the human says yes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Proposal {
    pub id: String,
    /// Proposal family; v1 ships `team_plan` only.
    pub kind: String,
    /// Producer of the proposal: `scheduled` | `idle` | `manual`.
    pub source: String,
    /// Serialized `services::team_former::TeamPlanDraft`.
    pub plan_json: String,
    pub status: ProposalStatus,
    pub workspace_id: String,
    pub resolved_at: Option<i64>,
    pub created_at: i64,
}

/// Target type a schedule creates when it fires.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleTargetKind {
    Task,
    Chat,
    Group,
}

impl ScheduleTargetKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ScheduleTargetKind::Task => "task",
            ScheduleTargetKind::Chat => "chat",
            ScheduleTargetKind::Group => "group",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "task" => Some(ScheduleTargetKind::Task),
            "chat" => Some(ScheduleTargetKind::Chat),
            "group" => Some(ScheduleTargetKind::Group),
            _ => None,
        }
    }
}

/// Whether a schedule creates a new session per trigger or reuses one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleSessionMode {
    PerTrigger,
    Reuse,
}

impl ScheduleSessionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ScheduleSessionMode::PerTrigger => "per_trigger",
            ScheduleSessionMode::Reuse => "reuse",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "per_trigger" => Some(ScheduleSessionMode::PerTrigger),
            "reuse" => Some(ScheduleSessionMode::Reuse),
            _ => None,
        }
    }
}

/// A cron/interval trigger that generates queued tasks or conversations.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Schedule {
    pub id: String,
    pub name: String,
    /// 5-field cron subset or `@every <seconds>` (see scheduler_service).
    pub cron_expr: String,
    pub task_title: String,
    pub task_description: String,
    pub enabled: bool,
    pub last_triggered_at: Option<i64>,
    pub next_trigger_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
    pub target_kind: ScheduleTargetKind,
    pub agent: Option<(AgentRefKind, String)>,
    pub team_id: Option<String>,
    pub session_mode: ScheduleSessionMode,
    pub session_id: Option<String>,
    pub auto_dispatch: bool,
    pub workspace_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptStatus {
    Candidate,
    Active,
    Retired,
}

/// Versioned system-prompt record produced by the evolution engine.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PromptVersion {
    pub id: String,
    /// Prompt slot name, default `"system_prompt"`; evolution may version others.
    pub plugin: String,
    pub version: i64,
    pub status: PromptStatus,
    pub content: String,
    /// Human/LLM-readable diff against `parent_version`.
    pub diff_text: Option<String>,
    pub parent_version: Option<i64>,
    pub activated_at: Option<i64>,
    pub created_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CliFlavor {
    ClaudeCode,
    Codex,
    Plain,
}

impl CliFlavor {
    pub fn as_str(self) -> &'static str {
        match self {
            CliFlavor::ClaudeCode => "claude_code",
            CliFlavor::Codex => "codex",
            CliFlavor::Plain => "plain",
        }
    }

    pub fn parse(s: &str) -> Option<CliFlavor> {
        match s {
            "claude_code" => Some(CliFlavor::ClaudeCode),
            "codex" => Some(CliFlavor::Codex),
            "plain" => Some(CliFlavor::Plain),
            _ => None,
        }
    }
}

/// An executable external CLI agent (Claude Code / Codex / custom scripts).
/// `args` is a JSON array template supporting a `{prompt}` placeholder;
/// `env` is a JSON object of extra environment variables.
/// `model_id` optionally pins a specific model served by this CLI agent,
/// enabling per-ModelId binding granularity in the Roles UI.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentProfile {
    pub id: String,
    pub name: String,
    /// Adapter kind; v1 only supports `cli`.
    pub adapter: String,
    pub flavor: CliFlavor,
    pub command: String,
    pub args: serde_json::Value,
    pub env: serde_json::Value,
    pub working_dir: Option<String>,
    pub enabled: bool,
    #[serde(default)]
    pub model_id: Option<String>,
    /// CLI 会话保持参数模板（ADR 0012 D6），如 `--resume {session_id}`。
    /// 非空时覆盖方言默认；`{session_id}` 占位符运行时替换。
    #[serde(default)]
    pub resume_args: Option<String>,
    /// 续传参数前缀模板（ADR-0047 P2）：token 插在 `{prompt}` 之前（子命令
    /// 之后），供 Codex 这类 `exec resume <id>` 顺序敏感的 CLI 使用。
    #[serde(default)]
    pub resume_prefix_args: Option<String>,
    /// BTW 旁问专用 argv 模板（ADR-0047 D8）：支持 `{session_id}` / `{prompt}`
    /// 占位符；非空时覆盖方言默认（只读/禁写参数）。
    #[serde(default)]
    pub btw_args: Option<String>,
    /// BTW 旁问专用环境变量（JSON object，值为字符串），例如 opencode 的
    /// `OPENCODE_PERMISSION`。非空时与进程环境合并（profile 值优先）。
    #[serde(default)]
    pub btw_env: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Per (session, role_agent) CLI Agent session handle (ADR 0012 D4).
/// Stores the CLI Agent's own session id for resume — different Role Agents
/// each hold an independent handle, even if bound to the same CLI Agent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionCliHandle {
    pub session_id: String,
    pub role_agent_id: String,
    pub agent_profile_id: String,
    pub cli_session_id: Option<String>,
    pub updated_at: i64,
}

/// Per (session, role_agent) CLI session handle used by **BTW 旁问**
/// (ADR-0047 D8). Deliberately a separate table from `session_cli_handles`:
/// a side question may fork or create its own CLI session, and that id must
/// never overwrite the main conversation's resume handle.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionBtwCliHandle {
    pub session_id: String,
    pub role_agent_id: String,
    pub agent_profile_id: String,
    pub cli_session_id: Option<String>,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntegrationKind {
    FeishuBot,
    QqWebhook,
    Telemetry,
}

impl IntegrationKind {
    pub fn as_str(self) -> &'static str {
        match self {
            IntegrationKind::FeishuBot => "feishu_bot",
            IntegrationKind::QqWebhook => "qq_webhook",
            IntegrationKind::Telemetry => "telemetry",
        }
    }

    pub fn parse(s: &str) -> Option<IntegrationKind> {
        match s {
            "feishu_bot" => Some(IntegrationKind::FeishuBot),
            "qq_webhook" => Some(IntegrationKind::QqWebhook),
            "telemetry" => Some(IntegrationKind::Telemetry),
            _ => None,
        }
    }
}

/// An outbound integration endpoint: bot webhook or telemetry receiver
/// (`integrations` table, migration 0004). `config` carries endpoint fields
/// such as `webhook_url`, `secret` (feishu) and `headers`; `events` lists the
/// bus topics the integration subscribes to.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Integration {
    pub id: String,
    pub name: String,
    pub kind: IntegrationKind,
    pub config: serde_json::Value,
    pub events: Vec<String>,
    pub enabled: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Attachment kind — how the file entered the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentKind {
    File,
    Image,
    Paste,
    Text,
}

impl AttachmentKind {
    pub fn as_str(self) -> &'static str {
        match self {
            AttachmentKind::File => "file",
            AttachmentKind::Image => "image",
            AttachmentKind::Paste => "paste",
            AttachmentKind::Text => "text",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "file" => Some(AttachmentKind::File),
            "image" => Some(AttachmentKind::Image),
            "paste" => Some(AttachmentKind::Paste),
            "text" => Some(AttachmentKind::Text),
            _ => None,
        }
    }
}

/// Per-session attachment metadata (content-addressed on disk).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Attachment {
    pub id: String,
    pub session_id: String,
    pub seq: Option<i64>,
    pub kind: AttachmentKind,
    pub name: String,
    pub mime: String,
    pub rel_path: String,
    pub size_bytes: i64,
    pub sha256: String,
    pub created_at: i64,
}

// ---------------------------------------------------------------------------
// Self-Evolution settings (PrimeAgent Continual Harness H=(ρ,G,K,M) + RSI +
// Hermes auto-skill-creation). Stored as a single JSON row in `app_settings`
// under key `evolution_settings`. The four value objects map to the four
// configuration dimensions exposed in the Settings → 自进化 tab.
// ---------------------------------------------------------------------------

/// Minimum-edit strategy for GEPA-style prompt refinement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RefineStrategy {
    #[default]
    PromptNote,
    Memory,
    Skill,
    SubAgentSpec,
}

/// Format for auto-created skill documents (agentskills.io compatible).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SkillFormat {
    #[default]
    SkillMd,
}

/// Cross-session memory retrieval strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RetrievalStrategy {
    #[default]
    Keyword,
    Semantic,
    Hybrid,
}

/// Dimension (1): allowlisted online learning sources.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OnlineLearningConfig {
    pub authorized: bool,
    pub allowlist: Vec<String>,
}

impl Default for OnlineLearningConfig {
    fn default() -> Self {
        Self {
            authorized: false,
            allowlist: DEFAULT_RESEARCH_DOMAINS
                .iter()
                .map(|s| s.to_string())
                .collect(),
        }
    }
}

/// Dimension (2): GEPA-style reflection / refinement parameters.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RefineConfig {
    pub trigger_failures: u32,
    pub min_edit_strategy: RefineStrategy,
    pub evidence_threshold: f64,
    pub rollback_enabled: bool,
}

impl Default for RefineConfig {
    fn default() -> Self {
        Self {
            trigger_failures: 3,
            min_edit_strategy: RefineStrategy::default(),
            evidence_threshold: 0.8,
            rollback_enabled: true,
        }
    }
}

/// Dimension (3): automatic skill creation (Hermes-style).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SkillCreationConfig {
    pub enabled: bool,
    pub format: SkillFormat,
}

/// Per-role memory configuration stored in `Role.params["memory"]`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoleMemoryConfig {
    pub enabled: bool,
    pub tags: Vec<String>,
    pub auto_remember: AutoRemember,
}

/// Auto-remember strategy for turn-end memory writing.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoRemember {
    #[default]
    Off,
    UserInputOnly,
}

/// Dimension (4): persistent memory policy.
///
/// The embedding fields are an explicit opt-in (ADR-0044): leaving
/// `embedding_provider_id` / `embedding_model` empty keeps retrieval on the
/// keyword/FTS paths byte-for-byte identical to the pre-ADR behaviour, and
/// nothing ever leaves the machine.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryPolicy {
    pub retention_days: u32,
    pub retrieval: RetrievalStrategy,
    /// ProviderConfig id whose base URL/key serve embedding requests.
    #[serde(default)]
    pub embedding_provider_id: Option<String>,
    /// Embedding model id sent on the wire.
    #[serde(default)]
    pub embedding_model: Option<String>,
    /// Candidates fetched per retrieval channel before fusion.
    #[serde(default = "default_embedding_top_k")]
    pub embedding_top_k: u32,
    /// Reciprocal-rank-fusion smoothing constant.
    #[serde(default = "default_hybrid_rrf_k")]
    pub hybrid_rrf_k: u32,
    /// Minimum cosine for the semantic channel (single-channel hits only).
    #[serde(default = "default_min_similarity")]
    pub min_similarity: f32,
    /// Session-scope TTL in days (ADR-0048 D11). Session memory is storage-
    /// bounded but not deleted when the session goes away.
    #[serde(default = "default_session_retention_days")]
    pub session_retention_days: u32,
    /// Project-scope TTL in days. `retention_days` stays as the compatible
    /// alias for this value.
    #[serde(default = "default_project_retention_days")]
    pub project_retention_days: u32,
    /// Global-scope TTL in days; `0` = never auto-retire (ADR-0048 D11).
    #[serde(default)]
    pub global_retention_days: u32,
    /// Recency-decay half life in hours (ADR-0048 D12, 138h ≈ 5.8 days).
    #[serde(default = "default_decay_half_life_hours")]
    pub decay_half_life_hours: u32,
}

fn default_embedding_top_k() -> u32 {
    40
}

fn default_hybrid_rrf_k() -> u32 {
    60
}

fn default_min_similarity() -> f32 {
    0.25
}

fn default_session_retention_days() -> u32 {
    14
}

fn default_project_retention_days() -> u32 {
    90
}

fn default_decay_half_life_hours() -> u32 {
    138
}

impl MemoryPolicy {
    /// TTL for one scope (ADR-0048 §4). `0` means "never auto-retire".
    pub fn retention_days_for(&self, scope: MemoryScope) -> u32 {
        match scope {
            MemoryScope::Session => self.session_retention_days,
            MemoryScope::Project => {
                if self.project_retention_days == 0 {
                    self.retention_days
                } else {
                    self.project_retention_days
                }
            }
            MemoryScope::Global => self.global_retention_days,
        }
    }

    /// True when the policy names both an embedding endpoint and a model.
    /// Capability tags on a provider are NOT authorization (ADR-0044 §8).
    pub fn embedding_enabled(&self) -> bool {
        self.embedding_provider_id.is_some() && self.embedding_model.is_some()
    }
}

impl Default for MemoryPolicy {
    fn default() -> Self {
        Self {
            retention_days: 90,
            retrieval: RetrievalStrategy::default(),
            embedding_provider_id: None,
            embedding_model: None,
            embedding_top_k: default_embedding_top_k(),
            hybrid_rrf_k: default_hybrid_rrf_k(),
            min_similarity: default_min_similarity(),
            session_retention_days: default_session_retention_days(),
            project_retention_days: default_project_retention_days(),
            global_retention_days: 0,
            decay_half_life_hours: default_decay_half_life_hours(),
        }
    }
}

/// Dimension (5): B1 user-layer self-evolution trigger and anti-fatigue config
/// (ADR-0025 §2.1 Slice 3).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct B1Config {
    /// Idle debounce window in seconds before triggering sedimentation check
    /// (ADR §2.1.2: default 60s).
    pub idle_debounce_secs: u64,
    /// Forced cooldown between two sedimentation proposals in the same session
    /// (ADR §2.1.3: default 600s = 10min).
    pub cooldown_secs: u64,
    /// Daily token budget for silent sedimentation judgments (ADR §2.1.3).
    pub daily_token_budget: u32,
    /// Whether dynamic debounce/cooldown adaptation is enabled (ADR §2.1.4).
    pub adaptive_enabled: bool,
    /// Minimum confidence threshold for high-confidence trigger (ADR §5: 0.8).
    pub min_confidence: f64,
}

impl Default for B1Config {
    fn default() -> Self {
        Self {
            idle_debounce_secs: 60,
            cooldown_secs: 600,
            daily_token_budget: 50_000,
            adaptive_enabled: true,
            min_confidence: 0.8,
        }
    }
}

/// Top-level self-evolution configuration aggregating all dimensions.
/// Stored as JSON in `app_settings` (key = `evolution_settings`).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EvolutionSettings {
    pub online_learning: OnlineLearningConfig,
    pub refine: RefineConfig,
    pub skill_creation: SkillCreationConfig,
    pub memory_policy: MemoryPolicy,
    #[serde(default)]
    pub b1: B1Config,
}

/// Default research domains — mirrors `evolution::research::ResearchAllowlist::DOMAINS`.
/// Duplicated here to avoid a domain → evolution dependency (domain is lower-level).
const DEFAULT_RESEARCH_DOMAINS: [&str; 9] = [
    "github.com",
    "raw.githubusercontent.com",
    "deepseek.com",
    "shikigami.dev",
    "t3.codes",
    "1code.dev",
    "aoagents.dev",
    "parallelcode.app",
    "agor.live",
];

/// ADR 0015: Message queue entry — a user message waiting to be processed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageQueueEntry {
    pub id: String,
    pub session_id: String,
    pub text: String,
    pub status: QueueStatus,
    pub seq: i64,
    pub created_at: i64,
}

/// Processing status of a queue entry.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum QueueStatus {
    Queued,
    Processing,
    Done,
    Failed,
}

impl QueueStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            QueueStatus::Queued => "queued",
            QueueStatus::Processing => "processing",
            QueueStatus::Done => "done",
            QueueStatus::Failed => "failed",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evolution_settings_default_values() {
        let s = EvolutionSettings::default();
        assert!(!s.online_learning.authorized);
        assert_eq!(s.online_learning.allowlist.len(), 9);
        assert!(s
            .online_learning
            .allowlist
            .contains(&"github.com".to_string()));
        assert_eq!(s.refine.trigger_failures, 3);
        assert_eq!(s.refine.evidence_threshold, 0.8);
        assert!(s.refine.rollback_enabled);
        assert!(matches!(
            s.refine.min_edit_strategy,
            RefineStrategy::PromptNote
        ));
        assert!(!s.skill_creation.enabled);
        assert!(matches!(s.skill_creation.format, SkillFormat::SkillMd));
        assert_eq!(s.memory_policy.retention_days, 90);
        assert!(matches!(
            s.memory_policy.retrieval,
            RetrievalStrategy::Keyword
        ));
    }

    #[test]
    fn evolution_settings_roundtrip_serde() {
        let original = EvolutionSettings {
            online_learning: OnlineLearningConfig {
                authorized: true,
                allowlist: vec!["custom.dev".into()],
            },
            refine: RefineConfig {
                trigger_failures: 5,
                min_edit_strategy: RefineStrategy::Skill,
                evidence_threshold: 0.9,
                rollback_enabled: false,
            },
            skill_creation: SkillCreationConfig {
                enabled: true,
                format: SkillFormat::SkillMd,
            },
            memory_policy: MemoryPolicy {
                retention_days: 180,
                retrieval: RetrievalStrategy::Hybrid,
                ..MemoryPolicy::default()
            },
            b1: B1Config {
                idle_debounce_secs: 90,
                cooldown_secs: 900,
                daily_token_budget: 100_000,
                adaptive_enabled: false,
                min_confidence: 0.85,
            },
        };
        let json = serde_json::to_string(&original).unwrap();
        let decoded: EvolutionSettings = serde_json::from_str(&json).unwrap();
        assert!(decoded.online_learning.authorized);
        assert_eq!(decoded.online_learning.allowlist, vec!["custom.dev"]);
        assert_eq!(decoded.refine.trigger_failures, 5);
        assert!(matches!(
            decoded.refine.min_edit_strategy,
            RefineStrategy::Skill
        ));
        assert_eq!(decoded.refine.evidence_threshold, 0.9);
        assert!(!decoded.refine.rollback_enabled);
        assert!(decoded.skill_creation.enabled);
        assert_eq!(decoded.memory_policy.retention_days, 180);
        assert!(matches!(
            decoded.memory_policy.retrieval,
            RetrievalStrategy::Hybrid
        ));
        assert_eq!(decoded.b1.idle_debounce_secs, 90);
        assert_eq!(decoded.b1.cooldown_secs, 900);
        assert_eq!(decoded.b1.daily_token_budget, 100_000);
        assert!(!decoded.b1.adaptive_enabled);
        assert!((decoded.b1.min_confidence - 0.85).abs() < 1e-9);
    }

    #[test]
    fn evolution_settings_snake_case_serde() {
        let json = r#"{
            "online_learning": {"authorized": true, "allowlist": []},
            "refine": {"trigger_failures": 1, "min_edit_strategy": "memory", "evidence_threshold": 0.5, "rollback_enabled": true},
            "skill_creation": {"enabled": false, "format": "skill_md"},
            "memory_policy": {"retention_days": 1, "retrieval": "semantic"}
        }"#;
        let decoded: EvolutionSettings = serde_json::from_str(json).unwrap();
        assert!(decoded.online_learning.authorized);
        assert!(matches!(
            decoded.refine.min_edit_strategy,
            RefineStrategy::Memory
        ));
        assert!(matches!(
            decoded.memory_policy.retrieval,
            RetrievalStrategy::Semantic
        ));
        // b1 uses #[serde(default)] — missing field yields B1Config::default().
        assert_eq!(decoded.b1.idle_debounce_secs, 60);
        assert_eq!(decoded.b1.cooldown_secs, 600);
        assert!(decoded.b1.adaptive_enabled);
    }

    #[test]
    fn evolution_settings_default_json_roundtrip() {
        let defaults = EvolutionSettings::default();
        let json = serde_json::to_string(&defaults).unwrap();
        let decoded: EvolutionSettings = serde_json::from_str(&json).unwrap();
        assert_eq!(
            decoded.refine.trigger_failures,
            defaults.refine.trigger_failures
        );
        assert_eq!(
            decoded.refine.evidence_threshold,
            defaults.refine.evidence_threshold
        );
        assert_eq!(
            decoded.memory_policy.retention_days,
            defaults.memory_policy.retention_days
        );
        assert_eq!(
            decoded.online_learning.allowlist,
            defaults.online_learning.allowlist
        );
    }

    #[test]
    fn reasoning_effort_roundtrips_all_six_levels() {
        for (wire, variant) in [
            ("low", ReasoningEffort::Low),
            ("medium", ReasoningEffort::Medium),
            ("high", ReasoningEffort::High),
            ("xhigh", ReasoningEffort::XHigh),
            ("max", ReasoningEffort::Max),
            ("ultra", ReasoningEffort::Ultra),
        ] {
            assert_eq!(variant.as_str(), wire);
            assert_eq!(ReasoningEffort::parse(wire), Some(variant));
            assert_eq!(serde_json::to_value(variant).unwrap(), wire);
            assert_eq!(
                serde_json::from_value::<ReasoningEffort>(serde_json::json!(wire)).unwrap(),
                variant
            );
        }
        assert_eq!(ReasoningEffort::ALL.len(), 6);
    }

    #[test]
    fn provider_reasoning_efforts_use_provider_override_or_protocol_default() {
        let mut settings = ProviderSettings::default();
        assert_eq!(
            settings.effective_reasoning_efforts(ProviderProtocol::OpenAiCompatible),
            ReasoningEffort::ALL.to_vec()
        );
        assert_eq!(
            settings.effective_reasoning_efforts(ProviderProtocol::AnthropicCompatible),
            ReasoningEffort::STANDARD.to_vec()
        );
        settings.supported_reasoning_efforts = vec![ReasoningEffort::Ultra];
        assert_eq!(
            settings.effective_reasoning_efforts(ProviderProtocol::AnthropicCompatible),
            vec![ReasoningEffort::Ultra]
        );
    }

    #[test]
    fn legacy_model_strings_default_reasoning_effort_to_none() {
        let params = serde_json::json!({
            "settings": { "models": ["gpt-4o", "o3"] }
        });
        let settings = ProviderSettings::from_params(&params);
        assert_eq!(settings.models.len(), 2);
        assert!(settings
            .models
            .iter()
            .all(|m| m.reasoning_effort.is_none() && m.top_p.is_none()));
        assert_eq!(settings.models[0].capabilities, vec![Capability::Reasoning]);
    }

    #[test]
    fn model_entry_reasoning_effort_roundtrips_lowercase() {
        let params = serde_json::json!({
            "settings": {
                "models": [{
                    "id": "o3",
                    "capabilities": ["reasoning"],
                    "temperature": 0.2,
                    "top_p": 0.9,
                    "max_tokens": 2048,
                    "reasoning_effort": "high"
                }]
            }
        });
        let settings = ProviderSettings::from_params(&params);
        let entry = settings.model("o3").expect("model entry");
        assert_eq!(entry.reasoning_effort, Some(ReasoningEffort::High));
        assert_eq!(entry.top_p, Some(0.9));
        let encoded = serde_json::to_value(&settings).unwrap();
        assert_eq!(encoded["models"][0]["reasoning_effort"], "high");
    }

    #[test]
    fn stale_default_model_resolves_to_none_instead_of_switching() {
        let stale = serde_json::json!({
            "settings": { "default_model": "gone", "models": [{ "id": "a" }, { "id": "b" }] }
        });
        assert_eq!(ProviderSettings::from_params(&stale).resolve_model(), None);
        let ok = serde_json::json!({
            "settings": { "default_model": "b", "models": [{ "id": "a" }, { "id": "b" }] }
        });
        assert_eq!(
            ProviderSettings::from_params(&ok)
                .resolve_model()
                .as_deref(),
            Some("b")
        );
        // Empty / whitespace-only default_model counts as unset.
        let blank = serde_json::json!({
            "settings": { "default_model": "  ", "models": [] }
        });
        assert_eq!(ProviderSettings::from_params(&blank).resolve_model(), None);
    }

    #[test]
    fn model_capabilities_merge_legacy_provider_level_tags() {
        let config = ProviderConfig {
            id: "p1".into(),
            name: "p1".into(),
            protocol: ProviderProtocol::OpenAiCompatible,
            base_url: "http://localhost:9/v1".into(),
            keyring_ref: None,
            capabilities: vec!["image".into()],
            is_master: false,
            params: serde_json::json!({
                "settings": { "models": ["legacy-model"] }
            }),
            created_at: 1,
            updated_at: 1,
        };
        let caps = config
            .model_capabilities("legacy-model")
            .expect("listed model");
        assert!(caps.contains(&Capability::Reasoning));
        assert!(caps.contains(&Capability::Image));
        assert!(config.model_capabilities("ghost").is_none());

        // Explicit per-model entries stay strict: provider-level tags no
        // longer inflate a modern model's capabilities (ADR-0049 D8).
        let modern = ProviderConfig {
            capabilities: vec!["image".into()],
            params: serde_json::json!({
                "settings": { "models": [{ "id": "text", "capabilities": ["reasoning"] }] }
            }),
            ..config
        };
        assert_eq!(
            modern.model_capabilities("text"),
            Some(vec![Capability::Reasoning])
        );
    }
}
