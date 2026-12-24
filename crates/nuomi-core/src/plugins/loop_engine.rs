//! Loop Engine: the ReAct executor (thought → tool_call → tool_result …).
//!
//! Follows pi's dual-queue model: a *steering* queue injects external
//! interjections before the next assistant response while the run is
//! in-flight, and a *follow-up* queue extends the run after the agent
//! stops naturally. A per-turn hook (`prepareNextTurn`) may override
//! request parameters (model / temperature / provider) before each turn.

use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use futures::StreamExt;

use tokio_util::sync::CancellationToken;

use crate::harness::{Context, Event, HarnessError, Plugin};
use crate::providers::compact::{
    compact_surface, CompactTemplate, SurfaceCompactRequest, DEFAULT_PROTECT_HEAD,
    DEFAULT_TAIL_RATIO,
};
use crate::providers::context::prune_view_frozen;
use crate::providers::token_meter::{MeterConfig, QuerySource, TokenMeter};
use crate::providers::{ChatMessage, ChatRequest, LlmProvider, SecretStore, StreamEvent, ToolCall};
use crate::services::authorization::{AuthorizationGate, GateOutcome};
use crate::services::source_collector::{self, SourceEntry};
use crate::steward::llm_loop::CONTEXT_BUDGET_TOKENS;
use crate::tools::budget::ResultBudget;
use crate::tools::catalog::ToolCatalog;
use crate::tools::events::ToolEventSink;
use crate::tools::executor::Executor;
use crate::tools::policy::PolicyEngine;
use crate::tools::{SuspendRequest, ToolContext, ToolErrorCode, ToolResult};
use async_trait::async_trait;

use super::hooks::{HookDecision, HookPoint, HookRegistry};
use super::tools::ToolRegistry;
use super::MemoryService;

/// Limits and knobs for a loop run.
#[derive(Debug, Clone)]
pub struct LoopConfig {
    pub model: String,
    pub max_steps: usize,
    /// Memory keywords injected at session start (tag filter).
    pub memory_tag: Option<String>,
    /// Per-agent memory isolation: filters recall to role_id + global entries.
    pub role_id: Option<String>,
    /// Cache-lineage scope (session lineage root) forwarded to providers
    /// that route their prompt cache by key (OpenAI `prompt_cache_key`).
    pub cache_scope: Option<String>,
    /// CLI Agent 外部会话 id（ADR 0012 D8），传入 ChatRequest 以让 CLI
    /// adapter 在后续轮次生成 resume 参数。非 CLI provider 忽略。
    pub external_session_id: Option<String>,
    /// Session this loop runs in — scopes the `session.cancelled` bus event
    /// so the shell bridge can route it onto `event://session/{id}`
    /// (ADR-0002 session topics require a `sessionId` in the payload).
    pub session_id: Option<String>,
    /// Workspace the session belongs to (ADR-0048 P1): together with
    /// `session_id` + `role_id` it forms the scoped memory reader, and it is
    /// forwarded to tools so memory writes land in the right project.
    pub workspace_id: Option<String>,
    /// Live transcript mirror (ADR-0047 D3). When set, the loop copies its
    /// transcript into this slot at step boundaries, so a side question can
    /// read this turn's tool rounds before they are persisted.
    pub live_transcript: Option<Arc<Mutex<Vec<ChatMessage>>>>,
}

impl Default for LoopConfig {
    fn default() -> Self {
        Self {
            model: "default".into(),
            max_steps: 16,
            memory_tag: None,
            role_id: None,
            cache_scope: None,
            external_session_id: None,
            session_id: None,
            workspace_id: None,
            live_transcript: None,
        }
    }
}

/// Overrides a single turn's request, returned by the prepare-next-turn
/// hook. All fields default to "keep the configured value".
#[derive(Default)]
pub struct TurnOverride {
    pub model: Option<String>,
    pub temperature: Option<f64>,
    pub max_tokens: Option<i64>,
    /// Swaps the provider for this turn (per-turn model hot-switch).
    pub provider: Option<Arc<dyn LlmProvider>>,
}

/// Callback invoked before every turn with the 1-based turn number.
pub type TurnHook = Arc<dyn Fn(usize) -> TurnOverride + Send + Sync>;

/// Outcome of one loop run.
#[derive(Debug)]
pub struct LoopRunResult {
    pub transcript: Vec<ChatMessage>,
    pub final_text: String,
    pub steps: usize,
    /// True if `max_steps` was exhausted without a final answer.
    pub truncated: bool,
    /// CLI Agent 自身会话 id（ADR 0012 D8），从最后一轮 provider 响应提取。
    /// 非 CLI provider 为 None。用于持久化到 session_cli_handles。
    pub cli_session_id: Option<String>,
    /// 本轮宿主 read/检索类工具的来源证据（chat_rich_bind spec 5.2，D1）。
    /// agent 身份字段在持久化阶段补齐。CLI 会话（宿主无工具循环）为空，
    /// 由持久化阶段按 participants 注入 cli_agent 身份条目。
    pub sources: Vec<SourceEntry>,
    /// True if the loop was suspended by a suspend-type tool waiting for
    /// async confirmation (ADR-0030). The caller should not treat this as
    /// a final answer — the loop will resume when confirmation arrives.
    pub suspended: bool,
    /// The confirm handle when suspended (e.g. "resolve_proposal").
    pub suspend_handle: Option<String>,
}

/// Streaming delta observer (e.g. CLI stdout printer).
pub type DeltaCallback = Arc<dyn Fn(String) + Send + Sync>;

/// Drives one agent's ReAct loop over a provider + tools + hooks.
pub struct LoopEngine {
    provider: Arc<dyn LlmProvider>,
    config: LoopConfig,
    on_delta: Option<DeltaCallback>,
    /// Streaming reasoning/thinking observer (live `session.thought` bridge).
    on_reasoning: Option<DeltaCallback>,
    turn_hook: Option<TurnHook>,
    /// External interjections injected before the next assistant response.
    steering: Arc<Mutex<VecDeque<String>>>,
    /// Messages that continue the run after a natural stop.
    follow_ups: Arc<Mutex<VecDeque<String>>>,
    /// Cooperative stop signal. Checked at every step boundary *and*
    /// raced against the in-flight provider stream (mid-token abort):
    /// on cancel the stream future is dropped, which for CLI agents
    /// kills the child (`kill_on_drop`) and for native providers drops
    /// the in-flight HTTP body.
    cancel: Option<CancellationToken>,
    /// Role-level system prompt override (D4). When `Some`, replaces the
    /// `SystemPromptService` default for this run.
    system_prompt_override: Option<String>,
    /// Role-level tool allowlist (D4). Non-empty = only these tool ids are
    /// exposed to the LLM; empty = unrestricted (matches orchestrator
    /// convention).
    tool_allowlist: Vec<String>,
    /// Source evidence collected from host tool calls this run (spec 5.2).
    /// Shared so hook/denied paths and the normal path all drain it into
    /// [`LoopRunResult::sources`] at every return point.
    sources: Arc<Mutex<Vec<SourceEntry>>>,
    /// File-operation authorization gate (chat_rich_bind spec 5.4, D4:
    /// native-provider HOST tools only). `None` = ungated (legacy callers).
    authorization: Option<Arc<AuthorizationGate>>,
    /// ADR-0045: runtime state for context-aware tools (db + secrets). When
    /// unset, the executor path gets a minimal throwaway context.
    tool_runtime: Option<(Arc<str>, Arc<dyn SecretStore>)>,
    /// ADR-0045: route the tool batch through the Executor (parallel /
    /// timeout / structured errors / budget). Off until double-run passes.
    use_executor: bool,
    /// Result budget threshold in chars; 0 disables truncation.
    result_budget_chars: usize,
    /// ADR-0043/0045: freeze the already-sent prefix and prune only the
    /// tail, so the provider's prompt cache keeps hitting.
    cache_first: bool,
    /// Context budget used by pruning + compaction (tests lower it).
    context_budget_tokens: usize,
    /// ADR-0045 P2: serve a core set + tool_search above the size threshold.
    tool_search: bool,
    tool_search_threshold: usize,
    /// Tools discovered through tool_search in this run.
    activated: Mutex<HashSet<String>>,
    /// Set when tool_search grew the active set (drives cache rotation).
    tool_set_changed: AtomicBool,
}

/// Name of the deferred-discovery builtin.
pub const TOOL_SEARCH: &str = "tool_search";
/// Default size above which the request defers non-core tools.
pub const TOOL_SEARCH_THRESHOLD: usize = 30;

/// Drains the collected source evidence (poison-tolerant, like drain_queue).
fn drain_sources(sources: &Mutex<Vec<SourceEntry>>) -> Vec<SourceEntry> {
    std::mem::take(
        &mut *sources
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
    )
}

/// Provider-facing definition of the discovery tool.
fn tool_search_def() -> crate::providers::ToolDef {
    crate::providers::ToolDef {
        name: TOOL_SEARCH.to_string(),
        description: "Search the deferred tool catalog by keywords when the tool you need is not listed. Returns the matching tools (now available on the next turn).".to_string(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "description": "Keywords describing the capability you need." },
                "limit": { "type": "integer", "minimum": 1, "description": "Maximum tools to return (default 5)." }
            },
            "required": ["query"]
        }),
        reproducible: true,
    }
}

/// Extracts the generation counter from a lineage scope of the form
/// `{session_id}:gN`; unset / legacy scopes start at generation 0.
fn generation_of(scope: Option<&str>) -> u32 {
    scope
        .and_then(|scope| scope.rsplit_once(":g"))
        .and_then(|(_, generation)| generation.parse().ok())
        .unwrap_or(0)
}

/// Recovers the queue even if a panicking writer poisoned the mutex.
fn drain_queue(queue: &Mutex<VecDeque<String>>) -> Vec<String> {
    std::mem::take(
        &mut *queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
    )
    .into_iter()
    .collect()
}

impl LoopEngine {
    pub fn new(provider: Arc<dyn LlmProvider>, config: LoopConfig) -> Self {
        Self {
            provider,
            config,
            on_delta: None,
            on_reasoning: None,
            turn_hook: None,
            steering: Arc::new(Mutex::new(VecDeque::new())),
            follow_ups: Arc::new(Mutex::new(VecDeque::new())),
            cancel: None,
            system_prompt_override: None,
            tool_allowlist: Vec::new(),
            sources: Arc::new(Mutex::new(Vec::new())),
            authorization: None,
            tool_runtime: None,
            use_executor: false,
            result_budget_chars: 0,
            cache_first: false,
            context_budget_tokens: CONTEXT_BUDGET_TOKENS,
            tool_search: false,
            tool_search_threshold: TOOL_SEARCH_THRESHOLD,
            activated: Mutex::new(HashSet::new()),
            tool_set_changed: AtomicBool::new(false),
        }
    }

    /// Enables on-demand tool discovery (ADR-0045 P2).
    pub fn with_tool_search(mut self, enabled: bool) -> Self {
        self.tool_search = enabled;
        self
    }

    /// Overrides the deferral threshold (tests lower it).
    pub fn with_tool_search_threshold(mut self, threshold: usize) -> Self {
        self.tool_search_threshold = threshold;
        self
    }

    /// Overrides the context budget (compaction/prune water marks).
    pub fn with_context_budget(mut self, tokens: usize) -> Self {
        self.context_budget_tokens = tokens;
        self
    }

    /// Enables prefix freezing + tail-only pruning (ADR-0043 discipline).
    pub fn with_cache_first(mut self, enabled: bool) -> Self {
        self.cache_first = enabled;
        self
    }

    /// Gives context-aware tools the database + secret store they need.
    pub fn with_tool_runtime(mut self, db_path: Arc<str>, secrets: Arc<dyn SecretStore>) -> Self {
        self.tool_runtime = Some((db_path, secrets));
        self
    }

    /// Enables the unified Executor for tool batches (ADR-0045 T0.10).
    pub fn with_executor(mut self, enabled: bool) -> Self {
        self.use_executor = enabled;
        self
    }

    /// Enables result budgeting at `chars` characters (0 = off).
    pub fn with_result_budget(mut self, chars: usize) -> Self {
        self.result_budget_chars = chars;
        self
    }

    /// Attaches the file-operation authorization gate (chat_rich_bind
    /// 5.4): gated tools pause on pending user decisions before executing.
    pub fn with_authorization(mut self, gate: Arc<AuthorizationGate>) -> Self {
        self.authorization = Some(gate);
        self
    }

    /// Sets a role-level system prompt override (D4). When `Some`, replaces
    /// the `SystemPromptService` default for this run.
    pub fn with_system_prompt_override(mut self, prompt: Option<String>) -> Self {
        self.system_prompt_override = prompt;
        self
    }

    /// Sets a role-level tool allowlist (D4). Non-empty = only these tool
    /// ids are exposed; empty = unrestricted.
    pub fn with_tool_allowlist(mut self, allowlist: Vec<String>) -> Self {
        self.tool_allowlist = allowlist;
        self
    }

    /// Attaches a cooperative stop signal: when it is cancelled the loop
    /// returns at the next step boundary with whatever it produced so far.
    pub fn with_cancel(mut self, token: CancellationToken) -> Self {
        self.cancel = Some(token);
        self
    }

    fn cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .map(|t| t.is_cancelled())
            .unwrap_or(false)
    }

    /// Persists the rotated lineage when a database is available, so the
    /// next run starts on the new generation (ADR-0043).
    async fn persist_cache_scope(&self, scope: &str) {
        let Some((db_path, _)) = &self.tool_runtime else {
            return;
        };
        let Some(session_id) = &self.config.session_id else {
            return;
        };
        let path = db_path.clone();
        let session_id = session_id.clone();
        let scope = scope.to_string();
        let _ = tokio::task::spawn_blocking(move || {
            let db = crate::store::Db::open(&path)?;
            crate::store::repos::sessions::set_cache_scope(&db.0, &session_id, &scope)?;
            Ok::<_, crate::store::StoreError>(())
        })
        .await;
    }

    /// Provider-facing tool list for one turn. Above the threshold only the
    /// small core set plus tool_search is sent; discovered tools join on the
    /// next turn.
    async fn request_defs(&self, tools: &ToolRegistry) -> Vec<crate::providers::ToolDef> {
        let mut defs = tools.defs_for(&self.tool_allowlist).await;
        if !self.tool_search || defs.len() <= self.tool_search_threshold {
            return defs;
        }
        let activated = self
            .activated
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        defs.retain(|def| def.name == TOOL_SEARCH || activated.contains(&def.name));
        defs.push(tool_search_def());
        defs
    }

    /// Runs tool_search inline: ranks the catalog, activates the hits, and
    /// answers with a compact discovery listing.
    async fn run_tool_search(&self, tools: &ToolRegistry, args: &serde_json::Value) -> String {
        let query = args
            .get("query")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let limit = args
            .get("limit")
            .and_then(serde_json::Value::as_u64)
            .map(|value| value as usize)
            .unwrap_or(5)
            .clamp(1, 20);
        let descriptors = tools.descriptors_for(&self.tool_allowlist).await;
        let catalog = ToolCatalog::from_descriptors(descriptors);
        let hits = catalog.search(query, limit);
        if hits.is_empty() {
            return format!("[tool_search] no tools matched '{query}'");
        }
        let mut activated = self
            .activated
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut changed = false;
        let mut out =
            String::from("[tool_search] activated tools (available from the next turn):\n");
        for hit in hits {
            changed |= activated.insert(hit.name.clone());
            out.push_str(&format!(
                "- {}: {}\n  parameters: {}\n",
                hit.name, hit.description, hit.parameters
            ));
        }
        if changed {
            self.tool_set_changed.store(true, Ordering::SeqCst);
        }
        out
    }

    /// ADR-0045 T0.10: one assistant turn's tool batch through the unified
    /// executor. Returns the suspend request when a tool paused the turn.
    #[allow(clippy::too_many_arguments)]
    async fn run_tool_batch(
        &self,
        transcript: &mut Vec<ChatMessage>,
        calls: &[ToolCall],
        tools: &ToolRegistry,
        hooks: Option<&HookRegistry>,
        ctx: &Context,
        output_truncated: bool,
    ) -> Option<SuspendRequest> {
        if output_truncated {
            for call in calls {
                let mut msg = ChatMessage::tool_result(
                    call.id.clone(),
                    "[tool call skipped] output truncated; arguments may be incomplete",
                );
                msg.tool_error = Some(true);
                transcript.push(msg);
            }
            return None;
        }

        // Role allowlist is enforced before execution: a model that invents a
        // tool name gets a structured denial, not a registry lookup.
        let mut allowed: Vec<ToolCall> = Vec::new();
        for call in calls {
            if self.tool_allowlist.is_empty()
                || self.tool_allowlist.iter().any(|name| name == &call.name)
            {
                allowed.push(call.clone());
                continue;
            }
            let mut msg = ChatMessage::tool_result(
                call.id.clone(),
                format!("[denied] tool '{}' is not in the role allowlist", call.name),
            );
            msg.tool_error = Some(true);
            transcript.push(msg);
        }

        let (db_path, secrets) = self.tool_runtime.clone().unwrap_or_else(|| {
            (
                Arc::<str>::from("/tmp/nuomi-tool-runtime.db"),
                Arc::new(crate::providers::MemorySecretStore::default()) as Arc<dyn SecretStore>,
            )
        });
        let session_id = self.config.session_id.clone().unwrap_or_default();
        let tool_ctx = ToolContext {
            db_path: db_path.clone(),
            secrets,
            session_id: Some(session_id.clone()),
            workspace_id: self.config.workspace_id.clone(),
            role_id: self.config.role_id.clone(),
            bus: Some(ctx.bus()),
            budget: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            cancel: self.cancel.clone().unwrap_or_default(),
            authorization_handled: self.authorization.is_some(),
        };
        let policy = match &self.authorization {
            Some(gate) => PolicyEngine::new().with_authorization(gate.clone()),
            None => PolicyEngine::new(),
        };
        let budget = if self.result_budget_chars > 0 {
            ResultBudget::new(self.result_budget_chars, &db_path, session_id)
        } else {
            ResultBudget::passthrough()
        };
        let sink = ToolEventSink::new(Some(ctx.bus()));
        let executor = Executor::default();
        let plan = executor.plan(allowed.clone(), tools).await;
        let results = executor
            .run(plan, tools, &tool_ctx, &policy, &budget, &sink, hooks)
            .await;

        let mut suspend = None;
        for (call_id, result) in results {
            let call = allowed.iter().find(|call| call.id == call_id);
            match result {
                ToolResult::Ok { content, .. } => {
                    if let Some(call) = call {
                        let mut collected = self
                            .sources
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        source_collector::collect_from_tool_call(
                            &call.name,
                            &call.arguments,
                            &content,
                            &mut collected,
                        );
                    }
                    transcript.push(ChatMessage::tool_result(call_id, content));
                }
                ToolResult::Err(error) => {
                    let mut msg =
                        ChatMessage::tool_result(call_id, crate::tools::error_text(&error));
                    msg.tool_error = Some(true);
                    transcript.push(msg);
                }
                ToolResult::Suspend(request) => {
                    transcript.push(ChatMessage::tool_result(call_id, request.summary.clone()));
                    suspend = Some(request);
                }
            }
        }
        suspend
    }

    /// Sets an optional callback invoked for every streamed text delta
    /// (used by the headless CLI to echo tokens to the terminal).
    pub fn with_delta_callback(mut self, cb: Option<DeltaCallback>) -> Self {
        self.on_delta = cb;
        self
    }

    /// Sets an optional callback invoked for every streamed reasoning delta
    /// (used by the facade to publish live `session.thought` events).
    pub fn with_reasoning_callback(mut self, cb: Option<DeltaCallback>) -> Self {
        self.on_reasoning = cb;
        self
    }

    /// Sets the per-turn hook (pi-style `prepareNextTurn`): called before
    /// each turn; its [`TurnOverride`] adjusts the outgoing request.
    pub fn with_turn_hook(mut self, hook: TurnHook) -> Self {
        self.turn_hook = Some(hook);
        self
    }

    /// Queues an external interjection; it enters the context before the
    /// next assistant response (or extends the run after a natural stop).
    pub fn push_steering(&self, msg: impl Into<String>) {
        self.steering
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push_back(msg.into());
    }

    /// Queues a follow-up; when the agent stops naturally and this queue
    /// is non-empty, the messages are sent and the run continues.
    /// Shared steering queue (ADR-0047 D9). The shell registers this handle
    /// while a turn runs so a `steerSession` call can reach the loop.
    pub fn steering_handle(&self) -> Arc<Mutex<VecDeque<String>>> {
        Arc::clone(&self.steering)
    }

    /// Shared follow-up queue handle (see `steering_handle`).
    pub fn follow_up_handle(&self) -> Arc<Mutex<VecDeque<String>>> {
        Arc::clone(&self.follow_ups)
    }

    /// Copies the in-flight transcript into the shared mirror (ADR-0047 D3).
    fn mirror(&self, transcript: &[ChatMessage]) {
        if let Some(sink) = &self.config.live_transcript {
            let mut slot = sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            *slot = transcript.to_vec();
        }
    }

    pub fn push_follow_up(&self, msg: impl Into<String>) {
        self.follow_ups
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push_back(msg.into());
    }

    async fn stream_once(
        &self,
        provider: &Arc<dyn LlmProvider>,
        request: &ChatRequest,
    ) -> Result<
        (
            crate::providers::ChatResponse,
            Option<(String, Option<u64>)>,
        ),
        HarnessError,
    > {
        let mut stream = provider.stream(request);
        let mut final_resp = None;
        let mut reasoning = String::new();
        let mut reasoning_started: Option<std::time::Instant> = None;
        let mut reasoning_ended: Option<std::time::Instant> = None;
        while let Some(item) = stream.next().await {
            match item {
                Ok(StreamEvent::ReasoningDelta(delta)) => {
                    if reasoning_started.is_none() {
                        reasoning_started = Some(std::time::Instant::now());
                    }
                    reasoning_ended = None;
                    if let Some(cb) = &self.on_reasoning {
                        cb(delta.clone());
                    }
                    reasoning.push_str(&delta);
                }
                Ok(StreamEvent::TextDelta(delta)) => {
                    if !reasoning.is_empty() && reasoning_ended.is_none() {
                        reasoning_ended = Some(std::time::Instant::now());
                    }
                    if let Some(cb) = &self.on_delta {
                        cb(delta);
                    }
                    // Deltas are for UI streaming; the assembled response
                    // arrives in Completed.
                }
                Ok(StreamEvent::Completed(resp)) => {
                    if !reasoning.is_empty() && reasoning_ended.is_none() {
                        reasoning_ended = Some(std::time::Instant::now());
                    }
                    final_resp = Some(resp);
                }
                Err(e) => {
                    return Err(HarnessError::PluginFailed {
                        plugin: "loop_engine".into(),
                        phase: "provider_stream",
                        message: e.to_string(),
                    })
                }
            }
        }
        let response = final_resp.ok_or_else(|| HarnessError::PluginFailed {
            plugin: "loop_engine".into(),
            phase: "provider_stream",
            message: "stream ended without Completed event".into(),
        })?;
        let thought = if reasoning.trim().is_empty() {
            None
        } else {
            let duration_ms = match (reasoning_started, reasoning_ended) {
                (Some(start), Some(end)) => {
                    let ms = end.duration_since(start).as_millis() as u64;
                    if ms > 0 {
                        Some(ms)
                    } else {
                        None
                    }
                }
                _ => None,
            };
            Some((reasoning, duration_ms))
        };
        Ok((response, thought))
    }

    /// Runs the loop until the model answers without tool calls or limits hit.
    pub async fn run(
        &self,
        ctx: &Context,
        tools: &ToolRegistry,
        hooks: Option<&HookRegistry>,
        memory: Option<&MemoryService>,
        user_task: &str,
    ) -> Result<LoopRunResult, HarnessError> {
        self.run_with_history(ctx, tools, hooks, memory, Vec::new(), user_task)
            .await
    }

    /// Like [`run`], but seeds the transcript with a previously persisted
    /// conversation (session resume). `history` must already be ordered and
    /// must not end with a dangling tool call.
    pub async fn run_with_history(
        &self,
        ctx: &Context,
        tools: &ToolRegistry,
        hooks: Option<&HookRegistry>,
        memory: Option<&MemoryService>,
        history: Vec<ChatMessage>,
        user_task: &str,
    ) -> Result<LoopRunResult, HarnessError> {
        ctx.publish(Event::new(
            "session.start",
            serde_json::json!({ "task": user_task }),
        ));

        let system_prompt = match &self.system_prompt_override {
            Some(ov) => ov.clone(),
            None => resolve_system_prompt(ctx).await?,
        };
        let mut defs = self.request_defs(tools).await;

        // Injected messages are inserted *after* the replayed history so the
        // caller's `transcript[history_len..]` slice still starts exactly at
        // this turn's messages (inserting at 0 shifted the boundary and made
        // the last history message persist twice).
        let history_len = history.len();
        let mut transcript = history;
        transcript.push(ChatMessage::user(user_task.to_string()));
        self.mirror(&transcript);

        // Memory injection: recall by tag / first words of the task.
        //
        // ADR-0048 §7 check: the digest is inserted at `history_len` — after
        // every previously sent message and before this turn's user message,
        // so it lands in the *unsent* tail rather than inside the frozen
        // prefix. Within one run it is inserted once, so later steps reuse the
        // same bytes. The residual cache cost is transience, not position: the
        // digest is never persisted, so the next turn cannot reproduce it.
        if let Some(mem) = memory {
            // Use the first few words (up to 3) as the recall query so FTS5
            // can match on multiple tokens; the Keyword (LIKE) path inside
            // recall falls back to the first token for substring matching.
            let keyword = {
                let words: Vec<&str> = user_task.split_whitespace().take(3).collect();
                if words.is_empty() {
                    None
                } else {
                    Some(words.join(" "))
                }
            };
            // ADR-0048 D2: an agent turn needs a full identity
            // (workspace + session + role) to have a legal read scope. The
            // pre-0048 fallback carried no scope predicate at all, so it handed
            // global rows to a RoleAgent; an unbound loop now recalls nothing
            // rather than reading across scopes.
            let reader = match (
                self.config.workspace_id.clone(),
                self.config.session_id.clone(),
                self.config.role_id.clone(),
            ) {
                (Some(ws), Some(sid), Some(rid)) => {
                    Some(crate::domain::MemoryReader::role(ws, sid, rid))
                }
                _ => {
                    tracing::debug!(
                        "memory recall skipped: loop has no workspace/session/role binding"
                    );
                    None
                }
            };
            if let Some(reader) = &reader {
                if let Ok(hits) = mem
                    .recall_scoped(reader, keyword, self.config.memory_tag.clone(), 5)
                    .await
                {
                    if !hits.is_empty() {
                        let digest = hits
                            .iter()
                            .map(|m| format!("- {}", m.content))
                            .collect::<Vec<_>>()
                            .join("\n");
                        transcript.insert(
                            history_len,
                            ChatMessage::system(format!("Relevant long-term memories:\n{digest}")),
                        );
                    }
                }
            }
        }

        let mut steps = 0usize;
        let mut last_cli_session_id: Option<String> = None;
        // ADR-0043/0045: messages sent so far stay byte-identical; only the
        // tail may be pruned. `sent_len` is a message count into `transcript`.
        let mut sent_len = transcript.len();
        let mut cache_scope = self.config.cache_scope.clone();
        let mut generation = generation_of(cache_scope.as_deref());
        let mut meter = TokenMeter::new(MeterConfig {
            window_tokens: self.context_budget_tokens,
            ..MeterConfig::default()
        });
        let mut previous_summary: Option<String> = None;
        // Event sink for the legacy per-call path: it must publish the same
        // `tool.*` schema the unified executor does (ADR-0045).
        let sink = ToolEventSink::new(Some(ctx.bus()));
        while steps < self.config.max_steps {
            if self.cancelled() {
                // Session-scoped payload: the shell bridge drops session
                // topics that carry no `sessionId` (they cannot be routed).
                let mut payload = serde_json::json!({ "steps": steps });
                if let Some(sid) = &self.config.session_id {
                    payload["sessionId"] = serde_json::json!(sid);
                }
                ctx.publish(Event::new("session.cancelled", payload));
                return Ok(LoopRunResult {
                    transcript,
                    final_text: String::new(),
                    steps,
                    truncated: false,
                    cli_session_id: last_cli_session_id,
                    sources: drain_sources(&self.sources),
                    suspended: false,
                    suspend_handle: None,
                });
            }
            steps += 1;
            // prepareNextTurn hook: per-turn overrides (model hot-switch …).
            let turn_override = self
                .turn_hook
                .as_ref()
                .map(|hook| hook(steps))
                .unwrap_or_default();
            let provider = turn_override.provider.as_ref().unwrap_or(&self.provider);
            let request_messages = if self.cache_first {
                // Generational compaction: only at the BodyAfterPrefix water
                // mark, and always followed by a lineage rotation so the cache
                // rebuild is paid exactly once (ADR-0043).
                if sent_len > 0 && meter.should_compact(&transcript, QuerySource::Normal) {
                    let session = self
                        .config
                        .session_id
                        .clone()
                        .unwrap_or_else(|| "session".to_string());
                    let request = SurfaceCompactRequest {
                        surface: &transcript,
                        budget_tokens: meter.effective_budget(),
                        tool_defs: &defs,
                        session_id: &session,
                        generation,
                        template: CompactTemplate::NineSection,
                        previous_summary: previous_summary.as_deref(),
                        protect_head: DEFAULT_PROTECT_HEAD,
                        tail_ratio: DEFAULT_TAIL_RATIO,
                    };
                    match compact_surface(&request) {
                        Ok(result) => {
                            generation += 1;
                            let new_scope = format!("{session}:g{generation}");
                            cache_scope = Some(new_scope.clone());
                            transcript = result.surface.clone();
                            sent_len = transcript.len();
                            if !result.summary.is_empty() {
                                previous_summary = Some(result.summary.clone());
                            }
                            meter.record_success();
                            meter.snip_freed = result.freed_tokens;
                            ctx.publish(Event::new(
                                "loop.compaction",
                                serde_json::json!({
                                    "phase": "committed",
                                    "generation": generation,
                                    "cache_scope": new_scope,
                                    "shadowed_start": result.shadowed.0,
                                    "shadowed_end": result.shadowed.1,
                                    "freed_tokens": result.freed_tokens,
                                    "summary_chars": result.summary.len(),
                                }),
                            ));
                            self.persist_cache_scope(&new_scope).await;
                        }
                        Err(rejection) => {
                            meter.record_failure();
                            ctx.publish(Event::new(
                                "loop.compaction",
                                serde_json::json!({
                                    "phase": "rejected",
                                    "generation": generation,
                                    "reason": rejection.to_string(),
                                }),
                            ));
                        }
                    }
                }
                let pruned = prune_view_frozen(&transcript, sent_len, self.context_budget_tokens);
                transcript = pruned.messages.clone();
                sent_len = pruned.messages.len();
                pruned.messages
            } else {
                transcript.clone()
            };
            let request = ChatRequest {
                model: turn_override
                    .model
                    .unwrap_or_else(|| self.config.model.clone()),
                system_prompt: Some(system_prompt.clone()),
                messages: request_messages,
                tools: defs.clone(),
                temperature: turn_override.temperature,
                top_p: None,
                max_tokens: turn_override.max_tokens,
                reasoning_effort: None,
                skip_model_defaults: false,
                // ADR-0043: ask the effective endpoint (a turn hook may
                // hot-swap it) instead of hardcoding None.
                cache_retention: provider.cache_capability().retention(),
                cache_scope: cache_scope.clone(),
                external_session_id: self.config.external_session_id.clone(),
            };
            // Mid-stream cancel: race the provider stream against the cancel
            // token. On cancel, `stream_once`'s future is dropped → the
            // provider stream is dropped → for CLI agents `kill_on_drop`
            // terminates the child process immediately (instead of waiting
            // for it to finish thinking). Native HTTP providers likewise
            // drop their in-flight response body.
            let (response, thought) = match &self.cancel {
                Some(cancel) => {
                    tokio::select! {
                        biased;
                        r = self.stream_once(provider, &request) => r?,
                        _ = cancel.cancelled() => {
                            let mut payload = serde_json::json!({ "steps": steps });
                            if let Some(sid) = &self.config.session_id {
                                payload["sessionId"] = serde_json::json!(sid);
                            }
                            ctx.publish(Event::new("session.cancelled", payload));
                            return Ok(LoopRunResult {
                                transcript,
                                final_text: String::new(),
                                steps,
                                truncated: false,
                                cli_session_id: last_cli_session_id,
                                sources: drain_sources(&self.sources),
                                suspended: false,
                                suspend_handle: None,
                            });
                        }
                    }
                }
                None => self.stream_once(provider, &request).await?,
            };
            if let Some(ref sid) = response.cli_session_id {
                last_cli_session_id = Some(sid.clone());
            }
            // A length-capped response means emitted tool arguments were cut
            // mid-JSON; executing them would act on corrupt input.
            let output_truncated = response.finish_reason.as_deref() == Some("length");

            // Real usage (when the provider reports it) drives the compaction
            // water mark; CLI agents report nothing and fall back to chars/4.
            if self.cache_first {
                if let Some(usage) = response.usage.as_ref() {
                    meter.observe(Some(usage));
                }
            }

            if response.tool_calls.is_empty() {
                // Skip persisting an empty assistant message (e.g. model
                // expired with no content). The frontend surfaces a toast in
                // this case; an empty bubble would be meaningless noise.
                if !response.content.is_empty() {
                    let mut assistant = ChatMessage::assistant(response.content.clone());
                    if let Some((content, duration_ms)) = thought {
                        assistant.reasoning = Some(content);
                        assistant.reasoning_duration_ms = duration_ms;
                    }
                    transcript.push(assistant);
                }
                // Dual-queue check on natural stop: interjections and
                // follow-ups extend the run with a new turn.
                let steering = drain_queue(&self.steering);
                let follow_ups = drain_queue(&self.follow_ups);
                let mut injected = false;
                for (kind, msgs) in [("steering", steering), ("follow_up", follow_ups)] {
                    for msg in msgs {
                        ctx.publish(Event::new(
                            "message.injected",
                            serde_json::json!({ "kind": kind, "content": msg }),
                        ));
                        let mut injected_msg = ChatMessage::user(msg);
                        if kind == "steering" {
                            injected_msg.source = Some("steer".to_string());
                        }
                        transcript.push(injected_msg);
                        injected = true;
                    }
                }
                if !injected {
                    ctx.publish(Event::new(
                        "session.end",
                        serde_json::json!({ "steps": steps }),
                    ));
                    return Ok(LoopRunResult {
                        transcript,
                        final_text: response.content,
                        steps,
                        truncated: false,
                        cli_session_id: last_cli_session_id,
                        sources: drain_sources(&self.sources),
                        suspended: false,
                        suspend_handle: None,
                    });
                }
                continue;
            }

            let mut assistant = ChatMessage::assistant(response.content.clone());
            assistant.tool_calls = response.tool_calls.clone();
            if let Some((content, duration_ms)) = thought {
                assistant.reasoning = Some(content);
                assistant.reasoning_duration_ms = duration_ms;
            }
            transcript.push(assistant);

            // ADR-0045 P2: tool_search runs inline; normal calls flow through
            // the executor/legacy path below.
            let mut normal_calls: Vec<ToolCall> = Vec::new();
            for call in response.tool_calls.clone() {
                if call.name == TOOL_SEARCH {
                    let text = self.run_tool_search(tools, &call.arguments).await;
                    transcript.push(ChatMessage::tool_result(call.id, text));
                } else {
                    normal_calls.push(call);
                }
            }
            // A discovery hit changes the provider-facing tool list, which is
            // part of the cached prefix: rotate the lineage once.
            if self.tool_set_changed.swap(false, Ordering::SeqCst) {
                defs = self.request_defs(tools).await;
                generation += 1;
                let session = self
                    .config
                    .session_id
                    .clone()
                    .unwrap_or_else(|| "session".to_string());
                let new_scope = format!("{session}:g{generation}");
                cache_scope = Some(new_scope.clone());
                sent_len = transcript.len();
                self.persist_cache_scope(&new_scope).await;
            }
            if normal_calls.is_empty() {
                continue;
            }

            if self.use_executor {
                if let Some(suspend_req) = self
                    .run_tool_batch(
                        &mut transcript,
                        &normal_calls,
                        tools,
                        hooks,
                        ctx,
                        output_truncated,
                    )
                    .await
                {
                    ctx.publish(Event::new(
                        "tool.suspended",
                        serde_json::json!({
                            "confirm_handle": suspend_req.confirm_handle,
                            "entity_id": suspend_req.entity_id,
                            "summary": suspend_req.summary,
                        }),
                    ));
                    return Ok(LoopRunResult {
                        transcript,
                        final_text: String::new(),
                        steps,
                        truncated: false,
                        cli_session_id: last_cli_session_id,
                        sources: drain_sources(&self.sources),
                        suspended: true,
                        suspend_handle: Some(suspend_req.confirm_handle),
                    });
                }
            } else {
                for call in normal_calls {
                    if output_truncated {
                        let mut msg = ChatMessage::tool_result(
                            call.id,
                            "[tool call skipped] output truncated; arguments may be incomplete",
                        );
                        msg.tool_error = Some(true);
                        transcript.push(msg);
                        continue;
                    }
                    let payload =
                        serde_json::json!({ "tool": call.name, "arguments": call.arguments });
                    let mut denied: Option<(String, crate::tools::events::DenySource)> = None;
                    if let Some(hook_reg) = hooks {
                        let decision = hook_reg.run(HookPoint::PreToolCall, &payload).await;
                        ctx.publish(HookRegistry::audit_event(
                            HookPoint::PreToolCall,
                            &payload,
                            &decision,
                        ));
                        if let HookDecision::Deny(reason) = decision {
                            denied = Some((reason, crate::tools::events::DenySource::Hook));
                        }
                    }
                    let annotations = tools
                        .annotations_for(&call.name)
                        .await
                        .unwrap_or_else(crate::tools::ToolAnnotations::undeclared);
                    sink.call(&call.name, &call.arguments, &annotations, false);

                    // Authorization gate (chat_rich_bind 5.4, D4): HOST write/
                    // delete tools (and out-of-bound reads, D7) pause on a
                    // pending user decision BEFORE executing.
                    if denied.is_none() {
                        if let Some(gate) = &self.authorization {
                            match gate.authorize(&call.name, &call.arguments).await {
                                Ok(GateOutcome::Allow) | Ok(GateOutcome::Grant) => {}
                                Ok(GateOutcome::Deny { reason }) => {
                                    denied = Some((
                                        reason,
                                        crate::tools::events::DenySource::Authorization,
                                    ));
                                }
                                Err(authz_error) => {
                                    // Authorization infrastructure failure: deny
                                    // closed (fail-safe — never execute ungated).
                                    denied = Some((
                                        format!("[authorization unavailable] {authz_error}"),
                                        crate::tools::events::DenySource::Policy,
                                    ));
                                }
                            }
                        }
                    }

                    let started = std::time::Instant::now();
                    let mut error_code: Option<ToolErrorCode> = None;
                    let result = match denied {
                        Some((ref reason, source)) => {
                            error_code = Some(ToolErrorCode::PermissionDenied);
                            crate::tools::error_text(&crate::tools::policy::denial_error(
                                reason, source,
                            ))
                        }
                        None => match tools.execute(&call.name, &call.arguments).await {
                            Ok(out) => out,
                            Err(e) => {
                                error_code = Some(ToolErrorCode::Internal);
                                crate::tools::error_text(&crate::tools::ToolError::internal(
                                    e.to_string(),
                                ))
                            }
                        },
                    };
                    let suspend_tool = tools.is_suspend_tool(&call.name).await;
                    let failed = error_code.is_some();
                    sink.result(
                        &call.name,
                        &call.id,
                        error_code.is_none(),
                        error_code,
                        if error_code.is_some() {
                            0
                        } else {
                            started.elapsed().as_millis() as u64
                        },
                        if suspend_tool || error_code.is_some() {
                            0
                        } else {
                            result.chars().count()
                        },
                        false,
                        &[],
                    );

                    // ADR-0030: Suspend-type tools pause the loop after
                    // execution. The tool's execute() has already completed
                    // its side effects (e.g. writing a proposal); its return
                    // value is a JSON-serialized SuspendRequest.
                    if denied.is_none() && suspend_tool {
                        if let Ok(suspend_req) =
                            serde_json::from_str::<super::tools::SuspendRequest>(&result)
                        {
                            // Feed the summary back to the model so it knows
                            // the action is pending confirmation.
                            transcript.push(ChatMessage::tool_result(
                                call.id,
                                suspend_req.summary.clone(),
                            ));
                            // Publish suspend event for the frontend.
                            ctx.publish(Event::new(
                                "tool.suspended",
                                serde_json::json!({
                                    "confirm_handle": suspend_req.confirm_handle,
                                    "entity_id": suspend_req.entity_id,
                                    "summary": suspend_req.summary,
                                }),
                            ));
                            return Ok(LoopRunResult {
                                transcript,
                                final_text: String::new(),
                                steps,
                                truncated: false,
                                cli_session_id: last_cli_session_id,
                                sources: drain_sources(&self.sources),
                                suspended: true,
                                suspend_handle: Some(suspend_req.confirm_handle),
                            });
                        }
                        // If deserialization fails, treat as normal result
                        // (the tool's execute returned a plain string).
                    }

                    // Source evidence: only calls that actually executed count
                    // (a denied call never touched the file/URL).
                    if denied.is_none() {
                        let mut collected = self
                            .sources
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        source_collector::collect_from_tool_call(
                            &call.name,
                            &call.arguments,
                            &result,
                            &mut collected,
                        );
                    }
                    if let Some(hook_reg) = hooks {
                        let payload = serde_json::json!({ "tool": call.name, "result": result });
                        let decision = hook_reg.run(HookPoint::PostToolCall, &payload).await;
                        ctx.publish(HookRegistry::audit_event(
                            HookPoint::PostToolCall,
                            &payload,
                            &decision,
                        ));
                    }
                    let mut msg = ChatMessage::tool_result(call.id, result);
                    msg.tool_error = Some(failed);
                    transcript.push(msg);
                }
            }
            // Step boundary: the tool batch is settled, so a side question may
            // read an internally consistent transcript (ADR-0047 D3).
            self.mirror(&transcript);

            if self.cache_first {
                // Everything produced this turn (assistant + tool results) is
                // frozen for the next request; only new steering stays tail.
                sent_len = transcript.len();
            }

            // Steering drained at turn end enters the context before the
            // next assistant response.
            for msg in drain_queue(&self.steering) {
                ctx.publish(Event::new(
                    "message.injected",
                    serde_json::json!({ "kind": "steering", "content": msg }),
                ));
                let mut injected_msg = ChatMessage::user(msg);
                injected_msg.source = Some("steer".to_string());
                transcript.push(injected_msg);
            }
        }

        Ok(LoopRunResult {
            transcript,
            final_text: String::new(),
            steps,
            truncated: true,
            cli_session_id: last_cli_session_id,
            sources: drain_sources(&self.sources),
            suspended: false,
            suspend_handle: None,
        })
    }
}

async fn resolve_system_prompt(ctx: &Context) -> Result<String, HarnessError> {
    if let Some(svc) = ctx
        .service::<super::SystemPromptService>("system_prompt")
        .await
    {
        return svc.active().await.map_err(|e| HarnessError::PluginFailed {
            plugin: "system_prompt".into(),
            phase: "resolve",
            message: e.to_string(),
        });
    }
    Ok("You are nuomi, a helpful agent.".to_string())
}

/// The plugin wrapper. Holds provider/config wiring done at boot time.
pub struct LoopEnginePlugin {
    engine: Arc<LoopEngine>,
}

impl LoopEnginePlugin {
    pub fn new(engine: LoopEngine) -> Self {
        Self {
            engine: Arc::new(engine),
        }
    }
}

#[async_trait]
impl Plugin for LoopEnginePlugin {
    fn id(&self) -> &str {
        "loop_engine"
    }

    async fn init(&self, ctx: &Context) -> Result<(), HarnessError> {
        ctx.register_service("loop_engine", "loop_engine", self.engine.clone())
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::{FakeLlm, MessageRole, ToolCall, ToolDef};
    use async_trait::async_trait;
    use serde_json::json;

    struct AddTool;

    #[async_trait]
    impl crate::plugins::tools::Tool for AddTool {
        fn def(&self) -> ToolDef {
            ToolDef {
                name: "add".into(),
                description: "adds".into(),
                parameters: json!({}),
                reproducible: false,
            }
        }
        async fn execute(&self, args: &serde_json::Value) -> Result<String, HarnessError> {
            let a = args["a"].as_i64().unwrap_or(0);
            let b = args["b"].as_i64().unwrap_or(0);
            Ok((a + b).to_string())
        }
    }

    fn tool_call_response() -> crate::providers::ChatResponse {
        crate::providers::ChatResponse {
            content: String::new(),
            tool_calls: vec![ToolCall {
                id: "c1".into(),
                name: "add".into(),
                arguments: json!({ "a": 1, "b": 2 }),
            }],
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn react_loop_executes_tool_then_answers() {
        let provider = Arc::new(FakeLlm::new(
            "fake",
            vec![tool_call_response(), FakeLlm::response("the sum is 3")],
        ));
        let ctx = Context::default();
        let tools = ToolRegistry::new();
        tools.register(Arc::new(AddTool)).await.unwrap();
        let engine = LoopEngine::new(provider, LoopConfig::default());
        let result = engine
            .run(&ctx, &tools, None, None, "compute 1+2")
            .await
            .unwrap();
        assert_eq!(result.final_text, "the sum is 3");
        assert_eq!(result.steps, 2);
        assert!(!result.truncated);
        // transcript contains the tool result message
        assert!(result
            .transcript
            .iter()
            .any(|m| m.role == MessageRole::Tool && m.content == "3"));
    }

    #[tokio::test]
    async fn pre_tool_hook_can_deny_and_audit() {
        let provider = Arc::new(FakeLlm::new(
            "fake",
            vec![
                tool_call_response(),
                FakeLlm::response("ok, denied earlier"),
            ],
        ));
        let ctx = Context::default();
        let tools = ToolRegistry::new();
        tools.register(Arc::new(AddTool)).await.unwrap();

        let hooks = HookRegistry::new();
        hooks
            .add(HookPoint::PreToolCall, 0, |payload| {
                Box::pin(async move {
                    if payload["tool"] == "add" {
                        HookDecision::Deny("not allowed in test".into())
                    } else {
                        HookDecision::Allow
                    }
                })
            })
            .await;

        let engine = LoopEngine::new(provider, LoopConfig::default());
        let result = engine
            .run(&ctx, &tools, Some(&hooks), None, "compute")
            .await
            .unwrap();
        assert!(result.transcript.iter().any(|m| m.role == MessageRole::Tool
            && m.content.contains("permission_denied")
            && m.content.contains("hook")));
    }

    #[tokio::test]
    async fn max_steps_exhaustion_marks_truncated() {
        // Always answers with a tool call → never converges.
        let provider = Arc::new(FakeLlm::new("fake", vec![]));
        provider.extend_script(std::iter::repeat_n(tool_call_response(), 3));

        let ctx = Context::default();
        let tools = ToolRegistry::new();
        tools.register(Arc::new(AddTool)).await.unwrap();
        let engine = LoopEngine::new(
            provider,
            LoopConfig {
                model: "m".into(),
                max_steps: 3,
                memory_tag: None,
                role_id: None,
                cache_scope: None,
                external_session_id: None,
                session_id: None,
                workspace_id: None,
                live_transcript: None,
            },
        );
        let result = engine
            .run(&ctx, &tools, None, None, "loop forever")
            .await
            .unwrap();
        assert!(result.truncated);
        assert_eq!(result.steps, 3);
    }

    #[tokio::test]
    async fn memory_is_injected_as_system_message() {
        let dir = tempfile::tempdir().unwrap();
        let db_path: Arc<str> = Arc::from(dir.path().join("t.db").to_string_lossy().to_string());
        let mem = MemoryService::new(db_path.clone());
        // ADR-0048: the loop only recalls with a full identity, and the row
        // must live in a scope that identity can see.
        let reader = crate::domain::MemoryReader::role("ws1", "s1", "role-a");
        mem.remember_scoped(
            &reader,
            crate::domain::MemoryScope::Session,
            "user prefers rust".into(),
            None,
            vec![],
            "note",
            false,
        )
        .await
        .unwrap();

        let provider = Arc::new(FakeLlm::new("fake", vec![FakeLlm::response("done")]));
        let ctx = Context::default();
        let tools = ToolRegistry::new();
        let engine = LoopEngine::new(
            provider.clone(),
            LoopConfig {
                workspace_id: Some("ws1".into()),
                session_id: Some("s1".into()),
                role_id: Some("role-a".into()),
                ..LoopConfig::default()
            },
        );
        let _ = engine
            .run(&ctx, &tools, None, Some(&mem), "rust question")
            .await
            .unwrap();
        let reqs = provider.requests.lock().unwrap();
        assert!(!reqs.is_empty());
        let has_memory = reqs[0]
            .messages
            .iter()
            .any(|m| m.role == MessageRole::System && m.content.contains("prefers rust"));
        assert!(has_memory);
    }

    /// ADR-0048 D2: a loop without workspace/session/role has no legal read
    /// scope, so global rows must not reach it through a legacy fallback.
    #[tokio::test]
    async fn unbound_loop_recalls_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let db_path: Arc<str> = Arc::from(dir.path().join("u.db").to_string_lossy().to_string());
        let mem = MemoryService::new(db_path.clone());
        let steward =
            crate::domain::MemoryReader::steward("ws1", "steward-sess", "role_steward_main");
        mem.remember_scoped(
            &steward,
            crate::domain::MemoryScope::Global,
            "user prefers rust".into(),
            None,
            vec![],
            "note",
            false,
        )
        .await
        .unwrap();

        let provider = Arc::new(FakeLlm::new("fake", vec![FakeLlm::response("done")]));
        let ctx = Context::default();
        let tools = ToolRegistry::new();
        let engine = LoopEngine::new(provider.clone(), LoopConfig::default());
        let _ = engine
            .run(&ctx, &tools, None, Some(&mem), "rust question")
            .await
            .unwrap();
        let reqs = provider.requests.lock().unwrap();
        let leaked = reqs[0]
            .messages
            .iter()
            .any(|m| m.content.contains("prefers rust"));
        assert!(!leaked, "global memory must not reach an unbound loop");
    }

    #[tokio::test]
    async fn delta_callback_receives_streamed_text() {
        let provider = Arc::new(FakeLlm::new(
            "fake",
            vec![FakeLlm::response("streamed answer")],
        ));
        let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = seen.clone();
        let engine = LoopEngine::new(provider, LoopConfig::default()).with_delta_callback(Some(
            Arc::new(move |delta: String| sink.lock().unwrap().push(delta)),
        ));
        let ctx = Context::default();
        let tools = ToolRegistry::new();
        let result = engine
            .run(&ctx, &tools, None, None, "say hi")
            .await
            .unwrap();
        assert_eq!(result.final_text, "streamed answer");
        assert_eq!(*seen.lock().unwrap(), vec!["streamed answer".to_string()]);
    }

    #[tokio::test]
    async fn reasoning_delta_reaches_callback_and_assistant_message() {
        let provider = Arc::new(
            FakeLlm::new("fake", vec![FakeLlm::response("final answer")])
                .with_reasoning("think step"),
        );
        let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = seen.clone();
        let engine =
            LoopEngine::new(provider, LoopConfig::default()).with_reasoning_callback(Some(
                Arc::new(move |delta: String| sink.lock().unwrap().push(delta)),
            ));
        let ctx = Context::default();
        let tools = ToolRegistry::new();
        let result = engine
            .run(&ctx, &tools, None, None, "think then answer")
            .await
            .unwrap();
        assert_eq!(*seen.lock().unwrap(), vec!["think step".to_string()]);
        let assistant = result
            .transcript
            .iter()
            .rev()
            .find(|m| m.role == MessageRole::Assistant)
            .expect("assistant message");
        assert_eq!(assistant.reasoning.as_deref(), Some("think step"));
        assert_eq!(assistant.content, "final answer");
    }

    #[tokio::test]
    async fn length_capped_response_skips_tool_execution() {
        let mut truncated = tool_call_response();
        truncated.finish_reason = Some("length".into());
        let provider = Arc::new(FakeLlm::new(
            "fake",
            vec![truncated, FakeLlm::response("recovered")],
        ));
        let ctx = Context::default();
        let tools = ToolRegistry::new();
        tools.register(Arc::new(AddTool)).await.unwrap();
        let engine = LoopEngine::new(provider, LoopConfig::default());
        let result = engine
            .run(&ctx, &tools, None, None, "compute 1+2")
            .await
            .unwrap();
        assert_eq!(result.final_text, "recovered");
        let tool_msg = result
            .transcript
            .iter()
            .find(|m| m.role == MessageRole::Tool)
            .expect("tool result present");
        assert_eq!(
            tool_msg.content,
            "[tool call skipped] output truncated; arguments may be incomplete"
        );
    }

    #[tokio::test]
    async fn memory_digest_does_not_shift_the_history_boundary() {
        // Regression: the digest used to be inserted at index 0, which moved
        // every history message one slot right — the caller's
        // `transcript[history_len..]` slice then re-persisted the last
        // history message on every turn.
        let dir = tempfile::tempdir().unwrap();
        let db_path: Arc<str> = Arc::from(dir.path().join("m.db").to_string_lossy().to_string());
        {
            let conn = crate::store::Db::open(&db_path).unwrap();
            crate::store::migrations::run(&conn.0).unwrap();
        }
        let memory = MemoryService::new(db_path);
        // The recall keyword is the first word of the task, so it must appear
        // in the stored entry for the digest to be injected at all. The row is
        // session-scoped and the loop runs with the matching identity
        // (ADR-0048: an unbound loop recalls nothing).
        let reader = crate::domain::MemoryReader::role("ws1", "s1", "role-a");
        memory
            .remember_scoped(
                &reader,
                crate::domain::MemoryScope::Session,
                "follow up: user prefers rust".into(),
                None,
                vec![],
                "note",
                false,
            )
            .await
            .unwrap();

        let provider = Arc::new(FakeLlm::new("fake", vec![FakeLlm::response("ok")]));
        let engine = LoopEngine::new(
            provider,
            LoopConfig {
                workspace_id: Some("ws1".into()),
                session_id: Some("s1".into()),
                role_id: Some("role-a".into()),
                ..LoopConfig::default()
            },
        );
        let ctx = Context::default();
        let tools = ToolRegistry::new();
        let history = vec![
            ChatMessage::user("earlier question"),
            ChatMessage::assistant("earlier answer"),
        ];
        let result = engine
            .run_with_history(&ctx, &tools, None, Some(&memory), history, "follow up")
            .await
            .unwrap();

        // History keeps its prefix verbatim: nothing was pushed into it.
        assert_eq!(result.transcript[0].content, "earlier question");
        assert_eq!(result.transcript[1].content, "earlier answer");
        // Everything the caller persists (from `history_len` on) is new: the
        // injected digest, then this turn's user message.
        let fresh = &result.transcript[2..];
        assert!(fresh.iter().any(|m| m.role == MessageRole::System));
        assert_eq!(fresh.last().unwrap().content, "ok");
    }

    #[tokio::test]
    async fn steering_message_carries_the_steer_source() {
        let provider = Arc::new(FakeLlm::new(
            "fake",
            vec![FakeLlm::response("first"), FakeLlm::response("second")],
        ));
        let engine = LoopEngine::new(provider, LoopConfig::default());
        engine.push_steering("please adjust");
        let ctx = Context::default();
        let tools = ToolRegistry::new();

        let result = engine.run(&ctx, &tools, None, None, "start").await.unwrap();
        assert_eq!(result.final_text, "second");
        let steered = result
            .transcript
            .iter()
            .find(|m| m.content == "please adjust")
            .expect("steering message entered the transcript");
        assert_eq!(steered.source.as_deref(), Some("steer"));
        // Ordinary user messages stay untagged.
        assert!(result
            .transcript
            .iter()
            .filter(|m| m.content != "please adjust")
            .all(|m| m.source.is_none()));
    }

    #[tokio::test]
    async fn live_transcript_mirror_tracks_step_boundaries() {
        let provider = Arc::new(FakeLlm::new(
            "fake",
            vec![tool_call_response(), FakeLlm::response("answer")],
        ));
        let mirror = Arc::new(Mutex::new(Vec::new()));
        let engine = LoopEngine::new(
            provider,
            LoopConfig {
                live_transcript: Some(Arc::clone(&mirror)),
                ..LoopConfig::default()
            },
        );
        let ctx = Context::default();
        let tools = ToolRegistry::new();
        tools.register(Arc::new(AddTool)).await.unwrap();

        let result = engine
            .run(&ctx, &tools, None, None, "compute 1+2")
            .await
            .unwrap();
        assert_eq!(result.final_text, "answer");

        let mirrored = mirror
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        assert_eq!(mirrored.len(), 3, "user + assistant(call) + tool result");
        assert_eq!(mirrored[0].content, "compute 1+2");
        assert!(mirrored[2].tool_call_id.is_some());
    }

    #[tokio::test]
    async fn cancelled_before_first_step_returns_immediately() {
        let provider = Arc::new(FakeLlm::new("fake", vec![FakeLlm::response("never used")]));
        let token = CancellationToken::new();
        token.cancel();
        let engine = LoopEngine::new(provider, LoopConfig::default()).with_cancel(token);
        let ctx = Context::default();
        let tools = ToolRegistry::new();
        let result = engine
            .run(&ctx, &tools, None, None, "compute 1+2")
            .await
            .unwrap();
        assert_eq!(result.steps, 0);
        assert!(result.final_text.is_empty());
    }

    #[tokio::test]
    async fn cancelled_event_carries_session_id_for_routing() {
        let provider = Arc::new(FakeLlm::new("fake", vec![FakeLlm::response("unused")]));
        let token = CancellationToken::new();
        token.cancel();
        let engine = LoopEngine::new(
            provider,
            LoopConfig {
                session_id: Some("s-cxl".into()),
                ..LoopConfig::default()
            },
        )
        .with_cancel(token);
        let ctx = Context::default();
        let mut rx = ctx.subscribe();
        let tools = ToolRegistry::new();
        let _ = engine.run(&ctx, &tools, None, None, "task").await.unwrap();

        let mut ev = rx.recv().await.expect("bus must carry events for the run");
        while ev.topic != "session.cancelled" {
            ev = rx
                .recv()
                .await
                .expect("session.cancelled must be published on cancel");
        }
        assert_eq!(ev.payload["sessionId"], "s-cxl");
        assert_eq!(ev.payload["steps"], 0);
    }

    #[tokio::test]
    async fn history_is_seeded_into_transcript_and_request() {
        let provider = Arc::new(FakeLlm::new("fake", vec![FakeLlm::response("continued")]));
        let engine = LoopEngine::new(provider.clone(), LoopConfig::default());
        let ctx = Context::default();
        let tools = ToolRegistry::new();
        let history = vec![
            ChatMessage::user("earlier question"),
            ChatMessage::assistant("earlier answer"),
        ];
        let result = engine
            .run_with_history(&ctx, &tools, None, None, history, "follow up")
            .await
            .unwrap();
        assert_eq!(result.final_text, "continued");
        // Rebuilt transcript keeps the resumed prefix before the new turn.
        assert_eq!(result.transcript[0].content, "earlier question");
        assert_eq!(result.transcript[1].content, "earlier answer");
        assert_eq!(result.transcript[2].role, MessageRole::User);

        let reqs = provider.requests.lock().unwrap();
        let sent: Vec<&str> = reqs[0]
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect();
        assert_eq!(
            sent,
            vec!["earlier question", "earlier answer", "follow up"]
        );
    }

    #[tokio::test]
    async fn steering_enters_context_before_next_turn() {
        let provider = Arc::new(FakeLlm::new(
            "fake",
            vec![tool_call_response(), FakeLlm::response("steered answer")],
        ));
        let engine = LoopEngine::new(provider.clone(), LoopConfig::default());
        engine.push_steering("user interjection");
        let ctx = Context::default();
        let tools = ToolRegistry::new();
        tools.register(Arc::new(AddTool)).await.unwrap();
        let result = engine
            .run(&ctx, &tools, None, None, "compute 1+2")
            .await
            .unwrap();
        assert_eq!(result.final_text, "steered answer");

        let reqs = provider.requests.lock().unwrap();
        assert!(!reqs[0]
            .messages
            .iter()
            .any(|m| m.content == "user interjection"));
        assert!(reqs[1]
            .messages
            .iter()
            .any(|m| m.role == MessageRole::User && m.content == "user interjection"));
    }

    #[tokio::test]
    async fn follow_up_extends_run_after_natural_stop() {
        let provider = Arc::new(FakeLlm::new(
            "fake",
            vec![
                FakeLlm::response("first answer"),
                FakeLlm::response("second answer"),
            ],
        ));
        let engine = LoopEngine::new(provider.clone(), LoopConfig::default());
        engine.push_follow_up("one more thing");
        let ctx = Context::default();
        let tools = ToolRegistry::new();
        let result = engine.run(&ctx, &tools, None, None, "hello").await.unwrap();
        assert_eq!(result.final_text, "second answer");
        assert_eq!(result.steps, 2);

        let reqs = provider.requests.lock().unwrap();
        let second: Vec<&str> = reqs[1]
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect();
        assert_eq!(second, vec!["hello", "first answer", "one more thing"]);
    }

    #[tokio::test]
    async fn turn_hook_overrides_model_and_temperature() {
        let provider = Arc::new(FakeLlm::new(
            "fake",
            vec![tool_call_response(), FakeLlm::response("done")],
        ));
        let hot_model: TurnHook = Arc::new(|turn| {
            let mut o = TurnOverride::default();
            if turn >= 2 {
                o.model = Some("hot-model".into());
                o.temperature = Some(0.3);
            }
            o
        });
        let engine =
            LoopEngine::new(provider.clone(), LoopConfig::default()).with_turn_hook(hot_model);
        let ctx = Context::default();
        let tools = ToolRegistry::new();
        tools.register(Arc::new(AddTool)).await.unwrap();
        let result = engine
            .run(&ctx, &tools, None, None, "compute 1+2")
            .await
            .unwrap();
        assert_eq!(result.final_text, "done");

        let reqs = provider.requests.lock().unwrap();
        assert_eq!(reqs[0].model, "default");
        assert_eq!(reqs[0].temperature, None);
        assert_eq!(reqs[1].model, "hot-model");
        assert_eq!(reqs[1].temperature, Some(0.3));
    }

    #[tokio::test]
    async fn cache_scope_is_forwarded_to_provider_requests() {
        let provider = Arc::new(FakeLlm::new("fake", vec![FakeLlm::response("ok")]));
        let config = LoopConfig {
            cache_scope: Some("lineage-root".into()),
            ..LoopConfig::default()
        };
        let engine = LoopEngine::new(provider.clone(), config);
        let ctx = Context::default();
        let tools = ToolRegistry::new();
        engine.run(&ctx, &tools, None, None, "hi").await.unwrap();
        let reqs = provider.requests.lock().unwrap();
        assert_eq!(reqs[0].cache_scope.as_deref(), Some("lineage-root"));
    }

    // --- ADR-0045 T0.10: unified executor path ---------------------------

    fn executor_engine(provider: Arc<FakeLlm>) -> crate::plugins::loop_engine::LoopEngine {
        LoopEngine::new(provider, LoopConfig::default()).with_executor(true)
    }

    struct BigTool;

    #[async_trait]
    impl crate::plugins::tools::Tool for BigTool {
        fn def(&self) -> ToolDef {
            ToolDef {
                name: "big".into(),
                description: "big".into(),
                parameters: json!({}),
                reproducible: true,
            }
        }
        async fn execute(&self, _args: &serde_json::Value) -> Result<String, HarnessError> {
            Ok("B".repeat(40_000))
        }
    }

    fn big_tool_call_response() -> crate::providers::ChatResponse {
        crate::providers::ChatResponse {
            content: String::new(),
            tool_calls: vec![ToolCall {
                id: "c1".into(),
                name: "big".into(),
                arguments: json!({}),
            }],
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn cache_first_compacts_and_rotates_the_generation() {
        let provider = Arc::new(FakeLlm::new(
            "fake",
            vec![big_tool_call_response(), FakeLlm::response("done")],
        ));
        let ctx = Context::default();
        let mut events = ctx.bus().subscribe();
        let tools = ToolRegistry::new();
        tools.register(Arc::new(BigTool)).await.unwrap();
        let engine = LoopEngine::new(
            provider.clone(),
            LoopConfig {
                session_id: Some("s1".into()),
                ..LoopConfig::default()
            },
        )
        .with_cache_first(true)
        .with_context_budget(20_000);
        let history: Vec<ChatMessage> = (0..60)
            .map(|i| {
                if i % 2 == 0 {
                    ChatMessage::user("u".repeat(400))
                } else {
                    ChatMessage::assistant("a".repeat(400))
                }
            })
            .collect();
        engine
            .run_with_history(&ctx, &tools, None, None, history, "big")
            .await
            .unwrap();

        let mut committed = false;
        let mut seen = Vec::new();
        while let Ok(event) = events.try_recv() {
            if event.topic == "loop.compaction" {
                seen.push(event.payload.clone());
                if event.payload["phase"] == "committed" {
                    committed = true;
                }
            }
        }
        let reqs = provider.requests.lock().unwrap();
        assert_eq!(reqs.len(), 2, "events: {seen:?}");
        assert!(committed, "compaction commit event missing; saw {seen:?}");
        assert_eq!(seen[0]["generation"], 1);
        assert!(
            reqs[1]
                .messages
                .iter()
                .any(|message| message.content.contains("[Context compacted")),
            "messages: {:?}",
            reqs[1].messages
        );
        assert!(reqs[1]
            .cache_scope
            .as_deref()
            .unwrap_or_default()
            .ends_with(":g1"));
    }

    // --- ADR-0045 double-run comparison (T0.5) ----------------------------

    fn assert_same_run(legacy: &LoopRunResult, unified: &LoopRunResult, label: &str) {
        assert_eq!(legacy.final_text, unified.final_text, "{label}: final text");
        assert_eq!(legacy.steps, unified.steps, "{label}: steps");
        assert_eq!(legacy.truncated, unified.truncated, "{label}: truncated");
        assert_eq!(legacy.suspended, unified.suspended, "{label}: suspended");
        assert_eq!(
            legacy.transcript.len(),
            unified.transcript.len(),
            "{label}: transcript length"
        );
        for (index, (old, new)) in legacy
            .transcript
            .iter()
            .zip(unified.transcript.iter())
            .enumerate()
        {
            assert_eq!(old.role, new.role, "{label}: role at {index}");
            assert_eq!(old.content, new.content, "{label}: content at {index}");
            assert_eq!(
                old.tool_calls.len(),
                new.tool_calls.len(),
                "{label}: tool_calls at {index}"
            );
        }
    }

    async fn run_two(
        script: impl Fn() -> Vec<crate::providers::ChatResponse> + Copy,
        tools: impl Fn() -> Vec<Arc<dyn crate::plugins::tools::Tool>>,
    ) -> (LoopRunResult, LoopRunResult) {
        let ctx = Context::default();
        let legacy_tools = ToolRegistry::new();
        for tool in tools() {
            legacy_tools.register(tool).await.unwrap();
        }
        let legacy = LoopEngine::new(
            Arc::new(FakeLlm::new("fake", script())),
            LoopConfig::default(),
        )
        .run(&ctx, &legacy_tools, None, None, "task")
        .await
        .unwrap();

        let unified_tools = ToolRegistry::new();
        for tool in tools() {
            unified_tools.register(tool).await.unwrap();
        }
        let unified = LoopEngine::new(
            Arc::new(FakeLlm::new("fake", script())),
            LoopConfig::default(),
        )
        .with_executor(true)
        .with_cache_first(true)
        .run(&ctx, &unified_tools, None, None, "task")
        .await
        .unwrap();
        (legacy, unified)
    }

    struct BoomTool;

    #[async_trait]
    impl crate::plugins::tools::Tool for BoomTool {
        fn def(&self) -> ToolDef {
            ToolDef {
                name: "add".into(),
                description: "fails".into(),
                parameters: json!({}),
                reproducible: false,
            }
        }
        async fn execute(&self, _args: &serde_json::Value) -> Result<String, HarnessError> {
            Err(HarnessError::PluginFailed {
                plugin: "test".into(),
                phase: "call",
                message: "boom".into(),
            })
        }
    }

    #[tokio::test]
    async fn double_run_tool_error_matches() {
        let (legacy, unified) = run_two(
            || vec![tool_call_response()],
            || vec![Arc::new(BoomTool) as Arc<dyn crate::plugins::tools::Tool>],
        )
        .await;
        assert_same_run(&legacy, &unified, "tool error");
        let text = legacy
            .transcript
            .iter()
            .find(|message| message.role == MessageRole::Tool)
            .expect("tool message")
            .content
            .clone();
        assert!(text.contains("\"code\":\"internal\""));
    }

    async fn install_deny_hook(hooks: &HookRegistry) {
        hooks
            .add(HookPoint::PreToolCall, 0, |payload| {
                Box::pin(async move {
                    if payload["tool"] == "add" {
                        HookDecision::Deny("not allowed in test".into())
                    } else {
                        HookDecision::Allow
                    }
                })
            })
            .await;
    }

    #[tokio::test]
    async fn double_run_denial_matches() {
        let ctx = Context::default();
        let legacy_hooks = HookRegistry::new();
        install_deny_hook(&legacy_hooks).await;
        let legacy_tools = ToolRegistry::new();
        legacy_tools.register(Arc::new(AddTool)).await.unwrap();
        let legacy = LoopEngine::new(
            Arc::new(FakeLlm::new(
                "fake",
                vec![tool_call_response(), FakeLlm::response("denied")],
            )),
            LoopConfig::default(),
        )
        .run(&ctx, &legacy_tools, Some(&legacy_hooks), None, "task")
        .await
        .unwrap();

        let unified_hooks = HookRegistry::new();
        install_deny_hook(&unified_hooks).await;
        let unified_tools = ToolRegistry::new();
        unified_tools.register(Arc::new(AddTool)).await.unwrap();
        let unified = LoopEngine::new(
            Arc::new(FakeLlm::new(
                "fake",
                vec![tool_call_response(), FakeLlm::response("denied")],
            )),
            LoopConfig::default(),
        )
        .with_executor(true)
        .with_cache_first(true)
        .run(&ctx, &unified_tools, Some(&unified_hooks), None, "task")
        .await
        .unwrap();

        assert_same_run(&legacy, &unified, "denial");
        let text = legacy
            .transcript
            .iter()
            .find(|message| message.role == MessageRole::Tool)
            .expect("tool message")
            .content
            .clone();
        assert!(text.contains("permission_denied"));
    }

    fn tool_events(
        ctx: &Context,
        mut rx: tokio::sync::broadcast::Receiver<Event>,
    ) -> Vec<(String, bool, Option<String>)> {
        let _ = ctx;
        let mut collected = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if event.topic == "tool.result" {
                collected.push((
                    event.payload["tool"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                    event.payload["ok"].as_bool().unwrap_or(false),
                    event.payload["code"].as_str().map(str::to_string),
                ));
            }
        }
        collected
    }

    #[tokio::test]
    async fn double_run_tool_events_match() {
        let ctx = Context::default();
        let legacy_rx = ctx.bus().subscribe();
        let legacy_tools = ToolRegistry::new();
        legacy_tools.register(Arc::new(AddTool)).await.unwrap();
        LoopEngine::new(
            Arc::new(FakeLlm::new(
                "fake",
                vec![tool_call_response(), FakeLlm::response("done")],
            )),
            LoopConfig::default(),
        )
        .run(&ctx, &legacy_tools, None, None, "task")
        .await
        .unwrap();
        let legacy_events = tool_events(&ctx, legacy_rx);

        let unified_rx = ctx.bus().subscribe();
        let unified_tools = ToolRegistry::new();
        unified_tools.register(Arc::new(AddTool)).await.unwrap();
        LoopEngine::new(
            Arc::new(FakeLlm::new(
                "fake",
                vec![tool_call_response(), FakeLlm::response("done")],
            )),
            LoopConfig::default(),
        )
        .with_executor(true)
        .with_cache_first(true)
        .run(&ctx, &unified_tools, None, None, "task")
        .await
        .unwrap();
        let unified_events = tool_events(&ctx, unified_rx);

        assert_eq!(legacy_events, unified_events, "tool.result events differ");
        assert_eq!(legacy_events.len(), 1);
        assert!(legacy_events[0].1);
    }

    #[tokio::test]
    async fn double_run_plain_answer_matches() {
        let (legacy, unified) = run_two(
            || vec![FakeLlm::response("hello")],
            Vec::<Arc<dyn crate::plugins::tools::Tool>>::new,
        )
        .await;
        assert_same_run(&legacy, &unified, "plain");
    }

    #[tokio::test]
    async fn double_run_tool_success_matches() {
        let (legacy, unified) = run_two(
            || vec![tool_call_response(), FakeLlm::response("done")],
            || vec![Arc::new(AddTool) as Arc<dyn crate::plugins::tools::Tool>],
        )
        .await;
        assert_same_run(&legacy, &unified, "tool success");
    }

    struct SuspendTool;

    #[async_trait]
    impl crate::plugins::tools::Tool for SuspendTool {
        fn def(&self) -> ToolDef {
            ToolDef {
                name: "propose".into(),
                description: "propose".into(),
                parameters: json!({}),
                reproducible: false,
            }
        }
        fn suspend_on_call(&self) -> bool {
            true
        }
        async fn execute(&self, _args: &serde_json::Value) -> Result<String, HarnessError> {
            Ok(serde_json::json!({
                "confirm_handle": "resolve_proposal",
                "summary": "pending",
                "entity_id": "p1"
            })
            .to_string())
        }
        async fn call(
            &self,
            _ctx: &crate::tools::ToolContext,
            _args: &serde_json::Value,
        ) -> crate::tools::ToolResult {
            crate::tools::ToolResult::Suspend(crate::tools::SuspendRequest::new(
                "resolve_proposal",
                "pending",
                Some("p1".into()),
            ))
        }
    }

    #[tokio::test]
    async fn double_run_suspend_matches() {
        let suspend_script = || {
            vec![crate::providers::ChatResponse {
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "propose".into(),
                    arguments: json!({}),
                }],
                ..Default::default()
            }]
        };
        let (legacy, unified) = run_two(suspend_script, || {
            vec![Arc::new(SuspendTool) as Arc<dyn crate::plugins::tools::Tool>]
        })
        .await;
        assert_same_run(&legacy, &unified, "suspend");
        assert_eq!(legacy.suspend_handle, unified.suspend_handle);
    }

    #[tokio::test]
    async fn executor_path_executes_tool_then_answers() {
        let provider = Arc::new(FakeLlm::new(
            "fake",
            vec![tool_call_response(), FakeLlm::response("the sum is 3")],
        ));
        let ctx = Context::default();
        let tools = ToolRegistry::new();
        tools.register(Arc::new(AddTool)).await.unwrap();
        let result = executor_engine(provider)
            .run(&ctx, &tools, None, None, "add")
            .await
            .unwrap();
        assert_eq!(result.final_text, "the sum is 3");
        assert!(result
            .transcript
            .iter()
            .any(|m| m.role == MessageRole::Tool && m.content == "3"));
    }

    #[tokio::test]
    async fn executor_path_reports_structured_errors() {
        struct FailingTool;
        #[async_trait]
        impl crate::plugins::tools::Tool for FailingTool {
            fn def(&self) -> ToolDef {
                ToolDef {
                    name: "add".into(),
                    description: "fails".into(),
                    parameters: json!({}),
                    reproducible: false,
                }
            }
            async fn execute(&self, _args: &serde_json::Value) -> Result<String, HarnessError> {
                Err(HarnessError::PluginFailed {
                    plugin: "test".into(),
                    phase: "call",
                    message: "boom".into(),
                })
            }
        }
        let provider = Arc::new(FakeLlm::new("fake", vec![tool_call_response()]));
        let ctx = Context::default();
        let tools = ToolRegistry::new();
        tools.register(Arc::new(FailingTool)).await.unwrap();
        let result = executor_engine(provider)
            .run(&ctx, &tools, None, None, "add")
            .await
            .unwrap();
        let tool_msg = result
            .transcript
            .iter()
            .find(|m| m.role == MessageRole::Tool)
            .expect("tool message");
        assert!(tool_msg.content.starts_with("[tool error]"));
        assert!(tool_msg.content.contains("\"code\":\"internal\""));
    }

    #[tokio::test]
    async fn cache_first_freezes_the_already_sent_prefix() {
        let provider = Arc::new(FakeLlm::new(
            "fake",
            vec![tool_call_response(), FakeLlm::response("done")],
        ));
        let ctx = Context::default();
        let tools = ToolRegistry::new();
        tools.register(Arc::new(AddTool)).await.unwrap();
        let engine =
            LoopEngine::new(provider.clone(), LoopConfig::default()).with_cache_first(true);
        engine.run(&ctx, &tools, None, None, "add").await.unwrap();

        let reqs = provider.requests.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        let first = &reqs[0].messages;
        let second = &reqs[1].messages;
        assert!(!first.is_empty());
        assert!(second.len() > first.len());
        for (a, b) in first.iter().zip(second.iter()) {
            assert_eq!(a.role, b.role);
            assert_eq!(a.content, b.content);
        }
    }

    #[tokio::test]
    async fn executor_path_enforces_the_role_allowlist() {
        let provider = Arc::new(FakeLlm::new("fake", vec![tool_call_response()]));
        let ctx = Context::default();
        let tools = ToolRegistry::new();
        tools.register(Arc::new(AddTool)).await.unwrap();
        let engine = executor_engine(provider).with_tool_allowlist(vec!["other".into()]);
        let result = engine.run(&ctx, &tools, None, None, "add").await.unwrap();
        let tool_msg = result
            .transcript
            .iter()
            .find(|m| m.role == MessageRole::Tool)
            .expect("tool message");
        assert!(tool_msg.content.contains("[denied]"));
        assert!(!tool_msg.content.contains("3"));
    }

    struct NamedEcho(String);

    #[async_trait]
    impl crate::plugins::tools::Tool for NamedEcho {
        fn def(&self) -> ToolDef {
            ToolDef {
                name: self.0.clone(),
                description: format!("echoes {}", self.0),
                parameters: json!({"type": "object"}),
                reproducible: true,
            }
        }
        async fn execute(&self, args: &serde_json::Value) -> Result<String, HarnessError> {
            Ok(args.to_string())
        }
    }

    fn call_response(
        id: &str,
        name: &str,
        arguments: serde_json::Value,
    ) -> crate::providers::ChatResponse {
        crate::providers::ChatResponse {
            content: String::new(),
            tool_calls: vec![ToolCall {
                id: id.into(),
                name: name.into(),
                arguments,
            }],
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn tool_search_activates_a_deferred_tool() {
        let provider = Arc::new(FakeLlm::new(
            "fake",
            vec![
                call_response("s1", TOOL_SEARCH, json!({ "query": "special" })),
                call_response("c2", "special_tool", json!({})),
                FakeLlm::response("done"),
            ],
        ));
        let ctx = Context::default();
        let tools = ToolRegistry::new();
        for index in 0..31 {
            tools
                .register(Arc::new(NamedEcho(format!("filler_{index}"))))
                .await
                .unwrap();
        }
        tools
            .register(Arc::new(NamedEcho("special_tool".into())))
            .await
            .unwrap();
        let engine = LoopEngine::new(
            provider,
            LoopConfig {
                session_id: Some("s1".into()),
                cache_scope: Some("s1:g0".into()),
                ..Default::default()
            },
        )
        .with_tool_search(true)
        .with_tool_search_threshold(5);
        let result = engine.run(&ctx, &tools, None, None, "go").await.unwrap();
        assert_eq!(result.final_text, "done");
        let discovery = result
            .transcript
            .iter()
            .find(|m| m.role == MessageRole::Tool && m.content.contains("[tool_search]"))
            .expect("discovery message");
        assert!(discovery.content.contains("special_tool"));
        assert!(result
            .transcript
            .iter()
            .any(|m| m.role == MessageRole::Tool && m.content == "{}"));
    }
}
