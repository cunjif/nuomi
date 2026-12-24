//! Kernel assembly facade: one struct that boots a fully wired harness
//! kernel (storage + provider + plugins) for the headless CLI and tests.
//!
//! SPEC T10 / AC17–AC18. The CLI reads `NUOMI_API_KEY` from the environment;
//! keys are never persisted or logged.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use serde_json::json;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::domain::{new_id, now_ms, AutoRemember, EventRecord, ProviderProtocol, Session};
use crate::harness::config_bridge::ConfigRpc;
use crate::harness::sideload::{
    apply_to_report, scan, BootReport, LoadOutcome, SideloadedPlugin, Tolerant,
};
use crate::harness::{Context, HarnessError, Kernel, Plugin};
use crate::plugins::sdk_builtin;
use crate::plugins::{
    agent_task_tools::{build_agent_task_tools, AgentTaskToolContext},
    BuiltinLanguagePlugin, DeltaCallback, HookRegistry, HooksPlugin, LoopConfig, LoopEngine,
    LoopRunResult, MemoryPlugin, MemoryService, SandboxPlugin, SandboxService, SystemPromptPlugin,
    SystemPromptService, ToolRegistry, ToolsPlugin, TurnHook, TurnOverride,
};
use crate::providers::{
    sensenova_base_url, AnthropicCompatibleClient, ChatMessage, ChatResponse, FakeLlm, LlmProvider,
    MessageRole, OpenAiCompatibleClient,
};
use crate::sdk::SdkRegistry;
use crate::store::{migrations, repos, Db};
use crate::{CoreError, CoreResult};

use crate::services::RoleOverlay;
use rusqlite::OptionalExtension;

const DEFAULT_SYSTEM_PROMPT: &str = "You are nuomi, a helpful agent.";

/// Default CubeSandbox-class runtime service endpoint (ADR-0022).
const DEFAULT_SANDBOX_CUBE_URL: &str = "http://127.0.0.1:8819";
/// `app_settings` key overriding the sandbox service endpoint.
const SANDBOX_CUBE_URL_SETTING: &str = "sandbox_cube_url";

/// Resolves the sandbox executor endpoint: the `NUOMI_SANDBOX_CUBE_URL`
/// environment variable wins (tests/CI), then the persisted
/// `sandbox_cube_url` setting, then the default loopback endpoint.
async fn resolve_sandbox_base_url(db_path: &Arc<str>) -> String {
    if let Ok(url) = std::env::var("NUOMI_SANDBOX_CUBE_URL") {
        let url = url.trim().to_string();
        if !url.is_empty() {
            return url;
        }
    }
    let path = Arc::clone(db_path);
    let persisted = tokio::task::spawn_blocking(move || {
        let db = Db::open(&path)?;
        repos::settings::get(&db.0, SANDBOX_CUBE_URL_SETTING)
    })
    .await;
    if let Ok(Ok(Some(raw))) = persisted {
        let raw = raw.trim().to_string();
        if !raw.is_empty() {
            return raw;
        }
    }
    DEFAULT_SANDBOX_CUBE_URL.to_string()
}

/// Title for brand-new sessions until the first user task derives a real
/// one. Shared single source of truth by:
/// - CLI path (`create_session_row`)
/// - UI path (`impl_create_session` in `src-tauri::commands`)
/// - Unnamed-state judgement (`is_unnamed_title`)
///
/// Per ADR 0013 / spec §4.4.2, callers must reference this constant instead
/// of hardcoding the literal.
pub const DEFAULT_SESSION_TITLE: &str = "nuomi session";

/// Returns true when a session title is in the "unnamed" state and thus
/// eligible for auto-derivation. Two representations are treated as unnamed
/// (spec §5.1.1 rule 2):
///   1. Exactly the [`DEFAULT_SESSION_TITLE`] placeholder (CLI path).
///   2. Blank — empty string or whitespace-only (UI path stores `""` when
///      the user omits a title; also covers legacy rows).
///
/// A user-named session (neither placeholder nor blank) returns `false` and
/// is never overwritten by auto-derivation (spec §5.1.1 rule 3).
pub fn is_unnamed_title(title: &str) -> bool {
    title == DEFAULT_SESSION_TITLE || title.trim().is_empty()
}

/// Auto-derived titles never exceed this many characters.
const TITLE_MAX_CHARS: usize = 40;

/// Above this character count the input is considered "long" and a
/// keyword-frequency extractor replaces first-line/first-sentence heuristics.
const TITLE_LONG_THRESHOLD: usize = 200;

/// A concrete model endpoint (CLI v1: key comes from `NUOMI_API_KEY`).
#[derive(Debug, Clone)]
pub struct ProviderEndpoint {
    pub protocol: ProviderProtocol,
    pub base_url: String,
    /// Passed in memory only; never written to disk or logs.
    pub api_key: String,
    pub model: String,
}

/// Which LLM backs the kernel.
#[derive(Debug, Clone)]
pub enum ProviderSource {
    Endpoint(ProviderEndpoint),
    /// Deterministic playback provider — shared by tests and demo mode.
    Fake(Vec<ChatResponse>),
}

#[derive(Debug, Clone)]
pub struct NuomiConfig {
    pub db_path: PathBuf,
    pub provider: ProviderSource,
    /// Additional plugin side-load directories (ADR 0009), searched after
    /// `NUOMI_PLUGIN_PATH` and before the user config dir. Empty = defaults.
    pub plugin_paths: Vec<PathBuf>,
    /// Safe Mode (ADR-0025 §6.2/§6.7): skips all third-party sideload
    /// plugins and evolved overlays (`.nuomi/plugins/evolved/`). Only
    /// built-in plugins are registered. Set by `--safe-mode` CLI flag or
    /// by the crash watchdog when `boot_attempt.count >= CRASH_THRESHOLD`.
    pub safe_mode: bool,
}

impl NuomiConfig {
    pub fn new(db_path: PathBuf, endpoint: ProviderEndpoint) -> Self {
        Self {
            db_path,
            provider: ProviderSource::Endpoint(endpoint),
            plugin_paths: Vec::new(),
            safe_mode: false,
        }
    }

    /// TEST/DEMO-ONLY: boots against a scripted [`FakeLlm`] instead of a
    /// real endpoint.
    pub fn with_fake_provider(db_path: PathBuf, script: Vec<ChatResponse>) -> Self {
        Self {
            db_path,
            provider: ProviderSource::Fake(script),
            plugin_paths: Vec::new(),
            safe_mode: false,
        }
    }

    /// Sets additional plugin side-load directories (ADR 0009).
    pub fn with_plugin_paths(mut self, paths: Vec<PathBuf>) -> Self {
        self.plugin_paths = paths;
        self
    }

    /// Enables Safe Mode (ADR-0025 §6.2/§6.7).
    pub fn with_safe_mode(mut self, safe: bool) -> Self {
        self.safe_mode = safe;
        self
    }
}

struct SessionState {
    /// `None` until the first operation that needs a session (lazy create
    /// on first `run_task`/`ensure_session_id`). Avoids creating an empty
    /// session row on every boot.
    session_id: Option<String>,
    /// Rebuilt transcript prefix (populated by `resume`, extended after
    /// every successful run).
    history: Vec<ChatMessage>,
    /// Live-stream delta ordinal for the active session (1-based, in-memory
    /// only, reset whenever the session switches). NON-PERSISTENT by design:
    /// it exists purely so consumers can dedupe replays and restore order
    /// within one live `session.delta` stream. The authoritative ordering seq
    /// for durable rows stays the per-aggregate `seq` assigned by the
    /// `events` table (`repos::events::append`) — the two never mix.
    delta_seq: Arc<AtomicU64>,
}

/// Shared per-session message injection queue (ADR-0030). Background tasks
/// (e.g. self-dispatched team runs) push messages here; `run_turn` drains
/// them into the transcript before the next loop iteration.
pub type SessionInjectionQueue = Arc<StdMutex<HashMap<String, VecDeque<String>>>>;

/// One running conversation turn, exposed to the shell (ADR-0047 D3/D9).
///
/// - `live_transcript` is mirrored by the loop at step boundaries, so a side
///   question can see this turn's tool rounds before they are persisted.
/// - `steering` / `follow_ups` are the loop's own queues: a `steerSession`
///   call pushes into them and the loop drains them at its safe points.
/// - the provider/model/prompt/cache fields let a side question reuse the
///   exact request shape, which keeps the prompt-cache prefix warm.
#[derive(Clone)]
pub struct TurnHandle {
    pub turn_id: String,
    pub steering: Arc<StdMutex<VecDeque<String>>>,
    pub follow_ups: Arc<StdMutex<VecDeque<String>>>,
    pub live_transcript: Arc<StdMutex<Vec<ChatMessage>>>,
    pub provider: Arc<dyn LlmProvider>,
    pub model: String,
    pub system_prompt: Option<String>,
    pub temperature: Option<f64>,
    pub cache_scope: Option<String>,
    /// True when the turn runs on a CLI agent adapter (cannot be steered).
    pub cli_bound: bool,
    pub started_at: i64,
}

/// `session_id -> running turn` (ADR-0047). One turn per session: the shell
/// already serialises turns through `sessions.agent_busy`.
#[derive(Default, Clone)]
pub struct SessionTurnRegistry {
    inner: Arc<StdMutex<HashMap<String, TurnHandle>>>,
}

impl SessionTurnRegistry {
    pub fn register(&self, session_id: &str, handle: TurnHandle) {
        let mut map = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.insert(session_id.to_string(), handle);
    }

    /// Removes the entry only when it is still the turn that registered it
    /// (a newer turn must never be evicted by a late cleaner).
    pub fn deregister(&self, session_id: &str, turn_id: &str) {
        let mut map = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if map
            .get(session_id)
            .is_some_and(|handle| handle.turn_id == turn_id)
        {
            map.remove(session_id);
        }
    }

    pub fn get(&self, session_id: &str) -> Option<TurnHandle> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(session_id)
            .cloned()
    }

    /// Snapshot of the in-flight transcript, when a turn is running.
    pub fn live_transcript(&self, session_id: &str) -> Option<Vec<ChatMessage>> {
        let map = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.get(session_id).map(|handle| {
            handle
                .live_transcript
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        })
    }
}

/// ADR-0045 rollout switches read from `app_settings` once per run. The
/// unified executor and cache-first paths default to **true** now that the
/// double-run comparison passes; an explicit `0/false/off` row opts out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolSwitches {
    pub unified_executor: bool,
    pub cache_first: bool,
    pub host_fs: bool,
    pub annotations_strict: bool,
    pub tool_search: bool,
    pub codegen: bool,
}

impl Default for ToolSwitches {
    fn default() -> Self {
        Self {
            unified_executor: true,
            cache_first: true,
            host_fs: true,
            annotations_strict: true,
            tool_search: false,
            codegen: false,
        }
    }
}

fn parse_switch(value: &str, default: bool) -> bool {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" => true,
        "0" | "false" | "off" => false,
        _ => default,
    }
}

/// Reads one boolean flag from `app_settings` (blocking work off-runtime).
pub async fn tool_flag(db_path: &Arc<str>, key: &str, default: bool) -> bool {
    let path = Arc::clone(db_path);
    let key = key.to_string();
    tokio::task::spawn_blocking(move || {
        let Ok(db) = Db::open(&path) else {
            return default;
        };
        match crate::store::repos::settings::get(&db.0, &key) {
            Ok(Some(value)) => parse_switch(&value, default),
            _ => default,
        }
    })
    .await
    .unwrap_or(default)
}

async fn tool_switches(db_path: &Arc<str>) -> ToolSwitches {
    let path = Arc::clone(db_path);
    tokio::task::spawn_blocking(move || {
        let Ok(db) = Db::open(&path) else {
            return ToolSwitches::default();
        };
        let read = |key: &str, default: bool| {
            crate::store::repos::settings::get(&db.0, key)
                .ok()
                .flatten()
                .map(|value| parse_switch(&value, default))
                .unwrap_or(default)
        };
        ToolSwitches {
            unified_executor: read("tools.unified_executor", true),
            cache_first: read("tools.cache_first", true),
            host_fs: read("tools.host_fs_enabled", true),
            annotations_strict: read("tools.annotations_strict", true),
            tool_search: read("tools.tool_search_enabled", false),
            codegen: read("tools.codegen_enabled", false),
        }
    })
    .await
    .unwrap_or_else(|_| ToolSwitches::default())
}

/// MCP servers are user configuration; boot reads the enabled rows and
/// hands them to the plugin. Pending servers still connect so their tool set
/// can be listed for approval (approved tools alone enter the registry).
async fn load_mcp_configs(db_path: &Arc<str>) -> Vec<crate::plugins::mcp::McpServerConfig> {
    let path = Arc::clone(db_path);
    let (rows, outbound) = tokio::task::spawn_blocking(move || {
        let Ok(db) = Db::open(&path) else {
            return (
                Vec::new(),
                crate::tools::outbound::OutboundPolicy::default(),
            );
        };
        let policy = crate::tools::outbound::OutboundPolicy::from_conn(&db.0).unwrap_or_default();
        (
            crate::store::repos::mcp_servers::list(&db.0).unwrap_or_default(),
            policy,
        )
    })
    .await
    .unwrap_or_default();
    rows.into_iter()
        .filter(|row| row.enabled)
        .filter_map(|row| {
            let spec = parse_mcp_transport(&row.name, &row.transport)?;
            // ADR-0045 T2.3: HTTP servers must pass the deployment allowlist.
            if let crate::plugins::mcp::McpServerSpec::Http { url, .. } = &spec {
                if !outbound.allows_url(url) {
                    tracing::warn!(
                        server = %row.name,
                        "MCP server skipped: host not in {}",
                        crate::tools::outbound::HOSTS_KEY
                    );
                    return None;
                }
            }
            Some(crate::plugins::mcp::McpServerConfig {
                approved: row.approval_state == crate::store::repos::mcp_servers::APPROVED,
                id: row.id,
                spec,
            })
        })
        .collect()
}

fn parse_mcp_transport(name: &str, raw: &str) -> Option<crate::plugins::mcp::McpServerSpec> {
    use crate::plugins::mcp::McpServerSpec;
    let value: serde_json::Value = serde_json::from_str(raw).ok()?;
    let kind = value.get("kind").and_then(|kind| kind.as_str())?;
    match kind {
        "stdio" => Some(McpServerSpec::Stdio {
            name: name.to_string(),
            program: value.get("program").and_then(|v| v.as_str())?.to_string(),
            args: value
                .get("args")
                .and_then(|v| v.as_array())
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| item.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
            envs: json_pairs(value.get("envs")),
        }),
        "http" => Some(McpServerSpec::Http {
            name: name.to_string(),
            url: value.get("url").and_then(|v| v.as_str())?.to_string(),
            headers: json_pairs(value.get("headers")),
        }),
        _ => None,
    }
}

/// Accepts either an object map or an array of [key, value] pairs.
fn json_pairs(value: Option<&serde_json::Value>) -> Vec<(String, String)> {
    match value {
        Some(serde_json::Value::Object(map)) => map
            .iter()
            .filter_map(|(key, value)| value.as_str().map(|v| (key.clone(), v.to_string())))
            .collect(),
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .filter_map(|item| {
                let pair = item.as_array()?;
                Some((
                    pair.first()?.as_str()?.to_string(),
                    pair.get(1)?.as_str()?.to_string(),
                ))
            })
            .collect(),
        _ => Vec::new(),
    }
}

pub struct NuomiKernel {
    db_path: Arc<str>,
    model: String,
    provider: Arc<dyn LlmProvider>,
    ctx: Context,
    /// The live Kernel holding every registered plugin (built-ins + side-
    /// loaded). Kept alive for the whole NuomiKernel lifetime: dropping it
    /// would tear down side-loaded plugin processes. `shutdown()` runs the
    /// reverse-order dispose (graceful NPP shutdown included).
    kernel: Mutex<Kernel>,
    tools: Arc<ToolRegistry>,
    hooks: Arc<HookRegistry>,
    memory: MemoryService,
    /// Sandbox service (ADR-0022): submitted through the builtin sandbox
    /// plugin; the IPC layer (`sandbox_*` commands) reads it via
    /// [`NuomiKernel::sandbox`].
    sandbox: SandboxService,
    /// Side-load outcomes (loaded/skipped/failed) from boot (ADR 0009).
    boot_report: BootReport,
    delta_cb: Option<DeltaCallback>,
    /// Live-delta ordinals keyed by session id. Kept outside `SessionState`
    /// so the ordinal stays monotonic per session across resumes and across
    /// the isolated `run_task_in_session` path (a per-call counter restarted
    /// at 1 on every message and broke the frontend's delta dedupe).
    delta_seqs: Mutex<HashMap<String, Arc<AtomicU64>>>,
    state: Mutex<SessionState>,
    /// Secret store for provider keyring access (ADR-0030). Set by the
    /// shell layer after boot via [`NuomiKernel::set_secrets`]; defaults to
    /// an in-memory store when unset. Agent task dispatch tools need this
    /// to materialize providers for team planning / shadow team execution.
    secrets: Mutex<Option<Arc<dyn crate::providers::SecretStore>>>,
    /// Per-session pending message injections (ADR-0030). Background tasks
    /// push result summaries here; `run_turn` drains them into the transcript.
    injections: SessionInjectionQueue,
    /// SDK registry (ADR-0035): language runtime/build/LSP configs,
    /// contributed by BuiltinSdkPlugin + sideloaded plugins.
    sdk_registry: Arc<SdkRegistry>,
    /// Running turns by session (ADR-0047 D3/D9).
    turns: SessionTurnRegistry,
}

impl NuomiKernel {
    /// Opens the database, runs migrations, builds the provider and
    /// registers the core plugins. No session row is created here — the
    /// active session is created lazily on the first `run_task`/
    /// `ensure_session_id` call, so booting no longer leaves an empty
    /// session behind on every launch.
    pub async fn boot(config: NuomiConfig) -> CoreResult<Self> {
        let boot_started = std::time::Instant::now();
        let db_path: Arc<str> = Arc::from(config.db_path.to_string_lossy().to_string());
        {
            let path = db_path.clone();
            tokio::task::spawn_blocking(move || -> Result<(), CoreError> {
                let db = Db::open(&path)?;
                migrations::run(&db.0)?;
                let _ = crate::services::workspace_migration::run_if_needed(&db.0)?;
                Ok(())
            })
            .await
            .map_err(join_err)??;
        }
        tracing::info!(
            db_boot_ms = boot_started.elapsed().as_millis() as u64,
            "kernel database boot complete (open + migrations)"
        );

        // ADR-0043 P3: bounded artifact storage. Best-effort background GC of
        // offloaded tool outputs older than 30 days; never blocks boot.
        {
            let artifact_db = db_path.clone();
            tokio::spawn(async move {
                let removed = tokio::task::spawn_blocking(move || {
                    let store =
                        crate::steward::artifact_store::ArtifactStore::beside_db(&artifact_db);
                    store.gc(30 * 86_400_000).unwrap_or(0)
                })
                .await
                .unwrap_or(0);
                if removed > 0 {
                    tracing::info!(removed, "artifact gc removed stale tool outputs");
                }
            });
        }

        let model = match &config.provider {
            ProviderSource::Endpoint(ep) => ep.model.clone(),
            ProviderSource::Fake(_) => "fake-model".to_string(),
        };
        let provider: Arc<dyn LlmProvider> = match config.provider {
            ProviderSource::Endpoint(ep) => match ep.protocol {
                ProviderProtocol::OpenAiCompatible => {
                    Arc::new(OpenAiCompatibleClient::new(ep.base_url, ep.api_key))
                }
                ProviderProtocol::AnthropicCompatible => {
                    Arc::new(AnthropicCompatibleClient::new(ep.base_url, ep.api_key))
                }
                ProviderProtocol::SenseNova => Arc::new(OpenAiCompatibleClient::new(
                    sensenova_base_url(&ep.base_url),
                    ep.api_key,
                )),
            },
            ProviderSource::Fake(script) => Arc::new(FakeLlm::new("fake", script)),
        };

        // The Kernel is the production boot path (ADR 0009 §6): built-ins and
        // side-loaded plugins share one init→start→dispose lifecycle. The
        // facade keeps driving the run loop itself (it needs the run result
        // and delta callbacks synchronously), but every service is born and
        // resolved through the kernel's Context.
        let mut kernel = Kernel::new(Context::default());
        let ctx = kernel.context().clone();
        // Editor bridge: the shell's plugin_editor_call IPC resolves this
        // service to reach side-loaded plugins' editor RPC methods.
        ctx.register_service(
            "kernel",
            "editor_bridge",
            Arc::new(crate::harness::EditorBridgeRegistry::new()),
        )
        .await?;
        // Config bridge: the shell's plugin_config_call IPC resolves this
        // service to reach side-loaded plugins that declare [config]
        // (ADR-0036). Registered at the same moment as the editor bridge so
        // SideloadedPlugin::init always finds it.
        ctx.register_service(
            "kernel",
            "config_bridge",
            Arc::new(crate::harness::ConfigBridgeRegistry::new()),
        )
        .await?;
        // ADR-0045 Q8: strict annotation enforcement is on by default. The
        // registry is created here (not by the plugin) so third-party tools
        // are validated during kernel.boot, not after it.
        let tool_registry = Arc::new(ToolRegistry::new());
        tool_registry
            .set_annotations_strict(tool_flag(&db_path, "tools.annotations_strict", true).await);
        kernel.register(Arc::new(ToolsPlugin::new(tool_registry)))?;
        kernel.register(Arc::new(HooksPlugin::new(Arc::new(HookRegistry::new()))))?;
        kernel.register(Arc::new(SystemPromptPlugin::new(
            SystemPromptService::with_store(db_path.clone(), DEFAULT_SYSTEM_PROMPT),
        )))?;
        kernel.register(Arc::new(MemoryPlugin::new(db_path.clone())))?;
        // Sandbox (ADR-0022): the builtin plugin wires the executor, the
        // driver loop and the service surface; the default CubeSandbox
        // base URL is configuration (env > app_settings > default).
        let sandbox_base_url = resolve_sandbox_base_url(&db_path).await;
        kernel.register(Arc::new(SandboxPlugin::new(
            sandbox_base_url,
            db_path.clone(),
        )))?;
        // MCP (ADR-0045 T1.2/T1.3): servers come from the mcp_servers table;
        // tools enter the registry only once their set is approved.
        let mcp_configs = load_mcp_configs(&db_path).await;
        if !mcp_configs.is_empty() {
            kernel.register(Arc::new(crate::plugins::mcp::McpPlugin::with_configs(
                db_path.clone(),
                mcp_configs,
            )))?;
        }

        // SDK & Runtime Environment (ADR-0035/0037): the SdkRegistry service
        // is shared by builtin language plugins and sideloaded `[[sdk]]`
        // contributions (qualifier "sdk"). ONE builtin plugin per language
        // (`sdk.lang.<language>`), each contributing its runtime/LSP entry,
        // detector, and its owned project build types — configurable from the
        // Plugins page through the in-process ConfigRpc surface (ADR-0036
        // contract, in-memory transport).
        let sdk_registry = Arc::new(SdkRegistry::new());
        ctx.register_service("sdk", "sdk", Arc::clone(&sdk_registry))
            .await?;
        let config_bridge = ctx
            .service::<crate::harness::ConfigBridgeRegistry>("config_bridge")
            .await;
        for entry in sdk_builtin::builtin_entries() {
            let plugin = Arc::new(BuiltinLanguagePlugin::new(
                entry,
                Arc::clone(&sdk_registry),
                Arc::clone(&db_path),
            ));
            if plugin.configurable() {
                if let Some(bridge) = &config_bridge {
                    bridge
                        .register(
                            plugin.id().to_string(),
                            Arc::clone(&plugin) as Arc<dyn ConfigRpc>,
                        )
                        .await;
                }
            }
            kernel.register(plugin)?;
        }

        // Side-loaded third-party plugins (ADR 0009). Failures are recorded
        // into the boot report and never abort boot (Tolerant adapter).
        //
        // Safe Mode (ADR-0025 §6.2/§6.7): skips ALL sideload plugins
        // (third-party + evolved overlays) when `config.safe_mode` is set.
        // Only built-in plugins (Tools, Hooks, SystemPrompt, Memory,
        // Sandbox) remain registered — a clean recovery surface.
        let mut boot_report = BootReport::default();
        let report_handle = Arc::new(std::sync::Mutex::new(BootReport::default()));
        if !config.safe_mode {
            let outcomes = scan(&config.plugin_paths);
            apply_to_report(&outcomes, &mut boot_report);
            for outcome in outcomes {
                if let LoadOutcome::Loaded { dir, manifest, .. } = outcome {
                    let plugin = Arc::new(SideloadedPlugin::new(*manifest, dir.clone()));
                    let tolerant = Arc::new(Tolerant::new(
                        plugin,
                        dir.display().to_string(),
                        Arc::clone(&report_handle),
                    ));
                    if let Err(e) = kernel.register(tolerant) {
                        boot_report.record_failed(dir.display().to_string(), e.to_string());
                    }
                }
            }
        } else {
            tracing::warn!("safe mode active — skipping all sideload plugins and evolved overlays");
        }

        kernel.boot().await?;
        // Merge what Tolerant recorded during boot (init/start outcomes).
        if let Ok(booted) = report_handle.try_lock() {
            boot_report.loaded.extend(booted.loaded.iter().cloned());
            boot_report.skipped.extend(booted.skipped.iter().cloned());
            boot_report.failed.extend(booted.failed.iter().cloned());
        }
        boot_report.log_summary();

        // The registries the run loop needs are now Context-owned services
        // (qualifier == service name — the shared convention, ADR 0009 §6).
        let missing = |name: &str| {
            CoreError::from(HarnessError::ServiceNotFound {
                name: name.to_string(),
            })
        };
        let tools = ctx
            .service::<ToolRegistry>("tools")
            .await
            .ok_or_else(|| missing("tools"))?;
        let hooks = ctx
            .service::<HookRegistry>("hooks")
            .await
            .ok_or_else(|| missing("hooks"))?;
        let memory = (*ctx
            .service::<MemoryService>("memory")
            .await
            .ok_or_else(|| missing("memory"))?)
        .clone();
        let sandbox = (*ctx
            .service::<SandboxService>("sandbox")
            .await
            .ok_or_else(|| missing("sandbox"))?)
        .clone();

        // ADR-0045 T1.1: host filesystem tools (read/write/delete/search) are
        // opt-out via app_settings. They stay confined to the session's bound
        // work directory whenever no interactive authorization gate is in play.
        if tool_flag(&db_path, "tools.host_fs_enabled", true).await {
            for tool in crate::tools::host_fs::host_tools() {
                if let Err(error) = tools.register(tool).await {
                    tracing::warn!(%error, "host filesystem tool registration failed");
                }
            }
        }
        // ADR-0048 P1: memory tools. `memory_write` covers project/session
        // scopes; the global route is `memory_publish_global`, which only files
        // a pending grant (D4).
        for tool in crate::tools::memory::memory_tools() {
            if let Err(error) = tools.register(tool).await {
                tracing::warn!(%error, "memory tool registration failed");
            }
        }
        // ADR-0045 T3.3: installed skills (SKILL.md directories) contribute a
        // metadata list tool and an on-demand body loader.
        if let Some(config_dir) = dirs::config_dir() {
            let root = config_dir.join("nuomi").join("skills");
            if root.is_dir() {
                let catalog = Arc::new(crate::tools::skills::SkillCatalog::scan(&root));
                for tool in crate::tools::skills::skill_tools(catalog) {
                    if let Err(error) = tools.register(tool).await {
                        tracing::warn!(%error, "skill tool registration failed");
                    }
                }
            }
        }
        // ADR-0045 T3.2: code mode is opt-in. The runner submits `run_code`
        // sandbox tasks; the bridge (tools::code_mode) stays unregistered
        // until this switch is on.
        if tool_flag(&db_path, "tools.codegen_enabled", false).await {
            let runner = Arc::new(crate::plugins::code_mode_runner::SandboxCodeRunner::new(
                sandbox.clone(),
                "python",
            ));
            let tool = crate::tools::code_mode::CodeModeTool::new(&tools, runner, Vec::new());
            if let Err(error) = tools.register(Arc::new(tool)).await {
                tracing::warn!(%error, "code mode tool registration failed");
            }
        }
        // Annotation enforcement is a deployment decision: third-party tools
        // may legitimately arrive without declarations and receive the
        // visible conservative defaults (ADR-0045 Q8).
        tools.set_annotations_strict(tool_flag(&db_path, "tools.annotations_strict", false).await);

        Ok(Self {
            db_path,
            model,
            provider,
            ctx,
            kernel: Mutex::new(kernel),
            tools,
            hooks,
            memory,
            sandbox,
            boot_report,
            delta_cb: None,
            delta_seqs: Mutex::new(HashMap::new()),
            state: Mutex::new(SessionState {
                session_id: None,
                history: Vec::new(),
                delta_seq: Arc::new(AtomicU64::new(0)),
            }),
            secrets: Mutex::new(None),
            injections: Arc::new(StdMutex::new(HashMap::new())),
            sdk_registry,
            turns: SessionTurnRegistry::default(),
        })
    }

    /// Sets the secret store for provider keyring access (ADR-0030). Called
    /// by the shell layer after boot; agent task dispatch tools need this to
    /// materialize providers for team planning / shadow team execution.
    pub async fn set_secrets(&self, secrets: Arc<dyn crate::providers::SecretStore>) {
        *self.secrets.lock().await = Some(secrets.clone());
        // Memory embedding endpoints resolve keys through the same chain
        // (ADR-0044 §3); the service was built before the shell injected the
        // store, so it has to learn about it here.
        self.memory.set_secrets(secrets).await;
    }

    /// Returns the secret store, defaulting to an in-memory store when unset.
    async fn secrets_or_default(&self) -> Arc<dyn crate::providers::SecretStore> {
        self.secrets
            .lock()
            .await
            .clone()
            .unwrap_or_else(|| Arc::new(crate::providers::MemorySecretStore::default()))
    }

    /// Returns the shared session injection queue (ADR-0030). The caller
    /// (e.g. `build_agent_task_tools`) passes this to background tasks so
    /// they can push result summaries into the parent conversation.
    pub fn injections(&self) -> SessionInjectionQueue {
        Arc::clone(&self.injections)
    }

    /// Returns the SDK registry (ADR-0035), which holds all registered
    /// language runtime/build/LSP entries and detection strategies.
    pub fn sdk_registry(&self) -> Arc<SdkRegistry> {
        Arc::clone(&self.sdk_registry)
    }

    /// Answers a BTW side question for any session surface (ADR-0047):
    /// steward sessions delegate to the steward sidecar; ordinary sessions
    /// materialize the answerer (or the explicitly picked group member).
    pub async fn ask_side_question(
        &self,
        session_id: &str,
        question: &str,
        member_role_id: Option<String>,
        context_seq: Option<i64>,
    ) -> Result<
        crate::services::side_question::SideAnswer,
        crate::services::side_question::SideQuestionError,
    > {
        crate::services::side_question::ask_for_session(
            &self.db_path,
            self.secrets_or_default().await,
            &self.tools,
            &self.turns,
            Some(self.ctx.bus()),
            self.provider.clone(),
            self.model.clone(),
            session_id,
            question,
            member_role_id,
            context_seq,
        )
        .await
    }

    /// Running-turn registry (ADR-0047): the shell uses it to answer side
    /// questions from the in-flight transcript and to inject steering.
    pub fn turns(&self) -> &SessionTurnRegistry {
        &self.turns
    }

    /// Pushes a message into a session's pending injection queue (ADR-0030).
    /// The message will be drained into the transcript on the next
    /// `run_task_in_session` / `run_turn` call for that session.
    pub fn inject_session_message(&self, session_id: &str, msg: impl Into<String>) {
        let mut map = self
            .injections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.entry(session_id.to_string())
            .or_default()
            .push_back(msg.into());
    }

    /// Drains all pending injection messages for a session (ADR-0030).
    fn drain_injections(&self, session_id: &str) -> Vec<String> {
        let mut map = self
            .injections
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.remove(session_id)
            .unwrap_or_default()
            .into_iter()
            .collect()
    }

    /// Side-load outcomes (loaded/skipped/failed) from boot (ADR 0009).
    pub fn boot_report(&self) -> &BootReport {
        &self.boot_report
    }

    /// The sandbox service (ADR-0022): submissions, task reads, cancels
    /// and the declared runtime list. The builtin sandbox plugin's driver
    /// loop advances tasks in the background.
    pub fn sandbox(&self) -> &SandboxService {
        &self.sandbox
    }

    /// Graceful teardown: disposes started plugins in reverse order (side-
    /// loaded plugins get the NPP `shutdown` handshake before their process
    /// is killed). Errors are collected, never panic.
    pub async fn shutdown(&self) -> Vec<HarnessError> {
        self.kernel.lock().await.shutdown().await
    }

    /// Installs a streaming delta observer (CLI stdout echo).
    pub fn with_delta_callback(mut self, cb: Option<DeltaCallback>) -> Self {
        self.delta_cb = cb;
        self
    }

    /// Kernel event-bus access (used by the Tauri shell event bridge).
    pub fn context(&self) -> &Context {
        &self.ctx
    }

    /// Returns the active session id, or `None` if no session has been
    /// created/selected yet (lazy model — boot no longer pre-creates one).
    pub async fn session_id(&self) -> Option<String> {
        self.state.lock().await.session_id.clone()
    }

    /// Returns the active session id, creating one lazily if none exists
    /// yet. Use this when a caller needs a concrete session row (task
    /// dispatch, team runs) rather than the passive [`session_id`].
    pub async fn ensure_session_id(&self) -> CoreResult<String> {
        let mut state = self.state.lock().await;
        if let Some(id) = state.session_id.as_ref() {
            return Ok(id.clone());
        }
        // Hold the state lock across creation so two concurrent callers
        // can't both observe `None` and insert duplicate session rows.
        let id = self.create_session_row().await?;
        state.session_id = Some(id.clone());
        state.history = Vec::new();
        state.delta_seq = self.delta_counter(&id).await;
        Ok(id)
    }

    /// Inserts a fresh session row (shared by `ensure_session_id` and
    /// `new_session`) bound to the focused workspace when one is active.
    async fn create_session_row(&self) -> CoreResult<String> {
        let path = self.db_path.clone();
        let session = Session::new_chat(new_id(), DEFAULT_SESSION_TITLE.into(), now_ms());
        let id = session.id.clone();
        tokio::task::spawn_blocking(move || -> Result<(), CoreError> {
            let db = Db::open(&path)?;
            migrations::run(&db.0)?;
            let active_ws = repos::workspace_open_state::find_focused(&db.0)?
                .map(|r| r.workspace_id)
                .unwrap_or_default();
            repos::sessions::insert(&db.0, &session)?;
            if !active_ws.is_empty() {
                repos::sessions::set_workspace_id(&db.0, &session.id, &active_ws)?;
            }
            Ok(())
        })
        .await
        .map_err(join_err)??;
        Ok(id)
    }

    /// Runs one user task through the Loop Engine, persists the transcript
    /// as append-only session events, and extends the in-memory history.
    pub async fn run_task(&self, task: &str) -> CoreResult<LoopRunResult> {
        // Lazy session creation: the first turn materializes the session
        // row instead of boot doing it unconditionally.
        let session_id = self.ensure_session_id().await?;
        let mut state = self.state.lock().await;
        // One ordinal per session (not per SessionState) so it survives
        // resume/switch and matches the isolated session path below.
        let delta_counter = self.delta_counter(&session_id).await;
        state.delta_seq = delta_counter.clone();

        let history = std::mem::take(&mut state.history);
        let result = self
            .run_turn(
                &session_id,
                history,
                task,
                delta_counter.clone(),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await?;
        state.history = result.transcript.clone();
        Ok(result)
    }

    /// Returns the live-delta ordinal counter for `session_id`, creating it
    /// on first use. Shared across turns so the ordinal keeps increasing for
    /// the whole session (consumers dedupe/order `session.delta` by it).
    async fn delta_counter(&self, session_id: &str) -> Arc<AtomicU64> {
        let mut map = self.delta_seqs.lock().await;
        map.entry(session_id.to_string())
            .or_insert_with(|| Arc::new(AtomicU64::new(0)))
            .clone()
    }

    /// Runs a task in an isolated session context — loads history from DB,
    /// runs the Loop Engine without holding the global state lock, and
    /// persists results to the specified session. Allows concurrent runs
    /// in different sessions (D1, conversation-ux-plan §2.4).
    ///
    /// `cancel` is a cooperative stop signal: the loop returns at the next
    /// step boundary (an in-flight provider stream is not aborted mid-token)
    /// and whatever was produced is persisted before returning.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_task_in_session(
        &self,
        session_id: &str,
        task: &str,
        cancel: Option<CancellationToken>,
        provider: Option<Arc<dyn LlmProvider>>,
        model: Option<String>,
        overlay: Option<RoleOverlay>,
        external_session_id: Option<String>,
        max_history_chars: Option<usize>,
        quoted_event_seq: Option<i64>,
        quoted_excerpt: Option<String>,
    ) -> CoreResult<LoopRunResult> {
        let session_id = session_id.to_string();
        let task = task.to_string();

        let path = self.db_path.clone();
        let sid_for_load = session_id.clone();
        let mut history =
            tokio::task::spawn_blocking(move || -> Result<Vec<ChatMessage>, CoreError> {
                let db = Db::open(&path)?;
                repos::sessions::get(&db.0, &sid_for_load)?;
                let events =
                    repos::events::list_by_aggregate(&db.0, "session", &sid_for_load, None)?;
                Ok(rebuild_history(&events))
            })
            .await
            .map_err(join_err)??;

        // Truncate history on CLI binding change (ADR 0012 D7).
        if let Some(max_chars) = max_history_chars {
            history = truncate_history_chars(history, max_chars);
        }

        let delta_counter = self.delta_counter(&session_id).await;
        self.run_turn(
            &session_id,
            history,
            &task,
            delta_counter,
            cancel,
            provider,
            model,
            overlay,
            external_session_id,
            quoted_event_seq,
            quoted_excerpt,
        )
        .await
    }

    /// Shared core of [`run_task`] and [`run_task_in_session`]: bridges
    /// deltas onto the bus, runs the loop, persists only the new messages
    /// and republishes them with their authoritative `events.seq`.
    #[allow(clippy::too_many_arguments)]
    async fn run_turn(
        &self,
        session_id: &str,
        history: Vec<ChatMessage>,
        task: &str,
        delta_counter: Arc<AtomicU64>,
        cancel: Option<CancellationToken>,
        provider: Option<Arc<dyn LlmProvider>>,
        model: Option<String>,
        overlay: Option<RoleOverlay>,
        external_session_id: Option<String>,
        quoted_event_seq: Option<i64>,
        quoted_excerpt: Option<String>,
    ) -> CoreResult<LoopRunResult> {
        // ADR-0030: Drain pending injection messages (e.g. self-dispatched
        // task results) into the transcript as user messages before the
        // loop starts, so the model sees them in context.
        let injected_msgs = self.drain_injections(session_id);
        let history_len = history.len();
        // Bridge streaming deltas onto the kernel bus so the shell's event
        // bridge can forward them on `event://session/{id}` (ADR-0002).
        //
        // The injected `seq` is a NON-PERSISTENT live-stream ordinal (1-based,
        // per session). It lets the frontend dedupe replayed deltas and
        // restore ordering within one live stream; it has no relationship to
        // the durable `seq` of rows in the `events` table.
        let delta_counter_for_closure = delta_counter.clone();
        let session_id_for_delta = session_id.to_string();
        let user_cb = self.delta_cb.clone();
        let ctx = self.ctx.clone();
        let delta_bridge: Option<DeltaCallback> = Some(Arc::new(move |delta: String| {
            let seq = delta_counter_for_closure.fetch_add(1, Ordering::Relaxed) + 1;
            if let Some(cb) = &user_cb {
                cb(delta.clone());
            }
            ctx.publish(crate::harness::Event::new(
                "session.delta",
                serde_json::json!({ "sessionId": session_id_for_delta, "text": delta, "seq": seq }),
            ));
        }));
        // Bridge streaming reasoning deltas onto the kernel bus as live
        // `session.thought` events (not persisted; the durable `thought` row
        // is written from the assistant message during persistence).
        let ctx_for_thought = self.ctx.clone();
        let session_id_for_thought = session_id.to_string();
        let reasoning_bridge: Option<DeltaCallback> = Some(Arc::new(move |delta: String| {
            if delta.is_empty() {
                return;
            }
            ctx_for_thought.publish(crate::harness::Event::new(
                "session.thought",
                serde_json::json!({ "sessionId": session_id_for_thought, "content": delta }),
            ));
        }));

        let effective_provider = provider.unwrap_or_else(|| self.provider.clone());
        let effective_model = model.unwrap_or_else(|| self.model.clone());
        // ADR-0047: keep a handle to this turn's provider + a live transcript
        // mirror so side questions and steer can reach the running turn.
        let provider_for_turn = Arc::clone(&effective_provider);
        let cli_bound = provider_for_turn.is_cli_agent();
        let live_transcript = Arc::new(StdMutex::new(Vec::<ChatMessage>::new()));
        let overlay_role_id = overlay.as_ref().and_then(|ov| ov.role_id.clone());
        let overlay_memory_config = overlay.as_ref().and_then(|ov| ov.memory_config.clone());
        // ADR-0043: scope the prompt cache to this session's lineage root
        // (seeded in `sessions::insert`, rotated on generational compaction).
        let cache_scope = {
            let path = Arc::clone(&self.db_path);
            let sid = session_id.to_string();
            tokio::task::spawn_blocking(move || {
                Db::open(&path)
                    .ok()
                    .and_then(|db| repos::sessions::cache_scope(&db.0, &sid).ok().flatten())
            })
            .await
            .unwrap_or(None)
        };
        // ADR-0048 P1: the memory reader and the memory tools both need the
        // session's workspace. One indexed lookup per turn, reused below.
        let session_workspace = {
            let path = Arc::clone(&self.db_path);
            let sid = session_id.to_string();
            tokio::task::spawn_blocking(move || {
                Db::open(&path)
                    .ok()
                    .and_then(|db| repos::sessions::workspace_id_of(&db.0, &sid).ok())
            })
            .await
            .unwrap_or(None)
        };
        let engine = LoopEngine::new(
            effective_provider,
            LoopConfig {
                model: effective_model.clone(),
                external_session_id: external_session_id.clone(),
                role_id: overlay_role_id.clone(),
                session_id: Some(session_id.to_string()),
                workspace_id: session_workspace.clone(),
                cache_scope: cache_scope.clone(),
                live_transcript: Some(Arc::clone(&live_transcript)),
                ..LoopConfig::default()
            },
        )
        .with_delta_callback(delta_bridge)
        .with_reasoning_callback(reasoning_bridge);
        // ADR-0045: unified executor / cache-first switches (default on after
        // the double-run comparison; explicit 0/false/off opts out).
        let switches = tool_switches(&self.db_path).await;
        let engine = engine
            .with_tool_runtime(self.db_path.clone(), self.secrets_or_default().await)
            .with_executor(switches.unified_executor)
            .with_cache_first(switches.cache_first)
            .with_tool_search(switches.tool_search)
            .with_result_budget(if switches.unified_executor { 8_000 } else { 0 });
        // Apply RoleOverlay (D4): system_prompt override + tool allowlist +
        // temperature (via turn hook). Aligns with PipelineExecutor /
        // GroupChatExecutor existing injection points.
        let engine = match &overlay {
            Some(ov) => {
                let engine = engine
                    .with_system_prompt_override(ov.system_prompt.clone())
                    .with_tool_allowlist(ov.tool_allowlist.clone());
                // ADR-0049 D6: carry BOTH role temperature and max_tokens
                // through the turn override (max_tokens used to be dropped here
                // while the orchestrator topologies honored it).
                if ov.temperature.is_some() || ov.max_tokens.is_some() {
                    let temperature = ov.temperature;
                    let max_tokens = ov.max_tokens;
                    engine.with_turn_hook(Arc::new(move |_| TurnOverride {
                        temperature,
                        max_tokens,
                        ..Default::default()
                    }) as TurnHook)
                } else {
                    engine
                }
            }
            None => engine,
        };
        let engine = match cancel {
            Some(token) => engine.with_cancel(token),
            None => engine,
        };
        // Authorization gate (chat_rich_bind 5.4, D4): attach for
        // native-provider Role turns (role-attributed requests). CLI-bound
        // turns never dispatch HOST file tools, so the gate stays inert
        // there by construction.
        let engine = match &overlay_role_id {
            Some(role_id) => engine.with_authorization(Arc::new(
                crate::services::authorization::AuthorizationGate::new(
                    self.db_path.clone(),
                    crate::services::authorization::global_hub().clone(),
                    session_id.to_string(),
                    role_id.clone(),
                ),
            )),
            None => engine,
        };

        // Derive the session title from the user's task text BEFORE running
        // the Loop Engine, so the UI can show the new title immediately
        // without waiting for the assistant reply. The title is derived from
        // the user's input (not the assistant response), so there is no need
        // to defer it. A fallback in `persist_transcript` retries if this
        // early attempt fails (spec §5.1.3).
        self.try_derive_title_early(session_id, task).await;

        // ADR-0030: When a RoleOverlay is present, inject agent task
        // dispatch tools (create_self_task / propose_team_dispatch) into a
        // per-session ToolRegistry forked from the shared one.
        let session_tools: ToolRegistry = if let Some(ref role_id) = overlay_role_id {
            let workspace_id = {
                let path = self.db_path.clone();
                tokio::task::spawn_blocking(move || -> Option<String> {
                    let db = Db::open(&path).ok()?;
                    repos::workspace_open_state::find_focused(&db.0)
                        .ok()?
                        .map(|r| r.workspace_id)
                })
                .await
                .ok()
                .flatten()
                .unwrap_or_default()
            };
            let agent_ctx = AgentTaskToolContext {
                db_path: self.db_path.clone(),
                secrets: self.secrets_or_default().await,
                session_id: session_id.to_string(),
                workspace_id,
                role_id: role_id.clone(),
                bus: Some(self.ctx.bus()),
                task_budget: Arc::new(std::sync::atomic::AtomicU32::new(0)),
                injections: Arc::clone(&self.injections),
            };
            let extra_tools = build_agent_task_tools(agent_ctx);
            let fork = ToolRegistry::new();
            for tool in extra_tools {
                fork.register(tool).await.ok();
            }
            for tool in self.tools.snapshot_tools().await {
                fork.register(tool).await.ok();
            }
            fork
        } else {
            // No overlay → use the shared registry directly via a temporary
            // clone that shares the same internal state. We can't pass
            // &self.tools because we need a single code path below; instead
            // we snapshot + re-register into a local fork. This is cheap
            // (Arc clones) and keeps the exchange journal wired.
            let fork = ToolRegistry::new();
            for tool in self.tools.snapshot_tools().await {
                fork.register(tool).await.ok();
            }
            fork
        };

        // ADR-0030: Inject pending background task results as user messages
        // before the current task, so the model sees them in context.
        let mut history = history;
        for msg in injected_msgs {
            history.push(crate::providers::ChatMessage::user(msg));
        }

        let turn_id = crate::domain::new_id();
        self.turns.register(
            session_id,
            TurnHandle {
                turn_id: turn_id.clone(),
                steering: engine.steering_handle(),
                follow_ups: engine.follow_up_handle(),
                live_transcript: Arc::clone(&live_transcript),
                provider: provider_for_turn,
                model: effective_model.clone(),
                system_prompt: overlay.as_ref().and_then(|ov| ov.system_prompt.clone()),
                temperature: overlay.as_ref().and_then(|ov| ov.temperature),
                cache_scope: cache_scope.clone(),
                cli_bound,
                started_at: crate::domain::now_ms(),
            },
        );

        let run = engine
            .run_with_history(
                &self.ctx,
                &session_tools,
                Some(&self.hooks),
                Some(&self.memory),
                history,
                task,
            )
            .await;
        self.turns.deregister(session_id, &turn_id);
        let result = run?;

        // Persist only the new messages — replayed history is already in the
        // append-only log (and injected memory digests are prepended after
        // the history boundary, never before it). The auto-title rides the
        // same persistence phase: one spawn_blocking round-trip,
        // check-then-update so the derived name is written exactly once.
        let auto_title = derive_title(task);
        let mut fresh: Vec<ChatMessage> = result
            .transcript
            .get(history_len..)
            .unwrap_or_default()
            .to_vec();
        if let (Some(seq), Some(ref excerpt)) = (quoted_event_seq, &quoted_excerpt) {
            for msg in fresh.iter_mut() {
                if msg.role == MessageRole::User && msg.quoted_event_seq.is_none() {
                    msg.quoted_event_seq = Some(seq);
                    msg.quoted_excerpt = Some(excerpt.clone());
                    break;
                }
            }
        }
        let appended = self
            .persist_transcript(
                session_id,
                &fresh,
                &auto_title,
                result.sources.clone(),
                overlay_role_id.as_deref(),
            )
            .await?;

        // Publish what was just persisted (iron rule: persist first, then
        // emit). Each record rides the session channel carrying its
        // AUTHORITATIVE `seq` — the per-aggregate `events`-table seq used for
        // gap recovery via `listEvents(afterSeq)`. Assistant messages
        // additionally carry `deltaTo`: the live-delta high-water mark this
        // answer covers, so the UI can swap buffer→full text in one step.
        let total_deltas = delta_counter.load(Ordering::Relaxed);
        for rec in &appended {
            let mut body = rec.payload.clone();
            if let Some(obj) = body.as_object_mut() {
                obj.insert("sessionId".into(), json!(session_id));
                obj.insert("seq".into(), json!(rec.seq));
                let is_assistant_message = rec.kind == "message"
                    && rec.payload.get("role").and_then(|r| r.as_str()) == Some("assistant");
                if is_assistant_message {
                    obj.insert("deltaTo".into(), json!(total_deltas));
                }
            }
            self.ctx
                .publish(crate::harness::Event::new("session.message", body));
        }

        // Auto-write hook: if the role has memory enabled with auto_remember =
        // user_input_only, persist the user's input as a per-agent memory entry.
        if let Some(ref mc) = overlay_memory_config {
            if mc.enabled && matches!(mc.auto_remember, AutoRemember::UserInputOnly) {
                let mem = self.memory.clone();
                let sid = session_id.to_string();
                let tags = mc.tags.clone();
                let task_text = task.to_string();
                // ADR-0043 P3: decide ADD/UPDATE/DELETE/NOOP instead of
                // appending every turn. No candidate → local ADD (no LLM);
                // any provider failure → ADD (never silently drop).
                let decide_provider = Arc::clone(&self.provider);
                let decide_model = self.model.clone();
                // Session scope is the turn-end default; promotion to project
                // or global is an explicit grant (ADR-0048 D2/D4).
                // No workspace/role binding → no legal scope for this write.
                // Writing global here is exactly the silent black hole the
                // scope model exists to remove (ADR-0048), so the turn simply
                // remembers nothing in that case.
                let reader = match (session_workspace.clone(), overlay_role_id.clone()) {
                    (Some(ws), Some(role)) => Some(crate::domain::MemoryReader::role(
                        ws,
                        session_id.to_string(),
                        role,
                    )),
                    _ => {
                        tracing::debug!(
                            session_id = %session_id,
                            "auto_remember skipped: turn has no workspace/role binding"
                        );
                        None
                    }
                };
                tokio::spawn(async move {
                    let facts = crate::plugins::memory_decide::extract_facts(&task_text);
                    if facts.is_empty() {
                        // Nothing declarative in this turn: keep the legacy
                        // raw-turn row so short inputs are not lost.
                        if let Some(reader) = &reader {
                            let _ = mem
                                .remember_scoped(
                                    reader,
                                    crate::domain::MemoryScope::Session,
                                    task_text,
                                    Some(sid),
                                    tags,
                                    "turn_user_input",
                                    false,
                                )
                                .await;
                        }
                        return;
                    }
                    for fact in facts {
                        let candidates = match &reader {
                            Some(reader) => mem
                                .recall_scoped(reader, Some(fact.clone()), None, 5)
                                .await
                                .unwrap_or_default(),
                            None => Vec::new(),
                        };
                        let op = crate::plugins::memory_decide::decide(
                            Some(decide_provider.as_ref()),
                            &decide_model,
                            &fact,
                            &candidates,
                        )
                        .await;
                        if let Some(reader) = &reader {
                            let _ = crate::plugins::memory_decide::apply_scoped(
                                &mem,
                                &op,
                                reader,
                                crate::domain::MemoryScope::Session,
                                fact,
                                Some(sid.clone()),
                                tags.clone(),
                            )
                            .await;
                        }
                    }
                });
            }
        }

        Ok(result)
    }

    /// Switches to an existing session: replays its event log into a
    /// `ChatMessage` sequence that seeds the next run (AC17 resume).
    pub async fn resume(&self, session_id: &str) -> CoreResult<()> {
        let path = self.db_path.clone();
        let sid = session_id.to_string();
        let history =
            tokio::task::spawn_blocking(move || -> Result<Vec<ChatMessage>, CoreError> {
                let db = Db::open(&path)?;
                repos::sessions::get(&db.0, &sid)?;
                let events = repos::events::list_by_aggregate(&db.0, "session", &sid, None)?;
                Ok(rebuild_history(&events))
            })
            .await
            .map_err(join_err)??;

        let mut state = self.state.lock().await;
        state.session_id = Some(session_id.to_string());
        state.history = history;
        // The ordinal belongs to the session, not to the live stream: keep
        // the same counter across resumes so consumers can still dedupe.
        state.delta_seq = self.delta_counter(session_id).await;
        Ok(())
    }

    /// Starts a fresh session (`/new` in the REPL).
    pub async fn new_session(&self) -> CoreResult<String> {
        let id = self.create_session_row().await?;

        let mut state = self.state.lock().await;
        state.session_id = Some(id.clone());
        state.history = Vec::new();
        // Fresh session ⇒ the live delta ordinal starts at 1.
        state.delta_seq = self.delta_counter(&id).await;
        Ok(id)
    }

    /// Early title derivation: derive from the user's task text and write it
    /// back to the session row **before** the Loop Engine runs, so the UI
    /// can reflect the new title immediately without waiting for the
    /// assistant reply. Tolerates errors (spec §5.1.3) — a failed early
    /// derivation is retried by the fallback in `persist_transcript`.
    async fn try_derive_title_early(&self, session_id: &str, task: &str) {
        let auto_title = derive_title(task);
        if auto_title.is_empty() {
            return;
        }
        let path = self.db_path.clone();
        let sid = session_id.to_string();
        let title = auto_title.clone();
        let result = tokio::task::spawn_blocking(move || -> Result<(), CoreError> {
            let db = Db::open(&path)?;
            let conn = &db.0;
            let current = repos::sessions::get(conn, &sid)?;
            if is_unnamed_title(&current.title) {
                repos::sessions::update_title(conn, &sid, &title)?;
            }
            Ok(())
        })
        .await;
        match result {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::warn!(
                session_id = %session_id,
                error = %e,
                "early title derivation skipped; will retry after turn"
            ),
            Err(e) => tracing::warn!(
                session_id = %session_id,
                error = %e,
                "early title derivation task joined with error"
            ),
        }
    }

    pub async fn list_sessions(&self) -> CoreResult<Vec<Session>> {
        let path = self.db_path.clone();
        tokio::task::spawn_blocking(move || -> Result<Vec<Session>, CoreError> {
            let db = Db::open(&path)?;
            migrations::run(&db.0)?;
            let active_ws = repos::workspace_open_state::find_focused(&db.0)?
                .map(|r| r.workspace_id)
                .unwrap_or_default();
            let filter_ws = if active_ws.is_empty() {
                "__migrated__"
            } else {
                &active_ws
            };
            Ok(repos::sessions::list(&db.0, filter_ws, 100)?)
        })
        .await
        .map_err(join_err)?
    }

    async fn persist_transcript(
        &self,
        session_id: &str,
        transcript: &[ChatMessage],
        auto_title: &str,
        sources: Vec<crate::services::source_collector::SourceEntry>,
        role_id: Option<&str>,
    ) -> CoreResult<Vec<EventRecord>> {
        let path = self.db_path.clone();
        let sid = session_id.to_string();
        let messages = transcript.to_vec();
        let auto_title = auto_title.to_string();
        let role_id = role_id.map(str::to_string);
        tokio::task::spawn_blocking(move || -> Result<Vec<EventRecord>, CoreError> {
            let db = Db::open(&path)?;
            let conn = &db.0;
            let now = now_ms();
            // Complete the agent identity on every collected entry and derive
            // the CLI-agent identity fallback (spec 5.2.1-4): a turn with no
            // host-tool evidence on a session whose participants are ALL CLI
            // agents attributes the answer to those agents' profiles.
            let mut sources = sources;
            let sql_err = |e: rusqlite::Error| CoreError::from(crate::store::StoreError::Sqlite(e));
            if !sources.is_empty() {
                let (agent_id, agent_name) = match role_id.as_deref() {
                    Some(rid) => {
                        let name = conn
                            .query_row("SELECT name FROM roles WHERE id = ?1", [&rid], |r| {
                                r.get::<_, String>(0)
                            })
                            .optional()
                            .map_err(sql_err)?
                            .unwrap_or_else(|| rid.to_string());
                        (rid.to_string(), name)
                    }
                    None => (String::new(), String::new()),
                };
                for entry in sources.iter_mut() {
                    if entry.agent_id.is_empty() {
                        entry.agent_id = agent_id.clone();
                        entry.agent_name = agent_name.clone();
                    }
                }
            } else {
                let cli_names: Vec<(String, String)> = {
                    let mut stmt = conn
                        .prepare(
                            "SELECT p.agent_ref_id, a.name
                             FROM conversation_participants p
                             JOIN agent_profiles a ON a.id = p.agent_ref_id
                             WHERE p.session_id = ?1 AND p.agent_kind = 'cli'",
                        )
                        .map_err(sql_err)?;
                    let rows = stmt
                        .query_map([&sid], |r| {
                            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                        })
                        .map_err(sql_err)?;
                    rows.collect::<Result<Vec<_>, _>>().map_err(sql_err)?
                };
                let has_native: bool = conn
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM conversation_participants
                         WHERE session_id = ?1 AND agent_kind <> 'cli')",
                        [&sid],
                        |r| r.get::<_, bool>(0),
                    )
                    .map_err(sql_err)?;
                if !cli_names.is_empty() && !has_native {
                    sources = cli_names
                        .iter()
                        .map(|(id, name)| {
                            crate::services::source_collector::SourceEntry::cli_agent(id, name)
                        })
                        .collect();
                }
            }
            let mut appended = Vec::new();
            for m in &messages {
                match m.role {
                    MessageRole::User => {
                        let mut payload = json!({ "role": "user", "content": m.content });
                        // ADR-0047 D10: a mid-turn interjection is still a
                        // user message, but the UI badges it as a steer.
                        if let Some(source) = m.source.as_deref() {
                            payload["source"] = json!(source);
                        }
                        if let Some(seq) = m.quoted_event_seq {
                            payload["quoted_event_seq"] = json!(seq);
                            if let Some(excerpt) = &m.quoted_excerpt {
                                payload["quoted_excerpt"] = json!(excerpt);
                            }
                        }
                        appended.push(repos::events::append(
                            conn, "session", &sid, "message", &payload, now,
                        )?);
                    }
                    MessageRole::Assistant => {
                        if let Some(reasoning) =
                            m.reasoning.as_deref().filter(|r| !r.trim().is_empty())
                        {
                            let mut payload = json!({ "content": reasoning });
                            if let Some(ms) = m.reasoning_duration_ms {
                                payload["duration_ms"] = json!(ms);
                            }
                            appended.push(repos::events::append(
                                conn, "session", &sid, "thought", &payload, now,
                            )?);
                        }
                        for call in &m.tool_calls {
                            appended.push(repos::events::append(
                                conn,
                                "session",
                                &sid,
                                "tool_call",
                                &json!({
                                    "tool": call.name,
                                    "arguments": call.arguments,
                                    "call_id": call.id,
                                }),
                                now,
                            )?);
                        }
                        let mut payload = json!({ "role": "assistant", "content": m.content });
                        if !sources.is_empty() {
                            payload["sources"] = json!(sources);
                        }
                        appended.push(repos::events::append(
                            conn, "session", &sid, "message", &payload, now,
                        )?);
                    }
                    MessageRole::Tool => {
                        let call_id = m.tool_call_id.clone().unwrap_or_default();
                        let mut payload = json!({
                            "call_id": call_id,
                            "content": m.content,
                        });
                        if m.tool_error == Some(true) {
                            payload["ok"] = json!(false);
                        }
                        appended.push(repos::events::append(
                            conn,
                            "session",
                            &sid,
                            "tool_result",
                            &payload,
                            now,
                        )?);
                        persist_tool_result_product(conn, &sid, &call_id, &m.content, now);
                    }
                    MessageRole::System => {}
                }
            }
            // Name a still-default session once from its first task
            // (check-then-update: later tasks must not overwrite).
            // Tolerate derivation errors so message persistence is never
            // blocked by a title-update failure (spec §5.1.3).
            let title_result = (|| -> Result<(), CoreError> {
                let current = repos::sessions::get(conn, &sid)?;
                if !auto_title.is_empty() && is_unnamed_title(&current.title) {
                    repos::sessions::update_title(conn, &sid, &auto_title)?;
                }
                Ok(())
            })();
            if let Err(e) = title_result {
                tracing::warn!(
                    session_id = %sid,
                    error = %e,
                    "session title derivation skipped; message persistence continues"
                );
            }
            repos::sessions::touch(conn, &sid, now)?;
            Ok(appended)
        })
        .await
        .map_err(join_err)?
    }
}

/// Persists a tool_result message content to the unified product directory
/// and registers it in `product_registry` so other modules (workbench,
/// terminal, steward, evolution) can discover and consume it.
///
/// Best-effort: failures are logged and never block transcript persistence.
fn persist_tool_result_product(
    conn: &rusqlite::Connection,
    session_id: &str,
    call_id: &str,
    content: &str,
    now_ms: i64,
) {
    use crate::services::product_dir::{
        default_ttl_ms, ensure_parent, file_sha256, product_path, Producer, ProducerModule,
        ProductKind,
    };

    let ws = match repos::workspaces::find_active(conn) {
        Ok(Some(ws)) => ws,
        _ => return,
    };
    let root = std::path::PathBuf::from(&ws.root_path);
    let producer = Producer::new(ProducerModule::Loop, session_id);
    let path = product_path(&root, ProductKind::ToolResult, &producer, call_id);

    if let Err(e) = ensure_parent(&path) {
        tracing::warn!(error = %e, "product_dir: failed to create parent for tool_result");
        return;
    }
    if let Err(e) = std::fs::write(&path, content) {
        tracing::warn!(error = %e, "product_dir: failed to write tool_result file");
        return;
    }

    let size = content.len() as i64;
    let sha = file_sha256(&path).ok();
    let ttl = default_ttl_ms(ProductKind::ToolResult);

    if let Err(e) = repos::product_registry::insert(
        conn,
        &repos::product_registry::InsertParams {
            kind: ProductKind::ToolResult,
            producer,
            workspace_id: Some(ws.id),
            session_id: Some(session_id.to_string()),
            run_id: None,
            key: call_id.to_string(),
            abs_path: path.to_string_lossy().to_string(),
            size_bytes: size,
            sha256: sha,
            created_at: now_ms,
            expires_at: ttl.map(|t| now_ms + t),
            metadata: None,
        },
    ) {
        tracing::warn!(error = %e, "product_registry: failed to insert tool_result");
    }
}

/// Derives a session auto-title from the first task input using a
/// length-tiered extractor:
/// - **≤ 40 chars**: trimmed first line, capped at [`TITLE_MAX_CHARS`].
/// - **41–200 chars**: first sentence (split on `。！？.!?`), capped.
/// - **> 200 chars**: top-3 frequency keywords (stopword-filtered), joined
///   with spaces and capped.
///
/// Whitespace-only input maps to `""` (meaning "keep the default title").
fn derive_title(input: &str) -> String {
    let text = input.trim();
    if text.is_empty() {
        return String::new();
    }
    let char_count = text.chars().count();
    if char_count <= TITLE_MAX_CHARS {
        first_line_truncated(text)
    } else if char_count <= TITLE_LONG_THRESHOLD {
        first_sentence_truncated(text)
    } else {
        keyword_title(text)
    }
}

/// First non-empty line, truncated to [`TITLE_MAX_CHARS`] with a trailing `…`.
fn first_line_truncated(text: &str) -> String {
    let first_line = text.lines().next().unwrap_or("").trim_end();
    truncate_with_ellipsis(first_line, TITLE_MAX_CHARS)
}

/// First sentence (up to the first sentence-ending punctuation), truncated.
/// Falls back to [`first_line_truncated`] when no sentence terminator is found.
fn first_sentence_truncated(text: &str) -> String {
    let end = text
        .char_indices()
        .find(|(_, c)| matches!(c, '。' | '！' | '？' | '.' | '!' | '?'));
    let sentence = match end {
        Some((idx, c)) => text[..idx + c.len_utf8()].trim(),
        None => text.lines().next().unwrap_or("").trim_end(),
    };
    if sentence.is_empty() {
        first_line_truncated(text)
    } else {
        truncate_with_ellipsis(sentence, TITLE_MAX_CHARS)
    }
}

/// Top-3 frequency keywords (stopword-filtered, ≥ 2 chars, ≤ 12 chars to
/// avoid whole-sentence tokens), joined with spaces. Falls back to
/// [`first_line_truncated`] when no keywords survive filtering.
fn keyword_title(text: &str) -> String {
    let mut freq: HashMap<&str, usize> = HashMap::new();
    for token in tokenize(text) {
        let len = token.chars().count();
        if !(2..=12).contains(&len) || is_stopword(token) {
            continue;
        }
        *freq.entry(token).or_insert(0) += 1;
    }
    let mut sorted: Vec<(&&str, &usize)> = freq.iter().collect();
    // Highest frequency first; tie-break by shorter token (more keyword-like).
    sorted.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.len().cmp(&b.0.len())));
    let keywords: Vec<&str> = sorted.iter().take(3).map(|(w, _)| **w).collect();
    if keywords.is_empty() {
        first_line_truncated(text)
    } else {
        truncate_with_ellipsis(&keywords.join(" "), TITLE_MAX_CHARS)
    }
}

/// Truncates `s` to `max` characters, appending `…` when truncation happened.
fn truncate_with_ellipsis(s: &str, max: usize) -> String {
    let mut title: String = s.chars().take(max).collect();
    if s.chars().count() > max {
        title.push('…');
    }
    title
}

/// Splits on whitespace and common punctuation, returning non-empty slices.
fn tokenize(text: &str) -> Vec<&str> {
    text.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '，' | ','
                    | '。'
                    | '.'
                    | '！'
                    | '!'
                    | '？'
                    | '?'
                    | '；'
                    | ';'
                    | '：'
                    | ':'
                    | '、'
                    | '/'
                    | '|'
                    | '-'
                    | '_'
                    | '"'
                    | '\''
                    | '`'
                    | '('
                    | ')'
                    | '（'
                    | '）'
                    | '【'
                    | '】'
                    | '['
                    | ']'
                    | '{'
                    | '}'
            )
    })
    .filter(|s| !s.is_empty())
    .collect()
}

/// Common Chinese/English function words and particles that carry no topic
/// signal for keyword extraction.
fn is_stopword(word: &str) -> bool {
    const STOPWORDS: &[&str] = &[
        "the", "a", "an", "and", "or", "but", "if", "then", "else", "for", "of", "to", "in", "on",
        "at", "by", "with", "from", "as", "is", "it", "this", "that", "these", "those", "i", "you",
        "he", "she", "we", "they", "me", "him", "her", "us", "them", "my", "your", "his", "its",
        "our", "their", "what", "which", "who", "when", "where", "why", "how", "do", "does", "did",
        "can", "could", "should", "would", "will", "shall", "may", "might", "must", "have", "has",
        "had", "be", "been", "being", "am", "are", "was", "were", "not", "no", "yes", "so", "too",
        "very", "just", "also", "only", "up", "down", "out", "about", "into", "over", "under",
        "again", "here", "there", "all", "any", "both", "each", "few", "more", "most", "other",
        "some", "such", "的", "了", "是", "在", "我", "你", "他", "她", "它", "们", "这", "那",
        "有", "和", "与", "或", "但", "如", "果", "一", "个", "上", "下", "中", "为", "以", "及",
        "等", "都", "也", "就", "还", "不", "没", "要", "会", "能", "可", "对", "让", "把", "被",
        "给", "向", "从", "到", "于", "之", "其", "而", "且", "并", "则", "若", "虽", "然", "因",
        "所", "吗", "呢", "吧", "啊", "呀", "哦", "嗯",
    ];
    STOPWORDS.contains(&word)
}

/// Rebuilds a `ChatMessage` sequence from persisted session events
/// (message/tool_result kinds; tool_call details are folded into the
/// assistant message on the wire, so replay keeps ordering only).
pub(crate) fn rebuild_history(events: &[EventRecord]) -> Vec<ChatMessage> {
    events
        .iter()
        .filter_map(|e| match e.kind.as_str() {
            "message" => match e.payload.get("role").and_then(|r| r.as_str()) {
                Some("user") => e
                    .payload
                    .get("content")
                    .and_then(|c| c.as_str())
                    .map(ChatMessage::user),
                Some("assistant") => e
                    .payload
                    .get("content")
                    .and_then(|c| c.as_str())
                    .map(ChatMessage::assistant),
                _ => None,
            },
            "tool_result" => {
                let call_id = e
                    .payload
                    .get("call_id")
                    .and_then(|c| c.as_str())
                    .unwrap_or_default();
                e.payload
                    .get("content")
                    .and_then(|c| c.as_str())
                    .map(|content| ChatMessage::tool_result(call_id, content))
            }
            _ => None,
        })
        .collect()
}

fn join_err(e: tokio::task::JoinError) -> CoreError {
    CoreError::Store(crate::store::StoreError::Sqlite(
        rusqlite::Error::ToSqlConversionFailure(Box::new(e)),
    ))
}

/// Truncates `history` to the last `max_chars` characters of content,
/// keeping message boundaries intact (ADR 0012 D7). When the total fits,
/// the history is returned unchanged.
fn truncate_history_chars(history: Vec<ChatMessage>, max_chars: usize) -> Vec<ChatMessage> {
    let total: usize = history.iter().map(|m| m.content.chars().count()).sum();
    if total <= max_chars {
        return history;
    }
    let mut kept = Vec::new();
    let mut accumulated = 0usize;
    for msg in history.into_iter().rev() {
        let len = msg.content.chars().count();
        if accumulated + len > max_chars {
            break;
        }
        accumulated += len;
        kept.push(msg);
    }
    kept.reverse();
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_config(path: PathBuf) -> NuomiConfig {
        NuomiConfig::with_fake_provider(
            path,
            vec![
                FakeLlm::response("first answer"),
                FakeLlm::response("second answer"),
            ],
        )
    }

    #[tokio::test]
    async fn boot_creates_session_and_run_persists_events() {
        let dir = tempfile::tempdir().unwrap();
        let kernel = NuomiKernel::boot(fake_config(dir.path().join("k.db")))
            .await
            .unwrap();

        let result = kernel.run_task("hello there").await.unwrap();
        assert_eq!(result.final_text, "first answer");
        assert_eq!(result.steps, 1);

        // Events were appended under aggregate_type="session".
        let path = dir.path().join("k.db");
        let conn = rusqlite::Connection::open(&path).unwrap();
        let events = repos::events::list_by_aggregate(
            &conn,
            "session",
            &kernel.session_id().await.unwrap(),
            None,
        )
        .unwrap();
        let kinds: Vec<&str> = events.iter().map(|e| e.kind.as_str()).collect();
        assert!(kinds.contains(&"message"));
        let user_msg = events
            .iter()
            .find(|e| e.kind == "message" && e.payload["role"] == "user")
            .unwrap();
        assert_eq!(user_msg.payload["content"], "hello there");
    }

    #[tokio::test]
    async fn resume_replays_history_and_continues_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("k.db");

        // First kernel instance: run one turn then "shut down".
        let first = NuomiKernel::boot(fake_config(db_path.clone()))
            .await
            .unwrap();
        let session_id = first.ensure_session_id().await.unwrap();
        first.run_task("hello").await.unwrap();

        // Second instance over the same db: resume + continue (own script).
        let second = NuomiKernel::boot(NuomiConfig::with_fake_provider(
            db_path.clone(),
            vec![FakeLlm::response("second answer")],
        ))
        .await
        .unwrap();
        second.resume(&session_id).await.unwrap();
        let result = second.run_task("more").await.unwrap();
        assert_eq!(result.final_text, "second answer");
        assert_eq!(result.transcript.len(), 4); // u/a from turn 1 + new user + reply

        // Both turns are persisted in order.
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let events = repos::events::list_by_aggregate(&conn, "session", &session_id, None).unwrap();
        let user_contents: Vec<&str> = events
            .iter()
            .filter(|e| e.kind == "message" && e.payload["role"] == "user")
            .filter_map(|e| e.payload["content"].as_str())
            .collect();
        assert_eq!(user_contents, vec!["hello", "more"]);
    }

    #[tokio::test]
    async fn resume_unknown_session_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let kernel = NuomiKernel::boot(fake_config(dir.path().join("k.db")))
            .await
            .unwrap();
        assert!(kernel.resume("no-such-session").await.is_err());
    }

    #[tokio::test]
    async fn list_sessions_and_new_session_work() {
        let dir = tempfile::tempdir().unwrap();
        let kernel = NuomiKernel::boot(fake_config(dir.path().join("k.db")))
            .await
            .unwrap();
        let sessions = kernel.list_sessions().await.unwrap();
        assert_eq!(sessions.len(), 0);

        let new_id = kernel.new_session().await.unwrap();
        let sessions = kernel.list_sessions().await.unwrap();
        assert_eq!(sessions.len(), 1);
        assert!(sessions.iter().any(|s| s.id == new_id));
        // History was reset with the fresh session.
        let result = kernel.run_task("fresh start").await.unwrap();
        assert_eq!(result.transcript.len(), 2);
    }

    #[test]
    fn is_unnamed_title_table() {
        // Placeholder constant (CLI path) → unnamed.
        assert!(is_unnamed_title(DEFAULT_SESSION_TITLE));
        // Empty string (UI path stores "" when title omitted) → unnamed.
        assert!(is_unnamed_title(""));
        // Whitespace-only variants → unnamed.
        assert!(is_unnamed_title("   "));
        assert!(is_unnamed_title("\t\n"));
        assert!(is_unnamed_title(" \t \n "));
        // User-named sessions → not unnamed (protected from auto-derivation).
        assert!(!is_unnamed_title("我的会话"));
        assert!(!is_unnamed_title("my session"));
        // Already-derived titles → not unnamed (second message must not rename).
        assert!(!is_unnamed_title("首条消息"));
        assert!(!is_unnamed_title("first message"));
    }

    #[test]
    fn derive_title_table() {
        let exact = "x".repeat(TITLE_MAX_CHARS);
        let overlong_ascii = "x".repeat(TITLE_MAX_CHARS + 5);
        let truncated_ascii = format!("{}…", "x".repeat(TITLE_MAX_CHARS));
        let overlong_cjk = "糯".repeat(TITLE_MAX_CHARS + 1);
        let truncated_cjk = format!("{}…", "糯".repeat(TITLE_MAX_CHARS));
        let cases: Vec<(&str, &str)> = vec![
            // Empty / whitespace-only → keep default (empty marker).
            ("", ""),
            ("   \n\t ", ""),
            // Single line, short.
            ("hello", "hello"),
            ("  padded  ", "padded"),
            // Multi-line → first line only, trailing spaces dropped.
            ("first line\nsecond line", "first line"),
            ("trailing spaces   \nnext", "trailing spaces"),
            ("第一行\n第二行", "第一行"),
            // Exactly 40 chars → no ellipsis.
            (exact.as_str(), exact.as_str()),
            // Overlong single line → truncated with ellipsis.
            (overlong_ascii.as_str(), truncated_ascii.as_str()),
            // Multi-byte chars count per character, not per byte.
            (overlong_cjk.as_str(), truncated_cjk.as_str()),
            // Medium text (41-200 chars): first sentence extraction.
            ("hello world. this is a longer test sentence exceeding forty.", "hello world."),
            ("这是一个测试。后面跟着足够多的填充文字来确保总长度超过四十个字符才行所以多写一些。", "这是一个测试。"),
            ("first sentence here? second one continues past forty chars!", "first sentence here?"),
        ];
        for (input, expected) in cases {
            assert_eq!(derive_title(input), expected, "input: {input:?}");
        }
    }

    #[test]
    fn derive_title_long_text_uses_keywords() {
        // > 200 chars: keyword extraction path.
        let long_en = format!(
            "{}{}{}",
            "alpha ".repeat(5),
            "beta ".repeat(3),
            "gamma ".repeat(2),
        ) + &"x ".repeat(100);
        let title = derive_title(&long_en);
        assert!(!title.is_empty(), "long text should yield a title");
        assert!(
            title.chars().count() <= TITLE_MAX_CHARS + 1,
            "title must fit within max chars (plus ellipsis): got {title:?}"
        );
        // alpha (5x) should surface before beta (3x) / gamma (2x).
        assert!(
            title.contains("alpha"),
            "top keyword alpha should appear: {title:?}"
        );

        let long_cjk = "错误 ".repeat(60);
        let title_cjk = derive_title(&long_cjk);
        assert!(!title_cjk.is_empty(), "long CJK text should yield a title");
        assert!(
            title_cjk.chars().count() <= TITLE_MAX_CHARS + 1,
            "CJK title must fit: got {title_cjk:?}"
        );
    }

    #[test]
    fn truncate_history_chars_returns_unchanged_when_within_budget() {
        let history = vec![ChatMessage::user("hello"), ChatMessage::assistant("world")];
        let truncated = truncate_history_chars(history.clone(), 100);
        assert_eq!(truncated, history);
    }

    #[test]
    fn truncate_history_chars_drops_oldest_messages() {
        let history = vec![
            ChatMessage::user("aaaa"),      // 4
            ChatMessage::assistant("bbbb"), // 4
            ChatMessage::user("cccc"),      // 4
            ChatMessage::assistant("dddd"), // 4
        ];
        // Budget 10 → keep last 2 messages (8 chars), 3rd would exceed (12).
        let truncated = truncate_history_chars(history, 10);
        assert_eq!(truncated.len(), 2);
        assert_eq!(truncated[0].content, "cccc");
        assert_eq!(truncated[1].content, "dddd");
    }

    #[test]
    fn truncate_history_chars_empty_budget_yields_empty() {
        let history = vec![ChatMessage::user("x")];
        let truncated = truncate_history_chars(history, 0);
        assert!(truncated.is_empty());
    }

    #[tokio::test]
    async fn first_task_titles_default_session_and_later_tasks_keep_it() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("k.db");
        let kernel = NuomiKernel::boot(NuomiConfig::with_fake_provider(
            db_path.clone(),
            vec![FakeLlm::response("a"), FakeLlm::response("b")],
        ))
        .await
        .unwrap();
        let sid = kernel.ensure_session_id().await.unwrap();

        kernel
            .run_task("fix the login bug\nrepro steps inside")
            .await
            .unwrap();
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            assert_eq!(
                repos::sessions::get(&conn, &sid).unwrap().title,
                "fix the login bug"
            );
        }

        // A second task in the same session must NOT overwrite the title.
        kernel.run_task("now a different task").await.unwrap();
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        assert_eq!(
            repos::sessions::get(&conn, &sid).unwrap().title,
            "fix the login bug"
        );
    }

    /// Drains `session.delta` payload seqs observed on the kernel bus.
    async fn delta_seqs(
        rx: &mut tokio::sync::broadcast::Receiver<crate::harness::Event>,
    ) -> Vec<u64> {
        let mut seqs = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if ev.topic == "session.delta" {
                seqs.push(
                    ev.payload
                        .get("seq")
                        .and_then(|s| s.as_u64())
                        .unwrap_or_else(|| panic!("delta without seq: {:?}", ev.payload)),
                );
            }
        }
        seqs
    }

    #[tokio::test]
    async fn live_delta_seq_is_strictly_increasing_within_a_session() {
        let dir = tempfile::tempdir().unwrap();
        let kernel = NuomiKernel::boot(fake_config(dir.path().join("k.db")))
            .await
            .unwrap();
        let mut rx = kernel.context().subscribe();

        // Two runs in the SAME session: the counter continues across runs.
        kernel.run_task("one").await.unwrap();
        kernel.run_task("two").await.unwrap();
        assert_eq!(delta_seqs(&mut rx).await, vec![1, 2]);
    }

    #[tokio::test]
    async fn new_session_resets_live_delta_counter() {
        let dir = tempfile::tempdir().unwrap();
        let kernel = NuomiKernel::boot(NuomiConfig::with_fake_provider(
            dir.path().join("k.db"),
            vec![
                FakeLlm::response("first answer"),
                FakeLlm::response("second answer"),
            ],
        ))
        .await
        .unwrap();
        let mut rx = kernel.context().subscribe();

        kernel.run_task("one").await.unwrap();
        assert_eq!(delta_seqs(&mut rx).await, vec![1]);

        kernel.new_session().await.unwrap();
        kernel.run_task("two").await.unwrap();
        // Counter restarted with the fresh session (non-persistent ordinal).
        assert_eq!(delta_seqs(&mut rx).await, vec![1]);
    }

    #[tokio::test]
    async fn persisted_message_events_carry_authoritative_seq_distinct_from_delta_ordinal() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("k.db");
        let kernel = NuomiKernel::boot(fake_config(db_path.clone()))
            .await
            .unwrap();
        let sid = kernel.ensure_session_id().await.unwrap();
        let mut rx = kernel.context().subscribe();

        kernel.run_task("hello").await.unwrap();

        // The fake provider streams exactly one TextDelta per response, so the
        // live ordinal is 1 while the assistant row's persisted seq is 2 —
        // proving the two numbering spaces are independent by construction.
        let mut messages = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if ev.topic == "session.message" {
                messages.push(ev.payload);
            }
        }
        let user = messages
            .iter()
            .find(|p| p["role"] == "user")
            .expect("user message published");
        let assistant = messages
            .iter()
            .find(|p| p["role"] == "assistant")
            .expect("assistant message published");
        assert_eq!(user["sessionId"], json!(sid));
        assert_eq!(user["seq"], 1); // authoritative events-table seq
        assert_eq!(user.get("deltaTo"), None); // only assistant answers cover deltas

        assert_eq!(assistant["seq"], 2);
        assert_eq!(
            assistant["deltaTo"], 1,
            "deltaTo is the live-delta high-water mark, not the persisted seq"
        );

        // Cross-check the published seqs against the durable rows.
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let rows = repos::events::list_by_aggregate(&conn, "session", &sid, None).unwrap();
        assert_eq!(rows[0].seq, user["seq"].as_i64().unwrap());
        assert_eq!(rows[1].seq, assistant["seq"].as_i64().unwrap());
        assert_ne!(
            rows[1].seq as u64, 1,
            "persisted seq must not be confused with the live delta ordinal"
        );
    }

    // ---- chat_rich_bind: message payload.sources injection (spec 5.2)

    use crate::services::source_collector::SourceEntry;

    fn collected_source() -> Vec<SourceEntry> {
        vec![SourceEntry {
            kind: "workspace_file".into(),
            target: "C:\\proj\\src\\main.rs".into(),
            label: "main.rs".into(),
            agent_id: String::new(),
            agent_name: String::new(),
        }]
    }

    #[tokio::test]
    async fn persist_injects_sources_with_role_identity_on_assistant_message() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("k.db");
        let kernel = NuomiKernel::boot(fake_config(db_path.clone()))
            .await
            .unwrap();
        let sid = kernel.ensure_session_id().await.unwrap();
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "INSERT INTO roles (id, name, created_at, updated_at) VALUES ('role_1', 'Researcher', 1, 1)",
            [],
        )
        .unwrap();

        let appended = kernel
            .persist_transcript(
                &sid,
                &[ChatMessage::assistant("answer with evidence")],
                "",
                collected_source(),
                Some("role_1"),
            )
            .await
            .unwrap();

        let events = repos::events::list_by_aggregate(&conn, "session", &sid, None).unwrap();
        let assistant = events
            .iter()
            .find(|e| e.kind == "message" && e.payload["role"] == "assistant")
            .unwrap();
        let sources = assistant.payload["sources"].as_array().unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0]["target"], "C:\\proj\\src\\main.rs");
        assert_eq!(sources[0]["agent_id"], "role_1");
        assert_eq!(sources[0]["agent_name"], "Researcher");
        // 与消息同事务落库：live 事件的 body 即 payload（含 sources）。
        let live_body = appended
            .last()
            .map(|r| r.payload.clone())
            .unwrap_or_default();
        assert_eq!(live_body["sources"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn persist_attaches_cli_agent_identity_for_pure_cli_session() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("k.db");
        let kernel = NuomiKernel::boot(fake_config(db_path.clone()))
            .await
            .unwrap();
        let sid = kernel.ensure_session_id().await.unwrap();
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "INSERT INTO agent_profiles (id, name, adapter, flavor, command, enabled, created_at, updated_at)
             VALUES ('ap-1', 'Codex CLI', 'cli', 'plain', 'codex', 1, 1, 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversation_participants (session_id, agent_kind, agent_ref_id, joined_at)
             VALUES (?1, 'cli', 'ap-1', 1)",
            [&sid],
        )
        .unwrap();

        kernel
            .persist_transcript(
                &sid,
                &[ChatMessage::assistant("cli answer")],
                "",
                Vec::new(),
                None,
            )
            .await
            .unwrap();

        let events = repos::events::list_by_aggregate(&conn, "session", &sid, None).unwrap();
        let assistant = events
            .iter()
            .find(|e| e.kind == "message" && e.payload["role"] == "assistant")
            .unwrap();
        let sources = assistant.payload["sources"].as_array().unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0]["kind"], "cli_agent");
        assert_eq!(sources[0]["label"], "Codex CLI");
        assert_eq!(sources[0]["agent_id"], "ap-1");
    }

    #[tokio::test]
    async fn persist_skips_cli_identity_for_native_or_mixed_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("k.db");
        let kernel = NuomiKernel::boot(fake_config(db_path.clone()))
            .await
            .unwrap();
        let sid = kernel.ensure_session_id().await.unwrap();
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        // Mixed participants (cli + role): no attribution without evidence.
        conn.execute(
            "INSERT INTO agent_profiles (id, name, adapter, flavor, command, enabled, created_at, updated_at)
             VALUES ('ap-1', 'Codex CLI', 'cli', 'plain', 'codex', 1, 1, 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversation_participants (session_id, agent_kind, agent_ref_id, joined_at)
             VALUES (?1, 'cli', 'ap-1', 1), (?1, 'role', 'role_9', 2)",
            [&sid],
        )
        .unwrap();

        kernel
            .persist_transcript(
                &sid,
                &[ChatMessage::assistant("mixed")],
                "",
                Vec::new(),
                None,
            )
            .await
            .unwrap();

        let events = repos::events::list_by_aggregate(&conn, "session", &sid, None).unwrap();
        let assistant = events
            .iter()
            .find(|e| e.kind == "message" && e.payload["role"] == "assistant")
            .unwrap();
        assert!(
            assistant.payload.get("sources").is_none(),
            "mixed session without evidence gets no cli_agent attribution"
        );
    }

    #[tokio::test]
    async fn persist_writes_reasoning_thought_and_tool_failure_marker() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("k.db");
        let kernel = NuomiKernel::boot(fake_config(db_path.clone()))
            .await
            .unwrap();
        let sid = kernel.ensure_session_id().await.unwrap();
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let mut assistant = ChatMessage::assistant("answer");
        assistant.reasoning = Some("step by step".into());
        assistant.reasoning_duration_ms = Some(1200);
        assistant.tool_calls = vec![crate::providers::ToolCall {
            id: "call-1".into(),
            name: "read_file".into(),
            arguments: serde_json::json!({ "path": "a.rs" }),
        }];
        let mut tool = ChatMessage::tool_result("call-1", "boom");
        tool.tool_error = Some(true);

        kernel
            .persist_transcript(&sid, &[assistant, tool], "", Vec::new(), None)
            .await
            .unwrap();

        let events = repos::events::list_by_aggregate(&conn, "session", &sid, None).unwrap();
        let kinds: Vec<&str> = events.iter().map(|e| e.kind.as_str()).collect();
        assert_eq!(
            kinds,
            vec!["thought", "tool_call", "message", "tool_result"]
        );
        assert_eq!(events[0].payload["content"], "step by step");
        assert_eq!(events[0].payload["duration_ms"], 1200);
        assert_eq!(events[1].payload["call_id"], "call-1");
        assert_eq!(events[3].payload["call_id"], "call-1");
        assert_eq!(events[3].payload["ok"], false);
    }
}
