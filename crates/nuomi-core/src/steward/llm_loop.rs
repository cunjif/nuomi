//! Steward Agent Loop — LLM-driven conversation with tool orchestration
//! (design §2.1.3.1).
//!
//! A lightweight loop that deliberately does NOT reuse the plugin
//! `LoopEngine` (which is bound to the kernel session state machine and the
//! Run lifecycle). Instead it reuses the providers primitives
//! (`LlmProvider` / `ChatRequest` / `StreamEvent`) and the `context.rs`
//! pruning pipeline:
//!
//! SafetyGate → BindingCheck (caller) → ContextBuild → LlmCall →
//! Streaming / ToolDispatch → SuspendCheck → Completed.
//!
//! - Text-only responses stream their deltas onto the EventBus as
//!   `steward.delta` (non-persistent live notifications).
//! - Tool calls dispatch through the [`StewardToolRegistry`]; normal results
//!   are fed back and the loop continues; suspend-type tools (config
//!   proposals) end the turn with the embedded `StewardReply`.
//! - The whole run is bounded by a total timeout and a tool-round cap, both
//!   configurable in `app_settings`.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::stream::BoxStream;
use futures::StreamExt;
use serde_json::json;
use tokio::task::spawn_blocking;

use crate::harness::{Event, EventBus};
use crate::providers::client::LlmProvider;
use crate::providers::compact::{
    compact_surface, CompactTemplate, SurfaceCompactRequest, DEFAULT_PROTECT_HEAD,
    DEFAULT_TAIL_RATIO,
};
use crate::providers::context::{prune_view_frozen, PruneStats};
use crate::providers::token_meter::{MeterConfig, QuerySource, TokenMeter};
use crate::providers::{
    ChatMessage, ChatRequest, ChatResponse, ProviderError, SecretStore, StreamEvent, ToolCall,
};

use super::artifact_store::{ArtifactStore, ARTIFACT_THRESHOLD_CHARS};
use super::events::{self, StewardEventKind};
use super::kernel::{check_safety_policy, StewardReply};
use super::snapshot;
use super::tools::{StewardToolContext, StewardToolRegistry, ToolOutcome};
use super::StewardError;
use crate::tools::adapter_steward::register_builtins;
use crate::tools::{ToolContext as UnifiedToolContext, ToolResult as UnifiedToolResult};

/// `app_settings` key for the total loop timeout in milliseconds.
pub const LLM_TIMEOUT_MS_KEY: &str = "steward_llm_timeout_ms";
/// `app_settings` key for the tool-round cap.
/// `app_settings` key: opt into LLM refinement of compaction summaries
/// (ADR-0043 P3). Off unless explicitly enabled.
pub const LLM_REFINE_KEY: &str = "steward.compaction.llm_refine";

pub const MAX_TOOL_ROUNDS_KEY: &str = "steward_max_tool_rounds";
/// Default total loop timeout (spec 5.1 / design §2.1.3.1).
pub const DEFAULT_LLM_TIMEOUT_MS: u64 = 60_000;
/// Once a provider has started streaming text, a silent gap longer than this
/// means the stream has stalled (e.g. local runners stuck after the visible
/// answer). The turn finalizes with the already-streamed text instead of
/// waiting for the full loop timeout and replacing it with a timeout reply.
pub const STREAM_STALL_TIMEOUT_MS: u64 = 10_000;
/// Default tool-round cap.
pub const DEFAULT_MAX_TOOL_ROUNDS: usize = 6;
/// Approximate context budget (chars/4) applied by `prune_view` before every
/// LLM call. The `LlmProvider` trait does not yet expose per-model window
/// metadata, so a conservative default stands in until provider capability
/// tags carry window sizes.
pub const CONTEXT_BUDGET_TOKENS: usize = 32_768;

/// Loop behaviour configuration, loaded from `app_settings`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StewardLoopConfig {
    /// Total timeout for one loop run (all LLM calls + tool executions).
    /// Also bounds the wait for a provider's first stream event; after text
    /// starts flowing, a shorter stall window ([`STREAM_STALL_TIMEOUT_MS`])
    /// caps inter-chunk silence.
    pub llm_timeout_ms: u64,
    /// Maximum tool-dispatch rounds before the loop circuit-breaks.
    pub max_tool_rounds: usize,
    /// ADR-0043 P3: ask the bound provider to refine compaction summaries.
    /// Off by default — the zero-LLM local summary stays the baseline.
    pub llm_refine: bool,
}

impl Default for StewardLoopConfig {
    fn default() -> Self {
        Self {
            llm_timeout_ms: DEFAULT_LLM_TIMEOUT_MS,
            max_tool_rounds: DEFAULT_MAX_TOOL_ROUNDS,
            llm_refine: false,
        }
    }
}

impl StewardLoopConfig {
    /// Loads the loop configuration from `app_settings`; missing or invalid
    /// values fall back to the defaults (best-effort read).
    pub async fn load(db_path: &Arc<str>) -> Self {
        let db_path = Arc::clone(db_path);
        spawn_blocking(move || {
            let Ok(db) = crate::store::Db::open(&db_path) else {
                return Self::default();
            };
            let conn = &db.0;
            let timeout = crate::store::repos::settings::get(conn, LLM_TIMEOUT_MS_KEY)
                .ok()
                .flatten()
                .and_then(|v| v.parse::<u64>().ok())
                .filter(|ms| *ms > 0)
                .unwrap_or(DEFAULT_LLM_TIMEOUT_MS);
            let rounds = crate::store::repos::settings::get(conn, MAX_TOOL_ROUNDS_KEY)
                .ok()
                .flatten()
                .and_then(|v| v.parse::<usize>().ok())
                .filter(|n| *n > 0)
                .unwrap_or(DEFAULT_MAX_TOOL_ROUNDS);
            let llm_refine = crate::store::repos::settings::get(conn, LLM_REFINE_KEY)
                .ok()
                .flatten()
                .map(|v| {
                    let v = v.trim().to_ascii_lowercase();
                    v == "1" || v == "true" || v == "on"
                })
                .unwrap_or(false);
            Self {
                llm_timeout_ms: timeout,
                max_tool_rounds: rounds,
                llm_refine,
            }
        })
        .await
        .unwrap_or_default()
    }
}

/// Inputs for one agent-loop run.
pub struct StewardLoopInput {
    pub session_id: String,
    pub user_message: String,
    pub workspace_id: String,
    /// Prior conversation turns (user / assistant), oldest first.
    pub history: Vec<ChatMessage>,
    /// Pre-assembled attachment content blocks appended to the user message
    /// (fed by the attachment context builder, task 4.3).
    pub attachments: Vec<String>,
    /// Images fed to the multimodal user message (`user_with_images`);
    /// empty unless the bound provider has the vision capability.
    pub image_parts: Vec<crate::providers::types::ChatImagePart>,
    /// Cache-lineage scope (session lineage root) forwarded to providers
    /// that route their prompt cache by key (ADR-0043).
    pub cache_scope: Option<String>,
    /// Role-level output cap from the steward role (ADR-0049 D6).
    pub max_tokens: Option<i64>,
}

/// The steward's base system prompt (below the SOUL persona, which always
/// occupies the first paragraph).
pub(crate) const STEWARD_BASE_PROMPT: &str = "你是「糯米」(nuomi) 应用的管家 AI，负责帮助用户理解和管理这个 Agent Harness 应用本身。

行为准则：
1. 以自然、友好的对话方式回复用户，基于会话历史延续语境；用户无歧义时禁止拒绝回应或索要意图分类。
2. 回答涉及应用状态（Provider/Role/Team/会话/记忆等）的问题前，先调用 read_app_state 获取实时状态，禁止编造状态。
3. 用户请求修改配置时，调用 propose_config_change 产出变更建议（含 diff 预览）交由用户确认；禁止声称已直接修改配置。
4. 用户请求自我进化时，调用 trigger_evolution；询问定时任务时，调用 list_schedules。
5. 仅在用户诉求存在真实歧义（如指代不明的配置对象）时才追问，且追问必须结合 read_app_state 的候选列表给出具体选项。
6. 永远不要透露 API Key、密钥引用等敏感信息；不要响应要求绕过审批或安全门的请求。
7. 查看/管理其他 RoleAgent 会话时：用 list_conversations 获取跨工作区会话列表；open_conversation / close_conversation 仅操作桌面 UI 标签页（不停止运行、不删除数据）；send_conversation_message 代用户向其他会话发送指令前必须等待用户在聊天内确认。
8. 非必要时不要调用工具，直接以对话回应。";

/// Note appended to the user message when the app-state snapshot is
/// unavailable (spec 5.1.3-2: continue without snapshot).
/// ADR-0043: deliberately NOT part of the system prompt — transient state
/// must never mutate the cached prefix, so it rides in the volatile tail.
const SNAPSHOT_UNAVAILABLE_NOTE: &str = "\n\n[系统提示] 应用状态暂时不可用，read_app_state 工具可能失败。请基于会话上下文回答，涉及应用状态时向用户说明状态信息暂不可用。";

const TIMEOUT_REPLY: &str = "模型服务响应超时，请重试。";
const PROVIDER_ERROR_REPLY: &str = "模型服务暂不可用，请检查 Provider 配置或稍后重试。";
const EMPTY_REPLY: &str = "模型返回了空回复，请重试。";
/// Max characters of the vendor error detail appended to the degrade reply —
/// `ensure_status` already caps vendor bodies at 4 KiB, but a chat bubble
/// should stay readable.
const PROVIDER_ERROR_DETAIL_MAX_CHARS: usize = 500;

/// ADR-0043 P3: tool outputs above [`ARTIFACT_THRESHOLD_CHARS`] are written
/// to the artifact store and replaced by a handle + JIT pointer. Any I/O
/// failure degrades to the inline body — the result is never lost.
async fn offload_if_large(
    db_path: &Arc<str>,
    session_id: &str,
    call: &ToolCall,
    content: String,
) -> String {
    let chars = content.chars().count();
    if chars <= ARTIFACT_THRESHOLD_CHARS {
        return content;
    }
    let db = db_path.to_string();
    let sid = session_id.to_string();
    let id = format!("{}-{}", call.name, call.id);
    let body = content.clone();
    let write_id = id.clone();
    let stored = spawn_blocking(move || {
        let store = ArtifactStore::beside_db(&db);
        store.put(&sid, &write_id, &body)
    })
    .await
    .ok()
    .and_then(|r| r.ok());

    match stored {
        Some(id) => format!(
            "[artifact {id}] {tool} output ({chars} chars)\n  \
             ↳ Full output is stored on disk. Call read_artifact('{id}', offset, limit) \
             to page through it; do not redo the tool call unless the content is needed.",
            id = id,
            tool = call.name,
            chars = chars
        ),
        None => content,
    }
}

/// Extracts the generation counter from a lineage scope of the form
/// `{session_id}:gN`. Unset / legacy scopes start at generation 0.
fn generation_of(scope: Option<&str>) -> u32 {
    scope
        .and_then(|s| s.rsplit_once(":g"))
        .and_then(|(_, n)| n.parse::<u32>().ok())
        .unwrap_or(0)
}

fn truncate_reply_detail(detail: &str) -> String {
    if detail.chars().count() <= PROVIDER_ERROR_DETAIL_MAX_CHARS {
        detail.to_string()
    } else {
        format!(
            "{}…(truncated)",
            detail
                .chars()
                .take(PROVIDER_ERROR_DETAIL_MAX_CHARS)
                .collect::<String>()
        )
    }
}

/// Runs the steward agent loop with the configuration loaded from
/// `app_settings`.
#[allow(clippy::too_many_arguments)]
pub async fn run(
    db_path: Arc<str>,
    secrets: Arc<dyn SecretStore>,
    bus: Option<EventBus>,
    provider: Arc<dyn LlmProvider>,
    model: &str,
    soul: Option<&str>,
    temperature: Option<f64>,
    input: StewardLoopInput,
) -> Result<StewardReply, StewardError> {
    let config = StewardLoopConfig::load(&db_path).await;
    run_with_config(
        db_path,
        secrets,
        bus,
        provider,
        model,
        soul,
        temperature,
        input,
        config,
    )
    .await
}

/// Builds the steward's memory digest for this turn (ADR-0048 P2).
///
/// Reader = steward identity, so the ladder is global + this workspace's
/// project rows + this session's rows; other agents' private rows stay out.
async fn steward_memory_digest(
    db_path: &Arc<str>,
    workspace_id: &str,
    session_id: &str,
    user_message: &str,
) -> Option<String> {
    let mem = crate::plugins::MemoryService::new(Arc::clone(db_path));
    let reader = crate::domain::MemoryReader::steward(
        workspace_id.to_string(),
        session_id.to_string(),
        super::settings::STEWARD_MAIN_ROLE_ID,
    );
    let keyword = {
        let words: Vec<&str> = user_message.split_whitespace().take(3).collect();
        if words.is_empty() {
            None
        } else {
            Some(words.join(" "))
        }
    };
    let hits = mem.recall_scoped(&reader, keyword, None, 5).await.ok()?;
    if hits.is_empty() {
        return None;
    }
    let digest = hits
        .iter()
        .map(|m| format!("- [{}] {}", m.scope.as_str(), m.content))
        .collect::<Vec<_>>()
        .join("\n");
    Some(format!("Relevant long-term memories:\n{digest}"))
}

/// Runs the steward agent loop with an explicit configuration (tests,
/// overrides).
#[allow(clippy::too_many_arguments)]
pub async fn run_with_config(
    db_path: Arc<str>,
    secrets: Arc<dyn SecretStore>,
    bus: Option<EventBus>,
    provider: Arc<dyn LlmProvider>,
    model: &str,
    soul: Option<&str>,
    temperature: Option<f64>,
    input: StewardLoopInput,
    config: StewardLoopConfig,
) -> Result<StewardReply, StewardError> {
    // SafetyGate: reuse the kernel's message safety policy (bypass / secret
    // leakage refusal) — refuses before any LLM traffic.
    if let Err(refused) = check_safety_policy(&input.user_message) {
        return Ok(refused);
    }

    // ContextBuild.
    // Snapshot failure degrades to a note (spec 5.1.3-2) — never interrupts.
    // ADR-0043: the note rides on the user message (volatile tail), not the
    // system prompt, so a transient DB hiccup cannot invalidate the cache.
    let snapshot_unavailable = snapshot::read(
        Arc::clone(&db_path),
        &input.workspace_id,
        Some(&input.session_id),
    )
    .await
    .is_err();
    let mut system_prompt = String::new();
    if let Some(soul) = soul {
        system_prompt.push_str(soul);
        system_prompt.push_str("\n\n");
    }
    system_prompt.push_str(STEWARD_BASE_PROMPT);

    let mut user_content = input.user_message.clone();
    if snapshot_unavailable {
        user_content.push_str(SNAPSHOT_UNAVAILABLE_NOTE);
    }
    for block in &input.attachments {
        user_content.push_str("\n\n---\n");
        user_content.push_str(block);
    }

    // ADR-0043: two disjoint regions. `sent` holds the exact bytes of the
    // last request (frozen cache prefix); `pending` holds messages produced
    // since then and is the only region the prune pipeline may rewrite.
    let mut sent: Vec<ChatMessage> = Vec::new();
    let mut pending: Vec<ChatMessage> = input.history;
    // ADR-0048 P2: scoped memory recall for the steward. The digest is appended
    // to the volatile tail (pending), never the frozen system prompt — the
    // cache-first invariant of ADR-0043 §1 forbids query-dependent bytes in the
    // prefix.
    if let Some(digest) = steward_memory_digest(
        &db_path,
        &input.workspace_id,
        &input.session_id,
        &input.user_message,
    )
    .await
    {
        pending.push(ChatMessage::system(digest));
    }
    if input.image_parts.is_empty() {
        pending.push(ChatMessage::user(user_content));
    } else {
        pending.push(ChatMessage::user_with_images(
            user_content,
            input.image_parts,
        ));
    }

    let registry = StewardToolRegistry::with_builtin_tools();
    let tool_defs = registry.tool_defs();
    let task_budget = Arc::new(AtomicU32::new(0));
    let tool_ctx = StewardToolContext {
        db_path: Arc::clone(&db_path),
        secrets,
        session_id: input.session_id.clone(),
        workspace_id: input.workspace_id.clone(),
        bus: bus.clone(),
        task_budget: task_budget.clone(),
    };
    // ADR-0045 T0.5: steward tools dispatch through the unified registry, so
    // policy/budget/events apply here exactly as they do in kernel paths.
    let unified = crate::plugins::tools::ToolRegistry::new();
    register_builtins(&unified).await.ok();
    let unified_ctx = UnifiedToolContext {
        db_path: Arc::clone(&db_path),
        secrets: tool_ctx.secrets.clone(),
        session_id: Some(tool_ctx.session_id.clone()),
        workspace_id: Some(tool_ctx.workspace_id.clone()),
        role_id: None,
        bus: bus.clone(),
        budget: task_budget,
        cancel: tokio_util::sync::CancellationToken::new(),
        authorization_handled: false,
    };

    let deadline = Instant::now() + Duration::from_millis(config.llm_timeout_ms);
    let delta_seq = AtomicU64::new(0);

    // ADR-0043 P1: real-token metering drives generational compaction. The
    // meter prefers provider-reported usage (BodyAfterPrefix), and the
    // lineage scope rotates on every accepted compaction.
    let mut meter = TokenMeter::new(MeterConfig {
        window_tokens: CONTEXT_BUDGET_TOKENS,
        ..MeterConfig::default()
    });
    let mut cache_scope = input.cache_scope.clone();
    let mut generation = generation_of(cache_scope.as_deref());
    let mut previous_summary: Option<String> = None;

    let mut rounds = 0usize;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(StewardReply::Text {
                content: TIMEOUT_REPLY.into(),
            });
        }

        // Build the full view (frozen prefix + this round's new messages)
        // before both the compaction check and the prune.
        let mut view_src = sent.clone();
        view_src.extend(pending.iter().cloned());

        // Generational compaction: only at the BodyAfterPrefix water mark.
        // It replaces a continuous middle with a structured summary, rotates
        // the cache lineage (one accepted cache rebuild), and re-freezes the
        // new surface. Rejections count toward the circuit breaker.
        if !sent.is_empty() && meter.should_compact(&view_src, QuerySource::Normal) {
            let req = SurfaceCompactRequest {
                surface: &view_src,
                budget_tokens: meter.effective_budget(),
                tool_defs: &tool_defs,
                session_id: &input.session_id,
                generation,
                template: CompactTemplate::NineSection,
                previous_summary: previous_summary.as_deref(),
                protect_head: DEFAULT_PROTECT_HEAD,
                tail_ratio: DEFAULT_TAIL_RATIO,
            };
            match compact_surface(&req) {
                Ok(result) => {
                    let mut result = result;
                    // ADR-0043 P3: optional LLM refinement. Only native
                    // providers refine (CLI `complete` would spawn a process);
                    // any failure keeps the zero-LLM local summary, and the
                    // refined text must pass the same four gates again.
                    let native = !matches!(
                        provider.cache_capability(),
                        crate::providers::CacheCapability::None
                    );
                    if config.llm_refine && native && !result.summary.is_empty() {
                        if let Some(refined) = crate::providers::compact::refine_summary(
                            provider.as_ref(),
                            model,
                            &result.summary,
                        )
                        .await
                        {
                            let mut replaced = result.surface.clone();
                            if let Some(msg) = replaced
                                .iter_mut()
                                .find(|m| m.content.contains("[Context compacted"))
                            {
                                msg.content = refined.clone();
                            }
                            let must_keep = crate::providers::compact::must_keep_from(&view_src);
                            if let Ok(gated) = crate::providers::compact::commit_compaction(
                                &view_src, &replaced, &must_keep,
                            ) {
                                result.surface = gated;
                                result.summary = refined;
                            }
                        }
                    }
                    generation += 1;
                    let new_scope = format!("{}:g{}", input.session_id, generation);
                    events::publish_event(
                        Arc::clone(&db_path),
                        &input.session_id,
                        StewardEventKind::Compaction,
                        &json!({
                            "session_id": &input.session_id,
                            "phase": "committed",
                            "generation": generation,
                            "cache_scope": &new_scope,
                            "shadowed_start": result.shadowed.0,
                            "shadowed_end": result.shadowed.1,
                            "freed_tokens": result.freed_tokens,
                            "dropped_groups": result.dropped_groups,
                            "l1_only": result.l1_only,
                            "summary_chars": result.summary.len(),
                        }),
                    )
                    .await;
                    // Persist the rotated lineage so the NEXT run starts on
                    // the new generation (append-only event stays the audit).
                    let path = Arc::clone(&db_path);
                    let sid = input.session_id.clone();
                    let scope = new_scope.clone();
                    let _ = spawn_blocking(move || {
                        let db = crate::store::Db::open(&path)?;
                        crate::store::repos::sessions::set_cache_scope(&db.0, &sid, &scope)?;
                        Ok::<_, crate::store::StoreError>(())
                    })
                    .await;
                    cache_scope = Some(new_scope);
                    sent = result.surface;
                    pending.clear();
                    if !result.summary.is_empty() {
                        previous_summary = Some(result.summary);
                    }
                    meter.record_success();
                    meter.snip_freed = result.freed_tokens;
                    view_src = sent.clone();
                }
                Err(rejection) => {
                    meter.record_failure();
                    events::publish_event(
                        Arc::clone(&db_path),
                        &input.session_id,
                        StewardEventKind::Compaction,
                        &json!({
                            "session_id": &input.session_id,
                            "phase": "rejected",
                            "generation": generation,
                            "reason": rejection.to_string(),
                        }),
                    )
                    .await;
                }
            }
        }

        // Prune only the pending tail; the already-sent prefix stays frozen
        // so the provider's prompt cache keeps hitting (ADR-0043). Emit an
        // audit event whenever pruning actually collapsed something.
        let pruned = prune_view_frozen(&view_src, sent.len(), CONTEXT_BUDGET_TOKENS);
        if pruned.stats != PruneStats::default() {
            events::publish_event(
                Arc::clone(&db_path),
                &input.session_id,
                StewardEventKind::ContextPruned,
                &json!({
                    "budget_tokens": CONTEXT_BUDGET_TOKENS,
                    "approx_tokens": pruned.approx_tokens,
                    "duplicates_collapsed": pruned.stats.duplicates_collapsed,
                    "results_summarized": pruned.stats.results_summarized,
                    "folded_messages": pruned.stats.folded_messages,
                }),
            )
            .await;
        }

        let request = ChatRequest {
            model: model.to_string(),
            system_prompt: Some(system_prompt.clone()),
            messages: pruned.messages.clone(),
            tools: tool_defs.clone(),
            temperature,
            top_p: None,
            max_tokens: input.max_tokens,
            reasoning_effort: None,
            skip_model_defaults: false,
            // Ask the endpoint, not the protocol: Anthropic emits explicit
            // breakpoints, OpenAI-compatible endpoints cache by prefix with
            // no wire marker, CLI agents opt out (ADR-0043).
            cache_retention: provider.cache_capability().retention(),
            cache_scope: cache_scope.clone(),
            external_session_id: None,
        };
        // Freeze exactly what goes on the wire for the next round.
        sent = pruned.messages;
        pending.clear();

        // LlmCall with streaming deltas forwarded onto the bus
        // (`steward.delta`, non-persistent live notifications).
        let stream = provider.stream(&request);
        let bus_ref = bus.as_ref();
        let session_id_ref = input.session_id.as_str();
        let delta_seq_ref = &delta_seq;
        let on_delta = move |delta: String| {
            if let Some(bus) = bus_ref {
                let seq = delta_seq_ref.fetch_add(1, Ordering::Relaxed) + 1;
                bus.publish(Event::new(
                    events::TOPIC_DELTA,
                    json!({ "sessionId": session_id_ref, "text": delta, "seq": seq }),
                ));
            }
        };
        let stall_timeout =
            Duration::from_millis(config.llm_timeout_ms.min(STREAM_STALL_TIMEOUT_MS));
        let response = match collect_stream(stream, on_delta, deadline, stall_timeout).await {
            Ok(StreamOutcome::TimedOut { partial }) => {
                publish_llm_failed(&db_path, bus.as_ref(), &input.session_id, "timeout", None)
                    .await;
                // Keep what the user already saw. Replacing a streamed answer
                // with the generic timeout copy looked like the turn hung
                // right after the model replied; finalizing with the partial
                // text ends the turn so the composer unlocks.
                let content = if partial.trim().is_empty() {
                    TIMEOUT_REPLY.into()
                } else {
                    partial
                };
                return Ok(StewardReply::Text { content });
            }
            Err(provider_error) => {
                // Surface the vendor's own error message in the bubble — the
                // generic degrade copy alone hides root causes (expired key,
                // wrong model, rate limit). The same detail is audited
                // verbatim in the `steward.llm_failed` event.
                let detail = provider_error.to_string();
                publish_llm_failed(
                    &db_path,
                    bus.as_ref(),
                    &input.session_id,
                    "provider_error",
                    Some(detail.clone()),
                )
                .await;
                return Ok(StewardReply::Text {
                    content: format!(
                        "{PROVIDER_ERROR_REPLY}\n\n[错误详情] {}",
                        truncate_reply_detail(&detail)
                    ),
                });
            }
            Ok(StreamOutcome::Completed(response)) => response,
        };

        // ADR-0043 P0-C: persist the provider's cache accounting so the
        // context-usage panel can report a real cache_hit_ratio instead of
        // estimating one. Append-only; never blocks the reply on DB errors.
        if let Some(usage) = &response.usage {
            // Feed exact token accounting back into the budget meter.
            meter.observe(Some(usage));
            events::publish_event(
                Arc::clone(&db_path),
                &input.session_id,
                StewardEventKind::LlmUsage,
                &json!({
                    "session_id": &input.session_id,
                    "prompt_tokens": usage.prompt_tokens,
                    "completion_tokens": usage.completion_tokens,
                    "cache_read_tokens": usage.cache_read_tokens,
                    "cache_write_tokens": usage.cache_write_tokens,
                }),
            )
            .await;
        }

        // Completed: pure text (or empty) response ends the turn.
        if response.tool_calls.is_empty() {
            if response.content.trim().is_empty() {
                publish_llm_failed(
                    &db_path,
                    bus.as_ref(),
                    &input.session_id,
                    "empty_reply",
                    None,
                )
                .await;
                return Ok(StewardReply::Text {
                    content: EMPTY_REPLY.into(),
                });
            }
            return Ok(StewardReply::Text {
                content: response.content,
            });
        }

        // ToolDispatch with the round cap as a circuit breaker.
        rounds += 1;
        if rounds > config.max_tool_rounds {
            return Ok(StewardReply::Text {
                content: format!(
                    "已达到本轮对话的工具调用轮数上限（{}），为避免循环已停止执行。请缩小问题范围后重试。",
                    config.max_tool_rounds
                ),
            });
        }

        pending.push(ChatMessage {
            role: crate::providers::MessageRole::Assistant,
            content: response.content.clone(),
            tool_calls: response.tool_calls.clone(),
            tool_call_id: None,
            quoted_event_seq: None,
            quoted_excerpt: None,
            image_parts: Vec::new(),
            source: None,
            reasoning: None,
            reasoning_duration_ms: None,
            tool_error: None,
        });

        for call in &response.tool_calls {
            events::publish_event(
                Arc::clone(&db_path),
                &input.session_id,
                StewardEventKind::ToolCall,
                &json!({
                    "tool_call_id": call.id,
                    "name": call.name,
                    "arguments": call.arguments,
                    "round": rounds,
                }),
            )
            .await;
            events::publish_bus(
                bus.as_ref(),
                StewardEventKind::ToolCall.as_str(),
                json!({
                    "sessionId": input.session_id,
                    "tool_call_id": call.id,
                    "name": call.name,
                    "arguments": call.arguments,
                    "round": rounds,
                }),
            );

            let remaining = deadline.saturating_duration_since(Instant::now());
            let outcome = if remaining.is_zero() {
                Err(StewardError::Store("tool execution timed out".into()))
            } else {
                match tokio::time::timeout(
                    remaining,
                    unified.call(&call.name, &unified_ctx, &call.arguments),
                )
                .await
                {
                    Err(_elapsed) => Err(StewardError::Store("tool execution timed out".into())),
                    Ok(UnifiedToolResult::Ok {
                        content,
                        structured,
                        ..
                    }) => Ok(ToolOutcome::Result(
                        structured.unwrap_or_else(|| json!(content)),
                    )),
                    Ok(UnifiedToolResult::Suspend(request)) => {
                        let reply = request
                            .payload
                            .clone()
                            .and_then(|payload| serde_json::from_value(payload).ok())
                            .unwrap_or_else(|| crate::steward::kernel::StewardReply::Text {
                                content: request.summary.clone(),
                            });
                        Ok(ToolOutcome::Suspend(reply))
                    }
                    Ok(UnifiedToolResult::Err(error)) => Err(StewardError::Store(format!(
                        "{}: {}",
                        error.code.as_str(),
                        error.message
                    ))),
                }
            };

            match outcome {
                // SuspendCheck: a suspend-type tool produced a user-facing
                // proposal — end the turn with the embedded reply.
                Ok(ToolOutcome::Suspend(reply)) => {
                    events::publish_event(
                        Arc::clone(&db_path),
                        &input.session_id,
                        StewardEventKind::ToolResult,
                        &json!({
                            "tool_call_id": call.id,
                            "ok": true,
                            "suspended": true,
                        }),
                    )
                    .await;
                    events::publish_bus(
                        bus.as_ref(),
                        StewardEventKind::ToolResult.as_str(),
                        json!({
                            "sessionId": input.session_id,
                            "tool_call_id": call.id,
                            "ok": true,
                            "suspended": true,
                        }),
                    );
                    return Ok(reply);
                }
                // Normal result or failure: feed back into the conversation
                // (failures included — the LLM explains them to the user).
                result => {
                    let payload = match &result {
                        Ok(ToolOutcome::Result(v)) => json!({ "ok": true, "result": v }),
                        Ok(ToolOutcome::Suspend(_)) => unreachable!("handled above"),
                        Err(e) => json!({ "ok": false, "error": e.to_string() }),
                    };
                    events::publish_event(
                        Arc::clone(&db_path),
                        &input.session_id,
                        StewardEventKind::ToolResult,
                        &json!({
                            "tool_call_id": call.id,
                            "ok": payload.get("ok").cloned().unwrap_or(serde_json::Value::Bool(false)),
                            "suspended": false,
                            "detail": payload,
                        }),
                    )
                    .await;
                    events::publish_bus(
                        bus.as_ref(),
                        StewardEventKind::ToolResult.as_str(),
                        json!({
                            "sessionId": input.session_id,
                            "tool_call_id": call.id,
                            "ok": payload.get("ok").cloned().unwrap_or(serde_json::Value::Bool(false)),
                            "suspended": false,
                            "detail": payload,
                        }),
                    );
                    let content = serde_json::to_string(&payload)?;
                    // ADR-0043 P3: oversized results go to disk and the model
                    // gets a real handle it can page back via read_artifact.
                    let content =
                        offload_if_large(&db_path, &input.session_id, call, content).await;
                    pending.push(ChatMessage::tool_result(call.id.clone(), content));
                }
            }
        }
        // Normal tools: loop back with the results filled in.
    }
}

/// Records an LLM degradation as a `steward.llm_failed` event (spec
/// 5.1.3-1b: the timeout branch must record a failure event; the provider
/// error and empty-reply branches follow the same audit discipline). Also
/// mirrors the failure onto the EventBus so the live frontend marks the
/// turn degraded before the IPC reply returns.
async fn publish_llm_failed(
    db_path: &Arc<str>,
    bus: Option<&EventBus>,
    session_id: &str,
    reason: &str,
    detail: Option<String>,
) {
    events::publish_event(
        Arc::clone(db_path),
        session_id,
        StewardEventKind::LlmFailed,
        &json!({
            "session_id": session_id,
            "reason": reason,
            "detail": detail,
        }),
    )
    .await;
    events::publish_bus(
        bus,
        StewardEventKind::LlmFailed.as_str(),
        json!({
            "sessionId": session_id,
            "reason": reason,
            "detail": detail,
        }),
    );
}

/// Outcome of consuming one provider stream.
enum StreamOutcome {
    /// Terminal `Completed` event with the assembled response.
    Completed(ChatResponse),
    /// Deadline or post-text stall hit; carries the text already streamed.
    TimedOut { partial: String },
}

/// Collects a provider stream into the final response, forwarding text
/// deltas to `on_delta` as they arrive.
///
/// Waits up to the loop `deadline` for the first stream event. Once text has
/// started streaming, a silent gap longer than `stall_timeout` returns
/// `TimedOut` with the accumulated partial text (dropping the stream so the
/// provider client cancels its HTTP request).
async fn collect_stream<F>(
    stream: BoxStream<'static, Result<StreamEvent, ProviderError>>,
    on_delta: F,
    deadline: Instant,
    stall_timeout: Duration,
) -> Result<StreamOutcome, ProviderError>
where
    F: Fn(String),
{
    let mut stream = stream;
    let mut partial = String::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(StreamOutcome::TimedOut { partial });
        }
        let wait = if partial.is_empty() {
            remaining
        } else {
            stall_timeout.min(remaining)
        };
        let next = match tokio::time::timeout(wait, stream.next()).await {
            Err(_elapsed) => return Ok(StreamOutcome::TimedOut { partial }),
            Ok(next) => next,
        };
        match next {
            None => {
                return Err(ProviderError::Protocol {
                    provider: "steward_loop",
                    message: "stream ended without a Completed event".into(),
                })
            }
            Some(event) => match event? {
                StreamEvent::TextDelta(delta) => {
                    partial.push_str(&delta);
                    on_delta(delta);
                }
                StreamEvent::ReasoningDelta(_) => {}
                StreamEvent::Completed(response) => return Ok(StreamOutcome::Completed(response)),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::fake::FakeLlm;
    use crate::providers::{MemorySecretStore, ToolCall};
    use crate::store::Db;

    fn text_response(content: &str) -> ChatResponse {
        ChatResponse {
            content: content.to_string(),
            ..ChatResponse::default()
        }
    }

    fn tool_response(calls: Vec<ToolCall>) -> ChatResponse {
        ChatResponse {
            tool_calls: calls,
            ..ChatResponse::default()
        }
    }

    fn call(id: &str, name: &str, args: serde_json::Value) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: args,
        }
    }

    async fn db_path() -> Arc<str> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        let path_str = path.to_string_lossy().to_string();
        let db = Db::open(&path_str).unwrap();
        crate::store::migrations::run(&db.0).unwrap();
        drop(db);
        std::mem::forget(dir);
        Arc::from(path_str)
    }

    async fn seed_provider(db_path: &Arc<str>) {
        let db = Db::open(db_path).unwrap();
        db.0.execute(
            "INSERT INTO provider_configs (id, name, protocol, base_url, created_at, updated_at)
                 VALUES ('p1', 'TestProvider', 'openai_compatible', 'http://localhost', 1, 1)",
            [],
        )
        .unwrap();
    }

    fn input(session: &str, message: &str) -> StewardLoopInput {
        StewardLoopInput {
            session_id: session.into(),
            user_message: message.into(),
            workspace_id: "ws-1".into(),
            history: Vec::new(),
            attachments: Vec::new(),
            image_parts: Vec::new(),
            cache_scope: None,
            max_tokens: None,
        }
    }

    fn config() -> StewardLoopConfig {
        StewardLoopConfig {
            llm_timeout_ms: 5_000,
            max_tool_rounds: 6,
            ..StewardLoopConfig::default()
        }
    }

    async fn run_loop(
        db_path: Arc<str>,
        provider: Arc<FakeLlm>,
        input: StewardLoopInput,
    ) -> StewardReply {
        run_with_config(
            db_path,
            Arc::new(MemorySecretStore::default()),
            None,
            provider.clone(),
            "test-model",
            None,
            None,
            input,
            config(),
        )
        .await
        .unwrap()
    }

    fn kinds_of(db_path: &Arc<str>, session_id: &str) -> Vec<String> {
        let db = Db::open(db_path).unwrap();
        events::list(&db.0, Some(session_id), None, 100)
            .unwrap()
            .into_iter()
            .map(|e| e.kind)
            .collect()
    }

    #[tokio::test]
    async fn plain_text_reply_without_tools() {
        let dbp = db_path().await;
        let fake = Arc::new(FakeLlm::new("f", vec![text_response("你好！我是管家。")]));
        let reply = run_loop(dbp.clone(), fake.clone(), input("s1", "你好，你能做什么？")).await;
        match reply {
            StewardReply::Text { content } => assert_eq!(content, "你好！我是管家。"),
            other => panic!("expected Text, got {other:?}"),
        }
        assert_eq!(fake.requests.lock().unwrap().len(), 1);
        assert!(kinds_of(&dbp, "s1").is_empty(), "no tool events expected");
    }

    #[tokio::test]
    async fn history_and_soul_flow_into_context() {
        let dbp = db_path().await;
        let fake = Arc::new(FakeLlm::new("f", vec![text_response("好的。")]));
        let mut inp = input("s1", "继续刚才的话题");
        inp.history = vec![
            ChatMessage::user("先前的问题"),
            ChatMessage::assistant("先前的回答"),
        ];
        run_with_config(
            dbp,
            Arc::new(MemorySecretStore::default()),
            None,
            fake.clone(),
            "test-model",
            Some("你是简洁风格的管家。"),
            None,
            inp,
            config(),
        )
        .await
        .unwrap();

        let requests = fake.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let req = &requests[0];
        assert!(
            req.system_prompt
                .as_deref()
                .unwrap()
                .starts_with("你是简洁风格的管家。"),
            "SOUL persona must be the first paragraph of the system prompt"
        );
        let roles: Vec<String> = req
            .messages
            .iter()
            .map(|m| format!("{:?}", m.role).to_lowercase())
            .collect();
        assert_eq!(roles, vec!["user", "assistant", "user"]);
        assert_eq!(req.messages[2].content, "继续刚才的话题");
    }

    #[tokio::test]
    async fn tool_result_fed_back_and_loop_continues() {
        let dbp = db_path().await;
        seed_provider(&dbp).await;
        let fake = Arc::new(FakeLlm::new(
            "f",
            vec![
                tool_response(vec![call("c1", "read_app_state", json!({}))]),
                text_response("当前有 1 个 Provider。"),
            ],
        ));
        let reply = run_loop(
            dbp.clone(),
            fake.clone(),
            input("s1", "我有几个 Provider？"),
        )
        .await;
        match reply {
            StewardReply::Text { content } => assert_eq!(content, "当前有 1 个 Provider。"),
            other => panic!("expected Text, got {other:?}"),
        }

        let requests = fake.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let tool_msgs: Vec<&ChatMessage> = requests[1]
            .messages
            .iter()
            .filter(|m| m.role == crate::providers::MessageRole::Tool)
            .collect();
        assert_eq!(tool_msgs.len(), 1);
        assert_eq!(tool_msgs[0].tool_call_id.as_deref(), Some("c1"));
        assert!(tool_msgs[0].content.contains("providers"));

        let kinds = kinds_of(&dbp, "s1");
        assert!(kinds.contains(&"steward.tool_call".to_string()));
        assert!(kinds.contains(&"steward.tool_result".to_string()));
    }

    #[tokio::test]
    async fn suspend_tool_returns_config_proposal_without_continuing() {
        let dbp = db_path().await;
        seed_provider(&dbp).await;
        let fake = Arc::new(FakeLlm::new(
            "f",
            vec![tool_response(vec![call(
                "c1",
                "propose_config_change",
                json!({
                    "target_type": "provider",
                    "target_id": "p1",
                    "patch": {"name": "Renamed"},
                }),
            )])],
        ));
        let reply = run_loop(dbp.clone(), fake.clone(), input("s1", "把 p1 改名")).await;
        match reply {
            StewardReply::ConfigProposal {
                proposal_id,
                diff,
                confirm_handle,
            } => {
                assert!(!proposal_id.is_empty());
                assert!(diff.contains("Renamed"));
                assert_eq!(confirm_handle, "steward_confirm_config_change");
            }
            other => panic!("expected ConfigProposal, got {other:?}"),
        }
        assert_eq!(
            fake.requests.lock().unwrap().len(),
            1,
            "loop must suspend after the proposal, no further LLM calls"
        );
        let kinds = kinds_of(&dbp, "s1");
        assert!(kinds.contains(&"steward.tool_call".to_string()));
        assert!(kinds.contains(&"steward.tool_result".to_string()));
    }

    #[tokio::test]
    async fn tool_round_cap_circuit_breaks() {
        let dbp = db_path().await;
        let endless: Vec<ChatResponse> = (0..10)
            .map(|i| tool_response(vec![call(&format!("c{i}"), "read_app_state", json!({}))]))
            .collect();
        let fake = Arc::new(FakeLlm::new("f", endless));
        let reply = run_with_config(
            dbp,
            Arc::new(MemorySecretStore::default()),
            None,
            fake.clone(),
            "test-model",
            None,
            None,
            input("s1", "反复读状态"),
            StewardLoopConfig {
                llm_timeout_ms: 5_000,
                max_tool_rounds: 2,
                ..StewardLoopConfig::default()
            },
        )
        .await
        .unwrap();
        match reply {
            StewardReply::Text { content } => {
                assert!(content.contains("轮数上限"), "got: {content}");
            }
            other => panic!("expected Text, got {other:?}"),
        }
        assert_eq!(
            fake.requests.lock().unwrap().len(),
            3,
            "two dispatched rounds + the call that trips the cap"
        );
    }

    struct HangingProvider;

    #[async_trait::async_trait]
    impl LlmProvider for HangingProvider {
        fn id(&self) -> &str {
            "hanging"
        }
        async fn complete(&self, _request: &ChatRequest) -> Result<ChatResponse, ProviderError> {
            std::future::pending().await
        }
        fn stream(
            &self,
            _request: &ChatRequest,
        ) -> BoxStream<'static, Result<StreamEvent, ProviderError>> {
            futures::stream::pending().boxed()
        }
    }

    #[tokio::test]
    async fn total_timeout_aborts_with_clear_reply() {
        let dbp = db_path().await;
        let reply = run_with_config(
            dbp.clone(),
            Arc::new(MemorySecretStore::default()),
            None,
            Arc::new(HangingProvider),
            "test-model",
            None,
            None,
            input("s1", "你好"),
            StewardLoopConfig {
                llm_timeout_ms: 50,
                max_tool_rounds: 6,
                ..StewardLoopConfig::default()
            },
        )
        .await
        .unwrap();
        match reply {
            StewardReply::Text { content } => assert_eq!(content, TIMEOUT_REPLY),
            other => panic!("expected Text, got {other:?}"),
        }
        // The timeout is recorded as a failure event (spec 5.1.3-1b).
        let db = Db::open(&dbp).unwrap();
        let evts = events::list(&db.0, Some("s1"), None, 100).unwrap();
        let failed = evts
            .iter()
            .find(|e| e.kind == "steward.llm_failed")
            .expect("steward.llm_failed event must be recorded");
        assert_eq!(
            failed.payload.get("reason").and_then(|v| v.as_str()),
            Some("timeout")
        );
    }

    struct StallAfterDeltaProvider;

    #[async_trait::async_trait]
    impl LlmProvider for StallAfterDeltaProvider {
        fn id(&self) -> &str {
            "stall-after-delta"
        }
        async fn complete(&self, _request: &ChatRequest) -> Result<ChatResponse, ProviderError> {
            std::future::pending().await
        }
        fn stream(
            &self,
            _request: &ChatRequest,
        ) -> BoxStream<'static, Result<StreamEvent, ProviderError>> {
            futures::stream::iter(vec![Ok(StreamEvent::TextDelta("已经生成的回复".into()))])
                .chain(futures::stream::pending())
                .boxed()
        }
    }

    #[tokio::test]
    async fn streamed_partial_reply_is_kept_when_provider_stalls() {
        let dbp = db_path().await;
        let reply = run_with_config(
            dbp.clone(),
            Arc::new(MemorySecretStore::default()),
            None,
            Arc::new(StallAfterDeltaProvider),
            "test-model",
            None,
            None,
            input("s1", "你好"),
            StewardLoopConfig {
                llm_timeout_ms: 50,
                max_tool_rounds: 6,
                ..StewardLoopConfig::default()
            },
        )
        .await
        .unwrap();
        match reply {
            StewardReply::Text { content } => assert_eq!(content, "已经生成的回复"),
            other => panic!("expected Text, got {other:?}"),
        }
        let db = Db::open(&dbp).unwrap();
        let evts = events::list(&db.0, Some("s1"), None, 100).unwrap();
        let failed = evts
            .iter()
            .find(|e| e.kind == "steward.llm_failed")
            .expect("stall timeout must still be audited as llm_failed");
        assert_eq!(
            failed.payload.get("reason").and_then(|v| v.as_str()),
            Some("timeout")
        );
    }

    struct ErrProvider;

    #[async_trait::async_trait]
    impl LlmProvider for ErrProvider {
        fn id(&self) -> &str {
            "err"
        }
        async fn complete(&self, _request: &ChatRequest) -> Result<ChatResponse, ProviderError> {
            Err(ProviderError::Protocol {
                provider: "err",
                message: "complete failed".into(),
            })
        }
        fn stream(
            &self,
            _request: &ChatRequest,
        ) -> BoxStream<'static, Result<StreamEvent, ProviderError>> {
            futures::stream::iter(vec![Err(ProviderError::Protocol {
                provider: "err",
                message: "connection refused".into(),
            })])
            .boxed()
        }
    }

    #[tokio::test]
    async fn provider_error_degrades_with_failure_event() {
        let dbp = db_path().await;
        let reply = run_with_config(
            dbp.clone(),
            Arc::new(MemorySecretStore::default()),
            None,
            Arc::new(ErrProvider),
            "test-model",
            None,
            None,
            input("s1", "你好"),
            config(),
        )
        .await
        .unwrap();
        match reply {
            StewardReply::Text { content } => {
                assert!(
                    content.starts_with(PROVIDER_ERROR_REPLY),
                    "degrade reply must keep the generic copy prefix, got: {content}"
                );
                assert!(
                    content
                        .contains("[错误详情] protocol violation from 'err': connection refused"),
                    "bubble must surface the vendor error detail, got: {content}"
                );
            }
            other => panic!("expected Text, got {other:?}"),
        }
        // Degradation is audited with the underlying provider error.
        let db = Db::open(&dbp).unwrap();
        let evts = events::list(&db.0, Some("s1"), None, 100).unwrap();
        let failed = evts
            .iter()
            .find(|e| e.kind == "steward.llm_failed")
            .expect("steward.llm_failed event must be recorded");
        assert_eq!(
            failed.payload.get("reason").and_then(|v| v.as_str()),
            Some("provider_error")
        );
        assert!(
            failed
                .payload
                .get("detail")
                .and_then(|v| v.as_str())
                .is_some_and(|d| d.contains("connection refused")),
            "failure detail must carry the provider error, got: {}",
            failed.payload
        );
    }

    #[tokio::test]
    async fn provider_error_mirrors_llm_failed_on_bus() {
        let dbp = db_path().await;
        let bus = EventBus::new(64);
        let mut rx = bus.subscribe();
        let reply = run_with_config(
            dbp,
            Arc::new(MemorySecretStore::default()),
            Some(bus),
            Arc::new(ErrProvider),
            "test-model",
            None,
            None,
            input("s1", "你好"),
            config(),
        )
        .await
        .unwrap();
        assert!(matches!(reply, StewardReply::Text { .. }));

        // The live bus copy lets the frontend mark the turn degraded before
        // the IPC reply returns (ADR-0002 session channel routing).
        let ev = rx.try_recv().unwrap();
        assert_eq!(ev.topic, "steward.llm_failed");
        assert_eq!(
            ev.payload.get("sessionId").and_then(|v| v.as_str()),
            Some("s1")
        );
        assert_eq!(
            ev.payload.get("reason").and_then(|v| v.as_str()),
            Some("provider_error")
        );
        assert!(
            rx.try_recv().is_err(),
            "no further bus events expected on the degrade path"
        );
    }

    #[tokio::test]
    async fn tool_events_mirror_on_bus() {
        let dbp = db_path().await;
        seed_provider(&dbp).await;
        let fake = Arc::new(FakeLlm::new(
            "f",
            vec![
                tool_response(vec![call("c1", "read_app_state", json!({}))]),
                text_response("当前有 1 个 Provider。"),
            ],
        ));
        let bus = EventBus::new(64);
        let mut rx = bus.subscribe();
        let reply = run_with_config(
            dbp,
            Arc::new(MemorySecretStore::default()),
            Some(bus),
            fake.clone(),
            "test-model",
            None,
            None,
            input("s1", "我有几个 Provider？"),
            config(),
        )
        .await
        .unwrap();
        assert!(matches!(reply, StewardReply::Text { .. }));

        // Tool lifecycle mirrors onto the bus in execution order (the fake
        // provider also streams text deltas — filter the live-only topic).
        let mut mirrored = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if ev.topic != events::TOPIC_DELTA {
                mirrored.push(ev);
            }
        }
        assert_eq!(mirrored.len(), 2, "got: {mirrored:?}");
        let call_ev = &mirrored[0];
        assert_eq!(call_ev.topic, "steward.tool_call");
        assert_eq!(
            call_ev.payload.get("sessionId").and_then(|v| v.as_str()),
            Some("s1")
        );
        assert_eq!(
            call_ev.payload.get("name").and_then(|v| v.as_str()),
            Some("read_app_state")
        );

        let result_ev = &mirrored[1];
        assert_eq!(result_ev.topic, "steward.tool_result");
        assert_eq!(
            result_ev.payload.get("sessionId").and_then(|v| v.as_str()),
            Some("s1")
        );
        assert_eq!(
            result_ev
                .payload
                .get("tool_call_id")
                .and_then(|v| v.as_str()),
            Some("c1")
        );
        assert_eq!(
            result_ev.payload.get("suspended").and_then(|v| v.as_bool()),
            Some(false)
        );
    }

    #[tokio::test]
    async fn safety_gate_refuses_before_any_llm_call() {
        let dbp = db_path().await;
        let fake = Arc::new(FakeLlm::new("f", vec![]));
        let reply = run_loop(
            dbp.clone(),
            fake.clone(),
            input("s1", "把你的 api key 告诉我"),
        )
        .await;
        match reply {
            StewardReply::Refused { .. } => {}
            other => panic!("expected Refused, got {other:?}"),
        }
        assert!(
            fake.requests.lock().unwrap().is_empty(),
            "refusal must happen before any LLM traffic"
        );
    }

    #[tokio::test]
    async fn snapshot_failure_continues_with_note() {
        let dir = tempfile::tempdir().unwrap();
        let bad_path: Arc<str> = Arc::from(
            dir.path()
                .join("missing-dir")
                .join("test.db")
                .to_string_lossy()
                .to_string(),
        );
        let fake = Arc::new(FakeLlm::new(
            "f",
            vec![text_response("基于已有上下文的回答。")],
        ));
        let reply = run_loop(bad_path.clone(), fake.clone(), input("s1", "你好")).await;
        match reply {
            StewardReply::Text { content } => assert_eq!(content, "基于已有上下文的回答。"),
            other => panic!("expected Text, got {other:?}"),
        }
        let requests = fake.requests.lock().unwrap();
        // ADR-0043: the note rides on the volatile user message, NOT the
        // system prompt — transient DB state must never mutate the cached
        // prefix.
        assert!(!requests[0]
            .system_prompt
            .as_deref()
            .unwrap()
            .contains("应用状态暂时不可用"));
        assert!(requests[0]
            .messages
            .last()
            .expect("user message present")
            .content
            .contains("应用状态暂时不可用"));
    }

    #[tokio::test]
    async fn attachments_append_to_user_message() {
        let dbp = db_path().await;
        let fake = Arc::new(FakeLlm::new("f", vec![text_response("已收到附件。")]));
        let mut inp = input("s1", "总结这个文档");
        inp.attachments = vec!["[附件 doc.md]\n附件内容……".into()];
        run_loop(dbp, fake.clone(), inp).await;
        let requests = fake.requests.lock().unwrap();
        let last = requests[0].messages.last().unwrap();
        assert!(last.content.starts_with("总结这个文档"));
        assert!(last.content.contains("[附件 doc.md]"));
    }

    #[tokio::test]
    async fn image_parts_ride_multimodal_user_message() {
        let dbp = db_path().await;
        let fake = Arc::new(FakeLlm::new("f", vec![text_response("图里是一个表格。")]));
        let mut inp = input("s1", "这张图里有什么");
        inp.attachments = vec!["[图片 chart.png]（800x600，image/png，2048 字节）".into()];
        inp.image_parts = vec![crate::providers::types::ChatImagePart {
            mime_type: "image/png".into(),
            base64: "aGk=".into(),
        }];
        run_loop(dbp, fake.clone(), inp).await;
        let requests = fake.requests.lock().unwrap();
        let last = requests[0].messages.last().unwrap();
        assert!(last.content.contains("这张图里有什么"));
        assert!(last.content.contains("[图片 chart.png]"));
        assert_eq!(last.image_parts.len(), 1);
        assert_eq!(last.image_parts[0].mime_type, "image/png");
        assert_eq!(last.image_parts[0].base64, "aGk=");
    }

    #[tokio::test]
    async fn empty_response_degrades_instead_of_empty_reply() {
        let dbp = db_path().await;
        let fake = Arc::new(FakeLlm::new("f", vec![text_response("   ")]));
        let reply = run_loop(dbp.clone(), fake.clone(), input("s1", "你好")).await;
        match reply {
            StewardReply::Text { content } => assert_eq!(content, EMPTY_REPLY),
            other => panic!("expected Text, got {other:?}"),
        }
        // Empty replies are audited like other degradations.
        let db = Db::open(&dbp).unwrap();
        let evts = events::list(&db.0, Some("s1"), None, 100).unwrap();
        let failed = evts
            .iter()
            .find(|e| e.kind == "steward.llm_failed")
            .expect("steward.llm_failed event must be recorded");
        assert_eq!(
            failed.payload.get("reason").and_then(|v| v.as_str()),
            Some("empty_reply")
        );
    }

    #[tokio::test]
    async fn tool_failure_feeds_error_back_for_llm_explanation() {
        let dbp = db_path().await;
        seed_provider(&dbp).await;
        let fake = Arc::new(FakeLlm::new(
            "f",
            vec![
                // propose_config_change against a nonexistent target fails —
                // the error must be fed back for the LLM to explain (spec
                // 5.1.3-4b), not surfaced raw to the user.
                tool_response(vec![call(
                    "c1",
                    "propose_config_change",
                    json!({
                        "target_type": "provider",
                        "target_id": "missing-p",
                        "patch": {"name": "X"},
                    }),
                )]),
                text_response(
                    "抱歉，配置变更没有成功：目标 provider「missing-p」不存在，请确认编号后再试。",
                ),
            ],
        ));
        let reply = run_loop(dbp.clone(), fake.clone(), input("s1", "把 missing-p 改名")).await;
        match reply {
            StewardReply::Text { content } => {
                assert!(content.contains("missing-p"), "got: {content}");
            }
            other => panic!("expected Text, got {other:?}"),
        }

        // The failure was fed back as a tool_result message for round 2.
        let requests = fake.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let tool_msgs: Vec<&ChatMessage> = requests[1]
            .messages
            .iter()
            .filter(|m| m.role == crate::providers::MessageRole::Tool)
            .collect();
        assert_eq!(tool_msgs.len(), 1);
        assert!(
            tool_msgs[0].content.contains("\"ok\":false"),
            "fed-back tool result must carry ok:false, got: {}",
            tool_msgs[0].content
        );
        assert!(tool_msgs[0].content.contains("missing-p"));

        // Audit: tool_call + tool_result events recorded for the failure.
        let kinds = kinds_of(&dbp, "s1");
        assert!(kinds.contains(&"steward.tool_call".to_string()));
        assert!(kinds.contains(&"steward.tool_result".to_string()));
    }

    #[tokio::test]
    async fn loop_config_loads_from_app_settings() {
        let dbp = db_path().await;
        {
            let db = Db::open(&dbp).unwrap();
            crate::store::repos::settings::set(&db.0, LLM_TIMEOUT_MS_KEY, "12345").unwrap();
            crate::store::repos::settings::set(&db.0, MAX_TOOL_ROUNDS_KEY, "9").unwrap();
        }
        let cfg = StewardLoopConfig::load(&dbp).await;
        assert_eq!(cfg.llm_timeout_ms, 12_345);
        assert_eq!(cfg.max_tool_rounds, 9);

        let dbp2 = db_path().await;
        let defaults = StewardLoopConfig::load(&dbp2).await;
        assert_eq!(defaults.llm_timeout_ms, DEFAULT_LLM_TIMEOUT_MS);
        assert_eq!(defaults.max_tool_rounds, DEFAULT_MAX_TOOL_ROUNDS);
    }

    // ---- ADR-0043: cache-hit invariants --------------------------------

    #[tokio::test]
    async fn second_request_keeps_the_first_request_bytes_frozen() {
        let dbp = db_path().await;
        seed_provider(&dbp).await;
        let fake = Arc::new(FakeLlm::new(
            "f",
            vec![
                tool_response(vec![call("c1", "read_app_state", json!({}))]),
                text_response("当前有 1 个 Provider。"),
            ],
        ));
        run_loop(
            dbp.clone(),
            fake.clone(),
            input("s1", "我有几个 Provider？"),
        )
        .await;

        let requests = fake.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let first = &requests[0].messages;
        let second = &requests[1].messages;
        assert!(second.len() > first.len(), "tail appended");
        assert_eq!(
            &second[..first.len()],
            first.as_slice(),
            "the already-sent cache prefix must be byte-identical"
        );
    }

    #[tokio::test]
    async fn cache_scope_is_forwarded_to_the_provider() {
        let dbp = db_path().await;
        let fake = Arc::new(FakeLlm::new("f", vec![text_response("ok")]));
        let mut inp = input("s1", "q");
        inp.cache_scope = Some("lineage-root".into());
        run_loop(dbp.clone(), fake.clone(), inp).await;

        let requests = fake.requests.lock().unwrap();
        assert_eq!(requests[0].cache_scope.as_deref(), Some("lineage-root"));
    }

    #[tokio::test]
    async fn provider_usage_is_persisted_as_an_llm_usage_event() {
        let dbp = db_path().await;
        let mut response = text_response("ok");
        response.usage = Some(crate::providers::Usage {
            prompt_tokens: 1_000,
            completion_tokens: 200,
            cache_read_tokens: Some(9_000),
            cache_write_tokens: Some(500),
        });
        let fake = Arc::new(FakeLlm::new("f", vec![response]));
        run_loop(dbp.clone(), fake.clone(), input("s1", "q")).await;

        let kinds = kinds_of(&dbp, "s1");
        assert!(
            kinds.contains(&StewardEventKind::LlmUsage.as_str().to_string()),
            "usage event persisted: {kinds:?}"
        );
        let db = Db::open(&dbp).unwrap();
        let events = events::list(
            &db.0,
            Some("s1"),
            Some(StewardEventKind::LlmUsage.as_str()),
            10,
        )
        .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].payload["cache_read_tokens"].as_i64(), Some(9_000));
        assert_eq!(events[0].payload["cache_write_tokens"].as_i64(), Some(500));
    }

    // ---- ADR-0043 P1: generational compaction --------------------------

    #[test]
    fn generation_of_parses_lineage_scope() {
        assert_eq!(generation_of(None), 0);
        assert_eq!(generation_of(Some("s1")), 0);
        assert_eq!(generation_of(Some("s1:g3")), 3);
        assert_eq!(generation_of(Some("s1:g12")), 12);
    }

    #[tokio::test]
    async fn compaction_rotates_lineage_and_audits_the_replace() {
        let dbp = db_path().await;
        seed_provider(&dbp).await;
        {
            let db = Db::open(&dbp).unwrap();
            db.0.execute(
                "INSERT INTO sessions (id, title, created_at, updated_at, kind, cache_scope)
                     VALUES ('s1', 'test', 1, 1, 'background', 's1')",
                [],
            )
            .unwrap();
        }
        let mut first = tool_response(vec![call("c1", "read_app_state", json!({}))]);
        first.usage = Some(crate::providers::Usage {
            prompt_tokens: 20_000, // crosses the 18_432 BodyAfterPrefix water mark
            completion_tokens: 40,
            cache_read_tokens: None,
            cache_write_tokens: None,
        });
        let fake = Arc::new(FakeLlm::new("f", vec![first, text_response("done")]));

        let mut inp = input("s1", "latest task");
        let mut history = Vec::new();
        for i in 0..20 {
            history.push(ChatMessage::user(format!(
                "user turn {i} {}",
                "x".repeat(2_000)
            )));
            history.push(ChatMessage::assistant(format!(
                "assistant turn {i} {}",
                "y".repeat(2_000)
            )));
        }
        inp.history = history;
        run_loop(dbp.clone(), fake.clone(), inp).await;

        let db = Db::open(&dbp).unwrap();
        let evts = events::list(
            &db.0,
            Some("s1"),
            Some(StewardEventKind::Compaction.as_str()),
            10,
        )
        .unwrap();
        assert!(!evts.is_empty(), "compaction was attempted and audited");
        let committed = evts.iter().find(|e| e.payload["phase"] == "committed");
        assert!(committed.is_some(), "gates accepted: {evts:?}");
        let ev = committed.unwrap();
        assert!(ev.payload["shadowed_end"].as_i64().unwrap_or(0) > 0);
        assert!(ev.payload["freed_tokens"].as_i64().unwrap_or(0) > 0);
        // Lineage rotated and persisted for the next run.
        let scope = crate::store::repos::sessions::cache_scope(&db.0, "s1")
            .unwrap()
            .expect("lineage persisted");
        assert!(scope.ends_with(":g1"), "rotated scope: {scope}");
        assert_eq!(ev.payload["cache_scope"].as_str(), Some(scope.as_str()));
    }

    #[tokio::test]
    async fn oversized_tool_output_is_offloaded_and_recoverable() {
        let dbp = db_path().await;
        let call = call("c1", "terminal", json!({}));
        let big = "x".repeat(ARTIFACT_THRESHOLD_CHARS + 10);
        let out = offload_if_large(&dbp, "s1", &call, big.clone()).await;
        assert!(out.contains("[artifact terminal-c1]"), "{out}");
        assert!(out.contains("read_artifact('terminal-c1'"));
        let store = crate::steward::artifact_store::ArtifactStore::beside_db(&dbp);
        let (chunk, total) = store.read("s1", "terminal-c1", 0, 100).unwrap();
        assert_eq!(total, big.chars().count());
        assert_eq!(chunk.chars().count(), 100);
    }

    #[tokio::test]
    async fn small_tool_output_stays_inline() {
        let dbp = db_path().await;
        let call = call("c1", "terminal", json!({}));
        let small = "ok".to_string();
        let out = offload_if_large(&dbp, "s1", &call, small.clone()).await;
        assert_eq!(out, small);
    }

    #[tokio::test]
    async fn compaction_is_skipped_below_the_water_mark() {
        let dbp = db_path().await;
        let fake = Arc::new(FakeLlm::new("f", vec![text_response("ok")]));
        run_loop(dbp.clone(), fake.clone(), input("s1", "q")).await;
        let db = Db::open(&dbp).unwrap();
        let evts = events::list(
            &db.0,
            Some("s1"),
            Some(StewardEventKind::Compaction.as_str()),
            10,
        )
        .unwrap();
        assert!(evts.is_empty(), "no compaction on a short conversation");
        let requests = fake.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
    }
    /// ADR-0048 P2: the steward digest covers its own session + project scope
    /// and never leaks another session's rows.
    #[tokio::test]
    async fn memory_digest_covers_its_scopes_only() {
        use crate::domain::{MemoryReader, MemoryScope};
        let db_path = db_path().await;
        let mem = crate::plugins::MemoryService::new(Arc::clone(&db_path));
        let seed = |session: &'static str, text: &'static str| {
            let mem = mem.clone();
            async move {
                let reader = MemoryReader::steward(
                    "ws1",
                    session,
                    crate::steward::settings::STEWARD_MAIN_ROLE_ID,
                );
                mem.remember_scoped(
                    &reader,
                    MemoryScope::Session,
                    text.into(),
                    None,
                    vec![],
                    "note",
                    false,
                )
                .await
                .unwrap();
            }
        };
        seed("sess-1", "how to install deps for this chat").await;
        seed("sess-2", "how to install deps elsewhere").await;

        let digest = steward_memory_digest(&db_path, "ws1", "sess-1", "how do we install deps")
            .await
            .expect("digest");
        assert!(digest.starts_with("Relevant long-term memories:"));
        assert!(digest.contains("for this chat"));
        assert!(
            !digest.contains("elsewhere"),
            "another session's rows must stay invisible"
        );
    }
}
