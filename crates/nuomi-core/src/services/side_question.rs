//! BTW side questions — read-only tool surface and snapshot assembly
//! (ADR-0047 D3/D4/D5).
//!
//! A side question runs **beside** the main turn: it never joins the
//! message queue, never flips `agent_busy`, and never appends `message`
//! events, so both history rebuilders (session events, steward timeline)
//! keep ignoring it by construction.
//!
//! - `read_only_fork` builds the only tool registry a side question may
//!   see: annotated read-only tools, minus suspend-type tools and the
//!   built-in deny list. Write tools are *absent*, not merely denied.
//! - `conversation_snapshot` / `fit_snapshot` assemble the context: the
//!   in-flight transcript when a turn is running (it already contains the
//!   replayed history, so the side question can see tool rounds that have
//!   not been persisted yet), otherwise the persisted events.

use std::sync::Arc;

use crate::plugins::tools::{Tool, ToolRegistry};
use crate::providers::context::{prune_view, PrunedView};
use crate::providers::ChatMessage;
use crate::store::{repos, Db, StoreError};
use crate::tools::AnnotationSource;

use super::btw_settings::BtwSettings;

/// Tool names a side question must never reach, even if a future annotation
/// claims they are read-only. Layered on top of `ToolAnnotations`.
pub const BUILTIN_DENY_TOOLS: &[&str] = &[
    // ADR-0030 agent task dispatch — writes task rows and launches runs.
    "create_self_task",
    "propose_team_dispatch",
    // ADR-0029 steward task dispatch.
    "create_background_task",
    "dispatch_task_now",
    // Steward config / evolution — mutates app state.
    "propose_config_change",
    "trigger_evolution",
];

/// True when `tool` may be offered to a side question.
///
/// Strict by design: an `Undeclared` annotation is treated as a write tool
/// (ADR-0045 default), so a partially migrated tool never leaks into BTW.
pub fn is_side_question_tool(tool: &dyn Tool, extra_deny: &[String]) -> bool {
    let name = tool.def().name;
    if BUILTIN_DENY_TOOLS.iter().any(|d| *d == name) || extra_deny.contains(&name) {
        return false;
    }
    if tool.suspend_on_call() {
        return false;
    }
    let annotations = tool.descriptor().annotations;
    annotations.read_only
        && !annotations.destructive
        && annotations.source != AnnotationSource::Undeclared
}

/// Forks a registry down to the read-only surface (ADR-0047 D4).
///
/// The returned registry is a fresh one: nothing outside this set is
/// registered, so the model cannot even name a write tool.
pub async fn read_only_fork(tools: &ToolRegistry, extra_deny: &[String]) -> ToolRegistry {
    let fork = ToolRegistry::new();
    for tool in tools.snapshot_tools().await {
        if !is_side_question_tool(tool.as_ref(), extra_deny) {
            continue;
        }
        if let Err(error) = fork.register(tool).await {
            tracing::warn!(error = %error, "btw: skipping tool in read-only fork");
        }
    }
    fork
}

/// Snapshot for an ordinary conversation session.
///
/// A live in-flight transcript already starts with the replayed history
/// (`LoopEngine::run_with_history` seeds it), so it wins whenever present —
/// that is what lets a side question see this turn's tool rounds before
/// they are persisted.
pub async fn conversation_snapshot(
    db_path: &Arc<str>,
    session_id: &str,
    live: Option<Vec<ChatMessage>>,
    until_seq: Option<i64>,
) -> Result<Vec<ChatMessage>, StoreError> {
    // An anchored side question ("ask about THIS bubble") is historical by
    // definition: anything in flight is newer than the anchor, so the live
    // transcript is not used.
    if until_seq.is_none() {
        if let Some(live) = live.filter(|l| !l.is_empty()) {
            return Ok(live);
        }
    }
    let path = Arc::clone(db_path);
    let sid = session_id.to_string();
    tokio::task::spawn_blocking(move || {
        let db = Db::open(&path)?;
        let mut events = repos::events::list_by_aggregate(&db.0, "session", &sid, None)?;
        if let Some(until) = until_seq {
            events.retain(|e| e.seq <= until);
        }
        Ok(crate::facade::rebuild_history(&events))
    })
    .await
    .map_err(join_err)?
}

/// Fits a snapshot into the token budget (ADR-0047 D3/D12).
///
/// `prune_view` already repairs the tool-call sequence (no orphan
/// `tool_result`, no unanswered `tool_call`), so the returned view is safe
/// to send as-is.
pub fn fit_snapshot(messages: &[ChatMessage], budget_tokens: usize) -> PrunedView {
    prune_view(messages, budget_tokens.max(1))
}

fn join_err(e: tokio::task::JoinError) -> StoreError {
    StoreError::Sqlite(rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
}

// ---------------------------------------------------------------- execution

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use futures::StreamExt;
use tokio_util::sync::CancellationToken;

use crate::harness::{Event, EventBus};
use crate::providers::{ChatRequest, ChatResponse, LlmProvider, SecretStore, StreamEvent, Usage};
use crate::tools::{ToolContext, ToolResult};

/// Tool results longer than this are clipped before they re-enter a side
/// question's context (the main turn has its own result budget).
const MAX_TOOL_RESULT_CHARS: usize = 8_000;

/// Which conversation surface a side question belongs to (ADR-0047 D6/D7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SideSurface {
    Conversation,
    Steward,
}

impl SideSurface {
    pub fn aggregate(self) -> &'static str {
        match self {
            Self::Conversation => "session",
            Self::Steward => "steward",
        }
    }

    pub fn audit_kind(self) -> &'static str {
        match self {
            Self::Conversation => "btw",
            Self::Steward => "steward.btw",
        }
    }

    pub fn delta_topic(self) -> &'static str {
        match self {
            Self::Conversation => "session.btw_delta",
            Self::Steward => "steward.btw_delta",
        }
    }

    pub fn done_topic(self) -> &'static str {
        match self {
            Self::Conversation => "session.btw_done",
            Self::Steward => "steward.btw_done",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SideQuestionError {
    #[error("BTW 旁问已被设置关闭")]
    Disabled,
    #[error("BTW 旁问已取消")]
    Cancelled,
    #[error("BTW 旁问超时")]
    TimedOut,
    #[error("管家尚未绑定模型，无法回答旁问")]
    StewardUnbound,
    #[error("群聊旁问需要先选择回答成员")]
    MemberRequired,
    #[error("旁问成员不存在：{0}")]
    MemberNotFound(String),
    #[error("旁问锚点消息不存在：seq={0}")]
    ContextInvalid(i64),
    #[error("旁问被安全策略拒绝：{0}")]
    Refused(String),
    #[error("store error: {0}")]
    Store(String),
    #[error("provider error: {0}")]
    Provider(String),
    /// The steward's provider binding is unusable (ADR-0049 D2) — keeps the
    /// stable `role.binding_*` code through to IPC.
    #[error("{0}")]
    Binding(crate::services::role_binding::BindingError),
}

/// CLI role identity used to persist the side question's own CLI session
/// handle (ADR-0047 D8). Never touches `session_cli_handles`.
#[derive(Debug, Clone)]
pub struct CliRoleRef {
    pub role_agent_id: String,
    pub agent_profile_id: String,
}

/// Everything one side question needs. The caller resolves the provider,
/// model, prompt and snapshot (facade / steward kernel) so this module stays
/// free of session-type branching.
pub struct SideQuestionRequest {
    pub session_id: String,
    pub question: String,
    pub surface: SideSurface,
    pub provider: Arc<dyn LlmProvider>,
    /// Real catalog key (ProviderConfig id / AgentProfile id) for audit events
    /// (ADR-0049 D13) — `provider.id()` is only the protocol tag.
    pub provider_key: Option<String>,
    pub model: String,
    pub system_prompt: Option<String>,
    pub temperature: Option<f64>,
    /// Role-level output cap (ADR-0049 D6).
    pub max_tokens: Option<i64>,
    pub cache_scope: Option<String>,
    pub snapshot: Vec<ChatMessage>,
    /// Read-only registry (see [`read_only_fork`]).
    pub tools: ToolRegistry,
    pub settings: BtwSettings,
    pub secrets: Arc<dyn SecretStore>,
    pub workspace_id: Option<String>,
    pub role_id: Option<String>,
    pub member_role_id: Option<String>,
    /// True when the main turn is running right now (audit only).
    pub in_flight: bool,
    /// True when this answer came from a forked CLI session (P0-5).
    pub cli_fork: bool,
    /// Present for CLI-bound roles: persists the BTW-only handle.
    pub cli_role: Option<CliRoleRef>,
    /// CLI session to fork (main conversation handle). `None` ⇒ fresh
    /// session (Codex degradation / first call).
    pub external_session_id: Option<String>,
    /// Bubble anchor: snapshot / history stop at this event seq (inclusive).
    pub context_seq: Option<i64>,
    pub cancel: Option<CancellationToken>,
    pub bus: Option<EventBus>,
}

/// Result of one side question.
#[derive(Debug, Clone)]
pub struct SideAnswer {
    pub id: String,
    pub answer: String,
    pub steps: usize,
    pub truncated: bool,
    /// Tool names the model actually invoked (read-only only).
    pub tool_calls: Vec<String>,
    pub usage: Option<Usage>,
    /// CLI session id handed back by a forked CLI agent (P0-5).
    pub cli_session_id: Option<String>,
}

/// Runs one side question (ADR-0047 D1/D2/D5).
///
/// Side effects are limited to: (a) streaming deltas on the `*.btw_delta`
/// topic, (b) one audit event (`btw` / `steward.btw`). The main transcript,
/// queue, busy flag, injections and memory are untouched by construction.
pub async fn ask(
    db_path: &Arc<str>,
    req: SideQuestionRequest,
) -> Result<SideAnswer, SideQuestionError> {
    if !req.settings.enabled {
        return Err(SideQuestionError::Disabled);
    }

    let btw_id = crate::domain::new_id();
    let view = fit_snapshot(&req.snapshot, req.settings.max_snapshot_tokens);
    let snapshot_messages = view.messages.len();
    let mut messages = view.messages;

    // ADR-0047 follow-ups: replay the recent side questions of this session so
    // "再问一句" keeps the thread. They live in the audit log only — this is
    // the one place they re-enter a prompt, and never the main history.
    for (question, answer) in recent_btw_exchanges(db_path, &req.session_id, req.surface).await {
        messages.push(ChatMessage::user(format!("[BTW] {question}")));
        messages.push(ChatMessage::assistant(answer));
    }
    messages.push(ChatMessage::user(side_instruction(&req.question)));

    let tool_defs = req.tools.defs_for(&[]).await;
    let tool_ctx = ToolContext {
        db_path: Arc::clone(db_path),
        secrets: Arc::clone(&req.secrets),
        session_id: Some(req.session_id.clone()),
        workspace_id: req.workspace_id.clone(),
        role_id: req.role_id.clone(),
        bus: req.bus.clone(),
        budget: Arc::new(AtomicU32::new(0)),
        cancel: req.cancel.clone().unwrap_or_default(),
        authorization_handled: false,
    };

    let delta_seq = Arc::new(AtomicU64::new(0));
    let on_delta = {
        let bus = req.bus.clone();
        let session_id = req.session_id.clone();
        let btw_id = btw_id.clone();
        let topic = req.surface.delta_topic();
        move |text: String| {
            if let Some(bus) = &bus {
                let seq = delta_seq.fetch_add(1, Ordering::Relaxed) + 1;
                bus.publish(Event::new(
                    topic,
                    serde_json::json!({
                        "sessionId": session_id,
                        "btwId": btw_id,
                        "text": text,
                        "seq": seq,
                    }),
                ));
            }
        }
    };

    let deadline = std::time::Duration::from_millis(req.settings.timeout_ms.max(1));
    let max_steps = req.settings.max_steps.max(1);
    let surface = req.surface;

    let outcome = tokio::time::timeout(deadline, async {
        let mut steps = 0usize;
        let mut last_text = String::new();
        let mut tool_calls: Vec<String> = Vec::new();
        let mut usage: Option<Usage> = None;
        let mut cli_session_id: Option<String> = None;

        loop {
            if req.cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
                return Err(SideQuestionError::Cancelled);
            }
            if steps >= max_steps {
                return Ok((last_text, true, steps, tool_calls, usage, cli_session_id));
            }

            let request = ChatRequest {
                model: req.model.clone(),
                system_prompt: req.system_prompt.clone(),
                messages: messages.clone(),
                tools: tool_defs.clone(),
                temperature: req.temperature,
                top_p: None,
                max_tokens: req.max_tokens,
                reasoning_effort: None,
                skip_model_defaults: false,
                cache_retention: req.provider.cache_capability().retention(),
                cache_scope: req.cache_scope.clone(),
                external_session_id: req.external_session_id.clone(),
            };
            let response = stream_once(&req.provider, &request, &on_delta).await?;
            merge_usage(&mut usage, response.usage.clone());
            if response.cli_session_id.is_some() {
                cli_session_id = response.cli_session_id.clone();
            }
            steps += 1;
            last_text = response.content.clone();

            if response.tool_calls.is_empty() {
                return Ok((
                    response.content,
                    false,
                    steps,
                    tool_calls,
                    usage,
                    cli_session_id,
                ));
            }

            let mut assistant = ChatMessage::assistant(response.content.clone());
            assistant.tool_calls = response.tool_calls.clone();
            messages.push(assistant);

            for call in &response.tool_calls {
                tool_calls.push(call.name.clone());
                let content = clip(
                    match req.tools.call(&call.name, &tool_ctx, &call.arguments).await {
                        ToolResult::Ok { content, .. } => content,
                        ToolResult::Err(error) => format!("[tool error] {}", error.to_json()),
                        ToolResult::Suspend(_) => {
                            "[tool error] confirmation tools are unavailable in a side question"
                                .to_string()
                        }
                    },
                );
                messages.push(ChatMessage::tool_result(call.id.clone(), content));
            }
        }
    })
    .await;

    let (answer, truncated, steps, tool_calls, usage, cli_session_id) = match outcome {
        Ok(Ok(parts)) => parts,
        Ok(Err(error)) => return Err(error),
        Err(_elapsed) => return Err(SideQuestionError::TimedOut),
    };

    let answer = if answer.trim().is_empty() && truncated {
        "（旁问达到步数上限，未得出结论）".to_string()
    } else {
        answer
    };

    let payload = serde_json::json!({
        "session_id": req.session_id,
        "btw_id": btw_id,
        "question": req.question,
        "answer": answer,
        "surface": match surface {
            SideSurface::Conversation => "conversation",
            SideSurface::Steward => "steward",
        },
        "member_role_id": req.member_role_id,
        "provider_id": req
            .provider_key
            .as_deref()
            .unwrap_or_else(|| req.provider.id()),
        "model": req.model,
        "in_flight": req.in_flight,
        "cli_fork": req.cli_fork,
        "context_seq": req.context_seq,
        "snapshot_messages": snapshot_messages,
        "steps": steps,
        "truncated": truncated,
        "tool_calls": tool_calls,
        "usage": usage,
    });
    append_audit(db_path, surface, &req.session_id, payload).await;
    // ADR-0047 D8: a CLI side question may hand back its own (forked) session
    // id. It is stored in the BTW-only table and never overwrites the main
    // conversation handle.
    if let Some(cli_role) = &req.cli_role {
        persist_btw_handle(db_path, &req.session_id, cli_role, cli_session_id.clone()).await;
    }

    if let Some(bus) = &req.bus {
        bus.publish(Event::new(
            surface.done_topic(),
            serde_json::json!({
                "sessionId": req.session_id,
                "btwId": btw_id,
                "answer": answer,
                "steps": steps,
                "truncated": truncated,
            }),
        ));
    }

    Ok(SideAnswer {
        id: btw_id,
        answer,
        steps,
        truncated,
        tool_calls,
        usage,
        cli_session_id,
    })
}

/// Shell entry point: resolves the session surface, materializes the
/// answerer and runs one side question (ADR-0047 D5/D6/D8).
#[allow(clippy::too_many_arguments)]
pub async fn ask_for_session(
    db_path: &Arc<str>,
    secrets: Arc<dyn SecretStore>,
    tools: &ToolRegistry,
    turns: &crate::facade::SessionTurnRegistry,
    bus: Option<EventBus>,
    fallback_provider: Arc<dyn LlmProvider>,
    fallback_model: String,
    session_id: &str,
    question: &str,
    member_role_id: Option<String>,
    context_seq: Option<i64>,
) -> Result<SideAnswer, SideQuestionError> {
    let settings = BtwSettings::load_async(db_path).await;
    if !settings.enabled {
        return Err(SideQuestionError::Disabled);
    }

    if is_steward_session(db_path, session_id).await {
        return ask_steward(db_path, secrets, session_id, question, context_seq, bus).await;
    }

    let participants = load_participants(db_path, session_id).await?;
    let target = match member_role_id {
        Some(id) => participants
            .iter()
            .find(|p| matches!(p.kind, crate::domain::AgentRefKind::Role) && p.id == id)
            .cloned()
            .ok_or(SideQuestionError::MemberNotFound(id))?,
        None if participants.len() == 1 => participants
            .first()
            .cloned()
            .ok_or_else(|| SideQuestionError::MemberNotFound("(none)".into()))?,
        None if participants.is_empty() => {
            return Err(SideQuestionError::MemberNotFound("(none)".into()))
        }
        None => return Err(SideQuestionError::MemberRequired),
    };

    if let Some(seq) = context_seq {
        if !is_message_event(db_path, session_id, seq).await {
            return Err(SideQuestionError::ContextInvalid(seq));
        }
    }

    let live = turns.live_transcript(session_id);
    let in_flight = turns.get(session_id).is_some();
    let snapshot = conversation_snapshot(db_path, session_id, live, context_seq)
        .await
        .map_err(|e| SideQuestionError::Store(e.to_string()))?;
    let cache_scope = session_cache_scope(db_path, session_id).await;

    let materialized = crate::services::materialize_single_role(
        Arc::clone(db_path),
        Arc::clone(&secrets),
        None,
        Some(&target),
    )
    .await
    .map_err(|e| match e {
        crate::CoreError::Binding(err) => SideQuestionError::Binding(err),
        other => SideQuestionError::Store(other.to_string()),
    })?;

    let (mut provider, mut provider_key, model, overlay) = match materialized {
        crate::services::SingleRoleContext::Materialized {
            provider,
            provider_key,
            model,
            overlay,
            ..
        } => (provider, Some(provider_key), model, overlay),
        crate::services::SingleRoleContext::EnvFallback { .. } => {
            (fallback_provider, None, fallback_model, None)
        }
    };

    let role_id = if matches!(target.kind, crate::domain::AgentRefKind::Role) {
        Some(target.id.clone())
    } else {
        None
    };

    // CLI-bound role: rebuild the client in BTW mode so the read-only argv and
    // the fork tokens apply (ADR-0047 D8).
    let mut cli_fork = false;
    let mut cli_role = None;
    let mut external_session_id = None;
    if let Some(role_id) = role_id.as_deref() {
        if let Some(profile) = role_cli_profile(db_path, role_id).await {
            let allowlist = crate::adapters::cli::command_allowlist(&profile.command);
            match crate::adapters::cli::CliAgentClient::new(profile.clone(), allowlist) {
                Ok(client) => {
                    provider = Arc::new(client.with_btw(true));
                    provider_key = Some(profile.id.clone());
                    cli_fork = true;
                    external_session_id = main_cli_handle(db_path, session_id, role_id).await;
                    cli_role = Some(CliRoleRef {
                        role_agent_id: role_id.to_string(),
                        agent_profile_id: profile.id.clone(),
                    });
                }
                Err(error) => return Err(SideQuestionError::Provider(error.to_string())),
            }
        }
    }

    let fork = read_only_fork(tools, &settings.deny_tools).await;

    ask(
        db_path,
        SideQuestionRequest {
            session_id: session_id.to_string(),
            question: question.to_string(),
            surface: SideSurface::Conversation,
            provider,
            provider_key,
            model,
            system_prompt: overlay.as_ref().and_then(|o| o.system_prompt.clone()),
            temperature: overlay.as_ref().and_then(|o| o.temperature),
            max_tokens: overlay.as_ref().and_then(|o| o.max_tokens),
            cache_scope,
            snapshot,
            tools: fork,
            settings,
            secrets,
            workspace_id: None,
            role_id,
            member_role_id: Some(target.id.clone()),
            in_flight,
            cli_fork,
            cli_role,
            external_session_id,
            context_seq,
            cancel: None,
            bus,
        },
    )
    .await
}

/// True when `seq` names a persisted `message` event of this session — the
/// only valid bubble anchor (a tool_result anchor would replay a dangling
/// result into the snapshot).
async fn is_message_event(db_path: &Arc<str>, session_id: &str, seq: i64) -> bool {
    let path = Arc::clone(db_path);
    let sid = session_id.to_string();
    tokio::task::spawn_blocking(move || -> bool {
        Db::open(&path)
            .ok()
            .and_then(|db| {
                repos::events::list_by_aggregate(&db.0, "session", &sid, None)
                    .ok()
                    .map(|events| events.iter().any(|e| e.seq == seq && e.kind == "message"))
            })
            .unwrap_or(false)
    })
    .await
    .unwrap_or(false)
}

/// Valid steward anchor: a persisted `steward.message_received` /
/// `steward.message_sent` event of this session.
async fn is_steward_message_event(db_path: &Arc<str>, session_id: &str, seq: i64) -> bool {
    let path = Arc::clone(db_path);
    let sid = session_id.to_string();
    tokio::task::spawn_blocking(move || -> bool {
        Db::open(&path)
            .ok()
            .and_then(|db| {
                repos::events::list_by_aggregate(&db.0, "steward", &sid, None)
                    .ok()
                    .map(|events| {
                        events.iter().any(|e| {
                            e.seq == seq
                                && matches!(
                                    e.kind.as_str(),
                                    "steward.message_received" | "steward.message_sent"
                                )
                        })
                    })
            })
            .unwrap_or(false)
    })
    .await
    .unwrap_or(false)
}

async fn is_steward_session(db_path: &Arc<str>, session_id: &str) -> bool {
    let path = Arc::clone(db_path);
    let sid = session_id.to_string();
    tokio::task::spawn_blocking(move || -> bool {
        Db::open(&path)
            .map(|db| repos::steward::get_steward_session(&db.0, &sid).is_ok())
            .unwrap_or(false)
    })
    .await
    .unwrap_or(false)
}

async fn load_participants(
    db_path: &Arc<str>,
    session_id: &str,
) -> Result<Vec<crate::services::ResolvedAgent>, SideQuestionError> {
    let path = Arc::clone(db_path);
    let sid = session_id.to_string();
    tokio::task::spawn_blocking(
        move || -> Result<Vec<crate::services::ResolvedAgent>, StoreError> {
            let db = Db::open(&path)?;
            crate::services::resolve_participants(&db.0, &sid)
        },
    )
    .await
    .map_err(|e| SideQuestionError::Store(e.to_string()))?
    .map_err(|e| SideQuestionError::Store(e.to_string()))
}

/// Role → bound CLI agent profile, when the role binds one.
async fn role_cli_profile(
    db_path: &Arc<str>,
    role_id: &str,
) -> Option<crate::domain::AgentProfile> {
    let path = Arc::clone(db_path);
    let rid = role_id.to_string();
    tokio::task::spawn_blocking(move || -> Option<crate::domain::AgentProfile> {
        let db = Db::open(&path).ok()?;
        let role = repos::roles::get(&db.0, &rid).ok()?;
        let profile_id = role.params.get("agent_profile_id")?.as_str()?.to_string();
        repos::agent_profiles::get(&db.0, &profile_id).ok()
    })
    .await
    .ok()
    .flatten()
}

/// Main conversation's CLI session id (the thing a BTW call forks).
async fn main_cli_handle(db_path: &Arc<str>, session_id: &str, role_id: &str) -> Option<String> {
    let path = Arc::clone(db_path);
    let sid = session_id.to_string();
    let rid = role_id.to_string();
    tokio::task::spawn_blocking(move || -> Option<String> {
        let db = Db::open(&path).ok()?;
        repos::session_cli_handles::get(&db.0, &sid, &rid)
            .ok()
            .flatten()
            .and_then(|h| h.cli_session_id)
    })
    .await
    .ok()
    .flatten()
}

/// Resolves the steward binding, snapshots its timeline and runs a side
/// question on the steward surface (ADR-0047 D6/AC9).
#[allow(clippy::too_many_arguments)]
pub async fn ask_steward(
    db_path: &Arc<str>,
    secrets: Arc<dyn SecretStore>,
    session_id: &str,
    question: &str,
    context_seq: Option<i64>,
    bus: Option<EventBus>,
) -> Result<SideAnswer, SideQuestionError> {
    if let Err(reply) = crate::steward::kernel::check_safety_policy(question) {
        return Err(SideQuestionError::Refused(refusal_text(&reply)));
    }
    let settings = BtwSettings::load_async(db_path).await;
    if !settings.enabled {
        return Err(SideQuestionError::Disabled);
    }
    let binding = match crate::steward::kernel::resolve_steward_binding(
        db_path,
        Arc::clone(&secrets),
    )
    .await
    {
        Ok(Some(binding)) => binding,
        Ok(None) => return Err(SideQuestionError::StewardUnbound),
        Err(crate::steward::StewardError::Binding(err)) => {
            return Err(SideQuestionError::Binding(err))
        }
        Err(other) => return Err(SideQuestionError::Store(other.to_string())),
    };

    if let Some(seq) = context_seq {
        if !is_steward_message_event(db_path, session_id, seq).await {
            return Err(SideQuestionError::ContextInvalid(seq));
        }
    }

    let snapshot =
        crate::steward::kernel::steward_timeline(Arc::clone(db_path), session_id, 200, context_seq)
            .await
            .map_err(|e| SideQuestionError::Store(e.to_string()))?;

    let registry = ToolRegistry::new();
    crate::tools::adapter_steward::register_builtins(&registry)
        .await
        .ok();
    let tools = read_only_fork(&registry, &settings.deny_tools).await;

    let mut system_prompt = String::new();
    if let Some(soul) = binding.soul.as_deref() {
        system_prompt.push_str(soul);
        system_prompt.push_str("\n\n");
    }
    system_prompt.push_str(crate::steward::llm_loop::STEWARD_BASE_PROMPT);

    let cache_scope = session_cache_scope(db_path, session_id).await;

    ask(
        db_path,
        SideQuestionRequest {
            session_id: session_id.to_string(),
            question: question.to_string(),
            surface: SideSurface::Steward,
            provider: binding.provider,
            provider_key: Some(binding.provider_key),
            model: binding.model,
            system_prompt: Some(system_prompt),
            temperature: binding.temperature,
            max_tokens: binding.max_tokens,
            cache_scope,
            snapshot,
            tools,
            settings,
            secrets,
            workspace_id: None,
            role_id: None,
            member_role_id: None,
            in_flight: false,
            cli_fork: false,
            cli_role: None,
            external_session_id: None,
            context_seq,
            cancel: None,
            bus,
        },
    )
    .await
}

/// The side-question instruction appended as the last user message.
fn side_instruction(question: &str) -> String {
    format!(
        "这是用户的「顺便提问」（BTW），不是新的主任务。\n\
         请只回答这个问题：{question}\n\n\
         约束：不要修改文件或应用状态；不要创建/派发任务、不要触发进化或配置变更；\
         只在确有必要时使用只读工具确认事实。不要声称执行了任何写操作。"
    )
}

/// How many prior side-question exchanges ride along as context.
const BTW_REPLAY_LIMIT: usize = 20;

/// Recent (question, answer) pairs of this session's side questions, oldest
/// first. Read from the audit events so the replay always matches what the
/// user actually saw.
async fn recent_btw_exchanges(
    db_path: &Arc<str>,
    session_id: &str,
    surface: SideSurface,
) -> Vec<(String, String)> {
    let path = Arc::clone(db_path);
    let sid = session_id.to_string();
    let kind = surface.audit_kind().to_string();
    let aggregate = surface.aggregate().to_string();
    tokio::task::spawn_blocking(move || -> Vec<(String, String)> {
        let Ok(db) = Db::open(&path) else {
            return Vec::new();
        };
        let Ok(events) = repos::events::list_by_aggregate(&db.0, &aggregate, &sid, None) else {
            return Vec::new();
        };
        let mut pairs: Vec<(String, String)> = events
            .into_iter()
            .filter(|e| e.kind == kind)
            .filter_map(|e| {
                let question = e.payload.get("question")?.as_str()?.to_string();
                let answer = e.payload.get("answer")?.as_str()?.to_string();
                if question.trim().is_empty() || answer.trim().is_empty() {
                    return None;
                }
                Some((question, answer))
            })
            .collect();
        if pairs.len() > BTW_REPLAY_LIMIT {
            pairs = pairs.split_off(pairs.len() - BTW_REPLAY_LIMIT);
        }
        pairs
    })
    .await
    .unwrap_or_default()
}

async fn stream_once(
    provider: &Arc<dyn LlmProvider>,
    request: &ChatRequest,
    on_delta: &(dyn Fn(String) + Send + Sync),
) -> Result<ChatResponse, SideQuestionError> {
    let mut stream = provider.stream(request);
    while let Some(event) = stream.next().await {
        match event.map_err(|e| SideQuestionError::Provider(e.to_string()))? {
            StreamEvent::TextDelta(delta) => on_delta(delta),
            StreamEvent::ReasoningDelta(_) => {}
            StreamEvent::Completed(response) => return Ok(response),
        }
    }
    Err(SideQuestionError::Provider(
        "stream ended without a Completed event".into(),
    ))
}

fn merge_usage(acc: &mut Option<Usage>, next: Option<Usage>) {
    if let Some(next) = next {
        match acc {
            Some(current) => {
                current.prompt_tokens += next.prompt_tokens;
                current.completion_tokens += next.completion_tokens;
                current.cache_read_tokens =
                    opt_add(current.cache_read_tokens, next.cache_read_tokens);
                current.cache_write_tokens =
                    opt_add(current.cache_write_tokens, next.cache_write_tokens);
            }
            None => *acc = Some(next),
        }
    }
}

fn opt_add(a: Option<i64>, b: Option<i64>) -> Option<i64> {
    match (a, b) {
        (None, None) => None,
        (a, b) => Some(a.unwrap_or(0) + b.unwrap_or(0)),
    }
}

fn clip(content: String) -> String {
    if content.chars().count() <= MAX_TOOL_RESULT_CHARS {
        return content;
    }
    let mut out: String = content.chars().take(MAX_TOOL_RESULT_CHARS).collect();
    out.push_str("\n[truncated for side question]");
    out
}

fn refusal_text(reply: &crate::steward::kernel::StewardReply) -> String {
    match reply {
        crate::steward::kernel::StewardReply::Refused { reason } => reason.clone(),
        _ => "请求被安全策略拒绝".to_string(),
    }
}

async fn session_cache_scope(db_path: &Arc<str>, session_id: &str) -> Option<String> {
    let path = Arc::clone(db_path);
    let sid = session_id.to_string();
    tokio::task::spawn_blocking(move || {
        Db::open(&path)
            .ok()
            .and_then(|db| repos::sessions::cache_scope(&db.0, &sid).ok().flatten())
    })
    .await
    .ok()
    .flatten()
}

async fn persist_btw_handle(
    db_path: &Arc<str>,
    session_id: &str,
    cli_role: &CliRoleRef,
    cli_session_id: Option<String>,
) {
    let Some(cli_session_id) = cli_session_id else {
        return;
    };
    let path = Arc::clone(db_path);
    let sid = session_id.to_string();
    let role = cli_role.clone();
    let _ = tokio::task::spawn_blocking(move || -> Result<(), StoreError> {
        let db = Db::open(&path)?;
        repos::session_btw_cli_handles::upsert(
            &db.0,
            &crate::domain::SessionBtwCliHandle {
                session_id: sid,
                role_agent_id: role.role_agent_id,
                agent_profile_id: role.agent_profile_id,
                cli_session_id: Some(cli_session_id),
                updated_at: crate::domain::now_ms(),
            },
        )?;
        Ok(())
    })
    .await;
}

async fn append_audit(
    db_path: &Arc<str>,
    surface: SideSurface,
    session_id: &str,
    payload: serde_json::Value,
) {
    let path = Arc::clone(db_path);
    let aggregate = surface.aggregate();
    let kind = surface.audit_kind();
    let sid = session_id.to_string();
    let _ = tokio::task::spawn_blocking(move || -> Result<(), StoreError> {
        let db = Db::open(&path)?;
        repos::events::append(
            &db.0,
            aggregate,
            &sid,
            kind,
            &payload,
            crate::domain::now_ms(),
        )?;
        Ok(())
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::{MessageRole, ToolCall};
    use crate::store::migrations;
    use crate::tools::ToolAnnotations;
    use serde_json::json;

    // ---------------------------------------------------------------- tools

    struct FakeTool {
        name: &'static str,
        annotations: Option<ToolAnnotations>,
        suspends: bool,
    }

    #[async_trait::async_trait]
    impl Tool for FakeTool {
        fn def(&self) -> crate::providers::ToolDef {
            crate::providers::ToolDef::new(self.name, "fake", json!({ "type": "object" }))
        }

        fn annotations(&self) -> Option<ToolAnnotations> {
            self.annotations.clone()
        }

        fn suspend_on_call(&self) -> bool {
            self.suspends
        }
    }

    fn tool(
        name: &'static str,
        annotations: Option<ToolAnnotations>,
        suspends: bool,
    ) -> Arc<dyn Tool> {
        Arc::new(FakeTool {
            name,
            annotations,
            suspends,
        })
    }

    async fn registry() -> ToolRegistry {
        let reg = ToolRegistry::new();
        reg.register(tool(
            "read_file",
            Some(ToolAnnotations::declared(true, false, true, false)),
            false,
        ))
        .await
        .unwrap();
        reg.register(tool(
            "write_file",
            Some(ToolAnnotations::declared(false, true, false, false)),
            false,
        ))
        .await
        .unwrap();
        reg.register(tool(
            "half_migrated",
            Some(ToolAnnotations::undeclared()),
            false,
        ))
        .await
        .unwrap();
        reg.register(tool("undeclared", None, false)).await.unwrap();
        reg.register(tool(
            "ask_confirm",
            Some(ToolAnnotations::declared(true, false, true, false)),
            true,
        ))
        .await
        .unwrap();
        // Denied by name even though its annotation claims read-only.
        reg.register(tool(
            "create_self_task",
            Some(ToolAnnotations::declared(true, false, true, false)),
            false,
        ))
        .await
        .unwrap();
        reg.register(tool(
            "open_world_read",
            Some(ToolAnnotations::declared(true, false, true, true)),
            false,
        ))
        .await
        .unwrap();
        reg
    }

    #[tokio::test]
    async fn fork_keeps_only_read_only_tools() {
        let fork = read_only_fork(&registry().await, &[]).await;
        let mut names: Vec<String> = fork
            .snapshot_tools()
            .await
            .into_iter()
            .map(|t| t.def().name)
            .collect();
        names.sort();
        assert_eq!(names, vec!["open_world_read", "read_file"]);
    }

    #[tokio::test]
    async fn extra_deny_removes_an_otherwise_allowed_tool() {
        let fork = read_only_fork(&registry().await, &["read_file".to_string()]).await;
        let names: Vec<String> = fork
            .snapshot_tools()
            .await
            .into_iter()
            .map(|t| t.def().name)
            .collect();
        assert_eq!(names, vec!["open_world_read"]);
    }

    // ------------------------------------------------------------- snapshot

    fn temp_db() -> (tempfile::TempDir, Arc<str>) {
        let dir = tempfile::tempdir().unwrap();
        let path: Arc<str> = Arc::from(
            dir.path()
                .join("nuomi-test.db")
                .to_string_lossy()
                .to_string(),
        );
        let db = Db::open(&path).unwrap();
        migrations::run(&db.0).unwrap();
        (dir, path)
    }

    #[tokio::test]
    async fn snapshot_replays_messages_and_ignores_btw_events() {
        let (_dir, path) = temp_db();
        {
            let db = Db::open(&path).unwrap();
            repos::events::append(
                &db.0,
                "session",
                "s1",
                "message",
                &json!({ "role": "user", "content": "main task" }),
                1,
            )
            .unwrap();
            repos::events::append(
                &db.0,
                "session",
                "s1",
                "message",
                &json!({ "role": "assistant", "content": "working on it" }),
                2,
            )
            .unwrap();
            // A side question's own audit row must never re-enter the model
            // history (ADR-0047 D7).
            repos::events::append(
                &db.0,
                "session",
                "s1",
                "btw",
                &json!({ "question": "quick q", "answer": "quick a" }),
                3,
            )
            .unwrap();
        }

        let snap = conversation_snapshot(&path, "s1", None, None)
            .await
            .unwrap();
        assert_eq!(snap.len(), 2);
        assert_eq!(snap[0].content, "main task");
        assert_eq!(snap[1].content, "working on it");
    }

    #[tokio::test]
    async fn anchored_snapshot_stops_at_the_bubble() {
        let (_dir, path) = temp_db();
        {
            let db = Db::open(&path).unwrap();
            for (seq, role, text) in [
                (1, "user", "first"),
                (2, "user", "second"),
                (3, "assistant", "third"),
            ] {
                repos::events::append(
                    &db.0,
                    "session",
                    "s1",
                    "message",
                    &json!({ "role": role, "content": text }),
                    seq,
                )
                .unwrap();
            }
        }

        let snap = conversation_snapshot(&path, "s1", None, Some(2))
            .await
            .unwrap();
        assert_eq!(snap.len(), 2);
        assert_eq!(snap[1].content, "second");
    }

    #[tokio::test]
    async fn anchor_must_be_a_message_event() {
        let (_dir, path) = temp_db();
        {
            let db = Db::open(&path).unwrap();
            repos::events::append(
                &db.0,
                "session",
                "s1",
                "btw",
                &json!({ "question": "q" }),
                1,
            )
            .unwrap();
            repos::events::append(
                &db.0,
                "session",
                "s1",
                "message",
                &json!({ "role": "user", "content": "hi" }),
                2,
            )
            .unwrap();
        }
        assert!(!is_message_event(&path, "s1", 1).await);
        assert!(!is_message_event(&path, "s1", 9).await);
        assert!(is_message_event(&path, "s1", 2).await);
    }

    #[tokio::test]
    async fn live_transcript_wins_over_persisted_events() {
        let (_dir, path) = temp_db();
        {
            let db = Db::open(&path).unwrap();
            repos::events::append(
                &db.0,
                "session",
                "s1",
                "message",
                &json!({ "role": "user", "content": "old" }),
                1,
            )
            .unwrap();
        }
        let live = vec![
            ChatMessage::user("old"),
            ChatMessage::user("in-flight task"),
        ];
        let snap = conversation_snapshot(&path, "s1", Some(live), None)
            .await
            .unwrap();
        assert_eq!(snap.len(), 2);
        assert_eq!(snap[1].content, "in-flight task");
    }

    #[test]
    fn fit_snapshot_keeps_the_tail_and_tool_pairs_valid() {
        let mut msgs = Vec::new();
        for i in 0..40 {
            msgs.push(ChatMessage::user(format!("turn {i} {}", "x".repeat(400))));
            let mut assistant = ChatMessage::assistant("calling");
            assistant.tool_calls = vec![ToolCall {
                id: format!("call-{i}"),
                name: "read_file".into(),
                arguments: json!({}),
            }];
            msgs.push(assistant);
            msgs.push(ChatMessage::tool_result(
                format!("call-{i}"),
                "y".repeat(400),
            ));
            msgs.push(ChatMessage::assistant("done"));
        }

        let before_chars: usize = msgs.iter().map(|m| m.content.chars().count()).sum();
        let view = fit_snapshot(&msgs, 2_000);
        assert!(
            view.messages.len() < msgs.len(),
            "pruning collapsed nothing"
        );
        assert!(
            view.approx_tokens < before_chars / 4,
            "pruned view did not shrink the context"
        );

        // Every tool result must be answered by an assistant call
        // (repair_message_sequence drops orphans).
        let mut seen_ids: Vec<String> = Vec::new();
        for m in &view.messages {
            if m.role == MessageRole::Assistant {
                seen_ids.extend(m.tool_calls.iter().map(|c| c.id.clone()));
            }
            if m.role == MessageRole::Tool {
                let id = m.tool_call_id.clone().unwrap_or_default();
                assert!(seen_ids.contains(&id), "orphan tool result {id}");
            }
        }
    }
}

#[cfg(test)]
mod exec_tests {
    use super::*;
    use crate::plugins::tools::Tool;
    use crate::providers::fake::FakeLlm;
    use crate::providers::{ChatResponse, MessageRole, ToolCall};
    use crate::store::migrations;
    use crate::tools::ToolAnnotations;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct ReadTool {
        hits: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl Tool for ReadTool {
        fn def(&self) -> crate::providers::ToolDef {
            crate::providers::ToolDef::new("read_file", "reads a file", json!({ "type": "object" }))
        }

        fn annotations(&self) -> Option<ToolAnnotations> {
            Some(ToolAnnotations::declared(true, false, true, false))
        }

        async fn call(&self, _ctx: &ToolContext, _args: &serde_json::Value) -> ToolResult {
            self.hits.fetch_add(1, Ordering::Relaxed);
            ToolResult::ok("file body")
        }
    }

    fn temp_db() -> (tempfile::TempDir, Arc<str>) {
        let dir = tempfile::tempdir().unwrap();
        let path: Arc<str> = Arc::from(
            dir.path()
                .join("nuomi-test.db")
                .to_string_lossy()
                .to_string(),
        );
        let db = Db::open(&path).unwrap();
        migrations::run(&db.0).unwrap();
        (dir, path)
    }

    fn secrets() -> Arc<dyn crate::providers::SecretStore> {
        Arc::new(crate::providers::MemorySecretStore::default())
    }

    fn settings() -> BtwSettings {
        BtwSettings::default()
    }

    fn req(
        provider: Arc<dyn LlmProvider>,
        tools: ToolRegistry,
        settings: BtwSettings,
    ) -> SideQuestionRequest {
        SideQuestionRequest {
            session_id: "s1".into(),
            question: "what is happening?".into(),
            surface: SideSurface::Conversation,
            provider,
            provider_key: None,
            model: "m".into(),
            system_prompt: Some("you are helpful".into()),
            temperature: None,
            max_tokens: None,
            cache_scope: None,
            snapshot: vec![ChatMessage::user("main task")],
            tools,
            settings,
            secrets: secrets(),
            workspace_id: None,
            role_id: None,
            member_role_id: None,
            in_flight: true,
            cli_fork: false,
            cli_role: None,
            external_session_id: None,
            context_seq: None,
            cancel: None,
            bus: None,
        }
    }

    fn tool_call_response(id: &str, name: &str) -> ChatResponse {
        ChatResponse {
            content: String::new(),
            tool_calls: vec![ToolCall {
                id: id.into(),
                name: name.into(),
                arguments: json!({}),
            }],
            ..Default::default()
        }
    }

    fn event_kinds(db_path: &Arc<str>, aggregate: &str, id: &str) -> Vec<String> {
        let db = Db::open(db_path).unwrap();
        repos::events::list_by_aggregate(&db.0, aggregate, id, None)
            .unwrap()
            .into_iter()
            .map(|e| e.kind)
            .collect()
    }

    #[tokio::test]
    async fn disabled_setting_refuses_to_run() {
        let (_dir, path) = temp_db();
        let provider = Arc::new(FakeLlm::new("fake", vec![FakeLlm::response("answer")]));
        let mut s = settings();
        s.enabled = false;
        let err = ask(&path, req(provider, ToolRegistry::new(), s))
            .await
            .unwrap_err();
        assert!(matches!(err, SideQuestionError::Disabled));
        assert!(event_kinds(&path, "session", "s1").is_empty());
    }

    #[tokio::test]
    async fn plain_answer_writes_only_a_btw_event_and_never_queues() {
        let (_dir, path) = temp_db();
        let provider = Arc::new(FakeLlm::new(
            "fake",
            vec![FakeLlm::response("quick answer")],
        ));
        let answer = ask(&path, req(provider, ToolRegistry::new(), settings()))
            .await
            .unwrap();
        assert_eq!(answer.answer, "quick answer");
        assert_eq!(answer.steps, 1);
        assert!(!answer.truncated);

        // The audit row is the only trace: no message/tool_result events.
        assert_eq!(event_kinds(&path, "session", "s1"), vec!["btw"]);

        // Queue and busy flag are untouched.
        let db = Db::open(&path).unwrap();
        let queued: i64 =
            db.0.query_row("SELECT COUNT(*) FROM message_queue", [], |r| r.get(0))
                .unwrap();
        assert_eq!(queued, 0);
    }

    #[tokio::test]
    async fn read_only_tool_runs_and_result_is_fed_back() {
        let (_dir, path) = temp_db();
        let hits = Arc::new(AtomicUsize::new(0));
        let tools = ToolRegistry::new();
        tools
            .register(Arc::new(ReadTool {
                hits: Arc::clone(&hits),
            }))
            .await
            .unwrap();

        let provider = Arc::new(FakeLlm::new(
            "fake",
            vec![
                tool_call_response("c1", "read_file"),
                FakeLlm::response("done"),
            ],
        ));
        let answer = ask(&path, req(provider.clone(), tools, settings()))
            .await
            .unwrap();

        assert_eq!(answer.answer, "done");
        assert_eq!(answer.steps, 2);
        assert_eq!(answer.tool_calls, vec!["read_file"]);
        assert_eq!(hits.load(Ordering::Relaxed), 1);

        // Second request saw the tool result.
        let requests = provider.requests.lock().unwrap();
        let last = requests.last().unwrap();
        assert!(last
            .messages
            .iter()
            .any(|m| m.role == MessageRole::Tool && m.content == "file body"));
        // The side instruction rides the tail, never the system prompt.
        assert_eq!(last.system_prompt.as_deref(), Some("you are helpful"));
    }

    #[tokio::test]
    async fn prior_side_questions_ride_along_as_context() {
        let (_dir, path) = temp_db();
        {
            let db = Db::open(&path).unwrap();
            for (i, (q, a)) in [("q1", "a1"), ("q2", "a2")].iter().enumerate() {
                repos::events::append(
                    &db.0,
                    "session",
                    "s1",
                    "btw",
                    &json!({ "question": q, "answer": a }),
                    i as i64 + 1,
                )
                .unwrap();
            }
        }

        let provider = Arc::new(FakeLlm::new("fake", vec![FakeLlm::response("third")]));
        let answer = ask(
            &path,
            req(provider.clone(), ToolRegistry::new(), settings()),
        )
        .await
        .unwrap();
        assert_eq!(answer.answer, "third");

        let requests = provider.requests.lock().unwrap();
        let first = requests.first().expect("one request");
        let texts: Vec<&str> = first.messages.iter().map(|m| m.content.as_str()).collect();
        assert!(texts.iter().any(|t| t.contains("[BTW] q1")), "{texts:?}");
        assert!(texts.contains(&"a1"), "{texts:?}");
        assert!(texts.iter().any(|t| t.contains("[BTW] q2")), "{texts:?}");
        // The new question is still the last user message.
        assert!(texts
            .last()
            .is_some_and(|t| t.contains("what is happening?")));
    }

    #[tokio::test]
    async fn unregistered_write_tool_is_reported_and_not_executed() {
        let (_dir, path) = temp_db();
        let provider = Arc::new(FakeLlm::new(
            "fake",
            vec![
                tool_call_response("c1", "write_file"),
                FakeLlm::response("cannot"),
            ],
        ));
        let answer = ask(
            &path,
            req(provider.clone(), ToolRegistry::new(), settings()),
        )
        .await
        .unwrap();
        assert_eq!(answer.answer, "cannot");

        let requests = provider.requests.lock().unwrap();
        let last = requests.last().unwrap();
        let tool_msg = last
            .messages
            .iter()
            .find(|m| m.role == MessageRole::Tool)
            .expect("tool result fed back");
        assert!(
            tool_msg.content.contains("not registered"),
            "{}",
            tool_msg.content
        );
        assert!(
            tool_msg.content.contains("permission_denied")
                || tool_msg.content.contains("not_found")
        );
    }

    #[tokio::test]
    async fn cli_side_question_persists_only_the_btw_handle() {
        let (_dir, path) = temp_db();
        {
            let db = Db::open(&path).unwrap();
            repos::session_cli_handles::upsert(
                &db.0,
                &crate::domain::SessionCliHandle {
                    session_id: "s1".into(),
                    role_agent_id: "r1".into(),
                    agent_profile_id: "cli-1".into(),
                    cli_session_id: Some("main-sess".into()),
                    updated_at: 1,
                },
            )
            .unwrap();
        }

        let provider = Arc::new(FakeLlm::new(
            "fake",
            vec![ChatResponse {
                content: "forked answer".into(),
                cli_session_id: Some("btw-fork".into()),
                ..Default::default()
            }],
        ));
        let mut request = req(provider, ToolRegistry::new(), settings());
        request.cli_fork = true;
        request.cli_role = Some(CliRoleRef {
            role_agent_id: "r1".into(),
            agent_profile_id: "cli-1".into(),
        });

        let answer = ask(&path, request).await.unwrap();
        assert_eq!(answer.cli_session_id.as_deref(), Some("btw-fork"));

        let db = Db::open(&path).unwrap();
        let main = repos::session_cli_handles::get(&db.0, "s1", "r1")
            .unwrap()
            .unwrap();
        assert_eq!(main.cli_session_id.as_deref(), Some("main-sess"));
        let btw = repos::session_btw_cli_handles::get(&db.0, "s1", "r1")
            .unwrap()
            .unwrap();
        assert_eq!(btw.cli_session_id.as_deref(), Some("btw-fork"));
    }

    #[test]
    fn turn_registry_guards_deregistration_by_turn_id() {
        use crate::facade::{SessionTurnRegistry, TurnHandle};
        use std::collections::VecDeque;
        use std::sync::Mutex as StdMutex;

        let reg = SessionTurnRegistry::default();
        let handle = |turn_id: &str| TurnHandle {
            turn_id: turn_id.into(),
            steering: Arc::new(StdMutex::new(VecDeque::new())),
            follow_ups: Arc::new(StdMutex::new(VecDeque::new())),
            live_transcript: Arc::new(StdMutex::new(vec![ChatMessage::user("in flight")])),
            provider: Arc::new(FakeLlm::new("fake", Vec::new())),
            model: "m".into(),
            system_prompt: None,
            temperature: None,
            cache_scope: None,
            cli_bound: false,
            started_at: 1,
        };

        reg.register("s1", handle("turn-a"));
        assert_eq!(reg.live_transcript("s1").unwrap()[0].content, "in flight");

        // A stale cleaner must not evict a newer turn.
        reg.deregister("s1", "turn-stale");
        assert!(reg.get("s1").is_some());

        reg.deregister("s1", "turn-a");
        assert!(reg.get("s1").is_none());
        assert!(reg.live_transcript("s1").is_none());
    }

    #[tokio::test]
    async fn steward_without_binding_is_rejected() {
        let (_dir, path) = temp_db();
        let err = ask_steward(&path, secrets(), "s1", "随便问问", None, None)
            .await
            .unwrap_err();
        assert!(matches!(err, SideQuestionError::StewardUnbound));
    }
}
