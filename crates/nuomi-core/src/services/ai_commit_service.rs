//! AI-assisted commit message generation service.
//!
//! Stateless orchestrator: collects staged diff + recent commit history,
//! resolves the selected (or default) RoleAgent, calls the LLM provider,
//! and returns a suggested commit message. Does NOT execute `git commit`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::StreamExt;
use rusqlite::Connection;
use tokio_util::sync::CancellationToken;

use crate::domain::AgentRefKind;
use crate::providers::{
    ChatRequest, ChatResponse, LlmProvider, ProviderError, SecretStore, StreamEvent,
};
use crate::services::{
    is_role_ready, materialize_single_role_read_only, GitService, ResolvedAgent, RoleOverlay,
    SingleRoleContext,
};
use crate::store::repos::{agent_profiles, roles, settings};
use crate::store::StoreError;
use crate::CoreError;

/// Setting key for the default RoleAgent used by AI commit generation.
/// Decoupled from `conversation.default_agent` to avoid cross-contamination.
pub const AI_COMMIT_DEFAULT_AGENT_KEY: &str = "ai_commit.default_agent";

/// Maximum diff text length (characters) sent to the AI; longer diffs are
/// hard-truncated and flagged with `truncated = true`.
pub const AI_COMMIT_DIFF_LIMIT: usize = 20000;

/// Overall timeout (ms) for a non-CLI provider. Large diffs and reasoning
/// models routinely exceed the old 15s budget.
pub const AI_COMMIT_TIMEOUT_MS: u64 = 120_000;

/// Overall timeout (ms) for a CLI agent turn. A CLI invocation includes
/// process startup, model latency and possibly tool calls, so it needs a
/// much larger budget than an HTTP completion.
pub const AI_COMMIT_CLI_TIMEOUT_MS: u64 = 300_000;

/// Idle timeout (ms) for CLI agents. Tool execution can leave gaps in the
/// output stream, so the CLI idle window is wider; HTTP providers use the
/// overall budget only (their wire path stays non-streaming).
pub const AI_COMMIT_CLI_IDLE_TIMEOUT_MS: u64 = 120_000;

/// Optional settings override for the overall timeout
/// (`ai_commit.timeout_ms`). Values below 5s are ignored.
pub const AI_COMMIT_TIMEOUT_KEY: &str = "ai_commit.timeout_ms";

/// Windows command lines are capped near 32k UTF-16 units. When a CLI
/// profile carries `{prompt}` in argv, the whole diff becomes one argument;
/// this conservative cap leaves room for the system/history/role prompt.
pub const AI_COMMIT_CLI_ARGV_DIFF_LIMIT: usize = 12_000;

/// Number of recent commit subjects used as style reference.
pub const AI_COMMIT_HISTORY_LIMIT: u32 = 10;

/// Errors specific to AI commit generation. Business-flow errors use static
/// codes (`ai_commit.*`) for IpcError mapping; infrastructure errors are
/// wrapped via `Core`.
#[derive(Debug, thiserror::Error)]
pub enum AiCommitError {
    #[error(transparent)]
    Core(#[from] CoreError),
    #[error("task join error: {0}")]
    Join(#[from] tokio::task::JoinError),
    #[error("no staged changes")]
    NoStagedChanges,
    #[error("agent unavailable: {0}")]
    AgentUnavailable(String),
    #[error("generation failed: {0}")]
    GenerationFailed(String),
    #[error("AI returned empty result")]
    EmptyResult,
    #[error("generation timed out after {0}ms")]
    Timeout(u64),
    #[error("generation cancelled")]
    Cancelled,
}

impl From<crate::services::GitError> for AiCommitError {
    fn from(e: crate::services::GitError) -> Self {
        Self::Core(CoreError::from(e))
    }
}

impl From<StoreError> for AiCommitError {
    fn from(e: StoreError) -> Self {
        Self::Core(CoreError::from(e))
    }
}

/// A selectable RoleAgent option for commit generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitAgentOption {
    pub kind: AgentRefKind,
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

/// The result of an AI commit generation request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiCommitResult {
    pub message: String,
    pub truncated: bool,
    pub agent_name: String,
    pub elapsed_ms: u64,
}

/// Lists all RoleAgents available for commit generation.
///
/// Source = enabled AgentProfiles ∪ usable Roles (non-ephemeral and ready).
/// The entry matching `ai_commit.default_agent` is flagged `is_default = true`.
pub fn list_commit_agents(conn: &Connection) -> Result<Vec<CommitAgentOption>, StoreError> {
    let mut options = Vec::new();

    let roles_list = roles::list(conn)?;
    for role in roles_list {
        if !role.ephemeral
            && is_role_ready(&role)
            && !crate::services::is_hidden_infrastructure_role(&role.id)
        {
            options.push(CommitAgentOption {
                kind: AgentRefKind::Role,
                id: role.id,
                name: role.name,
                is_default: false,
            });
        }
    }

    let profiles = agent_profiles::list(conn)?;
    for profile in profiles {
        if profile.enabled {
            options.push(CommitAgentOption {
                kind: AgentRefKind::Cli,
                id: profile.id,
                name: profile.name,
                is_default: false,
            });
        }
    }

    options.sort_by(|a, b| a.name.cmp(&b.name));

    if let Some(default) = settings::get(conn, AI_COMMIT_DEFAULT_AGENT_KEY)? {
        if let Some((kind, id)) = parse_agent_ref(&default) {
            for opt in &mut options {
                if opt.kind == kind && opt.id == id {
                    opt.is_default = true;
                    break;
                }
            }
        }
    }

    Ok(options)
}

/// Generates a commit message from the staged diff using the selected
/// (or default) RoleAgent.
///
/// Orchestrates: staged-check → diff-staged → truncate → log(10) →
/// resolve-agent → materialize → stream with idle/overall budget → validate.
pub async fn generate(
    role_agent: Option<(AgentRefKind, String)>,
    db_path: Arc<str>,
    secrets: Arc<dyn SecretStore>,
    cwd: Option<PathBuf>,
    git: &GitService,
    cancel: Option<CancellationToken>,
) -> Result<AiCommitResult, AiCommitError> {
    let status = git.status().await?;
    let has_staged = status.iter().any(|s| s.index_status != ' ');
    if !has_staged {
        return Err(AiCommitError::NoStagedChanges);
    }

    let diff = git.diff_staged().await?;
    let (diff_content, truncated) = truncate_diff(&diff);

    let history = git.log(AI_COMMIT_HISTORY_LIMIT).await?;
    let history_samples: Vec<&str> = history.iter().map(|c| c.subject.as_str()).collect();

    let context = resolve_context(&db_path, role_agent).await?;
    let resolved = context.agent;

    let agent_display_name = resolved
        .as_ref()
        .map(|r| r.name.clone())
        .unwrap_or_default();

    let ctx = materialize_single_role_read_only(db_path, secrets, cwd, resolved.as_ref()).await?;
    let (provider, model, overlay) = match ctx {
        SingleRoleContext::Materialized {
            provider,
            model,
            overlay,
            ..
        } => (provider, model, overlay),
        SingleRoleContext::EnvFallback { .. } => {
            tracing::warn!(
                agent = %agent_display_name,
                "ai_commit: EnvFallback — no provider available"
            );
            return Err(AiCommitError::AgentUnavailable(
                "no provider configured for the selected agent".into(),
            ));
        }
    };

    let is_cli = provider.is_cli_agent();
    let (diff_content, truncated) = apply_cli_argv_budget(diff_content, truncated, is_cli);

    let system_prompt = build_system_prompt(overlay.as_deref());
    let user_prompt = build_user_prompt(&diff_content, &history_samples);
    let mut req = ChatRequest::simple(&model, &system_prompt, &user_prompt);
    if let Some(ref ov) = overlay {
        if let Some(t) = ov.temperature {
            req.temperature = Some(t);
        }
        // ADR-0049 D6: role max_tokens rides along with temperature.
        req.max_tokens = ov.max_tokens;
    }

    let timeout_ms = timeout_budget(is_cli, context.timeout_override_ms);
    let idle_ms = if is_cli {
        AI_COMMIT_CLI_IDLE_TIMEOUT_MS
    } else {
        0
    };

    let start = Instant::now();
    let outcome = complete_with_budget(
        provider.as_ref(),
        &req,
        Duration::from_millis(timeout_ms),
        Duration::from_millis(idle_ms),
        cancel.as_ref(),
    )
    .await;

    match outcome {
        Err(CompleteFailure::Timeout(elapsed_ms)) => {
            tracing::warn!(
                agent = %agent_display_name,
                diff_chars = diff.len(),
                truncated,
                elapsed_ms,
                timeout_ms,
                idle_ms,
                is_cli,
                "ai_commit: timed out"
            );
            Err(AiCommitError::Timeout(elapsed_ms))
        }
        Err(CompleteFailure::Cancelled) => {
            tracing::info!(
                agent = %agent_display_name,
                diff_chars = diff.len(),
                truncated,
                "ai_commit: cancelled"
            );
            Err(AiCommitError::Cancelled)
        }
        Err(CompleteFailure::Provider(e)) => {
            tracing::warn!(
                agent = %agent_display_name,
                diff_chars = diff.len(),
                truncated,
                error = %e,
                "ai_commit: provider error"
            );
            Err(AiCommitError::GenerationFailed(e.to_string()))
        }
        Ok(response) => {
            let elapsed_ms = start.elapsed().as_millis() as u64;
            let message = response.content.trim().to_string();
            if message.is_empty() {
                tracing::warn!(
                    agent = %agent_display_name,
                    diff_chars = diff.len(),
                    truncated,
                    elapsed_ms,
                    "ai_commit: empty result"
                );
                return Err(AiCommitError::EmptyResult);
            }

            tracing::info!(
                agent = %agent_display_name,
                diff_chars = diff.len(),
                truncated,
                elapsed_ms,
                is_cli,
                "ai_commit: generation succeeded"
            );

            Ok(AiCommitResult {
                message,
                truncated,
                agent_name: agent_display_name,
                elapsed_ms,
            })
        }
    }
}

// ---- helpers ----

fn truncate_diff(diff: &str) -> (String, bool) {
    if diff.chars().count() > AI_COMMIT_DIFF_LIMIT {
        let truncated: String = diff.chars().take(AI_COMMIT_DIFF_LIMIT).collect();
        (truncated, true)
    } else {
        (diff.to_string(), false)
    }
}

/// Windows CLI profiles that carry `{prompt}` in argv put the whole diff into
/// one command-line argument. Re-truncate to the argv-safe budget so the
/// spawn cannot fail with a 32k command-line overflow. HTTP providers and
/// non-Windows platforms keep the full diff budget.
fn apply_cli_argv_budget(diff: String, truncated: bool, is_cli: bool) -> (String, bool) {
    if !is_cli || !cfg!(windows) || diff.chars().count() <= AI_COMMIT_CLI_ARGV_DIFF_LIMIT {
        return (diff, truncated);
    }
    (
        diff.chars().take(AI_COMMIT_CLI_ARGV_DIFF_LIMIT).collect(),
        true,
    )
}

fn build_system_prompt(overlay: Option<&RoleOverlay>) -> String {
    let base = "You are a commit message generator. Based on the staged diff \
                and recent commit history, generate a concise commit message \
                following the team's conventions (type prefix + concise subject \
                line + optional body). Output ONLY the commit message itself, \
                nothing else.";

    if let Some(ov) = overlay {
        if let Some(ref role_prompt) = ov.system_prompt {
            return format!("{role_prompt}\n\n{base}");
        }
    }
    base.to_string()
}

fn build_user_prompt(diff: &str, history: &[&str]) -> String {
    let mut prompt = String::new();

    if !history.is_empty() {
        prompt.push_str("Recent commit messages (for style reference):\n");
        for subject in history {
            prompt.push_str("  - ");
            prompt.push_str(subject);
            prompt.push('\n');
        }
        prompt.push('\n');
    }

    prompt.push_str("Staged diff:\n");
    prompt.push_str(diff);

    prompt
}

fn parse_agent_ref(s: &str) -> Option<(AgentRefKind, String)> {
    s.strip_prefix("cli:")
        .map(|id| (AgentRefKind::Cli, id.to_string()))
        .or_else(|| {
            s.strip_prefix("role:")
                .map(|id| (AgentRefKind::Role, id.to_string()))
        })
}

/// Overall budget for one generation: an explicit settings override wins,
/// otherwise CLI agents get the larger turn budget.
fn timeout_budget(is_cli: bool, override_ms: Option<u64>) -> u64 {
    override_ms.unwrap_or(if is_cli {
        AI_COMMIT_CLI_TIMEOUT_MS
    } else {
        AI_COMMIT_TIMEOUT_MS
    })
}

/// Failure modes of the streaming completion helper.
enum CompleteFailure {
    /// The overall or idle budget expired; carries the actual elapsed ms.
    Timeout(u64),
    Cancelled,
    Provider(ProviderError),
}

/// Drains the provider stream under an overall budget and an idle budget,
/// and honours a cancellation token. A CLI agent emits text deltas while it
/// works, so idle progress keeps a healthy long turn alive; a silent stream
/// is aborted without waiting for the full CLI budget.
async fn complete_with_budget(
    provider: &dyn LlmProvider,
    request: &ChatRequest,
    overall: Duration,
    idle: Duration,
    cancel: Option<&CancellationToken>,
) -> Result<ChatResponse, CompleteFailure> {
    if !provider.is_cli_agent() {
        // HTTP providers keep the non-streaming wire path; the overall
        // budget is the only control they need (and some compatible
        // endpoints do not support SSE).
        let started = Instant::now();
        let call = provider.complete(request);
        let result = if let Some(token) = cancel {
            tokio::select! {
                _ = token.cancelled() => return Err(CompleteFailure::Cancelled),
                res = tokio::time::timeout(overall, call) => res,
            }
        } else {
            tokio::time::timeout(overall, call).await
        };
        return match result {
            Err(_) => Err(CompleteFailure::Timeout(elapsed_ms(started))),
            Ok(Err(error)) => Err(CompleteFailure::Provider(error)),
            Ok(Ok(response)) => Ok(response),
        };
    }

    let started = Instant::now();
    let mut stream = provider.stream(request);
    let mut collected = String::new();

    loop {
        let remaining = overall.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Err(CompleteFailure::Timeout(elapsed_ms(started)));
        }
        let wait = remaining.min(idle);
        let next = if let Some(token) = cancel {
            tokio::select! {
                _ = token.cancelled() => return Err(CompleteFailure::Cancelled),
                event = tokio::time::timeout(wait, stream.next()) => event,
            }
        } else {
            tokio::time::timeout(wait, stream.next()).await
        };

        match next {
            Err(_) => return Err(CompleteFailure::Timeout(elapsed_ms(started))),
            Ok(None) => {
                return Err(CompleteFailure::Provider(ProviderError::Protocol {
                    provider: "ai-commit",
                    message: "stream ended without a completed response".into(),
                }))
            }
            Ok(Some(Err(error))) => return Err(CompleteFailure::Provider(error)),
            Ok(Some(Ok(StreamEvent::TextDelta(delta)))) => collected.push_str(&delta),
            Ok(Some(Ok(StreamEvent::ReasoningDelta(_)))) => {}
            Ok(Some(Ok(StreamEvent::Completed(response)))) => {
                // Some adapters deliver the final text only as deltas; fall
                // back to the accumulator when the terminal record is empty.
                if response.content.trim().is_empty() && !collected.trim().is_empty() {
                    return Ok(ChatResponse {
                        content: collected,
                        ..response
                    });
                }
                return Ok(response);
            }
        }
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis() as u64
}

/// Result of resolving the selected/default agent plus the optional timeout
/// override read from settings.
struct ResolvedContext {
    agent: Option<ResolvedAgent>,
    timeout_override_ms: Option<u64>,
}

async fn resolve_context(
    db_path: &Arc<str>,
    role_agent: Option<(AgentRefKind, String)>,
) -> Result<ResolvedContext, AiCommitError> {
    let db_path = db_path.clone();
    tokio::task::spawn_blocking(move || -> Result<ResolvedContext, AiCommitError> {
        let db = crate::store::Db::open(&db_path)?;
        crate::store::migrations::run(&db.0)?;
        let conn = &db.0;

        let timeout_override_ms = settings::get(conn, AI_COMMIT_TIMEOUT_KEY)?
            .and_then(|raw| raw.trim().parse::<u64>().ok())
            .filter(|ms| *ms >= 5_000);

        if let Some((kind, id)) = role_agent {
            return match resolve_ref(conn, kind, &id) {
                Some(agent) => Ok(ResolvedContext {
                    agent: Some(agent),
                    timeout_override_ms,
                }),
                // An explicit selection that no longer resolves must not
                // silently fall back to the default provider: the user would
                // get a message from a different model than the UI shows.
                None => Err(AiCommitError::AgentUnavailable(format!(
                    "{}:{id}",
                    kind.as_str()
                ))),
            };
        }

        if let Some(default) = settings::get(conn, AI_COMMIT_DEFAULT_AGENT_KEY)? {
            if let Some((kind, id)) = parse_agent_ref(&default) {
                if let Some(agent) = resolve_ref(conn, kind, &id) {
                    return Ok(ResolvedContext {
                        agent: Some(agent),
                        timeout_override_ms,
                    });
                }
            }
        }

        Ok(ResolvedContext {
            agent: None,
            timeout_override_ms,
        })
    })
    .await?
}

fn resolve_ref(conn: &Connection, kind: AgentRefKind, id: &str) -> Option<ResolvedAgent> {
    match kind {
        AgentRefKind::Cli => match agent_profiles::get(conn, id) {
            Ok(profile) if profile.enabled => Some(ResolvedAgent {
                kind: AgentRefKind::Cli,
                id: profile.id,
                name: profile.name,
            }),
            _ => None,
        },
        AgentRefKind::Role => match roles::get(conn, id) {
            Ok(role)
                if !role.ephemeral
                    && is_role_ready(&role)
                    && !crate::services::is_hidden_infrastructure_role(&role.id) =>
            {
                Some(ResolvedAgent {
                    kind: AgentRefKind::Role,
                    id: role.id,
                    name: role.name,
                })
            }
            _ => None,
        },
    }
}

/// Sets the default RoleAgent for commit generation (`ai_commit.default_agent`).
pub fn set_default_agent(
    conn: &Connection,
    kind: AgentRefKind,
    id: &str,
) -> Result<(), StoreError> {
    let value = format!("{}:{id}", kind.as_str());
    settings::set(conn, AI_COMMIT_DEFAULT_AGENT_KEY, &value)
}

/// Reads the default RoleAgent setting for commit generation.
pub fn get_default_agent(conn: &Connection) -> Result<Option<(AgentRefKind, String)>, StoreError> {
    let value = settings::get(conn, AI_COMMIT_DEFAULT_AGENT_KEY)?;
    Ok(value.as_deref().and_then(parse_agent_ref))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_diff_under_limit() {
        let diff = "short diff";
        let (result, truncated) = truncate_diff(diff);
        assert_eq!(result, diff);
        assert!(!truncated);
    }

    #[test]
    fn truncate_diff_over_limit() {
        let diff: String = "x".repeat(AI_COMMIT_DIFF_LIMIT + 100);
        let (result, truncated) = truncate_diff(&diff);
        assert_eq!(result.chars().count(), AI_COMMIT_DIFF_LIMIT);
        assert!(truncated);
    }

    #[test]
    fn truncate_diff_at_exact_limit() {
        let diff: String = "x".repeat(AI_COMMIT_DIFF_LIMIT);
        let (result, truncated) = truncate_diff(&diff);
        assert_eq!(result.chars().count(), AI_COMMIT_DIFF_LIMIT);
        assert!(!truncated);
    }

    #[test]
    fn cli_argv_budget_truncates_only_on_windows_cli() {
        let big: String = "x".repeat(AI_COMMIT_CLI_ARGV_DIFF_LIMIT + 10);

        let (http, http_truncated) = apply_cli_argv_budget(big.clone(), false, false);
        assert_eq!(http, big);
        assert!(!http_truncated);

        let (cli, cli_truncated) = apply_cli_argv_budget(big.clone(), false, true);
        #[cfg(windows)]
        {
            assert_eq!(cli.chars().count(), AI_COMMIT_CLI_ARGV_DIFF_LIMIT);
            assert!(cli_truncated);
        }
        #[cfg(not(windows))]
        {
            assert_eq!(cli, big);
            assert!(!cli_truncated);
        }
    }

    #[test]
    fn parse_agent_ref_cli() {
        let result = parse_agent_ref("cli:abc123");
        assert_eq!(result, Some((AgentRefKind::Cli, "abc123".to_string())));
    }

    #[test]
    fn parse_agent_ref_role() {
        let result = parse_agent_ref("role:def456");
        assert_eq!(result, Some((AgentRefKind::Role, "def456".to_string())));
    }

    #[test]
    fn parse_agent_ref_invalid() {
        assert_eq!(parse_agent_ref("invalid"), None);
        assert_eq!(parse_agent_ref(""), None);
    }

    #[test]
    fn timeout_budget_prefers_settings_override() {
        assert_eq!(timeout_budget(true, Some(42_000)), 42_000);
        assert_eq!(timeout_budget(false, Some(42_000)), 42_000);
    }

    #[test]
    fn timeout_budget_defaults_by_provider_kind() {
        assert_eq!(timeout_budget(false, None), AI_COMMIT_TIMEOUT_MS);
        assert_eq!(timeout_budget(true, None), AI_COMMIT_CLI_TIMEOUT_MS);
    }

    #[test]
    fn build_system_prompt_without_overlay() {
        let prompt = build_system_prompt(None);
        assert!(prompt.contains("commit message generator"));
    }

    #[test]
    fn build_system_prompt_with_overlay() {
        let overlay = RoleOverlay {
            system_prompt: Some("You are a senior Rust engineer.".into()),
            temperature: None,
            max_tokens: None,
            tool_allowlist: Vec::new(),
            role_id: None,
            memory_config: None,
        };
        let prompt = build_system_prompt(Some(&overlay));
        assert!(prompt.starts_with("You are a senior Rust engineer."));
        assert!(prompt.contains("commit message generator"));
    }

    #[test]
    fn build_user_prompt_with_history() {
        let history = vec!["feat: add login", "fix: crash on startup"];
        let prompt = build_user_prompt("diff content", &history);
        assert!(prompt.contains("Recent commit messages"));
        assert!(prompt.contains("feat: add login"));
        assert!(prompt.contains("fix: crash on startup"));
        assert!(prompt.contains("Staged diff:"));
        assert!(prompt.contains("diff content"));
    }

    #[test]
    fn build_user_prompt_without_history() {
        let prompt = build_user_prompt("diff content", &[]);
        assert!(!prompt.contains("Recent commit messages"));
        assert!(prompt.contains("Staged diff:"));
        assert!(prompt.contains("diff content"));
    }
}
