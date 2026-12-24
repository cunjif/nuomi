//! Dedicated in-editor Q&A service (Editor Tab selection floating Q&A).
//!
//! - Runs a hidden, independently configured Role (`role_editor_qa_main`) so
//!   the Q&A Agent never appears in conversation lists, RoleAgent pickers, or
//!   session/event history.
//! - Streams deltas over the kernel EventBus (`editor_qa.delta` / `done`)
//!   using a thread-scoped `sessionId` payload; the shell bridge forwards them
//!   on `event://session/{threadId}` without persisting anything.
//! - Every completed exchange is written to long-term memory as role-private
//!   project-scoped rows (`kind = "editor_qa"`, tag `editor-qa`).
//! - Memory recall is DEFAULT OFF: only `explicit_recall = true` triggers a
//!   scoped lookup of the editor Q&A memories for the active workspace.

use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::StreamExt;
use tokio_util::sync::CancellationToken;

use crate::domain::{AgentRefKind, MemoryEntry, MemoryReader, MemoryScope, Role};
use crate::harness::{Event, EventBus};
use crate::providers::{
    ChatMessage, ChatRequest, ChatResponse, LlmProvider, SecretStore, StreamEvent,
};
use crate::services::{
    is_role_ready, materialize_single_role_read_only, ResolvedAgent, RoleOverlay, SingleRoleContext,
};
use crate::store::repos::memory::{self as memory_repo, MemoryFilter};
use crate::store::repos::roles;
use crate::store::{migrations, Db, StoreError};

/// Hidden Role id seeded by migration 0059. Never shown in normal RoleAgent lists.
pub const EDITOR_QA_ROLE_ID: &str = "role_editor_qa_main";
/// Memory kind for editor Q&A exchanges (isolated from conversation memory).
pub const EDITOR_QA_KIND: &str = "editor_qa";
/// Memory tag used to scope explicit recall to editor Q&A memories.
pub const EDITOR_QA_TAG: &str = "editor-qa";
/// Maximum selected-text characters embedded into the prompt.
pub const EDITOR_QA_SELECTION_CHAR_LIMIT: usize = 16_000;
/// Maximum number of previous thread messages sent to the provider.
pub const EDITOR_QA_MAX_HISTORY_MESSAGES: usize = 12;
/// Explicit recall top-K.
pub const EDITOR_QA_RECALL_LIMIT: u32 = 5;
/// Overall timeout budget for HTTP providers.
pub const EDITOR_QA_TIMEOUT_MS: u64 = 120_000;
/// Overall timeout budget for CLI agents.
pub const EDITOR_QA_CLI_TIMEOUT_MS: u64 = 300_000;
/// Idle timeout budget for CLI agents.
pub const EDITOR_QA_CLI_IDLE_TIMEOUT_MS: u64 = 120_000;

/// Selected-text context sent from the Editor Tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorQaSelection {
    pub file_path: String,
    pub language: Option<String>,
    pub start_line: Option<u32>,
    pub end_line: Option<u32>,
    pub text: String,
}

/// Prior turn in the ephemeral floating Q&A thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorQaHistoryMessage {
    pub role: String,
    pub content: String,
}

/// Result of one editor Q&A turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorQaAnswer {
    pub answer: String,
    pub recalled: usize,
    pub memory_saved: bool,
}

/// Errors for the editor Q&A service.
#[derive(Debug, thiserror::Error)]
pub enum EditorQaError {
    #[error("editor Q&A agent is not configured")]
    Unconfigured,
    #[error("question must not be empty")]
    EmptyQuestion,
    #[error("editor Q&A cancelled")]
    Cancelled,
    #[error("editor Q&A timed out")]
    Timeout,
    #[error("editor Q&A provider error: {0}")]
    Provider(String),
    #[error("editor Q&A store error: {0}")]
    Store(String),
    /// Provider binding failure (ADR-0049 D2): keeps the stable
    /// `role.binding_*` code through to IPC.
    #[error("{0}")]
    Binding(crate::services::role_binding::BindingError),
}

impl From<StoreError> for EditorQaError {
    fn from(value: StoreError) -> Self {
        Self::Store(value.to_string())
    }
}

/// True when `role_id` is one of the hidden infrastructure Roles that must
/// never appear in user-facing RoleAgent pickers or default-agent chains.
pub fn is_hidden_infrastructure_role(role_id: &str) -> bool {
    role_id == EDITOR_QA_ROLE_ID || role_id == crate::steward::settings::STEWARD_MAIN_ROLE_ID
}

#[allow(clippy::too_many_arguments)]
pub async fn ask_editor_question(
    db_path: Arc<str>,
    secrets: Arc<dyn SecretStore>,
    bus: Option<EventBus>,
    request_id: &str,
    thread_id: &str,
    workspace_id: Option<&str>,
    selection: &EditorQaSelection,
    question: &str,
    history: &[EditorQaHistoryMessage],
    explicit_recall: bool,
    cancel: Option<CancellationToken>,
) -> Result<EditorQaAnswer, EditorQaError> {
    if question.trim().is_empty() {
        return Err(EditorQaError::EmptyQuestion);
    }
    let workspace_id = workspace_id.map(str::trim).filter(|s| !s.is_empty());

    let role = load_editor_qa_role(&db_path)
        .await?
        .ok_or(EditorQaError::Unconfigured)?;
    if !is_role_ready(&role) {
        return Err(EditorQaError::Unconfigured);
    }

    let resolved = ResolvedAgent {
        kind: AgentRefKind::Role,
        id: role.id.clone(),
        name: role.name.clone(),
    };
    let ctx =
        materialize_single_role_read_only(Arc::clone(&db_path), secrets, None, Some(&resolved))
            .await
            .map_err(|e| match e {
                crate::CoreError::Binding(err) => EditorQaError::Binding(err),
                other => EditorQaError::Store(other.to_string()),
            })?;
    let (provider, model, overlay) = match ctx {
        SingleRoleContext::Materialized {
            provider,
            model,
            overlay,
            ..
        } => (provider, model, overlay),
        SingleRoleContext::EnvFallback { .. } => return Err(EditorQaError::Unconfigured),
    };

    // DEFAULT: no memory recall. Only an explicit user mention / toggle turns it on.
    let recalled = if explicit_recall {
        match workspace_id {
            Some(ws) => load_recalled_memories(&db_path, ws, thread_id).await?,
            None => Vec::new(),
        }
    } else {
        Vec::new()
    };

    let system_prompt = build_system_prompt(overlay.as_deref());
    let messages = build_messages(selection, question, history, &recalled, workspace_id);
    let mut req = ChatRequest::simple(&model, &system_prompt, "");
    req.messages = messages;
    if let Some(ref ov) = overlay {
        if let Some(temperature) = ov.temperature {
            req.temperature = Some(temperature);
        }
        // ADR-0049 D6: role max_tokens rides along with temperature.
        req.max_tokens = ov.max_tokens;
    }

    let response = stream_with_events(
        provider.as_ref(),
        &req,
        bus.as_ref(),
        thread_id,
        request_id,
        cancel.as_ref(),
    )
    .await?;
    let answer = response.content.trim().to_string();
    if answer.is_empty() {
        return Err(EditorQaError::Provider(
            "provider returned an empty answer".into(),
        ));
    }

    let recalled_count = recalled.len();
    let memory_saved = if let Some(ws) = workspace_id {
        save_exchange_memory(&db_path, ws, selection, question, &answer).await?;
        true
    } else {
        false
    };

    if let Some(bus) = bus.as_ref() {
        bus.publish(Event::new(
            "editor_qa.done",
            serde_json::json!({
                "sessionId": thread_id,
                "threadId": thread_id,
                "requestId": request_id,
                "answer": answer,
                "recalled": recalled_count,
                "memorySaved": memory_saved,
            }),
        ));
    }

    Ok(EditorQaAnswer {
        answer,
        recalled: recalled_count,
        memory_saved,
    })
}

async fn load_editor_qa_role(db_path: &Arc<str>) -> Result<Option<Role>, EditorQaError> {
    let path = Arc::clone(db_path);
    tokio::task::spawn_blocking(move || -> Result<Option<Role>, StoreError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        match roles::get(&db.0, EDITOR_QA_ROLE_ID) {
            Ok(role) => Ok(Some(role)),
            Err(StoreError::NotFound { .. }) => Ok(None),
            Err(error) => Err(error),
        }
    })
    .await
    .map_err(|e| EditorQaError::Store(e.to_string()))?
    .map_err(EditorQaError::from)
}

fn build_system_prompt(overlay: Option<&RoleOverlay>) -> String {
    const BASE: &str = "You are the dedicated in-editor Q&A agent for selected text. \
Answer the user's question using the selected text context and the current Q&A thread. \
Be concise, accurate, and explicit when the snippet is insufficient. \
Do not modify files, call tools, or pretend to perform actions; you only answer questions.";
    match overlay.and_then(|o| o.system_prompt.as_deref()) {
        Some(role_prompt) if !role_prompt.trim().is_empty() => {
            format!("{role_prompt}\n\n{BASE}")
        }
        _ => BASE.to_string(),
    }
}

fn build_messages(
    selection: &EditorQaSelection,
    question: &str,
    history: &[EditorQaHistoryMessage],
    recalled: &[MemoryEntry],
    workspace_id: Option<&str>,
) -> Vec<ChatMessage> {
    let mut messages = Vec::new();
    let start = history.len().saturating_sub(EDITOR_QA_MAX_HISTORY_MESSAGES);
    for msg in &history[start..] {
        let content = msg.content.trim();
        if content.is_empty() {
            continue;
        }
        if msg.role.trim().eq_ignore_ascii_case("assistant") {
            messages.push(ChatMessage::assistant(content.to_string()));
        } else {
            messages.push(ChatMessage::user(content.to_string()));
        }
    }

    let mut current = String::new();
    if !recalled.is_empty() {
        current.push_str("[Explicitly recalled editor Q&A memories]\n");
        if let Some(ws) = workspace_id {
            current.push_str(&format!("Workspace: {ws}\n"));
        }
        for entry in recalled {
            current.push_str("- ");
            current.push_str(entry.content.trim());
            current.push('\n');
        }
        current.push('\n');
    }
    current.push_str(&format_selection_context(selection));
    current.push_str("\n\nQuestion:\n");
    current.push_str(question.trim());
    messages.push(ChatMessage::user(current));
    messages
}

fn format_selection_context(selection: &EditorQaSelection) -> String {
    let mut out = String::from("[Selected text context]\n");
    out.push_str(&format!("File: {}\n", selection.file_path));
    match (selection.start_line, selection.end_line) {
        (Some(start), Some(end)) if end >= start && start > 0 => {
            out.push_str(&format!("Lines: L{start}-L{end}\n"));
        }
        (Some(start), _) if start > 0 => {
            out.push_str(&format!("Lines: L{start}\n"));
        }
        _ => {}
    }
    if let Some(language) = selection
        .language
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        out.push_str(&format!("Language: {language}\n"));
    }
    let (text, truncated) = truncate_chars(&selection.text, EDITOR_QA_SELECTION_CHAR_LIMIT);
    let fence = fence_for(&text);
    out.push_str(&fence);
    out.push_str(selection.language.as_deref().unwrap_or("text"));
    out.push('\n');
    out.push_str(&text);
    if truncated {
        out.push_str("\n... (selection truncated)");
    }
    out.push('\n');
    out.push_str(&fence);
    out
}

fn truncate_chars(text: &str, limit: usize) -> (String, bool) {
    if text.chars().count() <= limit {
        return (text.to_string(), false);
    }
    (text.chars().take(limit).collect(), true)
}

/// Picks a backtick fence longer than any run inside `text`, so a selection
/// that itself contains triple backticks cannot break out of the context block.
fn fence_for(text: &str) -> String {
    let mut max_run = 0usize;
    let mut run = 0usize;
    for ch in text.chars() {
        if ch == '`' {
            run += 1;
            max_run = max_run.max(run);
        } else {
            run = 0;
        }
    }
    "`".repeat(max_run.max(2) + 1)
}

async fn stream_with_events(
    provider: &dyn LlmProvider,
    request: &ChatRequest,
    bus: Option<&EventBus>,
    thread_id: &str,
    request_id: &str,
    cancel: Option<&CancellationToken>,
) -> Result<ChatResponse, EditorQaError> {
    let is_cli = provider.is_cli_agent();
    let overall = Duration::from_millis(if is_cli {
        EDITOR_QA_CLI_TIMEOUT_MS
    } else {
        EDITOR_QA_TIMEOUT_MS
    });
    let idle = Duration::from_millis(if is_cli {
        EDITOR_QA_CLI_IDLE_TIMEOUT_MS
    } else {
        EDITOR_QA_TIMEOUT_MS
    });
    let started = Instant::now();
    let mut stream = provider.stream(request);
    let mut collected = String::new();

    loop {
        let remaining = overall.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Err(EditorQaError::Timeout);
        }
        let wait = if is_cli {
            remaining.min(idle)
        } else {
            remaining
        };
        let next = if let Some(token) = cancel {
            tokio::select! {
                _ = token.cancelled() => return Err(EditorQaError::Cancelled),
                res = tokio::time::timeout(wait, stream.next()) => res,
            }
        } else {
            tokio::time::timeout(wait, stream.next()).await
        };
        match next {
            Err(_) => return Err(EditorQaError::Timeout),
            Ok(None) => {
                if collected.trim().is_empty() {
                    return Err(EditorQaError::Provider(
                        "stream ended without a completed response".into(),
                    ));
                }
                return Ok(ChatResponse {
                    content: collected,
                    ..ChatResponse::default()
                });
            }
            Ok(Some(Err(error))) => return Err(EditorQaError::Provider(error.to_string())),
            Ok(Some(Ok(StreamEvent::ReasoningDelta(_)))) => {}
            Ok(Some(Ok(StreamEvent::TextDelta(delta)))) => {
                if !delta.is_empty() {
                    collected.push_str(&delta);
                    publish_delta(bus, thread_id, request_id, &delta);
                }
            }
            Ok(Some(Ok(StreamEvent::Completed(response)))) => {
                if response.content.trim().is_empty() && !collected.trim().is_empty() {
                    return Ok(ChatResponse {
                        content: collected,
                        ..response
                    });
                }
                if collected.trim().is_empty() && !response.content.trim().is_empty() {
                    publish_delta(bus, thread_id, request_id, &response.content);
                }
                return Ok(response);
            }
        }
    }
}

fn publish_delta(bus: Option<&EventBus>, thread_id: &str, request_id: &str, text: &str) {
    if let Some(bus) = bus {
        bus.publish(Event::new(
            "editor_qa.delta",
            serde_json::json!({
                "sessionId": thread_id,
                "threadId": thread_id,
                "requestId": request_id,
                "text": text,
            }),
        ));
    }
}

fn editor_qa_reader(workspace_id: &str, thread_id: &str) -> MemoryReader {
    MemoryReader::role(
        workspace_id,
        format!("editor-qa:{thread_id}"),
        EDITOR_QA_ROLE_ID,
    )
}

async fn load_recalled_memories(
    db_path: &Arc<str>,
    workspace_id: &str,
    thread_id: &str,
) -> Result<Vec<MemoryEntry>, EditorQaError> {
    let path = Arc::clone(db_path);
    let ws = workspace_id.to_string();
    let reader = editor_qa_reader(&ws, thread_id);
    tokio::task::spawn_blocking(move || -> Result<Vec<MemoryEntry>, StoreError> {
        let db = Db::open(&path)?;
        let filter = MemoryFilter::for_reader(&reader);
        let rows = memory_repo::search_scoped(
            &db.0,
            None,
            Some(EDITOR_QA_TAG),
            &filter,
            EDITOR_QA_RECALL_LIMIT * 4,
        )?;
        Ok(rows
            .into_iter()
            .filter(|entry| entry.kind == EDITOR_QA_KIND)
            .take(EDITOR_QA_RECALL_LIMIT as usize)
            .collect())
    })
    .await
    .map_err(|e| EditorQaError::Store(e.to_string()))?
    .map_err(EditorQaError::from)
}

async fn save_exchange_memory(
    db_path: &Arc<str>,
    workspace_id: &str,
    selection: &EditorQaSelection,
    question: &str,
    answer: &str,
) -> Result<(), EditorQaError> {
    let path = Arc::clone(db_path);
    let workspace = workspace_id.to_string();
    let selection = selection.clone();
    let question = question.trim().to_string();
    let answer = truncate_chars(answer.trim(), 2_000).0;
    tokio::task::spawn_blocking(move || -> Result<(), StoreError> {
        let db = Db::open(&path)?;
        let now = crate::domain::now_ms();
        let mut tags = vec![
            EDITOR_QA_TAG.to_string(),
            selection.file_path.clone(),
            "editor-qa-memory".to_string(),
        ];
        if let Some(language) = selection.language.as_deref() {
            if !language.trim().is_empty() {
                tags.push(language.to_string());
            }
        }
        let content = format!(
            "Q: {question}\nA: {answer}\nSource: {}",
            selection_location(&selection)
        );
        let entry = MemoryEntry {
            id: crate::domain::new_id(),
            content,
            source_session_id: None,
            tags,
            kind: EDITOR_QA_KIND.to_string(),
            user_profile: false,
            created_at: now,
            updated_at: now,
            role_id: Some(EDITOR_QA_ROLE_ID.to_string()),
            layer: "episodic".to_string(),
            valid_from: now,
            valid_to: None,
            scope: MemoryScope::Project,
            workspace_id: Some(workspace),
            session_id: None,
            origin_memory_id: None,
            grant_id: None,
            last_recalled_at: None,
            invalidated_at: None,
        };
        memory_repo::insert(&db.0, &entry)
    })
    .await
    .map_err(|e| EditorQaError::Store(e.to_string()))?
    .map_err(EditorQaError::from)
}

fn selection_location(selection: &EditorQaSelection) -> String {
    match (selection.start_line, selection.end_line) {
        (Some(start), Some(end)) if end >= start => {
            format!("{} (L{start}-L{end})", selection.file_path)
        }
        (Some(start), _) => format!("{} (L{start})", selection.file_path),
        _ => selection.file_path.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::repos::memory as memory_repo;

    fn temp_db() -> (tempfile::TempDir, Arc<str>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path: Arc<str> =
            Arc::from(dir.path().join("test.sqlite").to_string_lossy().to_string());
        let db = Db::open(&path).expect("open");
        migrations::run(&db.0).expect("migrations");
        (dir, path)
    }

    fn selection(text: &str) -> EditorQaSelection {
        EditorQaSelection {
            file_path: "src/demo.ts".into(),
            language: Some("typescript".into()),
            start_line: Some(3),
            end_line: Some(5),
            text: text.into(),
        }
    }

    #[test]
    fn hidden_role_constants_cover_steward_and_editor_qa() {
        assert!(is_hidden_infrastructure_role(EDITOR_QA_ROLE_ID));
        assert!(is_hidden_infrastructure_role(
            crate::steward::settings::STEWARD_MAIN_ROLE_ID
        ));
        assert!(!is_hidden_infrastructure_role("role_frontend"));
    }

    #[test]
    fn fence_for_handles_backticks_inside_selection() {
        assert_eq!(fence_for("plain"), "```");
        assert_eq!(fence_for("a ``` block"), "````");
        assert_eq!(fence_for("````"), "`````");
    }

    #[test]
    fn build_messages_includes_context_history_and_only_passed_recall() {
        let sel = selection("let x = 1;");
        let history = vec![
            EditorQaHistoryMessage {
                role: "user".into(),
                content: "what is x?".into(),
            },
            EditorQaHistoryMessage {
                role: "assistant".into(),
                content: "x is one.".into(),
            },
        ];
        let no_recall = build_messages(&sel, "explain?", &history, &[], Some("ws1"));
        assert_eq!(no_recall.len(), 3);
        assert!(no_recall[2].content.contains("[Selected text context]"));
        assert!(no_recall[2].content.contains("File: src/demo.ts"));
        assert!(no_recall[2].content.contains("Lines: L3-L5"));
        assert!(!no_recall[2].content.contains("Explicitly recalled"));

        let recalled = vec![MemoryEntry {
            id: "m1".into(),
            content: "old answer".into(),
            source_session_id: None,
            tags: vec![EDITOR_QA_TAG.into()],
            kind: EDITOR_QA_KIND.into(),
            user_profile: false,
            created_at: 1,
            updated_at: 1,
            role_id: Some(EDITOR_QA_ROLE_ID.into()),
            layer: "episodic".into(),
            valid_from: 1,
            valid_to: None,
            scope: MemoryScope::Project,
            workspace_id: Some("ws1".into()),
            session_id: None,
            origin_memory_id: None,
            grant_id: None,
            last_recalled_at: None,
            invalidated_at: None,
        }];
        let with_recall = build_messages(&sel, "recall?", &history, &recalled, Some("ws1"));
        assert!(with_recall[2].content.contains("Explicitly recalled"));
        assert!(with_recall[2].content.contains("old answer"));
    }

    #[tokio::test]
    async fn saved_memory_is_role_private_and_requires_explicit_load() {
        let (_dir, path) = temp_db();
        let sel = selection("let x = 1;");
        save_exchange_memory(&path, "ws1", &sel, "what is x?", "x is one.")
            .await
            .expect("save");

        // Role-private: another role in the same workspace cannot recall it.
        let other = MemoryReader::role("ws1", "sess-1", "role_frontend");
        let other_filter = MemoryFilter::for_reader(&other);
        let other_hits = {
            let p = Arc::clone(&path);
            tokio::task::spawn_blocking(move || {
                let db = Db::open(&p).expect("open");
                memory_repo::search_scoped(&db.0, None, Some(EDITOR_QA_TAG), &other_filter, 10)
                    .expect("search")
            })
            .await
            .expect("join")
        };
        assert!(other_hits.is_empty());

        // Editor Q&A role can explicitly load its own project rows.
        let hits = load_recalled_memories(&path, "ws1", "thread-1")
            .await
            .expect("recall");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].kind, EDITOR_QA_KIND);
        assert!(hits[0].content.contains("what is x?"));
        assert_eq!(hits[0].workspace_id.as_deref(), Some("ws1"));
        assert_eq!(hits[0].role_id.as_deref(), Some(EDITOR_QA_ROLE_ID));
        assert_eq!(hits[0].scope, MemoryScope::Project);
        assert!(hits[0].session_id.is_none());
    }

    #[test]
    fn migration_seeds_hidden_editor_qa_role() {
        let (_dir, path) = temp_db();
        let db = Db::open(&path).expect("open");
        let role = roles::get(&db.0, EDITOR_QA_ROLE_ID).expect("seeded role");
        assert_eq!(role.name, "Editor QA: Main");
        assert!(role.builtin);
        assert!(!is_role_ready(&role));
    }
}
