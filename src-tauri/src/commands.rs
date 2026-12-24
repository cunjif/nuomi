//! All IPC commands, grouped by surface. Thin validation + forwarding only.
//!
//! Every command: `#[tauri::command] #[specta::specta]`, returns
//! `Result<T, IpcError>`, snake_case verb naming (ipc-contract rules).
//! The `#[tauri::command]`/invoke wiring is applied in `lib.rs`; the inner
//! `impl_*` free functions are testable without a Tauri runtime.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use tauri::{Emitter, Manager};

use nuomi_core::domain::run_state::{ApprovalOutcome, RunEvent};
use nuomi_core::domain::{
    AgentProfile, AgentRefKind, CliFlavor, ConversationKind, EventRecord, Integration,
    IntegrationKind, Proposal, ProposalStatus, ProviderConfig, ProviderProtocol, Role, RunState,
    Schedule, ScheduleSessionMode, ScheduleTargetKind, Session, SessionCliHandle, Task, TaskStatus,
    Team, TeamTopology, WhiteBoardNote,
};
use nuomi_core::evolution::research::{
    online_authorized as core_online_authorized, set_online_authorized,
};
use nuomi_core::integrations::OutboundSink;
use nuomi_core::orchestrator::OrchestratorError;
use nuomi_core::plugins::approval_gate;
use nuomi_core::plugins::LoopRunResult;
use nuomi_core::services::capability_router::RouteOutcome;
use nuomi_core::services::parse_schedule;
use nuomi_core::services::{
    check_provider_refs, check_role_refs, delete_and_nullify_provider_refs,
    delete_and_nullify_role_refs, detect_missing_provider, emit_env_fallback,
    emit_materialize_warnings, emit_materialized, emit_param_conflict, emit_provider_missing,
    emit_role_applied, materialize_single_role, resolve_participants, run_team as core_run_team,
    MissingProviderHint, ResolvedAgent, SingleRoleContext, TeamRunOutcome,
};
use nuomi_core::services::{GitService, SeedReport};
use nuomi_core::store::{migrations, repos, Db, StoreError};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::{ChildStderr, ChildStdout};
use tokio_util::sync::CancellationToken;

use crate::ipc_error::IpcError;
use crate::state::{join_err, AppState};

/// Returns the currently focused workspace id, if any. Used to bind runs to
/// their workspace context for parallel-run isolation (task 7.1).
fn focused_workspace_id(db_path: &str) -> Option<String> {
    let db = Db::open(db_path).ok()?;
    migrations::run(&db.0).ok()?;
    repos::workspace_open_state::find_focused(&db.0)
        .ok()?
        .map(|r| r.workspace_id)
}

/// The registered workspace root a session belongs to (ADR-0050). Returns
/// `None` for legacy `__migrated__` rows or unregistered workspace ids so
/// callers can fall back to the focused workspace.
fn session_workspace_root(
    conn: &rusqlite::Connection,
    session_id: &str,
) -> Option<std::path::PathBuf> {
    let ws_id = repos::sessions::workspace_id_of(conn, session_id).ok()?;
    if ws_id == "__migrated__" {
        return None;
    }
    let ws = repos::workspaces::find_by_id(conn, &ws_id).ok().flatten()?;
    Some(std::path::PathBuf::from(ws.root_path))
}

/// Workspace id for a team run: the session's own registered workspace,
/// falling back to the focused workspace for legacy/unregistered rows.
fn session_team_workspace_id(db_path: &str, session_id: &str) -> Option<String> {
    if let Ok(db) = Db::open(db_path) {
        if let Ok(ws_id) = repos::sessions::workspace_id_of(&db.0, session_id) {
            if ws_id != "__migrated__"
                && matches!(repos::workspaces::find_by_id(&db.0, &ws_id), Ok(Some(_)))
            {
                return Some(ws_id);
            }
        }
    }
    focused_workspace_id(db_path)
}

// ---------- sessions / chat ----------

pub async fn impl_create_session(state: &AppState) -> Result<SessionDto, IpcError> {
    let id = state.kernel.new_session().await?;
    let now = now_ms();
    Ok(SessionDto {
        id,
        title: nuomi_core::facade::DEFAULT_SESSION_TITLE.into(),
        created_at: now,
        updated_at: now,
    })
}

pub async fn impl_list_sessions(state: &AppState) -> Result<Vec<SessionDto>, IpcError> {
    Ok(state
        .kernel
        .list_sessions()
        .await?
        .into_iter()
        .map(|s| SessionDto {
            id: s.id,
            title: s.title,
            created_at: s.created_at,
            updated_at: s.updated_at,
        })
        .collect())
}

pub async fn impl_resume_session(state: &AppState, session_id: String) -> Result<(), IpcError> {
    state.kernel.resume(&session_id).await?;
    Ok(())
}

/// Cursor-paginated history for gap recovery (`afterSeq = 0` → full replay).
pub async fn impl_list_events(
    state: &AppState,
    session_id: String,
    after_seq: i64,
) -> Result<Vec<EventDto>, IpcError> {
    let path = state.db_path.clone();
    let records = tokio::task::spawn_blocking(move || -> Result<Vec<EventRecord>, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        repos::sessions::get(&db.0, &session_id)?;
        Ok(repos::events::list_by_aggregate(
            &db.0,
            "session",
            &session_id,
            Some(after_seq),
        )?)
    })
    .await??;
    Ok(records.into_iter().map(EventDto::from).collect())
}

/// Persists the CLI Agent's own session id back to `session_cli_handles`
/// (ADR 0012 D8). Called after each conversation turn; no-op when the
/// provider was not a CLI agent or did not report a session id.
#[allow(clippy::type_complexity)]
async fn upsert_cli_handle(
    db_path: &str,
    session_id: &str,
    cli_handle: &Option<(String, Option<String>, Option<String>, Option<usize>)>,
    result: &LoopRunResult,
) -> Result<(), IpcError> {
    let Some((role_agent_id, agent_profile_id, _, _)) = cli_handle else {
        return Ok(());
    };
    let Some(ref cli_session_id) = result.cli_session_id else {
        return Ok(());
    };
    let sid = session_id.to_string();
    let role_id = role_agent_id.clone();
    let profile_id = agent_profile_id.clone().unwrap_or_default();
    let cli_id = cli_session_id.clone();
    let path = db_path.to_string();
    tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        repos::session_cli_handles::upsert(
            &db.0,
            &SessionCliHandle {
                session_id: sid,
                role_agent_id: role_id,
                agent_profile_id: profile_id,
                cli_session_id: Some(cli_id),
                updated_at: now_ms(),
            },
        )?;
        Ok(())
    })
    .await
    .map_err(join_err)??;
    Ok(())
}

/// Runs one conversation turn against an explicit session: history is
/// loaded from (and persisted to) that session, so two conversations can
/// run concurrently and a message never lands in the wrong transcript.
///
/// The run registers a cooperative cancellation token under its session id
/// so `/stop` and the background tray can abort it; the loop returns at the
/// next step boundary and whatever it produced is persisted.
#[allow(clippy::type_complexity)]
pub async fn run_conversation_turn(
    state: &AppState,
    session_id: &str,
    text: &str,
    quoted_event_seq: Option<i64>,
) -> Result<RunResultDto, IpcError> {
    if session_id.trim().is_empty() {
        return Err(IpcError::new(
            "session.invalid_id",
            "session id must not be empty",
        ));
    }
    let token = state.session_cancels.begin(session_id);

    let quoted_excerpt: Option<String> = match quoted_event_seq {
        Some(seq) => {
            let db_path = state.db_path.clone();
            let sid = session_id.to_string();
            tokio::task::spawn_blocking(move || -> Result<Option<String>, StoreError> {
                let db = Db::open(&db_path)?;
                let events =
                    repos::events::list_by_aggregate(&db.0, "session", &sid, Some(seq - 1))?;
                Ok(events
                    .into_iter()
                    .find(|e| e.seq == seq && e.kind == "message")
                    .and_then(|e| {
                        e.payload
                            .get("content")
                            .and_then(|c| c.as_str())
                            .map(|s| s.chars().take(80).collect())
                    }))
            })
            .await
            .map_err(join_err)??
        }
        None => None,
    };

    // Dispatch based on team_id (D1 / D3). Wrapped in a block so that
    // `finish` is always called — even on error paths (`?` inside the block
    // returns from the block, not the function).
    let result = {
        // Load session row + resolve participants (ADR 0013: multi-participant
        // group chat). Wrapped in a block so that `finish` is always called.
        let db_path = state.db_path.clone();
        let sid_load = session_id.to_string();
        let (session, participants, missing_hint, cli_handle) =
            tokio::task::spawn_blocking(
                move || -> Result<
                    (
                        Session,
                        Vec<ResolvedAgent>,
                        Option<MissingProviderHint>,
                        Option<(String, Option<String>, Option<String>, Option<usize>)>,
                    ),
                    IpcError,
                > {
                    let db = Db::open(&db_path)?;
                    let session = repos::sessions::get(&db.0, &sid_load)
                        .map_err(|_| IpcError::new("session.not_found", "session not found"))?;
                    let participants =
                        resolve_participants(&db.0, &session.id).ok().unwrap_or_default();
                    tracing::info!(
                        session_id = %sid_load,
                        count = participants.len(),
                        ids = ?participants.iter().map(|p| (&p.kind, &p.id)).collect::<Vec<_>>(),
                        "resolved participants",
                    );
                    let resolved = participants.first().cloned();
                    // Detect missing provider for Role-bound agents (AC6 runtime).
                    let missing_hint = match &resolved {
                        Some(r) if matches!(r.kind, AgentRefKind::Role) => {
                            repos::roles::get(&db.0, &r.id)
                                .ok()
                                .and_then(|role| detect_missing_provider(&role))
                        }
                        _ => None,
                    };
                    // Look up CLI session handle for Role agents (ADR 0012 D8).
                    // Detect binding change: if the handle's agent_profile_id
                    // differs from the current binding, clear the handle and
                    // pass truncated context (ADR 0012 D7).
                    let cli_handle = match &resolved {
                        Some(r) if matches!(r.kind, AgentRefKind::Role) => {
                            let current_profile_id = repos::roles::get(&db.0, &r.id)
                                .ok()
                                .and_then(|role| {
                                    role.params
                                        .get("agent_profile_id")
                                        .and_then(serde_json::Value::as_str)
                                        .map(|s| s.to_string())
                                });
                            let existing_handle = repos::session_cli_handles::get(
                                &db.0,
                                &sid_load,
                                &r.id,
                            )
                            .ok()
                            .flatten();
                            let (external_session_id, max_history_chars) =
                                match &existing_handle {
                                    Some(h) if h.agent_profile_id
                                        != current_profile_id.clone().unwrap_or_default() =>
                                    {
                                        // Binding changed: clear old handle,
                                        // start fresh with truncated context.
                                        let _ = repos::session_cli_handles::clear(
                                            &db.0,
                                            &sid_load,
                                            &r.id,
                                        );
                                        let handover_tokens = repos::settings::get(
                                            &db.0,
                                            "cli_context_handover_tokens",
                                        )
                                        .ok()
                                        .flatten()
                                        .and_then(|s| s.parse::<usize>().ok())
                                        .unwrap_or(65536);
                                        // tokens → chars (≈4 chars/token).
                                        (None, Some(handover_tokens * 4))
                                    }
                                    Some(h) => (h.cli_session_id.clone(), None),
                                    None => (None, None),
                                };
                            Some((
                                r.id.clone(),
                                current_profile_id,
                                external_session_id,
                                max_history_chars,
                            ))
                        }
                        _ => None,
                    };
                    Ok((session, participants, missing_hint, cli_handle))
                },
            )
            .await
            .map_err(join_err)??;

        // Emit provider.missing hint if detected (non-blocking warning).
        if let Some(ref hint) = missing_hint {
            let bus = state.kernel.context().bus();
            let db_path = state.db_path.clone();
            emit_provider_missing(&bus, &db_path, session_id, &hint.role_id, &hint.role_name)
                .await
                .ok();
        }

        if let Some(ref team_id) = session.team_id {
            // Team path: dispatch to core_run_team (群聊拓扑: Selector +
            // Handoff + WhiteBoard). 续传时按 team_id 有无分派，未绑定的
            // 既有会话走单 Role/Provider 路径 (D3).
            let db_path = state.db_path.clone();
            let secrets = state.secrets.clone();
            let cwd = Some(session_cwd(state, session_id).await);
            let bus = state.kernel.context().bus();
            let ws_id = session_team_workspace_id(&db_path, session_id);
            // SPEC 5.8.1-5: an in-line team chat turn must honor the
            // session's cancel token. Racing the executor drops it at its
            // next await point — whatever already hit the whiteboard stays
            // (append-only), no further rounds run. A finished executor
            // still wins over a simultaneous cancellation (same rule as
            // spawn_team_run).
            // ADR-0047 P2: only the group-chat executor has a round boundary
            // to drain steering into. Pipeline/router teams would accept the
            // text and never read it, so their steer falls back to the
            // message queue (push returns false when nothing is registered).
            let drains_steering = matches!(
                team_topology(state, team_id).await,
                Some(nuomi_core::domain::TeamTopology::GroupChat)
            );
            if drains_steering {
                nuomi_core::services::group_steering::register(session_id);
            }
            let outcome: Result<
                nuomi_core::services::team_runner::TeamRunOutcome,
                nuomi_core::orchestrator::OrchestratorError,
            > = tokio::select! {
                biased;
                r = core_run_team(
                    db_path,
                    Some(bus),
                    team_id,
                    session_id,
                    text,
                    secrets,
                    cwd,
                    ws_id,
                ) => r,
                _ = token.cancelled() => {
                    tracing::info!(session_id, "team chat turn cancelled by user");
                    Ok(nuomi_core::services::team_runner::TeamRunOutcome {
                        final_output: String::new(),
                        converged: false,
                        rounds: 0,
                        cli_handles: Vec::new(),
                    })
                }
            };
            // Deregister on every path (including a failed run): a leaked
            // queue would swallow later steers that nobody drains.
            if drains_steering {
                nuomi_core::services::group_steering::deregister(session_id);
            }
            let outcome = outcome.map_err(map_orchestrator_error)?;
            LoopRunResult {
                final_text: outcome.final_output,
                steps: outcome.rounds,
                truncated: !outcome.converged,
                transcript: Vec::new(),
                cli_session_id: None,
                sources: Vec::new(),
                suspended: false,
                suspend_handle: None,
            }
        } else if participants.len() > 1 {
            // ADR 0013: IM group chat — Selector mode. First participant is
            // the Selector; it picks which of the remaining agents should
            // respond to the user message.
            run_selector_turn(state, session_id, text, &token, &participants).await?
        } else {
            // Single role path: materialize from DB config (D1).
            let resolved = participants.first().cloned();
            let db_path = state.db_path.clone();
            let secrets = state.secrets.clone();
            let cwd = Some(session_cwd(state, session_id).await);
            let ctx = materialize_single_role(db_path, secrets, cwd, resolved.as_ref()).await?;
            let external_session_id = cli_handle.as_ref().and_then(|(_, _, sid, _)| sid.clone());
            let max_history_chars = cli_handle.as_ref().and_then(|(_, _, _, m)| *m);

            match ctx {
                SingleRoleContext::Materialized {
                    provider,
                    provider_key,
                    binding_source,
                    model,
                    param_conflict,
                    overlay,
                    warnings,
                } => {
                    let bus = state.kernel.context().bus();
                    let db_path = state.db_path.clone();
                    emit_materialized(
                        &bus,
                        &db_path,
                        session_id,
                        &provider_key,
                        &model,
                        binding_source.as_str(),
                    )
                    .await
                    .ok();
                    if param_conflict {
                        let db_path = state.db_path.clone();
                        emit_param_conflict(
                            &bus,
                            &db_path,
                            session_id,
                            &provider_key,
                            &model,
                            "role temperature suppresses the model-level reasoning level",
                        )
                        .await
                        .ok();
                    }
                    // AC7: materialize skip+warnings → EventRecord (not hard error).
                    if !warnings.is_empty() {
                        let db_path = state.db_path.clone();
                        emit_materialize_warnings(&bus, &db_path, session_id, &warnings)
                            .await
                            .ok();
                    }
                    if let (Some(ref ov), Some(ref r)) = (&overlay, &resolved) {
                        if matches!(r.kind, AgentRefKind::Role) {
                            let db_path = state.db_path.clone();
                            emit_role_applied(&bus, &db_path, session_id, &r.id, ov)
                                .await
                                .ok();
                        }
                    }
                    // SPEC 5.8.1-5: honor the session cancel token. The
                    // loop engine already races the token mid-stream, but
                    // this outer select is a belt-and-suspenders guard:
                    // if the engine ever blocks on a non-cancellable await
                    // (e.g. a host tool call), dropping the future here
                    // still kills the CLI child via `kill_on_drop`.
                    let result = tokio::select! {
                        biased;
                        r = state.kernel.run_task_in_session(
                            session_id,
                            text,
                            Some(token.clone()),
                            Some(provider),
                            Some(model),
                            overlay.map(|ov| *ov),
                            external_session_id,
                            max_history_chars,
                            quoted_event_seq,
                            quoted_excerpt.clone(),
                        ) => r?,
                        _ = token.cancelled() => {
                            tracing::info!(session_id, "single role turn cancelled by user");
                            LoopRunResult {
                                transcript: Vec::new(),
                                final_text: String::new(),
                                steps: 0,
                                truncated: false,
                                cli_session_id: None,
                                sources: Vec::new(),
                                suspended: false,
                                suspend_handle: None,
                            }
                        }
                    };
                    // P1-6: CLI handle persistence is best-effort. The
                    // reply is already persisted at this point; a failure
                    // here (e.g. DB write error) should not surface as an
                    // IPC error — that would make the frontend retry and
                    // duplicate the message.
                    if let Err(e) =
                        upsert_cli_handle(state.db_path.as_ref(), session_id, &cli_handle, &result)
                            .await
                    {
                        tracing::warn!(error = %e, session_id, "failed to persist cli handle; reply is already saved");
                    }
                    result
                }
                SingleRoleContext::EnvFallback { warnings } => {
                    let bus = state.kernel.context().bus();
                    let db_path = state.db_path.clone();
                    if !warnings.is_empty() {
                        emit_materialize_warnings(&bus, &db_path, session_id, &warnings)
                            .await
                            .ok();
                    }
                    emit_env_fallback(&bus, &db_path, session_id).await.ok();
                    let result = state
                        .kernel
                        .run_task_in_session(
                            session_id,
                            text,
                            Some(token.clone()),
                            None,
                            None,
                            None,
                            external_session_id,
                            max_history_chars,
                            quoted_event_seq,
                            quoted_excerpt.clone(),
                        )
                        .await?;
                    // P1-6: same best-effort CLI handle persistence.
                    if let Err(e) =
                        upsert_cli_handle(state.db_path.as_ref(), session_id, &cli_handle, &result)
                            .await
                    {
                        tracing::warn!(error = %e, session_id, "failed to persist cli handle; reply is already saved");
                    }
                    result
                }
            }
        }
    };

    // A cancelled run was already deregistered by the canceller.
    if !token.is_cancelled() {
        state.session_cancels.finish(session_id);
    }
    Ok(RunResultDto {
        final_text: result.final_text,
        steps: result.steps,
        truncated: result.truncated,
        session_id: session_id.to_string(),
        suspended: result.suspended,
        suspend_handle: result.suspend_handle,
    })
}

/// Parses the selector's JSON reply `{"chosen_id": "..."}` and returns the
/// matching candidate by exact id. Returns `None` when the reply is malformed
/// or the id does not match any candidate, so the caller can log and fall back.
fn parse_selector_choice(reply: &str, candidates: &[ResolvedAgent]) -> Option<ResolvedAgent> {
    let parsed = serde_json::from_str::<serde_json::Value>(reply.trim()).ok()?;
    let chosen_id = parsed.get("chosen_id")?.as_str()?;
    candidates.iter().find(|p| p.id == chosen_id).cloned()
}

/// ADR 0013: IM group chat Selector mode. The first participant acts as
/// Selector — it receives the user message plus a list of candidate agents
/// and replies with the id of the agent who should respond. The selected
/// agent then processes the original user message.
async fn run_selector_turn(
    state: &AppState,
    session_id: &str,
    text: &str,
    token: &CancellationToken,
    participants: &[ResolvedAgent],
) -> Result<LoopRunResult, IpcError> {
    let selector = &participants[0];
    let candidates = &participants[1..];

    tracing::info!(
        session_id,
        selector_id = %selector.id,
        selector_name = %selector.name,
        candidate_count = candidates.len(),
        "group chat: selector mode",
    );

    // 1. Materialize Selector agent.
    let db_path = state.db_path.clone();
    let secrets = state.secrets.clone();
    let cwd = Some(session_cwd(state, session_id).await);
    let selector_ctx = materialize_single_role(db_path, secrets, cwd, Some(selector))
        .await
        .map_err(|e| match e {
            nuomi_core::CoreError::Binding(err) => {
                IpcError::with_details(err.code(), err.to_string(), err.details())
            }
            other => IpcError::new("selector.materialize_failed", other.to_string()),
        })?;

    // 2. Build selector prompt with candidate list.
    let candidate_list = candidates
        .iter()
        .map(|p| format!("- id: {}, name: {}", p.id, p.name))
        .collect::<Vec<_>>()
        .join("\n");
    let selector_prompt = format!(
        "You are a selector. Choose the best agent to respond to the user message.\n\n\
         Available agents:\n{}\n\n\
         User message: {}\n\n\
         Reply with ONLY a JSON object: {{\"chosen_id\": \"<the id of the chosen agent>\"}}",
        candidate_list, text
    );

    // 3. Run Selector to pick the responding agent.
    let selector_result =
        run_single_role_context(state, session_id, &selector_prompt, token, selector_ctx).await?;

    tracing::info!(
        session_id,
        selector_reply = %selector_result.final_text,
        "selector responded",
    );

    // 4. Parse selector reply as JSON {"chosen_id": "..."} and match against
    //    candidate ids exactly. Falls back to the first candidate on malformed
    //    output (logged as a warning so silent mismatches are observable).
    let selected = parse_selector_choice(&selector_result.final_text, candidates).or_else(|| {
        tracing::warn!(
            session_id,
            selector_reply = %selector_result.final_text,
            "selector reply did not contain a valid chosen_id; falling back to first candidate"
        );
        candidates.first().cloned()
    });

    tracing::info!(
        session_id,
        selected_id = ?selected.as_ref().map(|p| &p.id),
        selected_name = ?selected.as_ref().map(|p| &p.name),
        "selected agent for response",
    );

    // 5. Materialize and run the selected agent with the original user message.
    let db_path = state.db_path.clone();
    let secrets = state.secrets.clone();
    let cwd = Some(session_cwd(state, session_id).await);
    let selected_ctx = materialize_single_role(db_path, secrets, cwd, selected.as_ref())
        .await
        .map_err(|e| match e {
            nuomi_core::CoreError::Binding(err) => {
                IpcError::with_details(err.code(), err.to_string(), err.details())
            }
            other => IpcError::new("selected.materialize_failed", other.to_string()),
        })?;

    run_single_role_context(state, session_id, text, token, selected_ctx).await
}

/// Helper: run a SingleRoleContext (Materialized or EnvFallback) through the
/// kernel. Emits materialized/env_fallback events for UI diagnostics.
async fn run_single_role_context(
    state: &AppState,
    session_id: &str,
    text: &str,
    token: &CancellationToken,
    ctx: SingleRoleContext,
) -> Result<LoopRunResult, IpcError> {
    match ctx {
        SingleRoleContext::Materialized {
            provider,
            provider_key,
            binding_source,
            model,
            param_conflict,
            overlay,
            warnings,
        } => {
            let bus = state.kernel.context().bus();
            let db_path = state.db_path.clone();
            emit_materialized(
                &bus,
                &db_path,
                session_id,
                &provider_key,
                &model,
                binding_source.as_str(),
            )
            .await
            .ok();
            if param_conflict {
                let db_path = state.db_path.clone();
                emit_param_conflict(
                    &bus,
                    &db_path,
                    session_id,
                    &provider_key,
                    &model,
                    "role temperature suppresses the model-level reasoning level",
                )
                .await
                .ok();
            }
            if !warnings.is_empty() {
                let db_path = state.db_path.clone();
                emit_materialize_warnings(&bus, &db_path, session_id, &warnings)
                    .await
                    .ok();
            }
            state
                .kernel
                .run_task_in_session(
                    session_id,
                    text,
                    Some(token.clone()),
                    Some(provider),
                    Some(model),
                    overlay.map(|ov| *ov),
                    None,
                    None,
                    None,
                    None,
                )
                .await
                .map_err(|e| IpcError::new("agent.run_failed", e.to_string()))
        }
        SingleRoleContext::EnvFallback { warnings } => {
            let bus = state.kernel.context().bus();
            let db_path = state.db_path.clone();
            if !warnings.is_empty() {
                emit_materialize_warnings(&bus, &db_path, session_id, &warnings)
                    .await
                    .ok();
            }
            emit_env_fallback(&bus, &db_path, session_id).await.ok();
            state
                .kernel
                .run_task_in_session(
                    session_id,
                    text,
                    Some(token.clone()),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .await
                .map_err(|e| IpcError::new("agent.run_failed", e.to_string()))
        }
    }
}

pub async fn impl_submit_task(
    app_handle: tauri::AppHandle,
    state: &AppState,
    session_id: String,
    input: String,
    quoted_event_seq: Option<i64>,
) -> Result<RunResultDto, IpcError> {
    // P1-1: use try_set_busy so we don't clobber a running turn. If the
    // agent is already busy, the frontend should route through
    // `enqueue_message` instead of `submit_task`.
    let acquired = {
        let db_path = state.db_path.clone();
        let sid = session_id.clone();
        tokio::task::spawn_blocking(move || -> Result<bool, StoreError> {
            let db = Db::open(&db_path)?;
            repos::sessions::try_set_busy(&db.0, &sid)
        })
        .await
        .map_err(join_err)??
    };
    if !acquired {
        return Err(IpcError::new(
            "session.agent_busy",
            "agent is already processing a turn; use enqueue_message instead",
        ));
    }
    let result = run_conversation_turn(state, &session_id, &input, quoted_event_seq).await;
    // Release the busy lock and notify the frontend.
    release_busy_and_emit(state, &session_id).await;
    // P0-5: lost-wakeup — a producer may have enqueued while this direct
    // turn held the busy lock (impl_enqueue_message only spawns a drainer
    // when IT acquires the lock). Re-check the queue and start a drainer
    // if any messages were orphaned by this turn.
    maybe_start_drainer(app_handle, state, &session_id).await;
    result
}

/// ADR 0015: Marks the session's agent busy/idle in the DB.
async fn set_agent_busy(state: &AppState, session_id: &str, busy: bool) {
    let db_path = state.db_path.clone();
    let sid = session_id.to_string();
    let _ = tokio::task::spawn_blocking(move || -> Result<(), StoreError> {
        let db = Db::open(&db_path)?;
        repos::sessions::set_busy(&db.0, &sid, busy)
    })
    .await;
}

/// ADR 0015: Emits `session.turn_end` with the remaining queue length so
/// the frontend can refresh the queue list. Does NOT touch the busy flag
/// — used by the drainer between turns to keep the lock held (P0-2 fix).
async fn emit_turn_end(state: &AppState, session_id: &str) {
    let db_path = state.db_path.clone();
    let sid = session_id.to_string();
    let remaining = tokio::task::spawn_blocking(move || -> Result<i64, StoreError> {
        let db = Db::open(&db_path)?;
        repos::message_queue::count_queued(&db.0, &sid)
    })
    .await
    .ok()
    .and_then(|r| r.ok())
    .unwrap_or(0);
    state
        .kernel
        .context()
        .publish(nuomi_core::harness::Event::new(
            "session.turn_end",
            serde_json::json!({ "sessionId": session_id, "queueRemaining": remaining }),
        ));
}

/// ADR 0015: Releases the busy lock (sets `agent_busy = 0`) and emits
/// `session.turn_end`. Used by `impl_submit_task` after a direct (non-
/// queued) turn completes.
async fn release_busy_and_emit(state: &AppState, session_id: &str) {
    let db_path = state.db_path.clone();
    let sid = session_id.to_string();
    let remaining = tokio::task::spawn_blocking(move || -> Result<i64, StoreError> {
        let db = Db::open(&db_path)?;
        repos::sessions::set_busy(&db.0, &sid, false)?;
        repos::message_queue::count_queued(&db.0, &sid)
    })
    .await
    .ok()
    .and_then(|r| r.ok())
    .unwrap_or(0);
    state
        .kernel
        .context()
        .publish(nuomi_core::harness::Event::new(
            "session.turn_end",
            serde_json::json!({ "sessionId": session_id, "queueRemaining": remaining }),
        ));
}

/// P0-5: Lost-wakeup recovery for direct turns. A producer may have enqueued
/// via `impl_enqueue_message` while a `submit_task` turn held the busy lock —
/// in that window the producer's `try_set_busy` fails and no drainer is
/// spawned. After the direct turn releases the lock, atomically re-check the
/// queue and re-acquire the lock; if both succeed, start the drainer.
async fn maybe_start_drainer(app_handle: tauri::AppHandle, state: &AppState, session_id: &str) {
    let db_path = state.db_path.clone();
    let sid = session_id.to_string();
    let reacquired = tokio::task::spawn_blocking(move || -> Result<bool, StoreError> {
        let db = Db::open(&db_path)?;
        let count = repos::message_queue::count_queued(&db.0, &sid)?;
        if count == 0 {
            return Ok(false);
        }
        repos::sessions::try_set_busy(&db.0, &sid)
    })
    .await
    .ok()
    .and_then(|r| r.ok())
    .unwrap_or(false);
    if reacquired {
        let sid = session_id.to_string();
        tokio::task::spawn(async move {
            process_queue(app_handle, sid).await;
        });
    }
}

// ---------------------------------------------------- ADR 0015: message queue

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct MessageQueueItemDto {
    pub id: String,
    pub text: String,
    pub seq: i64,
    pub created_at: i64,
}

/// Inserts one `message_queue` row for `session_id`. AppHandle-free and
/// directly testable; the wake-up step lives in [`wake_queue_drainer`].
async fn enqueue_message_row(
    state: &AppState,
    session_id: &str,
    text: &str,
) -> Result<nuomi_core::domain::MessageQueueEntry, IpcError> {
    let db_path = state.db_path.clone();
    let sid = session_id.to_string();
    let text = text.to_string();
    let entry = tokio::task::spawn_blocking(
        move || -> Result<nuomi_core::domain::MessageQueueEntry, StoreError> {
            let db = Db::open(&db_path)?;
            repos::message_queue::enqueue(&db.0, &sid, &text)
        },
    )
    .await
    .map_err(join_err)??;
    Ok(entry)
}

/// Tries to acquire the session busy lock and, on success, spawns the queue
/// drainer. Takes the `AppHandle` only (state is read from it) so there is no
/// unused parameter to trip clippy.
async fn wake_queue_drainer(
    app_handle: tauri::AppHandle,
    session_id: String,
) -> Result<(), IpcError> {
    let db_path = app_handle.state::<AppState>().db_path.clone();
    let sid_busy = session_id.clone();
    let acquired = tokio::task::spawn_blocking(move || -> Result<bool, StoreError> {
        let db = Db::open(&db_path)?;
        repos::sessions::try_set_busy(&db.0, &sid_busy)
    })
    .await
    .map_err(join_err)??;
    if acquired {
        let sid = session_id;
        tokio::task::spawn(async move {
            process_queue(app_handle, sid).await;
        });
    }
    Ok(())
}

/// Enqueues a message. If the agent is idle, spawns a background loop that
/// drains the queue turn by turn. Returns immediately (does not wait for
/// the turn to complete).
pub async fn impl_enqueue_message(
    app_handle: tauri::AppHandle,
    state: &AppState,
    session_id: String,
    input: String,
) -> Result<MessageQueueItemDto, IpcError> {
    let entry = enqueue_message_row(state, &session_id, &input).await?;
    wake_queue_drainer(app_handle, session_id).await?;
    Ok(MessageQueueItemDto {
        id: entry.id,
        text: entry.text,
        seq: entry.seq,
        created_at: entry.created_at,
    })
}

/// Background queue drainer: dequeues and processes messages one by one
/// until the queue is empty, then exits (releasing the busy lock).
///
/// Invariants (P0-2/P0-3/P0-4 fixes):
/// - The busy flag is held for the *entire* drain loop, not released
///   between turns. This prevents a second drainer from spawning while
///   the first is still running.
/// - Turn errors are recorded as `failed` (not `done`) and surfaced to
///   the frontend via `session.queue_error`; the entry is not retried.
/// - Before exiting, a double-check prevents lost-wakeup: after dequeue
///   returns None we re-count, and after releasing busy we re-count +
///   re-acquire. If a producer enqueued in the window, we continue.
async fn process_queue(app_handle: tauri::AppHandle, session_id: String) {
    loop {
        let state = app_handle.state::<AppState>();
        // Dequeue the oldest queued message.
        let entry = {
            let db_path = state.db_path.clone();
            let sid = session_id.clone();
            tokio::task::spawn_blocking(
                move || -> Result<Option<nuomi_core::domain::MessageQueueEntry>, StoreError> {
                    let db = Db::open(&db_path)?;
                    repos::message_queue::dequeue(&db.0, &sid)
                },
            )
            .await
            .ok()
            .and_then(|r| r.ok())
            .flatten()
        };
        match entry {
            Some(e) => {
                let turn_result = run_conversation_turn(&state, &session_id, &e.text, None).await;
                match turn_result {
                    Ok(_) => {
                        // Success — mark done.
                        let db_path = state.db_path.clone();
                        let id = e.id.clone();
                        let _ = tokio::task::spawn_blocking(move || -> Result<(), StoreError> {
                            let db = Db::open(&db_path)?;
                            repos::message_queue::mark_done(&db.0, &id)
                        })
                        .await;
                    }
                    Err(err) => {
                        // P0-3: turn failed — mark failed (not done) and
                        // surface the error to the frontend so the user
                        // can see/retry. Do not swallow.
                        let db_path = state.db_path.clone();
                        let id = e.id.clone();
                        let _ = tokio::task::spawn_blocking(move || -> Result<(), StoreError> {
                            let db = Db::open(&db_path)?;
                            repos::message_queue::mark_failed(&db.0, &id)
                        })
                        .await;
                        let err_msg = match &err {
                            crate::ipc_error::IpcError::Generic { message, .. } => message.clone(),
                        };
                        state
                            .kernel
                            .context()
                            .publish(nuomi_core::harness::Event::new(
                                "session.queue_error",
                                serde_json::json!({
                                    "sessionId": session_id,
                                    "queueId": e.id,
                                    "text": e.text,
                                    "error": err_msg,
                                }),
                            ));
                    }
                }
                // P0-2: emit turn_end so the frontend refreshes the queue
                // list, but do NOT release the busy flag here — we keep
                // the lock for the next iteration so no second drainer can
                // spawn.
                emit_turn_end(&state, &session_id).await;
            }
            None => {
                // P0-4: lost-wakeup double-check. After dequeue returns
                // None, a producer may have enqueued in the window before
                // we release busy. Sequence:
                //   1. count_queued → if >0, a producer raced ahead; loop.
                //   2. release busy.
                //   3. count_queued again → if >0, a producer enqueued
                //      after our count but before set_busy(0); try to
                //      re-acquire and loop. Otherwise exit.
                let state = app_handle.state::<AppState>();
                let count = {
                    let db_path = state.db_path.clone();
                    let sid = session_id.clone();
                    tokio::task::spawn_blocking(move || -> Result<i64, StoreError> {
                        let db = Db::open(&db_path)?;
                        repos::message_queue::count_queued(&db.0, &sid)
                    })
                    .await
                    .ok()
                    .and_then(|r| r.ok())
                    .unwrap_or(0)
                };
                if count > 0 {
                    continue;
                }
                // Release busy, then re-check + re-acquire.
                set_agent_busy(&state, &session_id, false).await;
                let reacquired = {
                    let db_path = state.db_path.clone();
                    let sid = session_id.clone();
                    tokio::task::spawn_blocking(move || -> Result<(bool, i64), StoreError> {
                        let db = Db::open(&db_path)?;
                        let count = repos::message_queue::count_queued(&db.0, &sid)?;
                        if count == 0 {
                            return Ok((false, 0));
                        }
                        let acquired = repos::sessions::try_set_busy(&db.0, &sid)?;
                        Ok((acquired, count))
                    })
                    .await
                    .ok()
                    .and_then(|r| r.ok())
                    .unwrap_or((false, 0))
                };
                if reacquired.0 {
                    // We re-acquired the lock and there are queued
                    // messages — keep draining.
                    continue;
                }
                break;
            }
        }
    }
}

// ------------------------------------------------- ADR-0047: BTW side question

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct SideQuestionUsageDto {
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub cache_read_tokens: Option<i64>,
    pub cache_write_tokens: Option<i64>,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct SideQuestionDto {
    pub id: String,
    pub session_id: String,
    pub answer: String,
    pub steps: usize,
    pub truncated: bool,
    pub tool_calls: Vec<String>,
    pub usage: Option<SideQuestionUsageDto>,
    pub cli_session_id: Option<String>,
}

/// Answers a BTW side question (ADR-0047). Read-only, no history write, and
/// never enqueued: the audit row is a `btw` / `steward.btw` event.
pub async fn impl_ask_side_question(
    state: &AppState,
    session_id: String,
    question: String,
    member_role_id: Option<String>,
    context_seq: Option<i64>,
) -> Result<SideQuestionDto, IpcError> {
    if question.trim().is_empty() {
        return Err(IpcError::new("btw.empty_question", "旁问内容不能为空"));
    }
    let answer = state
        .kernel
        .ask_side_question(&session_id, &question, member_role_id, context_seq)
        .await
        .map_err(map_side_question_error)?;
    Ok(SideQuestionDto {
        id: answer.id,
        session_id,
        answer: answer.answer,
        steps: answer.steps,
        truncated: answer.truncated,
        tool_calls: answer.tool_calls,
        usage: answer.usage.map(|u| SideQuestionUsageDto {
            prompt_tokens: u.prompt_tokens,
            completion_tokens: u.completion_tokens,
            cache_read_tokens: u.cache_read_tokens,
            cache_write_tokens: u.cache_write_tokens,
        }),
        cli_session_id: answer.cli_session_id,
    })
}

// ------------------------------------------------- Editor Tab selection Q&A

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct EditorQaSelectionDto {
    pub file_path: String,
    pub language: Option<String>,
    pub start_line: Option<u32>,
    pub end_line: Option<u32>,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct EditorQaHistoryMessageDto {
    pub role: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct EditorQaRequestDto {
    pub request_id: String,
    pub thread_id: String,
    pub workspace_id: Option<String>,
    pub selection: EditorQaSelectionDto,
    pub question: String,
    pub history: Vec<EditorQaHistoryMessageDto>,
    pub explicit_recall: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct EditorQaAnswerDto {
    pub answer: String,
    pub recalled: usize,
    pub memory_saved: bool,
}

/// Answers one editor-tab selection Q&A turn using the hidden dedicated Q&A
/// Role. Never creates a session or event transcript; completed exchanges are
/// written to editor-QA memory only, and recall is off unless
/// `explicit_recall` is set by an explicit user action/mention.
pub async fn impl_ask_editor_question(
    state: &AppState,
    request: EditorQaRequestDto,
) -> Result<EditorQaAnswerDto, IpcError> {
    if request.question.trim().is_empty() {
        return Err(IpcError::new(
            "editor_qa.empty_question",
            "editor Q&A question must not be empty",
        ));
    }
    let cancel = state.editor_qa_cancels.begin(&request.request_id);
    let selection = nuomi_core::services::EditorQaSelection {
        file_path: request.selection.file_path,
        language: request.selection.language,
        start_line: request.selection.start_line,
        end_line: request.selection.end_line,
        text: request.selection.text,
    };
    let history = request
        .history
        .into_iter()
        .map(|m| nuomi_core::services::EditorQaHistoryMessage {
            role: m.role,
            content: m.content,
        })
        .collect::<Vec<_>>();
    let db_path = state.db_path.clone();
    let secrets = state.secrets.clone();
    let bus = Some(state.kernel.context().bus());
    let answer = nuomi_core::services::ask_editor_question(
        db_path,
        secrets,
        bus,
        &request.request_id,
        &request.thread_id,
        request.workspace_id.as_deref(),
        &selection,
        &request.question,
        &history,
        request.explicit_recall,
        Some(cancel),
    )
    .await;
    state.editor_qa_cancels.finish(&request.request_id);
    let answer = answer.map_err(map_editor_qa_error)?;
    Ok(EditorQaAnswerDto {
        answer: answer.answer,
        recalled: answer.recalled,
        memory_saved: answer.memory_saved,
    })
}

/// Cancels an in-flight editor Q&A request. Returns whether one was running.
pub fn impl_cancel_editor_question(state: &AppState, request_id: String) -> Result<bool, IpcError> {
    Ok(state.editor_qa_cancels.cancel(&request_id))
}

fn map_editor_qa_error(error: nuomi_core::services::EditorQaError) -> IpcError {
    use nuomi_core::services::EditorQaError as E;
    match error {
        E::Unconfigured => IpcError::new(
            "editor_qa.unconfigured",
            "editor Q&A agent is not configured",
        ),
        E::EmptyQuestion => IpcError::new(
            "editor_qa.empty_question",
            "editor Q&A question must not be empty",
        ),
        E::Cancelled => IpcError::new("editor_qa.cancelled", "editor Q&A cancelled"),
        E::Timeout => IpcError::new("editor_qa.timeout", "editor Q&A timed out"),
        E::Provider(message) => IpcError::new("editor_qa.provider", message),
        E::Store(message) => IpcError::new("editor_qa.failed", message),
        E::Binding(err) => IpcError::with_details(err.code(), err.to_string(), err.details()),
    }
}

/// Topology of a team, or None when it cannot be read (deleted team,
/// unreachable db). Callers treat None as "no steering boundary".
async fn team_topology(
    state: &AppState,
    team_id: &str,
) -> Option<nuomi_core::domain::TeamTopology> {
    let path = state.db_path.clone();
    let tid = team_id.to_string();
    tokio::task::spawn_blocking(move || {
        Db::open(&path)
            .ok()
            .and_then(|db| repos::teams::get(&db.0, &tid).ok())
            .map(|team| team.topology)
    })
    .await
    .ok()
    .flatten()
}

/// Persists a group-chat interjection as a user message (ADR-0047 D10) so it
/// enters the transcript with the same `source` badge as a single-turn steer.
async fn persist_steer_message(state: &AppState, session_id: &str, text: &str) {
    let path = state.db_path.clone();
    let sid = session_id.to_string();
    let text = text.to_string();
    let _ = tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
        let db = Db::open(&path)?;
        repos::events::append(
            &db.0,
            "session",
            &sid,
            "message",
            &serde_json::json!({ "role": "user", "content": text, "source": "steer" }),
            nuomi_core::domain::now_ms(),
        )?;
        Ok(())
    })
    .await;
}

fn map_side_question_error(
    error: nuomi_core::services::side_question::SideQuestionError,
) -> IpcError {
    use nuomi_core::services::side_question::SideQuestionError as E;
    match error {
        E::Disabled => IpcError::new("btw.disabled", "BTW 旁问已在设置中关闭"),
        E::Cancelled => IpcError::new("btw.cancelled", "旁问已取消"),
        E::TimedOut => IpcError::new("btw.timeout", "旁问超时，请重试"),
        E::StewardUnbound => IpcError::new("btw.steward_unbound", "管家尚未绑定模型"),
        E::MemberRequired => IpcError::new("btw.member_required", "群聊旁问需要先选择回答成员"),
        E::MemberNotFound(id) => {
            IpcError::new("btw.member_not_found", format!("旁问成员不存在：{id}"))
        }
        E::ContextInvalid(seq) => IpcError::new(
            "btw.context_invalid",
            format!("旁问锚点消息不存在（seq={seq}），可能已被回退或删除"),
        ),
        E::Refused(reason) => IpcError::new("btw.refused", reason),
        E::Store(message) => IpcError::new("btw.failed", message),
        E::Provider(message) => IpcError::new("btw.provider_failed", message),
        E::Binding(err) => IpcError::with_details(err.code(), err.to_string(), err.details()),
    }
}

// ------------------------------------------------------ ADR-0047: steer

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct SteerResultDto {
    /// `steered` (injected into the running turn) or `queued` (degraded).
    pub disposition: String,
    /// Degrade reason: no_active_turn / turn_id_mismatch / cli_role / group_chat.
    pub reason: Option<String>,
    pub turn_id: Option<String>,
}

/// Mid-turn interjection (ADR-0047 D9).
///
/// Native single-role turns take the text on the loop's steering queue (it is
/// drained after the current tool batch settles, never between
/// `tool_use`/`tool_result`). Every unsupported surface — CLI-bound roles,
/// group/team turns, no active turn, stale `expectedTurnId` — degrades to the
/// message queue so nothing is lost.
pub async fn impl_steer_session(
    app_handle: tauri::AppHandle,
    state: &AppState,
    session_id: String,
    text: String,
    expected_turn_id: Option<String>,
) -> Result<SteerResultDto, IpcError> {
    if text.trim().is_empty() {
        return Err(IpcError::new("steer.empty", "插话内容不能为空"));
    }

    let queued = |reason: &str| SteerResultDto {
        disposition: "queued".to_string(),
        reason: Some(reason.to_string()),
        turn_id: None,
    };

    let path = state.db_path.clone();
    let sid = session_id.clone();
    let (is_team, is_group) =
        tokio::task::spawn_blocking(move || -> Result<(bool, bool), IpcError> {
            let db = Db::open(&path)?;
            let session = repos::sessions::get(&db.0, &sid)
                .map_err(|_| IpcError::new("session.not_found", "session not found"))?;
            let participants =
                nuomi_core::services::resolve_participants(&db.0, &sid).unwrap_or_default();
            Ok((session.team_id.is_some(), participants.len() > 1))
        })
        .await
        .map_err(join_err)??;

    if is_team || is_group {
        // A running team turn registered a round-boundary queue: inject there
        // and persist the text so the transcript shows what was said (and the
        // UI can badge it as a steer). Otherwise fall back to the queue.
        if nuomi_core::services::group_steering::push(&session_id, text.clone()) {
            persist_steer_message(state, &session_id, &text).await;
            return Ok(SteerResultDto {
                disposition: "steered".to_string(),
                reason: Some("group_chat".to_string()),
                turn_id: None,
            });
        }
        let _ = impl_enqueue_message(app_handle, state, session_id.clone(), text).await;
        return Ok(queued("group_chat"));
    }

    let Some(handle) = state.kernel.turns().get(&session_id) else {
        let _ = impl_enqueue_message(app_handle, state, session_id.clone(), text).await;
        return Ok(queued("no_active_turn"));
    };

    if handle.cli_bound {
        let _ = impl_enqueue_message(app_handle, state, session_id.clone(), text).await;
        return Ok(queued("cli_role"));
    }

    if let Some(expected) = expected_turn_id.as_deref() {
        if expected != handle.turn_id {
            let _ = impl_enqueue_message(app_handle, state, session_id.clone(), text).await;
            return Ok(queued("turn_id_mismatch"));
        }
    }

    handle
        .steering
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push_back(text);
    Ok(SteerResultDto {
        disposition: "steered".to_string(),
        reason: None,
        turn_id: Some(handle.turn_id),
    })
}

pub async fn impl_list_message_queue(
    state: &AppState,
    session_id: String,
) -> Result<Vec<MessageQueueItemDto>, IpcError> {
    let db_path = state.db_path.clone();
    let sid = session_id.clone();
    let entries = tokio::task::spawn_blocking(
        move || -> Result<Vec<nuomi_core::domain::MessageQueueEntry>, StoreError> {
            let db = Db::open(&db_path)?;
            repos::message_queue::list_queued(&db.0, &sid)
        },
    )
    .await
    .map_err(join_err)??;
    Ok(entries
        .into_iter()
        .map(|e| MessageQueueItemDto {
            id: e.id,
            text: e.text,
            seq: e.seq,
            created_at: e.created_at,
        })
        .collect())
}

pub async fn impl_cancel_message_queue_item(state: &AppState, id: String) -> Result<(), IpcError> {
    let db_path = state.db_path.clone();
    let qid = id.clone();
    tokio::task::spawn_blocking(move || -> Result<(), StoreError> {
        let db = Db::open(&db_path)?;
        repos::message_queue::cancel(&db.0, &qid)
    })
    .await
    .map_err(join_err)??;
    Ok(())
}

pub async fn impl_clear_message_queue(
    state: &AppState,
    session_id: String,
) -> Result<usize, IpcError> {
    let db_path = state.db_path.clone();
    let sid = session_id.clone();
    let count = tokio::task::spawn_blocking(move || -> Result<usize, StoreError> {
        let db = Db::open(&db_path)?;
        repos::message_queue::clear_queued(&db.0, &sid)
    })
    .await
    .map_err(join_err)??;
    Ok(count)
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct RunResultDto {
    pub final_text: String,
    pub steps: usize,
    pub truncated: bool,
    pub session_id: String,
    /// ADR-0030: true when the loop was suspended by a suspend-type tool
    /// waiting for async confirmation (e.g. approval inbox).
    pub suspended: bool,
    /// ADR-0030: the confirm handle when suspended (e.g. "resolve_proposal").
    pub suspend_handle: Option<String>,
}

// ---------- tasks ----------

pub async fn impl_create_task(
    state: &AppState,
    title: String,
    description: String,
) -> Result<TaskDto, IpcError> {
    if title.trim().is_empty() {
        return Err(IpcError::new(
            "task.invalid_title",
            "task title must not be empty",
        ));
    }
    let mut task = Task {
        id: nuomi_core::domain::new_id(),
        session_id: state.kernel.session_id().await,
        title,
        description,
        status: TaskStatus::Queued,
        created_at: now_ms(),
        updated_at: now_ms(),
        workspace_id: "__migrated__".to_string(),
        source: "manual".to_string(),
        assignee_team_id: None,
        created_by: None,
    };
    let path = state.db_path.clone();
    let created = tokio::task::spawn_blocking(move || -> Result<Task, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        if let Some(ws) = repos::workspace_open_state::find_focused(&db.0)? {
            task.workspace_id = ws.workspace_id;
        }
        repos::tasks_runs::insert_task(&db.0, &task)?;
        append_domain_event(
            &db.0,
            "task.created",
            task_id_payload(&task.id),
            task.created_at,
        )?;
        Ok(task)
    })
    .await??;
    Ok(TaskDto::from(created))
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct SessionDto {
    pub id: String,
    pub title: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct AgentRefDto {
    pub kind: String,
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct TodoItemDto {
    pub id: String,
    pub description: String,
    pub completed: bool,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ConversationDto {
    pub id: String,
    pub title: String,
    pub kind: String,
    pub team_id: Option<String>,
    pub task_id: Option<String>,
    pub schedule_id: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub goal: Option<String>,
    pub main_agent_id: Option<String>,
    pub route_mode: Option<String>,
    pub whiteboard_route_mode: Option<String>,
    pub participant_agents: Vec<AgentRefDto>,
    pub todo_list: Vec<TodoItemDto>,
    pub workspace_id: String,
    /// 会话绑定的工目录 id（spec 5.4/6.4，migration 0040）；未绑定时
    /// 为 None（遗留会话回退到 cwd 语义）。仅 `get_conversation` 填充
    /// 真实值，其余从 `Session` 构造的路径默认 None（前端 refetch 会修正）。
    #[serde(default)]
    pub work_directory_id: Option<String>,
    /// 归档时间戳（migration 0047）；None = 未归档。归档会话从正常列表隐藏，
    /// 在「全部」过滤的归档入口中可见。
    #[serde(default)]
    pub archived_at: Option<i64>,
    /// 归档时原工作区 root_path 快照（恢复时按路径匹配现有工作区）。
    #[serde(default)]
    pub archived_workspace_path: Option<String>,
    /// 归档时原工作目录 abs_path 快照（恢复时按路径匹配现有挂载目录）。
    #[serde(default)]
    pub archived_directory_path: Option<String>,
}

impl From<Session> for ConversationDto {
    fn from(s: Session) -> Self {
        Self {
            id: s.id,
            title: s.title,
            kind: s.kind.as_str().to_string(),
            team_id: s.team_id,
            task_id: s.task_id,
            schedule_id: s.schedule_id,
            created_at: s.created_at,
            updated_at: s.updated_at,
            goal: s.goal,
            main_agent_id: s.main_agent_id,
            route_mode: s.route_mode,
            whiteboard_route_mode: s.whiteboard_route_mode,
            participant_agents: Vec::new(),
            todo_list: Vec::new(),
            workspace_id: "__migrated__".to_string(),
            work_directory_id: None,
            archived_at: s.archived_at,
            archived_workspace_path: s.archived_workspace_path,
            archived_directory_path: s.archived_directory_path,
        }
    }
}

impl ConversationDto {
    /// Fills the DTO's real workspace id. `Session` (and the
    /// `From<Session>` conversion above) carries no workspace column, so
    /// callers read it from the sessions table and attach it here.
    fn with_workspace(mut self, workspace_id: String) -> Self {
        self.workspace_id = workspace_id;
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct AgentRefInput {
    pub kind: String,
    pub id: String,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct CommitAgentOptionDto {
    pub kind: String,
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct AiCommitResultDto {
    pub message: String,
    pub truncated: bool,
    pub agent_name: String,
    pub elapsed_ms: u64,
}

impl From<nuomi_core::services::CommitAgentOption> for CommitAgentOptionDto {
    fn from(opt: nuomi_core::services::CommitAgentOption) -> Self {
        Self {
            kind: opt.kind.as_str().to_string(),
            id: opt.id,
            name: opt.name,
            is_default: opt.is_default,
        }
    }
}

impl From<nuomi_core::services::AiCommitResult> for AiCommitResultDto {
    fn from(r: nuomi_core::services::AiCommitResult) -> Self {
        Self {
            message: r.message,
            truncated: r.truncated,
            agent_name: r.agent_name,
            elapsed_ms: r.elapsed_ms,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ConversationInput {
    pub kind: String,
    pub title: Option<String>,
    pub agent: Option<AgentRefInput>,
    pub team_id: Option<String>,
    pub workspace_id: String,
    /// Optional work-directory binding (chat_rich_bind 6.4): the directory
    /// must belong to `workspace_id` and be mounted; absent = unbound
    /// (legacy behavior, serde default keeps old callers unchanged).
    #[serde(default)]
    pub work_directory_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct AgentOptionDto {
    pub kind: String,
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub builtin: bool,
    pub role: Option<String>,
    pub responsibility: Option<String>,
    pub bound_model: Option<String>,
    pub provider: Option<String>,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct AgentDetailDto {
    pub kind: String,
    pub id: String,
    pub name: String,
    pub avatar_url: Option<String>,
    pub role: Option<String>,
    pub responsibility: Option<String>,
    pub bound_model: Option<String>,
    pub provider: Option<String>,
    /// 绑定来源："provider" | "cli" | null。配合 provider/cli_agent_* 字段使用。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding_kind: Option<String>,
    /// CLI Agent 名称（binding_kind="cli" 时填充）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_agent_name: Option<String>,
    /// CLI Agent 方言："claude_code" | "codex" | "plain"。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_agent_flavor: Option<String>,
    /// CLI Agent 模型标识（来自 AgentProfile.model_id）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_agent_model: Option<String>,
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ConversationUpdateInput {
    pub title: Option<String>,
    pub goal: Option<String>,
}

/// Workspace label map for board-style DTOs (ADR-0021 + ADR-0024): id →
/// display label. Priority: user `name` > derived `label` > `root_path`.
/// Empty derivations (no directory rows) fall back to `root_path` — v1 rows
/// still carry a real path there, v2 placeholders are only reachable for
/// anomalous workspaces.
fn workspace_label_map(
    conn: &rusqlite::Connection,
) -> Result<std::collections::HashMap<String, String>, IpcError> {
    repos::workspaces::list(conn)?
        .into_iter()
        .map(|w| {
            let value = if let Some(name) = &w.name {
                if !name.trim().is_empty() {
                    name.clone()
                } else {
                    derived_or_root(&w, conn)?
                }
            } else {
                derived_or_root(&w, conn)?
            };
            Ok((w.id, value))
        })
        .collect()
}

fn derived_or_root(
    w: &repos::workspaces::WorkspaceEntry,
    conn: &rusqlite::Connection,
) -> Result<String, IpcError> {
    let dirs = repos::work_directories::list_by_workspace(conn, &w.id)?;
    let label = nuomi_core::services::derive_label(&dirs);
    Ok(if label.label.is_empty() {
        w.root_path.clone()
    } else {
        label.label
    })
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct TaskDto {
    pub id: String,
    pub session_id: Option<String>,
    pub title: String,
    pub description: String,
    pub status: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub workspace_id: String,
    pub workspace_label: Option<String>,
    pub source: String,
    pub assignee_team_id: Option<String>,
    pub created_by: Option<String>,
}

impl From<Task> for TaskDto {
    fn from(t: Task) -> Self {
        Self {
            id: t.id,
            session_id: t.session_id,
            title: t.title,
            description: t.description,
            status: t.status.as_str().to_string(),
            created_at: t.created_at,
            updated_at: t.updated_at,
            workspace_id: t.workspace_id,
            workspace_label: None,
            source: t.source,
            assignee_team_id: t.assignee_team_id,
            created_by: t.created_by,
        }
    }
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct EventDto {
    pub seq: i64,
    pub kind: String,
    pub payload: serde_json::Value,
    pub created_at: i64,
}

impl From<EventRecord> for EventDto {
    fn from(e: EventRecord) -> Self {
        Self {
            seq: e.seq,
            kind: e.kind,
            payload: e.payload,
            created_at: e.created_at,
        }
    }
}

pub async fn impl_list_tasks(
    state: &AppState,
    status: Option<String>,
    workspace_id: Option<String>,
) -> Result<Vec<TaskDto>, IpcError> {
    let parsed =
        match status.as_deref() {
            None => None,
            Some(s) => Some(TaskStatus::parse(s).ok_or_else(|| {
                IpcError::new("task.invalid_status", format!("unknown status {s}"))
            })?),
        };
    let path = state.db_path.clone();
    let rows = tokio::task::spawn_blocking(move || -> Result<Vec<TaskDto>, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        let tasks: Vec<Task> = match (&workspace_id, &parsed) {
            (Some(ws), _) => repos::tasks_runs::list_tasks_by_workspace(&db.0, ws, 500)?,
            (None, Some(st)) => repos::tasks_runs::list_tasks_by_status(&db.0, *st, 500)?,
            (None, None) => repos::tasks_runs::list_tasks(&db.0, 500)?,
        };
        let ws_map = workspace_label_map(&db.0)?;
        Ok(tasks
            .into_iter()
            .map(|t| {
                let mut dto = TaskDto::from(t);
                dto.workspace_label = ws_map.get(&dto.workspace_id).cloned();
                dto
            })
            .collect())
    })
    .await??;
    Ok(rows)
}

/// Board transitions. `queued→running` auto-dispatches a run (SPEC D6):
/// creates the Run row, drives it to running, executes via the facade and
/// settles the terminal state — persisting each `state_changed` event first
/// (iron rule).
pub async fn impl_update_task_status(
    state: &AppState,
    task_id: String,
    status: String,
) -> Result<(), IpcError> {
    let next = TaskStatus::parse(&status)
        .ok_or_else(|| IpcError::new("task.invalid_status", format!("unknown status {status}")))?;
    let path = state.db_path.clone();
    let tid = task_id.clone();
    tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        let task = repos::tasks_runs::get_task(&db.0, &tid)?;
        let now = now_ms();
        repos::tasks_runs::update_task_status(&db.0, &tid, task.status, next, now)?;
        append_domain_event(
            &db.0,
            "task.status_changed",
            serde_json::json!({ "taskId": tid, "to": next.as_str() }),
            now,
        )?;
        Ok(())
    })
    .await??;

    if next == TaskStatus::Running {
        dispatch_run(state, task_id.clone()).await?;
    }
    if next == TaskStatus::Cancelled {
        // Board-level cancel stops any in-flight background team runs.
        state.run_cancels.cancel_by_task(&task_id);
    }
    Ok(())
}

async fn dispatch_run(state: &AppState, task_id: String) -> Result<String, IpcError> {
    let path = state.db_path.clone();
    let run_id = nuomi_core::domain::new_id();
    let session_id = state.kernel.ensure_session_id().await?;
    let run = nuomi_core::domain::Run {
        id: run_id.clone(),
        task_id: task_id.clone(),
        session_id: session_id.clone(),
        status: RunState::Queued,
        heartbeat_at: now_ms(),
        created_at: now_ms(),
        updated_at: now_ms(),
    };
    {
        let path = path.clone();
        let run = run.clone();
        tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
            let db = Db::open(&path)?;
            migrations::run(&db.0)?;
            repos::tasks_runs::insert_run(&db.0, &run)?;
            if let Some(ws) = repos::workspace_open_state::find_focused(&db.0)? {
                repos::tasks_runs::bind_run_workspace(&db.0, &run.id, &ws.workspace_id)?;
            }
            transition_run(&db.0, &run.id, RunState::Queued, RunEvent::Start)?;
            Ok(())
        })
        .await??;
    }

    // Execute asynchronously; board updates arrive via `event://domain`.
    // The kernel is shared behind an Arc so the spawned task outlives the
    // command call.
    let kernel = state.kernel.clone();
    let rid = run_id.clone();
    tokio::spawn(async move {
        let result = kernel.run_task("execute dispatched task").await;
        let event = match &result {
            Ok(r) if !r.truncated => RunEvent::Succeed,
            _ => RunEvent::Fail,
        };
        let settled = tokio::task::spawn_blocking({
            let db_path = path.clone();
            let rid = rid.clone();
            move || -> Result<(), IpcError> {
                let db = Db::open(&db_path)?;
                migrations::run(&db.0)?;
                let current = repos::tasks_runs::get_run(&db.0, &rid)?.status;
                transition_run(&db.0, &rid, current, event)?;
                Ok(())
            }
        })
        .await;
        match settled {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                tracing::warn!(error = %e, run = %rid, "failed to settle run state")
            }
            Err(e) => {
                tracing::warn!(error = %e, run = %rid, "settle task join failed")
            }
        }
    });

    Ok(run_id)
}

/// Deletes a board task with its children: approvals → runs → task in ONE
/// SQLite transaction (the 0002 FKs have no CASCADE, so order matters and
/// atomicity keeps observers from seeing half states). Running tasks are
/// refused — cancel first. The append-only `events` log is intentionally
/// left untouched: dangling aggregates are acceptable history.
pub async fn impl_delete_task(state: &AppState, task_id: String) -> Result<(), IpcError> {
    let path = state.db_path.clone();
    let tid = task_id.clone();
    tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        let task = match repos::tasks_runs::get_task(&db.0, &tid) {
            Ok(task) => task,
            Err(StoreError::NotFound { .. }) => {
                return Err(IpcError::new(
                    "task.not_found",
                    format!("task#{tid} not found"),
                ))
            }
            Err(e) => return Err(e.into()),
        };
        if matches!(task.status, TaskStatus::Running) {
            return Err(IpcError::new(
                "task.invalid_status",
                format!("task {} is running; cancel it before deleting", task.id),
            ));
        }
        if !repos::tasks_runs::delete_cascade(&db.0, &tid)? {
            return Err(IpcError::new(
                "task.not_found",
                format!("task#{tid} not found"),
            ));
        }
        append_domain_event(&db.0, "task.deleted", task_id_payload(&tid), now_ms())?;
        Ok(())
    })
    .await?
}

/// Applies one state-machine step with the persisted-event-first iron rule.
pub(crate) fn transition_run(
    conn: &rusqlite::Connection,
    run_id: &str,
    expected: RunState,
    ev: RunEvent,
) -> Result<RunState, IpcError> {
    transition_run_with_detail(conn, run_id, expected, ev, None)
}

/// [`transition_run`] optionally embedding an error message into the
/// `state_changed` payload (failed terminal states carry why they failed).
pub(crate) fn transition_run_with_detail(
    conn: &rusqlite::Connection,
    run_id: &str,
    expected: RunState,
    ev: RunEvent,
    error_message: Option<&str>,
) -> Result<RunState, IpcError> {
    let next = expected
        .transition(ev)
        .map_err(|e| IpcError::new("domain.invalid", e.to_string()))?;
    let now = now_ms();
    let mut payload = serde_json::json!({ "from": expected.as_str(), "to": next.as_str() });
    if let Some(message) = error_message {
        payload["error"] = serde_json::Value::String(message.to_string());
    }
    repos::events::append(conn, "run", run_id, "state_changed", &payload, now)?;
    repos::tasks_runs::update_run_status(conn, run_id, expected, next, now)?;
    Ok(next)
}

/// Like [`transition_run_with_detail`] but also publishes `run.state_changed`
/// to the kernel bus when `bus` is provided (plan §5.3).
pub(crate) fn transition_run_and_notify(
    conn: &rusqlite::Connection,
    bus: Option<&nuomi_core::harness::EventBus>,
    run_id: &str,
    expected: RunState,
    ev: RunEvent,
    error_message: Option<&str>,
) -> Result<RunState, IpcError> {
    let next = transition_run_with_detail(conn, run_id, expected, ev, error_message)?;
    if let Some(bus) = bus {
        let mut payload = serde_json::json!({
            "runId": run_id,
            "from": expected.as_str(),
            "to": next.as_str(),
        });
        if let Some(msg) = error_message {
            payload["error"] = serde_json::Value::String(msg.to_string());
        }
        bus.publish(nuomi_core::harness::Event::new(
            "run.state_changed",
            payload,
        ));
    }
    Ok(next)
}

// ---------- runs ----------

pub async fn impl_get_run(state: &AppState, run_id: String) -> Result<RunDto, IpcError> {
    let path = state.db_path.clone();
    tokio::task::spawn_blocking(move || -> Result<RunDto, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        Ok(repos::tasks_runs::get_run(&db.0, &run_id)?.into())
    })
    .await?
}

pub async fn impl_list_runs_by_task(
    state: &AppState,
    task_id: String,
) -> Result<Vec<RunDto>, IpcError> {
    let path = state.db_path.clone();
    tokio::task::spawn_blocking(move || -> Result<Vec<RunDto>, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        Ok(repos::tasks_runs::list_runs_by_task(&db.0, &task_id)?
            .into_iter()
            .map(Into::into)
            .collect())
    })
    .await?
}

// ---------- approvals ----------

pub async fn impl_list_pending_approvals(
    state: &AppState,
    workspace_id: Option<String>,
) -> Result<Vec<ApprovalDto>, IpcError> {
    let path = state.db_path.clone();
    tokio::task::spawn_blocking(move || -> Result<Vec<ApprovalDto>, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        let approvals = match &workspace_id {
            Some(ws) => repos::tasks_runs::list_pending_approvals_by_workspace(&db.0, ws)?,
            None => repos::tasks_runs::list_pending_approvals(&db.0)?,
        };
        let ws_map = workspace_label_map(&db.0)?;
        let approval_ws_map: std::collections::HashMap<String, String> = {
            let mut stmt = db.0.prepare(
                "SELECT a.id, r.workspace_id FROM approvals a
                 JOIN runs r ON a.run_id = r.id WHERE a.decision = 'pending'",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            rows.filter_map(|r| r.ok()).collect()
        };
        Ok(approvals
            .into_iter()
            .map(|a| {
                let mut dto = ApprovalDto::from(a);
                if let Some(ws_id) = approval_ws_map.get(&dto.id) {
                    dto.workspace_id = ws_id.clone();
                    dto.workspace_label = ws_map.get(ws_id).cloned();
                }
                dto
            })
            .collect())
    })
    .await?
}

pub async fn impl_resolve_approval(
    state: &AppState,
    approval_id: String,
    approved: bool,
) -> Result<(), IpcError> {
    approval_gate::resolve_approval(
        state.db_path.clone(),
        &approval_id,
        if approved {
            ApprovalOutcome::Approved
        } else {
            ApprovalOutcome::Denied
        },
    )
    .await?;
    Ok(())
}

// ---------- proposals (P2-F 组 2: advisory team plans) ----------

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct TeamPlanDraftMemberDto {
    pub kind: String,
    pub ref_id: String,
    pub role_name: String,
    pub system_prompt: Option<String>,
}

/// Commit-complete projection of a stored team-plan proposal: everything the
/// approval will build, including system-prompt overrides.
#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct TeamPlanDraftDto {
    pub task: String,
    pub task_ids: Vec<String>,
    pub topology: TeamTopologyDto,
    pub members: Vec<TeamPlanDraftMemberDto>,
    pub max_rounds: Option<i64>,
    pub required: Vec<String>,
    pub rationale: String,
}

impl From<nuomi_core::services::TeamPlanDraft> for TeamPlanDraftDto {
    fn from(draft: nuomi_core::services::TeamPlanDraft) -> Self {
        Self {
            task: draft.task,
            task_ids: draft.task_ids,
            topology: topology_to_dto(draft.topology),
            members: draft
                .members
                .into_iter()
                .map(|m| TeamPlanDraftMemberDto {
                    kind: m.kind,
                    ref_id: m.id,
                    role_name: m.role_name,
                    system_prompt: m.system_prompt,
                })
                .collect(),
            max_rounds: draft.max_rounds,
            required: draft.required,
            rationale: draft.rationale,
        }
    }
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ProposalDto {
    pub id: String,
    pub kind: String,
    pub source: String,
    pub plan: TeamPlanDraftDto,
    pub status: String,
    pub workspace_id: String,
    pub workspace_label: Option<String>,
    pub created_at: i64,
    pub resolved_at: Option<i64>,
}

/// Pending team-plan proposals for the approvals inbox (merged with tool
/// approvals client-side). Only `kind = "team_plan"` rows surface; future
/// kinds stay invisible until a consumer ships.
pub async fn impl_list_proposals(
    state: &AppState,
    workspace_id: Option<String>,
) -> Result<Vec<ProposalDto>, IpcError> {
    let path = state.db_path.clone();
    tokio::task::spawn_blocking(move || -> Result<Vec<ProposalDto>, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        let proposals = match &workspace_id {
            Some(ws) => repos::proposals::list_pending_by_workspace(&db.0, ws)?,
            None => repos::proposals::list_pending(&db.0)?,
        };
        let ws_map = workspace_label_map(&db.0)?;
        let mut out = Vec::with_capacity(proposals.len());
        for proposal in proposals {
            if proposal.kind != "team_plan" {
                tracing::warn!(
                    proposal_id = %proposal.id, kind = %proposal.kind,
                    "skipping proposal of unknown kind"
                );
                continue;
            }
            let plan: nuomi_core::services::TeamPlanDraft =
                match serde_json::from_str(&proposal.plan_json) {
                    Ok(plan) => plan,
                    Err(error) => {
                        tracing::warn!(
                            proposal_id = %proposal.id, error = %error,
                            "skipping proposal with unreadable plan"
                        );
                        continue;
                    }
                };
            out.push(ProposalDto {
                workspace_label: ws_map.get(&proposal.workspace_id).cloned(),
                id: proposal.id,
                kind: proposal.kind,
                source: proposal.source,
                plan: TeamPlanDraftDto::from(plan),
                status: proposal.status.as_str().to_string(),
                workspace_id: proposal.workspace_id,
                created_at: proposal.created_at,
                resolved_at: proposal.resolved_at,
            });
        }
        Ok(out)
    })
    .await?
}

/// Resolves a pending proposal.
///
/// Deny = guarded status flip only. Approve = `form_team_from_plan`
/// (commits the recorded plan verbatim, re-validated against the current
/// catalog; drift failures bubble up while the proposal stays pending —
/// retryable or deniable) → mark approved → dispatch every recorded task
/// onto the fresh team, skipping tasks that are no longer startable
/// (deleted, or already running/done while the proposal waited).
pub async fn impl_resolve_proposal(
    state: &AppState,
    proposal_id: String,
    approved: bool,
) -> Result<(), IpcError> {
    let path = state.db_path.clone();
    if !approved {
        let pid = proposal_id.clone();
        tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
            let db = Db::open(&path)?;
            migrations::run(&db.0)?;
            repos::proposals::resolve(&db.0, &pid, ProposalStatus::Denied, now_ms())?;
            Ok(())
        })
        .await??;
        state
            .kernel
            .context()
            .bus()
            .publish(nuomi_core::harness::Event::new(
                "proposal.resolved",
                serde_json::json!({ "proposalId": proposal_id, "approved": false }),
            ));
        return Ok(());
    }

    // ---- approve ----
    let path = state.db_path.clone();
    let pid = proposal_id.clone();
    let draft = tokio::task::spawn_blocking(
        move || -> Result<nuomi_core::services::TeamPlanDraft, IpcError> {
            let db = Db::open(&path)?;
            migrations::run(&db.0)?;
            let proposal = repos::proposals::get(&db.0, &pid)?;
            if proposal.status != ProposalStatus::Pending {
                return Err(IpcError::new(
                    "proposal.already_resolved",
                    format!("proposal#{pid} is already {}", proposal.status.as_str()),
                ));
            }
            if proposal.kind != "team_plan" {
                return Err(IpcError::new(
                    "proposal.unsupported_kind",
                    format!("proposal#{pid} has kind '{}'", proposal.kind),
                ));
            }
            serde_json::from_str(&proposal.plan_json)
                .map_err(|error| IpcError::new("proposal.plan_unreadable", error.to_string()))
        },
    )
    .await??;

    // Commit the recorded plan; the team row is the irreversible step, so
    // it goes first — failures here leave the proposal pending.
    let formed = nuomi_core::services::form_team_from_plan(
        state.db_path.clone(),
        Some(state.kernel.context().bus()),
        None,
        draft.clone(),
        FORM_TEAM_MAX_MEMBERS,
    )
    .await
    .map_err(map_form_error)?;

    // The team exists — the proposal is settled from here on.
    let path = state.db_path.clone();
    let pid = proposal_id.clone();
    tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        repos::proposals::resolve(&db.0, &pid, ProposalStatus::Approved, now_ms())?;
        Ok(())
    })
    .await??;

    // Dispatch every recorded task onto the fresh team. Tasks may have
    // moved on while the proposal waited: skipping is the honest outcome,
    // not an error. Started runs backfill the task's assignee (ADR 0029).
    let formed_team_id = formed.team.id.clone();
    for task_id in &draft.task_ids {
        match impl_run_team_on_task(state, task_id.clone(), formed_team_id.clone()).await {
            Ok(_) => {
                let path = state.db_path.clone();
                let tid = task_id.clone();
                let backfill_team_id = formed_team_id.clone();
                let at = now_ms();
                if let Err(error) = tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
                    let db = Db::open(&path)?;
                    repos::tasks_runs::assign_task_team(&db.0, &tid, &backfill_team_id, at)?;
                    Ok(())
                })
                .await
                {
                    tracing::warn!(
                        task_id = %task_id, error = %error,
                        "proposal dispatch: assignee backfill skipped"
                    );
                }
            }
            Err(error) => {
                tracing::warn!(
                    task_id = %task_id, error = %error,
                    "proposal dispatch skipped a task"
                );
            }
        }
    }

    state
        .kernel
        .context()
        .bus()
        .publish(nuomi_core::harness::Event::new(
            "proposal.resolved",
            serde_json::json!({
                "proposalId": proposal_id,
                "approved": true,
                "teamId": formed.team.id,
            }),
        ));
    Ok(())
}

/// In-chat confirmation of a steward direct dispatch (ADR 0029): confirmed
/// means `run_team_on_task` on the named team, with the assignee backfilled;
/// declined is a plain no-op. The dispatch tool itself only validated
/// targets — this is where the run actually starts.
pub async fn impl_steward_confirm_task_dispatch(
    state: &AppState,
    task_id: String,
    team_id: String,
    confirmed: bool,
) -> Result<Option<RunDto>, IpcError> {
    if !confirmed {
        return Ok(None);
    }
    let run = impl_run_team_on_task(state, task_id.clone(), team_id.clone()).await?;
    let path = state.db_path.clone();
    let at = now_ms();
    if let Err(error) = tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
        let db = Db::open(&path)?;
        repos::tasks_runs::assign_task_team(&db.0, &task_id, &team_id, at)?;
        Ok(())
    })
    .await
    {
        tracing::warn!(
            task_id = %run.task_id, error = %error,
            "direct dispatch: assignee backfill skipped"
        );
    }
    Ok(Some(run))
}

/// In-chat confirmation of a steward-initiated message to another RoleAgent
/// conversation (ADR-0050). The pending row is authoritative: only
/// `pending_id` + `confirmed` cross the IPC boundary, and
/// `claim_and_enqueue` atomically consumes the row (pending -> sent plus the
/// message_queue insert) so replayed or duplicate confirms never enqueue
/// twice. A missing/invalid target cancels the pending row and errors.
/// AppHandle-free core of the confirm IPC: validates the pending row,
/// re-validates the target (cancelling the row when it became invalid) and
/// claims + enqueues atomically. Split out so it is unit-testable without a
/// Tauri runtime.
fn confirm_pending_conversation_message(
    conn: &rusqlite::Connection,
    pending_id: &str,
) -> Result<(nuomi_core::domain::MessageQueueEntry, String), IpcError> {
    let pending = repos::steward_pending_messages::get(conn, pending_id)?.ok_or_else(|| {
        IpcError::new(
            "steward.conversation_message_not_pending",
            "pending message not found or already resolved",
        )
    })?;
    if pending.status != repos::steward_pending_messages::STATUS_PENDING {
        return Err(IpcError::new(
            "steward.conversation_message_not_pending",
            "pending message is no longer pending",
        ));
    }
    if let Err(error) =
        nuomi_core::steward::targets::load_target_conversation(conn, &pending.target_session_id)
    {
        let _ = repos::steward_pending_messages::cancel_pending(conn, &pending.id, now_ms());
        return Err(IpcError::new(
            "steward.conversation_target_invalid",
            error.to_string(),
        ));
    }
    let now = now_ms();
    let (row, entry) = repos::steward_pending_messages::claim_and_enqueue(conn, &pending.id, now)?
        .ok_or_else(|| {
            IpcError::new(
                "steward.conversation_message_not_pending",
                "pending message is no longer pending",
            )
        })?;
    Ok((entry, row.target_session_id))
}

/// AppHandle-free cancel path for the confirm IPC (declined confirmation).
fn cancel_pending_conversation_message(
    conn: &rusqlite::Connection,
    pending_id: &str,
) -> Result<(), IpcError> {
    repos::steward_pending_messages::cancel_pending(conn, pending_id, now_ms())?;
    Ok(())
}

pub async fn impl_steward_confirm_conversation_message(
    app_handle: tauri::AppHandle,
    state: &AppState,
    pending_id: String,
    confirmed: bool,
) -> Result<Option<MessageQueueItemDto>, IpcError> {
    let db_path = state.db_path.clone();
    if !confirmed {
        tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
            let db = Db::open(&db_path)?;
            cancel_pending_conversation_message(&db.0, &pending_id)
        })
        .await
        .map_err(join_err)??;
        return Ok(None);
    }

    let (entry, target_session_id) = tokio::task::spawn_blocking(
        move || -> Result<(nuomi_core::domain::MessageQueueEntry, String), IpcError> {
            let db = Db::open(&db_path)?;
            confirm_pending_conversation_message(&db.0, &pending_id)
        },
    )
    .await
    .map_err(join_err)??;

    wake_queue_drainer(app_handle, target_session_id).await?;
    Ok(Some(MessageQueueItemDto {
        id: entry.id,
        text: entry.text,
        seq: entry.seq,
        created_at: entry.created_at,
    }))
}

/// Persists a pending team-plan proposal and announces it on the bus. The
/// shared producer path for scheduled spontaneous formation (P2-F 组 3) and
/// idle backlog scans (组 4, ADR-0023) — not an IPC command; each producer
/// keeps its own trigger logic and calls this with a finished draft.
pub async fn impl_create_team_proposal(
    state: &AppState,
    draft: nuomi_core::services::TeamPlanDraft,
    source: &str,
    workspace_id: &str,
) -> Result<Proposal, IpcError> {
    let plan_json = serde_json::to_string(&draft)
        .map_err(|error| IpcError::new("proposal.plan_unserializable", error.to_string()))?;
    let proposal = Proposal {
        id: nuomi_core::domain::new_id(),
        kind: "team_plan".to_string(),
        source: source.to_string(),
        plan_json,
        status: ProposalStatus::Pending,
        workspace_id: workspace_id.to_string(),
        resolved_at: None,
        created_at: now_ms(),
    };
    let path = state.db_path.clone();
    let row = proposal.clone();
    tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        repos::proposals::insert(&db.0, &row)?;
        Ok(())
    })
    .await??;
    state
        .kernel
        .context()
        .bus()
        .publish(nuomi_core::harness::Event::new(
            "proposal.created",
            serde_json::json!({
                "proposalId": proposal.id,
                "source": source,
                "taskId": draft.task_ids.first(),
                "teamMemberCount": draft.members.len(),
                "workspaceId": workspace_id,
            }),
        ));
    Ok(proposal)
}

// ---------- idle proposal (ADR 0023, P2-F 组 4) ----------

#[derive(Debug, Clone, Copy, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct IdleProposalSettingsDto {
    pub enabled: bool,
    pub timeout_minutes: u32,
}

#[derive(Debug, Clone, Copy, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct IdleProposalSettingsInput {
    pub enabled: bool,
    pub timeout_minutes: u32,
}

/// Frontend-reported idle check (ADR 0023): runs the decision table
/// (config / focused-workspace backlog / anti-nag gates) and, on a pass,
/// plans one backlog-cleanup team and records a pending advisory
/// proposal. Returns the created proposal, or `None` when any gate said
/// no. Planning failures degrade to `None` with a warn log — advisory
/// proposals are never worth an error toast; the next idle window
/// retries naturally.
pub async fn impl_idle_check(state: &AppState) -> Result<Option<ProposalDto>, IpcError> {
    let path = state.db_path.clone();
    let verdict = tokio::task::spawn_blocking(
        move || -> Result<(nuomi_core::services::IdleCheckOutcome, Option<String>), IpcError> {
            let db = Db::open(&path)?;
            migrations::run(&db.0)?;
            let focused = repos::workspace_open_state::find_focused(&db.0)?;
            let workspace_id = focused.map(|r| r.workspace_id);
            let now = now_ms();
            let outcome =
                nuomi_core::services::evaluate_idle_proposal(&db.0, now, workspace_id.as_deref())?;
            Ok((outcome, workspace_id))
        },
    )
    .await??;
    let (outcome, workspace_id) = verdict;
    let tasks = match outcome {
        nuomi_core::services::IdleCheckOutcome::Trigger { tasks } => tasks,
        nuomi_core::services::IdleCheckOutcome::SkipDisabled => {
            tracing::info!("idle check: disabled — skipping");
            return Ok(None);
        }
        nuomi_core::services::IdleCheckOutcome::SkipNoBacklog { queued } => {
            tracing::info!(queued, "idle check: backlog below threshold — skipping");
            return Ok(None);
        }
        nuomi_core::services::IdleCheckOutcome::SkipPendingProposal => {
            tracing::info!("idle check: a pending idle proposal already exists — skipping");
            return Ok(None);
        }
        nuomi_core::services::IdleCheckOutcome::SkipCooldown { remaining_ms } => {
            tracing::info!(remaining_ms, "idle check: cooldown active — skipping");
            return Ok(None);
        }
    };
    let workspace_id = workspace_id.unwrap_or_else(|| "__migrated__".to_string());
    let prompt = nuomi_core::services::backlog_prompt(&tasks);
    let task_ids = tasks.iter().map(|t| t.id.clone()).collect::<Vec<_>>();
    let draft = match nuomi_core::services::draft_team_plan(
        state.db_path.clone(),
        state.secrets.clone(),
        Some(state.current_workspace()),
        &prompt,
        task_ids,
        FORM_TEAM_MAX_MEMBERS,
    )
    .await
    {
        Ok(draft) => draft,
        Err(e) => {
            tracing::warn!(error = %e, "idle check: team planning failed — no proposal recorded");
            return Ok(None);
        }
    };
    let proposal = impl_create_team_proposal(
        state,
        draft,
        nuomi_core::services::IDLE_PROPOSAL_SOURCE,
        &workspace_id,
    )
    .await?;
    let plan: nuomi_core::services::TeamPlanDraft = serde_json::from_str(&proposal.plan_json)
        .map_err(|error| IpcError::new("proposal.plan_unreadable", error.to_string()))?;
    Ok(Some(ProposalDto {
        id: proposal.id,
        kind: proposal.kind,
        source: proposal.source,
        plan: TeamPlanDraftDto::from(plan),
        status: proposal.status.as_str().to_string(),
        workspace_id: proposal.workspace_id,
        workspace_label: None,
        created_at: proposal.created_at,
        resolved_at: proposal.resolved_at,
    }))
}

/// Reads the two Settings-visible idle-proposal keys (ADR 0023 决策 7 —
/// the backlog threshold / cooldown keys stay documented defaults).
pub async fn impl_get_idle_proposal_settings(
    state: &AppState,
) -> Result<IdleProposalSettingsDto, IpcError> {
    let path = state.db_path.clone();
    let settings =
        tokio::task::spawn_blocking(move || -> Result<IdleProposalSettingsDto, IpcError> {
            let db = Db::open(&path)?;
            migrations::run(&db.0)?;
            let config = nuomi_core::services::IdleProposalConfig::load(&db.0);
            Ok(IdleProposalSettingsDto {
                enabled: config.enabled,
                timeout_minutes: u32::try_from(config.timeout_minutes)
                    .unwrap_or(nuomi_core::services::IDLE_DEFAULT_TIMEOUT_MINUTES as u32),
            })
        })
        .await??;
    Ok(settings)
}

/// Persists the two Settings-visible keys. `timeout_minutes` must be > 0;
/// the backlog/cooldown keys are left untouched.
pub async fn impl_set_idle_proposal_settings(
    state: &AppState,
    input: IdleProposalSettingsInput,
) -> Result<(), IpcError> {
    if input.timeout_minutes == 0 {
        return Err(IpcError::new(
            "idle_proposal.invalid_timeout",
            "timeout_minutes must be greater than zero",
        ));
    }
    let path = state.db_path.clone();
    tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        repos::settings::set(
            &db.0,
            nuomi_core::services::IDLE_ENABLED_KEY,
            &input.enabled.to_string(),
        )?;
        repos::settings::set(
            &db.0,
            nuomi_core::services::IDLE_TIMEOUT_KEY,
            &input.timeout_minutes.to_string(),
        )?;
        Ok(())
    })
    .await??;
    Ok(())
}

// ---------- workspace ----------

pub async fn impl_list_dir(
    state: &AppState,
    path: String,
    workspace_id: Option<String>,
) -> Result<Vec<FileEntryDto>, IpcError> {
    let ws = state.workspace_for(workspace_id.as_deref())?;
    Ok(ws
        .list_dir(&path)?
        .into_iter()
        .map(|e| FileEntryDto {
            name: e.name,
            is_dir: e.is_dir,
            size: e.size,
        })
        .collect())
}

pub async fn impl_read_file(
    state: &AppState,
    path: String,
    workspace_id: Option<String>,
) -> Result<String, IpcError> {
    // ADR-0021: a workspace may have multiple mounted work directories and
    // the active directory follows the most recently focused one. A file tab
    // stores only a relative path, so a read must search every mounted
    // directory (active first) — otherwise switching the active directory
    // (e.g. by adding a new one) makes already-open tabs unreadable.
    let roots = state.workspace_all_roots(workspace_id.as_deref())?;
    let mut last_err: Option<nuomi_core::services::WorkspaceError> = None;
    for root in &roots {
        let svc = match nuomi_core::services::WorkspaceService::new(root.clone()) {
            Ok(s) => s,
            Err(e) => {
                last_err = Some(e);
                continue;
            }
        };
        match svc.read_file(&path) {
            Ok(content) => return Ok(content),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.map(IpcError::from).unwrap_or_else(|| {
        IpcError::new("workspace.invalid_path", format!("not a file: {}", path))
    }))
}

pub async fn impl_write_file(
    state: &AppState,
    path: String,
    content: String,
    workspace_id: Option<String>,
) -> Result<(), IpcError> {
    // ADR-0021: write to the directory that already contains the file (preserve
    // origin across active-directory switches); for a brand-new file, write to
    // the active (first) root. This keeps an edited tab saving back to its
    // source directory instead of silently forking a copy under the active dir.
    let roots = state.workspace_all_roots(workspace_id.as_deref())?;
    let mut last_err: Option<nuomi_core::services::WorkspaceError> = None;
    for root in &roots {
        let svc = match nuomi_core::services::WorkspaceService::new(root.clone()) {
            Ok(s) => s,
            Err(e) => {
                last_err = Some(e);
                continue;
            }
        };
        if svc.resolve(&path).map(|p| p.is_file()).unwrap_or(false) {
            svc.write_file_atomic(&path, &content)?;
            return Ok(());
        }
    }
    if let Some(root) = roots.first() {
        let svc = nuomi_core::services::WorkspaceService::new(root.clone())?;
        svc.write_file_atomic(&path, &content)?;
        return Ok(());
    }
    Err(last_err.map(IpcError::from).unwrap_or_else(|| {
        IpcError::new("workspace.invalid_path", format!("not a file: {}", path))
    }))
}

pub async fn impl_create_file(
    state: &AppState,
    path: String,
    content: String,
    workspace_id: Option<String>,
) -> Result<(), IpcError> {
    state
        .workspace_for(workspace_id.as_deref())?
        .create_file(&path, &content)?;
    Ok(())
}

pub async fn impl_create_dir(
    state: &AppState,
    path: String,
    workspace_id: Option<String>,
) -> Result<(), IpcError> {
    state
        .workspace_for(workspace_id.as_deref())?
        .create_dir(&path)?;
    Ok(())
}

pub async fn impl_delete(
    state: &AppState,
    path: String,
    workspace_id: Option<String>,
) -> Result<(), IpcError> {
    state
        .workspace_for(workspace_id.as_deref())?
        .delete(&path)?;
    Ok(())
}

pub async fn impl_rename(
    state: &AppState,
    from: String,
    to: String,
    workspace_id: Option<String>,
) -> Result<(), IpcError> {
    state
        .workspace_for(workspace_id.as_deref())?
        .rename(&from, &to)?;
    Ok(())
}

pub async fn impl_copy(
    state: &AppState,
    from: String,
    to: String,
    workspace_id: Option<String>,
) -> Result<(), IpcError> {
    state
        .workspace_for(workspace_id.as_deref())?
        .copy(&from, &to)?;
    Ok(())
}

// ---------- git ----------

pub async fn impl_git_status(
    state: &AppState,
    workspace_id: Option<String>,
) -> Result<Vec<GitStatusDto>, IpcError> {
    let git = state.git_for(workspace_id.as_deref())?;
    Ok(git
        .status()
        .await?
        .into_iter()
        .map(|e| GitStatusDto {
            index_status: e.index_status.to_string(),
            worktree_status: e.worktree_status.to_string(),
            path: e.path,
        })
        .collect())
}

pub async fn impl_git_log(
    state: &AppState,
    limit: u32,
    workspace_id: Option<String>,
) -> Result<Vec<GitCommitDto>, IpcError> {
    let git = state.git_for(workspace_id.as_deref())?;
    Ok(git
        .log(limit)
        .await?
        .into_iter()
        .map(|c| GitCommitDto {
            hash: c.hash,
            subject: c.subject,
            author: c.author,
        })
        .collect())
}

pub async fn impl_git_stage(
    state: &AppState,
    paths: Vec<String>,
    workspace_id: Option<String>,
) -> Result<(), IpcError> {
    let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    state.git_for(workspace_id.as_deref())?.stage(&refs).await?;
    Ok(())
}

pub async fn impl_git_commit(
    state: &AppState,
    message: String,
    workspace_id: Option<String>,
) -> Result<String, IpcError> {
    if message.trim().is_empty() {
        return Err(IpcError::new(
            "git.empty_message",
            "commit message must not be empty",
        ));
    }
    Ok(state
        .git_for(workspace_id.as_deref())?
        .commit(&message)
        .await?)
}

pub async fn impl_git_push(
    state: &AppState,
    remote: String,
    branch: String,
    workspace_id: Option<String>,
) -> Result<String, IpcError> {
    Ok(state
        .git_for(workspace_id.as_deref())?
        .push(&remote, &branch)
        .await?)
}

pub async fn impl_git_worktrees(
    state: &AppState,
    workspace_id: Option<String>,
) -> Result<Vec<GitWorktreeDto>, IpcError> {
    let ws = state.workspace_for(workspace_id.as_deref())?;
    let root_str = ws.root().to_string_lossy().to_string();
    let git = GitService::new(ws.root().to_path_buf());
    Ok(git
        .list_worktrees()
        .await?
        .into_iter()
        .map(|w| GitWorktreeDto {
            is_current: w.path == root_str,
            path: w.path,
            head: w.head,
            branch: w.branch,
        })
        .collect())
}

pub async fn impl_git_diff(
    state: &AppState,
    path: String,
    staged: bool,
    workspace_id: Option<String>,
) -> Result<String, IpcError> {
    let git = state.git_for(workspace_id.as_deref())?;
    let out = git.diff_for_path(&path, staged).await?;
    if out.trim().is_empty() {
        // Untracked files have no diff at all (they only ever appear in the
        // status list), so synthesize one against /dev/null. A tracked file
        // with an empty diff is not in the status list in the first place.
        return Ok(git.diff_untracked(&path).await?);
    }
    Ok(out)
}

pub async fn impl_git_staged_diff(
    state: &AppState,
    workspace_id: Option<String>,
) -> Result<String, IpcError> {
    Ok(state
        .git_for(workspace_id.as_deref())?
        .diff_staged()
        .await?)
}

// ---------- ai commit ----------

pub async fn impl_list_commit_agents(
    state: &AppState,
) -> Result<Vec<CommitAgentOptionDto>, IpcError> {
    let path = state.db_path.clone();
    let rows = tokio::task::spawn_blocking(move || -> Result<Vec<_>, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        Ok(nuomi_core::services::ai_commit_list_commit_agents(&db.0)?)
    })
    .await??;
    Ok(rows.into_iter().map(CommitAgentOptionDto::from).collect())
}

pub async fn impl_ai_commit_generate(
    state: &AppState,
    workspace_id: Option<String>,
    role_agent: Option<AgentRefInput>,
    request_id: Option<String>,
) -> Result<AiCommitResultDto, IpcError> {
    let parsed = role_agent
        .as_ref()
        .and_then(|a| AgentRefKind::parse(&a.kind).map(|k| (k, a.id.clone())));

    // The Git page may show a non-focused workspace; use the same
    // workspace-scoped GitService as the status/diff/log commands.
    let git = state.git_for(workspace_id.as_deref())?;
    let db_path = state.db_path.clone();
    let secrets = state.secrets.clone();
    let cwd = Some(git.repo_root().to_path_buf());
    let cancel = request_id
        .as_deref()
        .map(|id| state.ai_commit_cancels.begin(id));

    let result =
        nuomi_core::services::ai_commit_generate(parsed, db_path, secrets, cwd, &git, cancel).await;

    if let Some(id) = request_id.as_deref() {
        state.ai_commit_cancels.finish(id);
    }

    match result {
        Ok(result) => Ok(AiCommitResultDto::from(result)),
        Err(e) => Err(map_ai_commit_error(e)),
    }
}

/// Cancels an in-flight AI commit generation by its request id.
pub fn impl_ai_commit_cancel(state: &AppState, request_id: String) -> Result<bool, IpcError> {
    Ok(state.ai_commit_cancels.cancel(&request_id))
}

fn map_ai_commit_error(e: nuomi_core::services::AiCommitError) -> IpcError {
    use nuomi_core::services::AiCommitError;
    match e {
        AiCommitError::NoStagedChanges => {
            IpcError::new("ai_commit.no_staged_changes", "no staged changes to commit")
        }
        AiCommitError::AgentUnavailable(msg) => IpcError::new("ai_commit.agent_unavailable", msg),
        AiCommitError::GenerationFailed(msg) => IpcError::new("ai_commit.generation_failed", msg),
        AiCommitError::EmptyResult => {
            IpcError::new("ai_commit.empty_result", "AI returned empty content")
        }
        AiCommitError::Timeout(ms) => IpcError::new(
            "ai_commit.timeout",
            format!("generation timed out after {ms}ms"),
        ),
        AiCommitError::Cancelled => IpcError::new("ai_commit.cancelled", "generation cancelled"),
        AiCommitError::Join(e) => IpcError::from(e),
        AiCommitError::Core(e) => IpcError::from(e),
    }
}

// ---------- schedules ----------

pub async fn impl_create_schedule(
    state: &AppState,
    name: String,
    cron_expr: String,
    task_title: String,
    task_description: String,
) -> Result<ScheduleDto, IpcError> {
    // Validate expression up-front (parse errors surface immediately).
    parse_schedule(&cron_expr)
        .map_err(|e| IpcError::new("scheduler.bad_expression", e.to_string()))?;
    let path = state.db_path.clone();
    let created = tokio::task::spawn_blocking(move || -> Result<Schedule, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        let ws = repos::workspace_open_state::find_focused(&db.0)?.ok_or_else(|| {
            IpcError::new(
                "scheduler.no_focused_workspace",
                "请先开启工作区后再创建定时任务",
            )
        })?;
        let now = now_ms();
        let schedule = Schedule {
            id: nuomi_core::domain::new_id(),
            name,
            cron_expr,
            task_title,
            task_description,
            enabled: true,
            last_triggered_at: None,
            next_trigger_at: None,
            created_at: now,
            updated_at: now,
            target_kind: ScheduleTargetKind::Task,
            agent: None,
            team_id: None,
            session_mode: ScheduleSessionMode::PerTrigger,
            session_id: None,
            auto_dispatch: true,
            workspace_id: ws.workspace_id,
        };
        repos::tasks_runs::insert_schedule(&db.0, &schedule)?;
        append_domain_event(
            &db.0,
            "schedule.created",
            serde_json::json!({ "scheduleId": schedule.id }),
            schedule.created_at,
        )?;
        Ok(schedule)
    })
    .await??;
    Ok(ScheduleDto::from(created))
}

pub async fn impl_list_schedules(
    state: &AppState,
    workspace_id: Option<String>,
) -> Result<Vec<ScheduleDto>, IpcError> {
    let path = state.db_path.clone();
    let rows = tokio::task::spawn_blocking(move || -> Result<Vec<ScheduleDto>, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        let schedules = match &workspace_id {
            Some(ws) => repos::tasks_runs::list_schedules_by_workspace(&db.0, ws, 200)?,
            None => repos::tasks_runs::list_schedules(&db.0, 200)?,
        };
        let ws_map = workspace_label_map(&db.0)?;
        let mut out = Vec::with_capacity(schedules.len());
        for schedule in &schedules {
            let mut dto = ScheduleDto::from(schedule.clone());
            dto.workspace_label = ws_map.get(&schedule.workspace_id).cloned();
            if let Some(agent) =
                nuomi_core::services::name_agent_ref(&db.0, schedule.agent.as_ref())?
            {
                dto.agent = Some(AgentRefDto {
                    kind: agent.kind.as_str().to_string(),
                    id: agent.id,
                    name: agent.name,
                });
            }
            out.push(dto);
        }
        Ok(out)
    })
    .await??;
    Ok(rows)
}

pub async fn impl_toggle_schedule(
    state: &AppState,
    schedule_id: String,
    enabled: bool,
) -> Result<(), IpcError> {
    let path = state.db_path.clone();
    tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        repos::tasks_runs::set_schedule_enabled(&db.0, &schedule_id, enabled, now_ms())?;
        Ok(())
    })
    .await?
}

pub async fn impl_delete_schedule(state: &AppState, schedule_id: String) -> Result<(), IpcError> {
    let path = state.db_path.clone();
    let sid = schedule_id.clone();
    tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        let mut s = match repos::tasks_runs::get_schedule(&db.0, &sid) {
            Ok(s) => s,
            Err(e) => return Err(e.into()),
        };
        s.enabled = false;
        s.updated_at = now_ms();
        // v1: soft-delete by disable+rename tombstone (append-only philosophy
        // lives in events; schedules table has no delete guard, but we keep
        // history via the domain event below).
        s.name = format!("{}#deleted#{}", s.name, s.id);
        repos::tasks_runs::update_schedule(&db.0, &s)?;
        append_domain_event(
            &db.0,
            "schedule.deleted",
            serde_json::json!({ "scheduleId": sid }),
            now_ms(),
        )?;
        Ok(())
    })
    .await?
}

// ---------- settings / providers ----------

/// Provider-level settings mirrored from
/// `nuomi_core::domain::entities::ProviderSettings` (stored inside the
/// provider row's `params_json` under the `"settings"` key).
#[derive(Debug, Clone, Default, Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ProviderSettingsDto {
    /// Per-model entries with capability tags. Legacy string model ids are
    /// normalized to `{ id, capabilities: ["reasoning"] }` by the entity.
    #[serde(default)]
    pub models: Vec<ModelEntryDto>,
    #[serde(default)]
    pub default_model: Option<String>,
    #[serde(default)]
    pub temperature: Option<f64>,
    #[serde(default)]
    pub top_p: Option<f64>,
    #[serde(default)]
    pub max_tokens: Option<i64>,
    #[serde(default)]
    pub priority: Option<f64>,
    /// Per-provider local network proxy (`http://host:port`); `None` = direct.
    #[serde(default)]
    pub proxy: Option<String>,
    /// Per-provider reasoning levels (empty = protocol default).
    #[serde(default)]
    pub supported_reasoning_efforts: Vec<ReasoningEffortDto>,
    #[serde(default)]
    pub enabled: bool,
    /// Auth mode (ADR-0049 D4): `bearer` needs a key, `none` marks a keyless
    /// local endpoint (Ollama / vLLM / LM Studio).
    #[serde(default)]
    pub auth_mode: AuthModeDto,
}

/// Provider auth mode (mirrors `nuomi_core::domain::AuthMode`).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, serde::Deserialize, specta::Type,
)]
#[serde(rename_all = "lowercase")]
pub enum AuthModeDto {
    #[default]
    Bearer,
    None,
}

impl From<nuomi_core::domain::AuthMode> for AuthModeDto {
    fn from(mode: nuomi_core::domain::AuthMode) -> Self {
        match mode {
            nuomi_core::domain::AuthMode::Bearer => Self::Bearer,
            nuomi_core::domain::AuthMode::None => Self::None,
        }
    }
}

impl From<AuthModeDto> for nuomi_core::domain::AuthMode {
    fn from(mode: AuthModeDto) -> Self {
        match mode {
            AuthModeDto::Bearer => Self::Bearer,
            AuthModeDto::None => Self::None,
        }
    }
}

/// One model exposed by a provider endpoint plus its capability tags
/// (KiloCode-style per-model capabilities).
#[derive(Debug, Clone, PartialEq, Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ModelEntryDto {
    pub id: String,
    pub capabilities: Vec<CapabilityDto>,
    #[serde(default)]
    pub temperature: Option<f64>,
    #[serde(default)]
    pub top_p: Option<f64>,
    #[serde(default)]
    pub max_tokens: Option<i64>,
    #[serde(default)]
    pub reasoning_effort: Option<ReasoningEffortDto>,
}

/// Per-model reasoning level (mirrors `nuomi_core::domain::ReasoningEffort`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffortDto {
    Low,
    Medium,
    High,
    XHigh,
    Max,
    Ultra,
}

impl From<nuomi_core::domain::ReasoningEffort> for ReasoningEffortDto {
    fn from(e: nuomi_core::domain::ReasoningEffort) -> Self {
        match e {
            nuomi_core::domain::ReasoningEffort::Low => Self::Low,
            nuomi_core::domain::ReasoningEffort::Medium => Self::Medium,
            nuomi_core::domain::ReasoningEffort::High => Self::High,
            nuomi_core::domain::ReasoningEffort::XHigh => Self::XHigh,
            nuomi_core::domain::ReasoningEffort::Max => Self::Max,
            nuomi_core::domain::ReasoningEffort::Ultra => Self::Ultra,
        }
    }
}

impl From<ReasoningEffortDto> for nuomi_core::domain::ReasoningEffort {
    fn from(e: ReasoningEffortDto) -> Self {
        match e {
            ReasoningEffortDto::Low => Self::Low,
            ReasoningEffortDto::Medium => Self::Medium,
            ReasoningEffortDto::High => Self::High,
            ReasoningEffortDto::XHigh => Self::XHigh,
            ReasoningEffortDto::Max => Self::Max,
            ReasoningEffortDto::Ultra => Self::Ultra,
        }
    }
}

/// System modality capability (mirrors `nuomi_core::domain::Capability`).
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    serde::Deserialize,
    specta::Type,
)]
#[serde(rename_all = "lowercase")]
pub enum CapabilityDto {
    Reasoning,
    Image,
    Voice,
    Video,
    /// Text-embedding endpoint (ADR-0044).
    Embedding,
}

impl From<nuomi_core::domain::Capability> for CapabilityDto {
    fn from(c: nuomi_core::domain::Capability) -> Self {
        match c {
            nuomi_core::domain::Capability::Reasoning => Self::Reasoning,
            nuomi_core::domain::Capability::Image => Self::Image,
            nuomi_core::domain::Capability::Voice => Self::Voice,
            nuomi_core::domain::Capability::Video => Self::Video,
            nuomi_core::domain::Capability::Embedding => Self::Embedding,
        }
    }
}

impl From<CapabilityDto> for nuomi_core::domain::Capability {
    fn from(c: CapabilityDto) -> Self {
        match c {
            CapabilityDto::Reasoning => nuomi_core::domain::Capability::Reasoning,
            CapabilityDto::Image => nuomi_core::domain::Capability::Image,
            CapabilityDto::Voice => nuomi_core::domain::Capability::Voice,
            CapabilityDto::Video => nuomi_core::domain::Capability::Video,
            CapabilityDto::Embedding => nuomi_core::domain::Capability::Embedding,
        }
    }
}

fn caps_to_dto(caps: &[nuomi_core::domain::Capability]) -> Vec<CapabilityDto> {
    caps.iter().copied().map(CapabilityDto::from).collect()
}

fn caps_from_dto(caps: &[CapabilityDto]) -> Vec<nuomi_core::domain::Capability> {
    caps.iter()
        .copied()
        .map(nuomi_core::domain::Capability::from)
        .collect()
}

impl ProviderSettingsDto {
    fn from_entity(settings: nuomi_core::domain::entities::ProviderSettings) -> Self {
        Self {
            models: settings
                .models
                .into_iter()
                .map(|m| ModelEntryDto {
                    id: m.id,
                    capabilities: caps_to_dto(&m.capabilities),
                    temperature: m.temperature,
                    top_p: m.top_p,
                    max_tokens: m.max_tokens,
                    reasoning_effort: m.reasoning_effort.map(ReasoningEffortDto::from),
                })
                .collect(),
            default_model: settings.default_model,
            temperature: settings.temperature,
            top_p: settings.top_p,
            max_tokens: settings.max_tokens,
            priority: settings.priority,
            proxy: settings.proxy,
            supported_reasoning_efforts: settings
                .supported_reasoning_efforts
                .into_iter()
                .map(ReasoningEffortDto::from)
                .collect(),
            enabled: settings.enabled,
            auth_mode: settings.auth_mode.into(),
        }
    }

    fn into_entity(self) -> nuomi_core::domain::entities::ProviderSettings {
        nuomi_core::domain::entities::ProviderSettings {
            models: self
                .models
                .into_iter()
                .map(|m| nuomi_core::domain::ModelEntry {
                    id: m.id,
                    capabilities: caps_from_dto(&m.capabilities),
                    temperature: m.temperature,
                    top_p: m.top_p,
                    max_tokens: m.max_tokens,
                    reasoning_effort: m.reasoning_effort.map(Into::into),
                })
                .collect(),
            default_model: self.default_model,
            temperature: self.temperature,
            top_p: self.top_p,
            max_tokens: self.max_tokens,
            priority: self.priority,
            proxy: self.proxy,
            supported_reasoning_efforts: self
                .supported_reasoning_efforts
                .into_iter()
                .map(Into::into)
                .collect(),
            enabled: self.enabled,
            auth_mode: self.auth_mode.into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ProviderInput {
    /// `None` inserts a fresh row; `Some(id)` updates that row in place.
    pub id: Option<String>,
    pub name: String,
    pub protocol: ProviderProtocolDto,
    pub base_url: String,
    pub capabilities: Vec<String>,
    pub is_master: bool,
    /// Plaintext only in transit — stored straight into the OS keyring,
    /// never persisted to SQLite or logs.
    pub api_key: Option<String>,
    /// Model/routing settings (persisted inside `params_json`).
    pub settings: ProviderSettingsDto,
}

fn protocol_from_dto(p: ProviderProtocolDto) -> ProviderProtocol {
    match p {
        ProviderProtocolDto::OpenAiCompatible => ProviderProtocol::OpenAiCompatible,
        ProviderProtocolDto::AnthropicCompatible => ProviderProtocol::AnthropicCompatible,
        ProviderProtocolDto::SenseNova => ProviderProtocol::SenseNova,
    }
}

fn protocol_to_dto(p: ProviderProtocol) -> ProviderProtocolDto {
    match p {
        ProviderProtocol::OpenAiCompatible => ProviderProtocolDto::OpenAiCompatible,
        ProviderProtocol::AnthropicCompatible => ProviderProtocolDto::AnthropicCompatible,
        ProviderProtocol::SenseNova => ProviderProtocolDto::SenseNova,
    }
}

/// `id` is the update handle: an existing provider id is updated in place
/// (keeping `created_at` and — when no new key is supplied — the stored
/// keyring reference), otherwise a fresh row is inserted. The `name` column
/// stays UNIQUE, so renaming onto a taken name fails at the store layer.
pub async fn impl_upsert_provider(
    state: &AppState,
    provider: ProviderInput,
) -> Result<(), IpcError> {
    // ADR-0049 D9: a stale `default_model` (not listed in `models`) would
    // break every unpinned role bound to this provider at write/run time —
    // reject before any secret/DB write so the user fixes it at the source.
    if let Some(default) = provider.settings.default_model.as_deref() {
        if !provider.settings.models.is_empty()
            && !provider.settings.models.iter().any(|m| m.id == default)
        {
            return Err(IpcError::with_details(
                "provider.default_model_not_found",
                format!("default model '{default}' is not in the provider's configured model list"),
                serde_json::json!({ "modelId": default }),
            ));
        }
    }
    // 1. Look up the existing row (for update) before any write so the
    //    keyring reference can be keyed by the stable provider id (ADR-0049
    //    D11 — a name-based reference used to collide on rename) and a
    //    retained ref can be validated against the live secret store.
    let path = state.db_path.clone();
    let existing: Option<ProviderConfig> = match provider.id.as_deref() {
        Some(id) => {
            let path = path.clone();
            let id = id.to_string();
            tokio::task::spawn_blocking(move || -> Result<Option<ProviderConfig>, IpcError> {
                let db = Db::open(&path)?;
                migrations::run(&db.0)?;
                match repos::providers::get_provider(&db.0, &id) {
                    Ok(row) => Ok(Some(row)),
                    Err(StoreError::NotFound { .. }) => Err(IpcError::new(
                        "provider.not_found",
                        format!("provider#{id} not found"),
                    )),
                    Err(e) => Err(e.into()),
                }
            })
            .await??
        }
        None => None,
    };
    let provider_id = existing
        .as_ref()
        .map(|row| row.id.clone())
        .unwrap_or_else(nuomi_core::domain::new_id);
    let id_ref = format!("provider/{provider_id}");
    // 2. Resolve the keyring reference. ADR-0049 D11:
    //    - a freshly supplied key is written under `provider/{id}` (stable
    //      across renames; no cross-provider collision);
    //    - no new key → keep the stored ref while its secret still exists; a
    //      legacy `provider/{name}` ref is migrated to `provider/{id}`
    //      best-effort.
    // A legacy name-keyed secret is deleted only AFTER the DB row points at
    // `provider/{id}` — deleting before the DB write would break the provider
    // if the write fails (e.g. name UNIQUE conflict).
    let mut legacy_ref_to_delete: Option<String> = None;
    let keyring_ref = match provider.api_key.as_ref() {
        Some(key) => {
            // Use the AppState's secret store (OS keyring in prod, injectable
            // MemorySecretStore in tests) so key writes stay consistent with
            // the reads in team_runner / resolve_probe_secrets.
            state.secrets.set(&id_ref, key).await?;
            if let Some(previous) = existing.as_ref().and_then(|row| row.keyring_ref.as_deref()) {
                if previous != id_ref {
                    legacy_ref_to_delete = Some(previous.to_string());
                }
            }
            Some(id_ref.clone())
        }
        None => match existing.as_ref().and_then(|row| row.keyring_ref.as_deref()) {
            Some(reference) if reference == id_ref => {
                if state.secrets.get(&id_ref).await.is_ok() {
                    Some(id_ref.clone())
                } else {
                    None
                }
            }
            Some(legacy) => match state.secrets.get(legacy).await {
                Ok(secret) => {
                    if state.secrets.set(&id_ref, &secret).await.is_ok() {
                        legacy_ref_to_delete = Some(legacy.to_string());
                        Some(id_ref.clone())
                    } else {
                        Some(legacy.to_string())
                    }
                }
                // Stale ref: cleared so has_key reports false and the UI
                // prompts for a new key instead of a misleading placeholder.
                Err(_) => None,
            },
            None => None,
        },
    };
    // 3. Write the DB row with the resolved keyring_ref.
    tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        let now = now_ms();
        let base_params = existing
            .as_ref()
            .map(|row| row.params.clone())
            .unwrap_or_else(|| serde_json::json!({}));
        let params = provider.settings.into_entity().into_params(base_params);
        let config = ProviderConfig {
            id: provider_id,
            name: provider.name,
            protocol: protocol_from_dto(provider.protocol),
            base_url: provider.base_url,
            keyring_ref,
            capabilities: provider.capabilities,
            is_master: provider.is_master,
            params,
            created_at: existing.as_ref().map(|row| row.created_at).unwrap_or(now),
            updated_at: now,
        };
        if existing.is_some() {
            Ok(repos::providers::update_provider(&db.0, &config)?)
        } else {
            Ok(repos::providers::insert_provider(&db.0, &config)?)
        }
    })
    .await??;
    if let Some(previous) = legacy_ref_to_delete.as_deref() {
        let _ = state.secrets.delete(previous).await;
    }
    Ok(())
}

pub async fn impl_delete_provider(
    state: &AppState,
    provider_id: String,
    force: bool,
) -> Result<(), IpcError> {
    let path = state.db_path.clone();
    // Fetch the keyring reference before the row is gone so we can clean up
    // the OS credential after the DB delete succeeds. Best-effort: a keyring
    // delete failure must not block the provider delete.
    let keyring_ref = {
        let path = path.clone();
        let pid = provider_id.clone();
        tokio::task::spawn_blocking(move || -> Result<Option<String>, IpcError> {
            let db = Db::open(&path)?;
            migrations::run(&db.0)?;
            match repos::providers::get_provider(&db.0, &pid) {
                Ok(row) => Ok(row.keyring_ref),
                Err(StoreError::NotFound { .. }) => Err(IpcError::new(
                    "provider.not_found",
                    format!("provider#{pid} not found"),
                )),
                Err(e) => Err(e.into()),
            }
        })
        .await??
    };
    tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
        let mut db = Db::open(&path)?;
        migrations::run(&db.0)?;

        // Two-phase delete (ADR 0011 D5): phase one — check refs.
        let refs = check_provider_refs(&db.0, &provider_id)?;
        if !refs.is_empty() && !force {
            return Err(IpcError::with_details(
                "entity.referenced",
                format!(
                    "provider#{provider_id} is referenced by {} role(s)",
                    refs.roles.len()
                ),
                serde_json::to_value(&refs).unwrap_or_default(),
            ));
        }

        // Phase two (force=true or no refs): delete + nullify in one tx.
        delete_and_nullify_provider_refs(&mut db.0, &provider_id)?;
        Ok(())
    })
    .await??;
    // Clean up the OS keyring entry (best-effort). A failure here leaves a
    // dangling credential but does not affect correctness — the provider row
    // is already gone, so the reference is unreachable. Without this cleanup a
    // same-name provider recreated later would inherit the orphaned secret.
    if let Some(reference) = keyring_ref {
        let _ = state.secrets.delete(&reference).await;
    }
    Ok(())
}

pub async fn impl_list_providers(state: &AppState) -> Result<Vec<ProviderDto>, IpcError> {
    let path = state.db_path.clone();
    let rows = tokio::task::spawn_blocking(move || -> Result<Vec<ProviderConfig>, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        Ok(repos::providers::list_providers(&db.0)?)
    })
    .await??;
    Ok(rows
        .into_iter()
        .map(|p| ProviderDto {
            id: p.id,
            name: p.name,
            protocol: protocol_to_dto(p.protocol),
            base_url: p.base_url,
            has_key: p.keyring_ref.is_some()
                && nuomi_core::domain::entities::ProviderSettings::from_params(&p.params).auth_mode
                    != nuomi_core::domain::AuthMode::None,
            capabilities: p.capabilities,
            is_master: p.is_master,
            settings: ProviderSettingsDto::from_entity(
                nuomi_core::domain::entities::ProviderSettings::from_params(&p.params),
            ),
        })
        .collect())
}

#[derive(Debug, Clone, Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct TestProviderConnectionInput {
    /// When set and `api_key` is empty, the stored keyring secret is used.
    pub provider_id: Option<String>,
    pub protocol: ProviderProtocolDto,
    pub base_url: String,
    pub api_key: Option<String>,
    /// Overrides the stored per-provider proxy when non-empty.
    pub proxy: Option<String>,
    /// Unused since the probe switched to a `GET /models` connectivity check.
    /// Retained to keep the IPC contract stable; callers may still send a
    /// model id but it is ignored by `impl_test_provider_connection`.
    pub model: Option<String>,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct TestProviderConnectionDto {
    pub ok: bool,
    pub latency_ms: Option<i64>,
    pub error: Option<String>,
}

/// API key + proxy for a read-only probe: explicitly typed values win,
/// otherwise both come from the stored provider row (`provider_id`); missing
/// rows/keys degrade to empty (direct connection). One DB read for both.
async fn resolve_probe_secrets(
    state: &AppState,
    provider_id: Option<&str>,
    api_key: Option<String>,
    proxy: Option<String>,
) -> Result<(String, Option<String>), IpcError> {
    let typed_key = api_key.filter(|k| !k.is_empty());
    let typed_proxy = proxy
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty());
    if typed_key.is_some() && typed_proxy.is_some() {
        return Ok((typed_key.unwrap_or_default(), typed_proxy));
    }
    let Some(provider_id) = provider_id else {
        return Ok((typed_key.unwrap_or_default(), typed_proxy));
    };
    let path = state.db_path.clone();
    let pid = provider_id.to_string();
    let (stored_key, stored_proxy) = tokio::task::spawn_blocking(
        move || -> Result<(Option<String>, Option<String>), IpcError> {
            let db = Db::open(&path)?;
            migrations::run(&db.0)?;
            match repos::providers::get_provider(&db.0, &pid) {
                Ok(row) => {
                    let settings =
                        nuomi_core::domain::entities::ProviderSettings::from_params(&row.params);
                    // ADR-0049 D4: a keyless endpoint (auth_mode = none) must
                    // not try to read a stale keyring_ref — probe goes out
                    // without an Authorization header.
                    let keyring_ref = if settings.auth_mode == nuomi_core::domain::AuthMode::None {
                        None
                    } else {
                        row.keyring_ref
                    };
                    Ok((keyring_ref, settings.proxy))
                }
                Err(StoreError::NotFound { .. }) => Err(IpcError::new(
                    "provider.not_found",
                    format!("provider#{pid} not found"),
                )),
                Err(e) => Err(e.into()),
            }
        },
    )
    .await??;
    // Keep the original semantics: typed key wins, else keyring secret.
    // A keyring read failure (stale keyring_ref, evicted credential, service
    // unavailable) is surfaced as an explicit error instead of being silently
    // swallowed into an empty string. An empty key would make `list_model_ids`
    // skip the Authorization header and the gateway would return a misleading
    // "401 Authorization Not Found" that looks like a network/auth problem
    // rather than a missing local secret. Callers turn this into a soft
    // `ok:false` / `error` so the UI can tell the user to re-enter the key.
    let api_key = match typed_key {
        Some(k) => k,
        None => match stored_key {
            Some(reference) => state.secrets.get(&reference).await.map_err(|e| {
                IpcError::new(
                    "provider.keyring_read_failed",
                    format!(
                        "存储的 API key 读取失败（引用 {reference}）：{e}。\
                             请在表单中重新录入 API Key 后重试。"
                    ),
                )
            })?,
            None => String::new(),
        },
    };
    Ok((api_key, typed_proxy.or(stored_proxy)))
}

/// Read-only connectivity probe (5s budget): resolves the API key (explicit
/// input, else the stored keyring secret for `provider_id`), then issues a
/// lightweight `GET {base_url}/models` — the same read the "pull model list"
/// button uses. A models GET is preferred over a chat-completion POST because
/// some OpenAI-compatible gateways answer 404 on `/v1/chat/completions` while
/// `/v1/models` stays reachable. Never persists anything; failures come back
/// as `ok:false`, never as IPC errors.
pub async fn impl_test_provider_connection(
    state: &AppState,
    input: TestProviderConnectionInput,
) -> Result<TestProviderConnectionDto, IpcError> {
    /// Probe budget; mirrors the CLI-agent check so a wedged endpoint
    /// surfaces as `ok:false`, never a hang.
    const TEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

    // resolve_probe_secrets surfaces a keyring read failure as an IpcError
    // (stale keyring_ref, evicted credential). Per the probe contract
    // ("failures come back as ok:false, never as IPC errors"), catch it here
    // and return a soft failure with an actionable message instead of letting
    // the IPC error propagate to the frontend as a thrown exception.
    let (api_key, proxy) = match resolve_probe_secrets(
        state,
        input.provider_id.as_deref(),
        input.api_key,
        input.proxy,
    )
    .await
    {
        Ok(v) => v,
        Err(e) => {
            return Ok(TestProviderConnectionDto {
                ok: false,
                latency_ms: None,
                error: Some(e.to_string()),
            });
        }
    };

    let protocol = protocol_from_dto(input.protocol);
    // Connectivity probe via `GET {base_url}/models` — the same lightweight
    // read the "pull model list" button uses. A chat-completion probe
    // (`POST /v1/chat/completions`) was rejected here because some
    // OpenAI-compatible gateways expose `/v1/models` but answer 404 on
    // `/v1/chat/completions` (tokens scoped to listing only, or chat routed
    // under a different path). A models GET is the minimal proof that the
    // base URL resolves, the key authenticates, and the versioned endpoint
    // exists — exactly what a "test connection" button promises.
    // `input.model` is intentionally unused; the field is retained to keep
    // the IPC contract stable (removing it would break specta bindings).
    let _ = input.model.as_deref();

    let started = std::time::Instant::now();
    let probe = nuomi_core::providers::list_model_ids(
        protocol,
        &input.base_url,
        &api_key,
        proxy.as_deref(),
    );
    let result = tokio::time::timeout(TEST_TIMEOUT, probe).await;
    let latency_ms = i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX);
    Ok(match result {
        Ok(Ok(_models)) => TestProviderConnectionDto {
            ok: true,
            latency_ms: Some(latency_ms),
            error: None,
        },
        Ok(Err(e)) => TestProviderConnectionDto {
            ok: false,
            latency_ms: Some(latency_ms),
            error: Some(e.to_string()),
        },
        Err(_elapsed) => TestProviderConnectionDto {
            ok: false,
            latency_ms: Some(latency_ms),
            error: Some(format!("timed out after {}s", TEST_TIMEOUT.as_secs())),
        },
    })
}

#[derive(Debug, Clone, Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ListProviderModelsInput {
    /// When set and `api_key` is empty, the stored keyring secret is used.
    pub provider_id: Option<String>,
    pub protocol: ProviderProtocolDto,
    pub base_url: String,
    pub api_key: Option<String>,
    /// Overrides the stored per-provider proxy when non-empty.
    pub proxy: Option<String>,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ListProviderModelsDto {
    /// Sorted, de-duplicated ids exposed by `GET {base_url}/models`.
    pub models: Vec<String>,
    /// Set instead of an IPC error on transport/HTTP/parse failures, so the
    /// settings form keeps the previously fetched list on screen.
    pub error: Option<String>,
}

/// Read-only model catalog fetch (KiloCode-style picker): resolves the API
/// key exactly like the connectivity probe, then lists the ids the endpoint
/// exposes. Never persists anything.
pub async fn impl_list_provider_models(
    state: &AppState,
    input: ListProviderModelsInput,
) -> Result<ListProviderModelsDto, IpcError> {
    let (api_key, proxy) = match resolve_probe_secrets(
        state,
        input.provider_id.as_deref(),
        input.api_key,
        input.proxy,
    )
    .await
    {
        Ok(v) => v,
        Err(e) => {
            return Ok(ListProviderModelsDto {
                models: Vec::new(),
                error: Some(e.to_string()),
            });
        }
    };
    let protocol = protocol_from_dto(input.protocol);
    match nuomi_core::providers::list_model_ids(
        protocol,
        &input.base_url,
        &api_key,
        proxy.as_deref(),
    )
    .await
    {
        Ok(models) => Ok(ListProviderModelsDto {
            models,
            error: None,
        }),
        Err(e) => Ok(ListProviderModelsDto {
            models: Vec::new(),
            error: Some(e.to_string()),
        }),
    }
}

pub async fn impl_set_sensitive_tools(
    state: &AppState,
    patterns: Vec<String>,
) -> Result<(), IpcError> {
    approval_gate::set_sensitive_tools(state.db_path.clone(), &patterns).await?;
    Ok(())
}

pub async fn impl_get_sensitive_tools(state: &AppState) -> Result<Option<Vec<String>>, IpcError> {
    Ok(approval_gate::read_sensitive_tools(state.db_path.clone())
        .await?
        .map(|p| p.patterns))
}

pub async fn impl_set_online_authorized(
    state: &AppState,
    authorized: bool,
) -> Result<(), IpcError> {
    set_online_authorized(state.db_path.clone(), authorized).await?;
    Ok(())
}

pub async fn impl_get_online_authorized(state: &AppState) -> Result<bool, IpcError> {
    Ok(core_online_authorized(state.db_path.clone()).await)
}

// ---------- evolution settings (自进化四维度) ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum RefineStrategyDto {
    PromptNote,
    Memory,
    Skill,
    SubAgentSpec,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum SkillFormatDto {
    SkillMd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum RetrievalStrategyDto {
    Keyword,
    Semantic,
    Hybrid,
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct OnlineLearningConfigDto {
    pub authorized: bool,
    pub allowlist: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct RefineConfigDto {
    pub trigger_failures: u32,
    pub min_edit_strategy: RefineStrategyDto,
    pub evidence_threshold: f64,
    pub rollback_enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct SkillCreationConfigDto {
    pub enabled: bool,
    pub format: SkillFormatDto,
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct MemoryPolicyDto {
    pub retention_days: u32,
    pub retrieval: RetrievalStrategyDto,
    /// Embedding endpoint + model (ADR-0044). Both empty = embedding off.
    #[serde(default)]
    pub embedding_provider_id: Option<String>,
    #[serde(default)]
    pub embedding_model: Option<String>,
    #[serde(default = "default_embedding_top_k")]
    pub embedding_top_k: u32,
    #[serde(default = "default_hybrid_rrf_k")]
    pub hybrid_rrf_k: u32,
    #[serde(default = "default_min_similarity")]
    pub min_similarity: f32,
    /// Session-scope TTL (ADR-0048 D11).
    #[serde(default = "default_session_retention_days")]
    pub session_retention_days: u32,
    /// Project-scope TTL.
    #[serde(default = "default_project_retention_days")]
    pub project_retention_days: u32,
    /// Global-scope TTL; `0` = never auto-retire.
    #[serde(default)]
    pub global_retention_days: u32,
    /// Recency-decay half life in hours (ADR-0048 D12).
    #[serde(default = "default_decay_half_life_hours")]
    pub decay_half_life_hours: u32,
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

fn default_embedding_top_k() -> u32 {
    40
}

fn default_hybrid_rrf_k() -> u32 {
    60
}

fn default_min_similarity() -> f32 {
    0.25
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct B1ConfigDto {
    pub idle_debounce_secs: u64,
    pub cooldown_secs: u64,
    pub daily_token_budget: u32,
    pub adaptive_enabled: bool,
    pub min_confidence: f64,
}

impl Default for B1ConfigDto {
    fn default() -> Self {
        let b = nuomi_core::domain::B1Config::default();
        Self {
            idle_debounce_secs: b.idle_debounce_secs,
            cooldown_secs: b.cooldown_secs,
            daily_token_budget: b.daily_token_budget,
            adaptive_enabled: b.adaptive_enabled,
            min_confidence: b.min_confidence,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct EvolutionSettingsDto {
    pub online_learning: OnlineLearningConfigDto,
    pub refine: RefineConfigDto,
    pub skill_creation: SkillCreationConfigDto,
    pub memory_policy: MemoryPolicyDto,
    #[serde(default)]
    pub b1: B1ConfigDto,
}

const EVOLUTION_SETTINGS_KEY: &str = "evolution_settings";

impl EvolutionSettingsDto {
    fn from_entity(e: nuomi_core::domain::EvolutionSettings) -> Self {
        use nuomi_core::domain::{
            MemoryPolicy, OnlineLearningConfig, RefineConfig, SkillCreationConfig,
        };
        let map_refine = |s: nuomi_core::domain::RefineStrategy| match s {
            nuomi_core::domain::RefineStrategy::PromptNote => RefineStrategyDto::PromptNote,
            nuomi_core::domain::RefineStrategy::Memory => RefineStrategyDto::Memory,
            nuomi_core::domain::RefineStrategy::Skill => RefineStrategyDto::Skill,
            nuomi_core::domain::RefineStrategy::SubAgentSpec => RefineStrategyDto::SubAgentSpec,
        };
        let map_skill = |s: nuomi_core::domain::SkillFormat| match s {
            nuomi_core::domain::SkillFormat::SkillMd => SkillFormatDto::SkillMd,
        };
        let map_retrieval = |s: nuomi_core::domain::RetrievalStrategy| match s {
            nuomi_core::domain::RetrievalStrategy::Keyword => RetrievalStrategyDto::Keyword,
            nuomi_core::domain::RetrievalStrategy::Semantic => RetrievalStrategyDto::Semantic,
            nuomi_core::domain::RetrievalStrategy::Hybrid => RetrievalStrategyDto::Hybrid,
        };
        let OnlineLearningConfig {
            authorized,
            allowlist,
        } = e.online_learning;
        let RefineConfig {
            trigger_failures,
            min_edit_strategy,
            evidence_threshold,
            rollback_enabled,
        } = e.refine;
        let SkillCreationConfig { enabled, format } = e.skill_creation;
        let MemoryPolicy {
            retention_days,
            retrieval,
            embedding_provider_id,
            embedding_model,
            embedding_top_k,
            hybrid_rrf_k,
            min_similarity,
            session_retention_days,
            project_retention_days,
            global_retention_days,
            decay_half_life_hours,
        } = e.memory_policy;
        let nuomi_core::domain::B1Config {
            idle_debounce_secs,
            cooldown_secs,
            daily_token_budget,
            adaptive_enabled,
            min_confidence,
        } = e.b1;
        Self {
            online_learning: OnlineLearningConfigDto {
                authorized,
                allowlist,
            },
            refine: RefineConfigDto {
                trigger_failures,
                min_edit_strategy: map_refine(min_edit_strategy),
                evidence_threshold,
                rollback_enabled,
            },
            skill_creation: SkillCreationConfigDto {
                enabled,
                format: map_skill(format),
            },
            memory_policy: MemoryPolicyDto {
                retention_days,
                retrieval: map_retrieval(retrieval),
                embedding_provider_id,
                embedding_model,
                embedding_top_k,
                hybrid_rrf_k,
                min_similarity,
                session_retention_days,
                project_retention_days,
                global_retention_days,
                decay_half_life_hours,
            },
            b1: B1ConfigDto {
                idle_debounce_secs,
                cooldown_secs,
                daily_token_budget,
                adaptive_enabled,
                min_confidence,
            },
        }
    }

    fn to_entity(&self) -> nuomi_core::domain::EvolutionSettings {
        use nuomi_core::domain::{
            EvolutionSettings, MemoryPolicy, OnlineLearningConfig, RefineConfig,
            SkillCreationConfig,
        };
        let map_refine = |s: RefineStrategyDto| match s {
            RefineStrategyDto::PromptNote => nuomi_core::domain::RefineStrategy::PromptNote,
            RefineStrategyDto::Memory => nuomi_core::domain::RefineStrategy::Memory,
            RefineStrategyDto::Skill => nuomi_core::domain::RefineStrategy::Skill,
            RefineStrategyDto::SubAgentSpec => nuomi_core::domain::RefineStrategy::SubAgentSpec,
        };
        let map_skill = |s: SkillFormatDto| match s {
            SkillFormatDto::SkillMd => nuomi_core::domain::SkillFormat::SkillMd,
        };
        let map_retrieval = |s: RetrievalStrategyDto| match s {
            RetrievalStrategyDto::Keyword => nuomi_core::domain::RetrievalStrategy::Keyword,
            RetrievalStrategyDto::Semantic => nuomi_core::domain::RetrievalStrategy::Semantic,
            RetrievalStrategyDto::Hybrid => nuomi_core::domain::RetrievalStrategy::Hybrid,
        };
        EvolutionSettings {
            online_learning: OnlineLearningConfig {
                authorized: self.online_learning.authorized,
                allowlist: self.online_learning.allowlist.clone(),
            },
            refine: RefineConfig {
                trigger_failures: self.refine.trigger_failures,
                min_edit_strategy: map_refine(self.refine.min_edit_strategy),
                evidence_threshold: self.refine.evidence_threshold,
                rollback_enabled: self.refine.rollback_enabled,
            },
            skill_creation: SkillCreationConfig {
                enabled: self.skill_creation.enabled,
                format: map_skill(self.skill_creation.format),
            },
            memory_policy: MemoryPolicy {
                retention_days: self.memory_policy.retention_days,
                retrieval: map_retrieval(self.memory_policy.retrieval),
                embedding_provider_id: self.memory_policy.embedding_provider_id.clone(),
                embedding_model: self.memory_policy.embedding_model.clone(),
                embedding_top_k: self.memory_policy.embedding_top_k,
                hybrid_rrf_k: self.memory_policy.hybrid_rrf_k,
                min_similarity: self.memory_policy.min_similarity,
                session_retention_days: self.memory_policy.session_retention_days,
                project_retention_days: self.memory_policy.project_retention_days,
                global_retention_days: self.memory_policy.global_retention_days,
                decay_half_life_hours: self.memory_policy.decay_half_life_hours,
            },
            b1: nuomi_core::domain::B1Config {
                idle_debounce_secs: self.b1.idle_debounce_secs,
                cooldown_secs: self.b1.cooldown_secs,
                daily_token_budget: self.b1.daily_token_budget,
                adaptive_enabled: self.b1.adaptive_enabled,
                min_confidence: self.b1.min_confidence,
            },
        }
    }
}

pub async fn impl_get_evolution_settings(
    state: &AppState,
) -> Result<EvolutionSettingsDto, IpcError> {
    let path = state.db_path.clone();
    let json = tokio::task::spawn_blocking(move || -> Result<Option<String>, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        repos::settings::get(&db.0, EVOLUTION_SETTINGS_KEY)
            .map_err(|e| IpcError::new("settings.get_failed", e.to_string()))
    })
    .await
    .map_err(|e| IpcError::new("settings.get_failed", e.to_string()))??;

    if let Some(raw) = json {
        let mut settings: nuomi_core::domain::EvolutionSettings = serde_json::from_str(&raw)
            .map_err(|e| IpcError::new("evolution.parse_failed", e.to_string()))?;
        let legacy_auth = core_online_authorized(state.db_path.clone()).await;
        if !settings.online_learning.authorized && legacy_auth {
            settings.online_learning.authorized = true;
        }
        return Ok(EvolutionSettingsDto::from_entity(settings));
    }

    let legacy_auth = core_online_authorized(state.db_path.clone()).await;
    let mut defaults = nuomi_core::domain::EvolutionSettings::default();
    defaults.online_learning.authorized = legacy_auth;
    Ok(EvolutionSettingsDto::from_entity(defaults))
}

#[allow(clippy::too_many_arguments)]
pub async fn impl_remember_memory(
    state: &AppState,
    content: String,
    tags: Vec<String>,
    kind: String,
    user_profile: bool,
    role_id: Option<String>,
    source_session_id: Option<String>,
    scope: Option<String>,
) -> Result<MemoryEntryDto, IpcError> {
    let mem = nuomi_core::plugins::MemoryService::new(state.db_path.clone());
    let entry = match scope.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        // Pre-0048 behaviour: manual entries default to global.
        None | Some("global") => mem
            .remember(
                content,
                source_session_id,
                tags,
                &kind,
                user_profile,
                role_id,
            )
            .await
            .map_err(|e| IpcError::new("memory.remember_failed", e.to_string()))?,
        // Project scope needs an owner; the settings panel writes to the
        // focused workspace (ADR-0048 §2).
        Some("project") => {
            let workspace_id = focused_workspace_id(&state.db_path).ok_or_else(|| {
                IpcError::new(
                    "memory.no_workspace",
                    "no focused workspace: open one before writing project memory",
                )
            })?;
            let reader = nuomi_core::domain::MemoryReader {
                audience: nuomi_core::domain::MemoryAudience::Steward,
                workspace_id: Some(workspace_id),
                session_id: None,
                role_id: None,
            };
            mem.remember_scoped(
                &reader,
                nuomi_core::domain::MemoryScope::Project,
                content,
                source_session_id,
                tags,
                &kind,
                user_profile,
            )
            .await
            .map_err(|e| IpcError::new("memory.remember_failed", e.to_string()))?
        }
        // Session rows belong to a live conversation; the settings panel has no
        // session context, so refuse instead of silently writing global.
        Some("session") => {
            return Err(IpcError::new(
                "memory.invalid_scope",
                "session memory is written by conversations, not the settings panel",
            ))
        }
        Some(other) => {
            return Err(IpcError::new(
                "memory.invalid_scope",
                format!("unknown scope '{other}' (global|project)"),
            ))
        }
    };
    Ok(MemoryEntryDto::from(entry))
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct MemoryCoverageDto {
    /// Currently-valid memory rows.
    pub active: u64,
    /// Of those, how many carry a vector for the configured model.
    pub embedded: u64,
}

/// Vector coverage for the settings panel (ADR-0044 §9): active rows vs rows
/// already indexed. A shortfall is the prompt to run `nuomi memory reindex`.
pub async fn impl_memory_embedding_coverage(
    state: &AppState,
) -> Result<MemoryCoverageDto, IpcError> {
    let mem = nuomi_core::plugins::MemoryService::new(state.db_path.clone());
    let (active, embedded) = mem
        .embedding_coverage()
        .await
        .map_err(|e| IpcError::new("memory.coverage_failed", e.to_string()))?;
    Ok(MemoryCoverageDto { active, embedded })
}

pub async fn impl_recall_memory(
    state: &AppState,
    query: Option<String>,
    tag: Option<String>,
    role_id: Option<String>,
    limit: u32,
) -> Result<Vec<MemoryEntryDto>, IpcError> {
    let mem = nuomi_core::plugins::MemoryService::new(state.db_path.clone());
    let entries = mem
        .recall(query, tag, role_id, limit)
        .await
        .map_err(|e| IpcError::new("memory.recall_failed", e.to_string()))?;
    Ok(entries.into_iter().map(MemoryEntryDto::from).collect())
}

pub async fn impl_list_memory(
    state: &AppState,
    role_id: Option<String>,
    limit: u32,
    scope: Option<String>,
) -> Result<Vec<MemoryEntryDto>, IpcError> {
    let mem = nuomi_core::plugins::MemoryService::new(state.db_path.clone());
    let entries = match scope.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        // ADR-0048: explicit scope filter. The role rule still applies, and
        // KV leftovers stay hidden — this is the settings panel view, not a
        // system path.
        Some(raw) => {
            let scope = nuomi_core::domain::MemoryScope::parse(raw).ok_or_else(|| {
                IpcError::new(
                    "memory.invalid_scope",
                    format!("unknown scope '{raw}' (global|project|session)"),
                )
            })?;
            // Project/session rows only make sense inside one workspace. The
            // settings panel is workspace-agnostic, so bind the filter to the
            // focused workspace and refuse when there is none — silently
            // listing every workspace's rows under a "project" label is the
            // kind of false precision this filter exists to avoid.
            let workspace_id = match scope {
                nuomi_core::domain::MemoryScope::Global => None,
                _ => Some(focused_workspace_id(&state.db_path).ok_or_else(|| {
                    IpcError::new(
                        "memory.no_workspace",
                        "no focused workspace: project/session filters need an open workspace",
                    )
                })?),
            };
            let filter = nuomi_core::store::repos::memory::MemoryFilter {
                scopes: Some(vec![scope]),
                workspace_id,
                session_id: None,
                role: match role_id {
                    Some(rid) => nuomi_core::store::repos::memory::RoleFilter::GlobalOr(Some(rid)),
                    None => nuomi_core::store::repos::memory::RoleFilter::Any,
                },
                exclude_settings: true,
            };
            // Session rows are narrowed to the workspace, not to one session:
            // the panel has no conversation context (see ADR-0048 P3).
            mem.list_filtered(filter, limit)
                .await
                .map_err(|e| IpcError::new("memory.list_failed", e.to_string()))?
        }
        None => mem
            .list(role_id, limit)
            .await
            .map_err(|e| IpcError::new("memory.list_failed", e.to_string()))?,
    };
    Ok(entries.into_iter().map(MemoryEntryDto::from).collect())
}

/// Pending memory grants (ADR-0048 D4). `workspaceId = None` lists every
/// workspace — the approvals inbox view.
pub async fn impl_list_memory_grants(
    state: &AppState,
    workspace_id: Option<String>,
) -> Result<Vec<MemoryGrantDto>, IpcError> {
    let grants =
        nuomi_core::services::memory_grants::list_pending(state.db_path.clone(), workspace_id)
            .await
            .map_err(|e| IpcError::new("memory.grants_failed", e.to_string()))?;
    Ok(grants.into_iter().map(MemoryGrantDto::from).collect())
}

/// Confirms or denies a pending grant as the human. Confirming materialises
/// the copy; denying writes nothing.
pub async fn impl_decide_memory_grant(
    state: &AppState,
    grant_id: String,
    approve: bool,
) -> Result<bool, IpcError> {
    let result = if approve {
        nuomi_core::services::memory_grants::confirm(state.db_path.clone(), &grant_id, "user")
            .await
            .map(|_| true)
    } else {
        nuomi_core::services::memory_grants::deny(state.db_path.clone(), &grant_id, "user").await
    };
    result.map_err(|e| IpcError::new("memory.grant_decide_failed", e.to_string()))
}

/// Hard delete from the settings panel (ADR-0048 §4 "delete 管权利"): this is
/// the user-erasure path, so it is deliberately a system surface — the panel
/// shows every scope, and a human asking to erase a row should not have to
/// prove which scope it lives in. Agent paths use invalidate_scoped.
pub async fn impl_delete_memory(state: &AppState, id: String) -> Result<bool, IpcError> {
    let mem = nuomi_core::plugins::MemoryService::new(state.db_path.clone());
    let deleted = mem
        .delete(id)
        .await
        .map_err(|e| IpcError::new("memory.delete_failed", e.to_string()))?;
    Ok(deleted)
}

pub async fn impl_set_evolution_settings(
    state: &AppState,
    dto: EvolutionSettingsDto,
) -> Result<(), IpcError> {
    if dto.refine.evidence_threshold < 0.5 {
        return Err(IpcError::new(
            "evolution.invalid_config",
            "evidence_threshold must be >= 0.5",
        ));
    }
    if dto.refine.trigger_failures < 1 {
        return Err(IpcError::new(
            "evolution.invalid_config",
            "trigger_failures must be >= 1",
        ));
    }
    if dto.memory_policy.retention_days < 1 {
        return Err(IpcError::new(
            "evolution.invalid_config",
            "retention_days must be >= 1",
        ));
    }

    let entity = dto.to_entity();
    let raw = serde_json::to_string(&entity)
        .map_err(|e| IpcError::new("evolution.serialize_failed", e.to_string()))?;

    let path = state.db_path.clone();
    let raw_clone = raw.clone();
    tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        repos::settings::set(&db.0, EVOLUTION_SETTINGS_KEY, &raw_clone)
            .map_err(|e| IpcError::new("settings.set_failed", e.to_string()))
    })
    .await
    .map_err(|e| IpcError::new("settings.set_failed", e.to_string()))??;

    set_online_authorized(state.db_path.clone(), entity.online_learning.authorized).await?;
    Ok(())
}

// ---------- cli agents (SPEC cli-agents-m1 C4) ----------

/// Probe budget for `check_cli_agent` (`--version` run).
const CLI_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// Upper bound for stderr excerpts embedded in check results.
const CHECK_STDERR_MAX_CHARS: usize = 300;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum CliFlavorDto {
    ClaudeCode,
    Codex,
    Plain,
}

fn flavor_to_dto(f: CliFlavor) -> CliFlavorDto {
    match f {
        CliFlavor::ClaudeCode => CliFlavorDto::ClaudeCode,
        CliFlavor::Codex => CliFlavorDto::Codex,
        CliFlavor::Plain => CliFlavorDto::Plain,
    }
}

fn flavor_from_dto(f: CliFlavorDto) -> CliFlavor {
    match f {
        CliFlavorDto::ClaudeCode => CliFlavor::ClaudeCode,
        CliFlavorDto::Codex => CliFlavor::Codex,
        CliFlavorDto::Plain => CliFlavor::Plain,
    }
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct AgentProfileDto {
    pub id: String,
    pub name: String,
    pub adapter: String,
    pub flavor: CliFlavorDto,
    pub command: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub working_dir: Option<String>,
    pub enabled: bool,
    pub model_id: Option<String>,
    /// CLI 会话保持参数模板（ADR 0012 D6）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_args: Option<String>,
    /// 续传前缀参数（ADR-0047 P2）：插在 `{prompt}` 之前的 token。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_prefix_args: Option<String>,
    /// BTW 旁问只读 argv（ADR-0047 D8）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub btw_args: Option<String>,
    /// BTW 旁问环境变量（JSON object 文本，ADR-0047 D8）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub btw_env: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

impl TryFrom<AgentProfile> for AgentProfileDto {
    type Error = IpcError;

    fn try_from(p: AgentProfile) -> Result<Self, Self::Error> {
        Ok(Self {
            id: p.id,
            name: p.name,
            adapter: p.adapter,
            flavor: flavor_to_dto(p.flavor),
            command: p.command,
            args: decode_string_array(p.args)?,
            env: decode_string_map(p.env)?,
            working_dir: p.working_dir,
            enabled: p.enabled,
            model_id: p.model_id,
            resume_args: p.resume_args,
            resume_prefix_args: p.resume_prefix_args,
            btw_args: p.btw_args,
            btw_env: p.btw_env,
            created_at: p.created_at,
            updated_at: p.updated_at,
        })
    }
}

fn decode_string_array(value: serde_json::Value) -> Result<Vec<String>, IpcError> {
    serde_json::from_value(value).map_err(|e| {
        IpcError::new(
            "agent_profile.invalid",
            format!("args must be a JSON array of strings: {e}"),
        )
    })
}

fn decode_string_map(value: serde_json::Value) -> Result<BTreeMap<String, String>, IpcError> {
    serde_json::from_value(value).map_err(|e| {
        IpcError::new(
            "agent_profile.invalid",
            format!("env must be a JSON object of strings: {e}"),
        )
    })
}

#[derive(Debug, Clone, Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct AgentProfileInput {
    pub name: String,
    pub flavor: CliFlavorDto,
    pub command: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub working_dir: Option<String>,
    pub enabled: bool,
    #[serde(default)]
    pub model_id: Option<String>,
    /// CLI 会话保持参数模板（ADR 0012 D6）。如 `--resume {session_id}`。
    #[serde(default)]
    pub resume_args: Option<String>,
    /// 续传前缀参数（ADR-0047 P2）：插在 `{prompt}` 之前（子命令之后）。
    #[serde(default)]
    pub resume_prefix_args: Option<String>,
    /// BTW 旁问只读 argv（ADR-0047 D8）。
    #[serde(default)]
    pub btw_args: Option<String>,
    /// BTW 旁问环境变量（JSON object 文本，ADR-0047 D8）。
    #[serde(default)]
    pub btw_env: Option<String>,
}

impl AgentProfileInput {
    fn validate(&self) -> Result<(), IpcError> {
        if self.name.trim().is_empty() {
            return Err(IpcError::new(
                "agent_profile.invalid",
                "agent profile name must not be empty",
            ));
        }
        if self.command.trim().is_empty() {
            return Err(IpcError::new(
                "agent_profile.invalid",
                "agent profile command must not be empty",
            ));
        }
        Ok(())
    }

    fn into_entity(self, id: String, created_at: i64, updated_at: i64) -> AgentProfile {
        AgentProfile {
            id,
            name: self.name,
            adapter: "cli".into(),
            flavor: flavor_from_dto(self.flavor),
            command: self.command,
            args: serde_json::json!(self.args),
            env: serde_json::json!(self.env),
            working_dir: self.working_dir,
            enabled: self.enabled,
            model_id: self.model_id,
            resume_args: self.resume_args,
            resume_prefix_args: self.resume_prefix_args,
            btw_args: self.btw_args,
            btw_env: self.btw_env,
            created_at,
            updated_at,
        }
    }
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct CliAgentCheckDto {
    pub ok: bool,
    pub version_line: Option<String>,
    pub error: Option<String>,
}

fn failed_check(message: String) -> CliAgentCheckDto {
    CliAgentCheckDto {
        ok: false,
        version_line: None,
        error: Some(message),
    }
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct CommandAvailableDto {
    pub ok: bool,
    pub path: Option<String>,
    pub error: Option<String>,
}

pub async fn impl_check_command_available(
    command: String,
) -> Result<CommandAvailableDto, IpcError> {
    let cmd = command.clone();
    tokio::task::spawn_blocking(move || -> Result<CommandAvailableDto, IpcError> {
        let candidates = nuomi_core::adapters::spawn_candidates(&cmd);
        for candidate in &candidates {
            let mut probe = std::process::Command::new(candidate);
            probe.arg("--version");
            probe.stdin(Stdio::null());
            probe.stdout(Stdio::null());
            probe.stderr(Stdio::null());
            match probe.spawn() {
                Ok(mut child) => match child.wait() {
                    Ok(status) if status.success() => {
                        return Ok(CommandAvailableDto {
                            ok: true,
                            path: Some(candidate.clone()),
                            error: None,
                        });
                    }
                    _ => continue,
                },
                Err(_) => continue,
            }
        }
        Ok(CommandAvailableDto {
            ok: false,
            path: None,
            error: Some(format!("{command} not found in PATH")),
        })
    })
    .await
    .map_err(|e| IpcError::new("command_check_failed", e.to_string()))?
}

/// Drains probe pipes so a chatty `--version` cannot deadlock `wait()`;
/// returns the first non-empty stdout line plus the truncated stderr.
async fn collect_probe_output(
    stdout: Option<ChildStdout>,
    stderr: Option<ChildStderr>,
) -> (Option<String>, String) {
    let mut first_line = None;
    if let Some(out) = stdout {
        let mut reader = BufReader::new(out);
        let mut buf = String::new();
        loop {
            buf.clear();
            match reader.read_line(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let trimmed = buf.trim();
                    if !trimmed.is_empty() {
                        first_line = Some(trimmed.to_string());
                        break;
                    }
                }
            }
        }
    }
    let mut err_text = String::new();
    if let Some(mut err) = stderr {
        // Errors while draining are irrelevant — the exit status decides.
        let _ = err.read_to_string(&mut err_text).await;
    }
    (
        first_line,
        truncate_chars(&err_text, CHECK_STDERR_MAX_CHARS),
    )
}

pub async fn impl_list_agent_profiles(state: &AppState) -> Result<Vec<AgentProfileDto>, IpcError> {
    let path = state.db_path.clone();
    let rows = tokio::task::spawn_blocking(move || -> Result<Vec<AgentProfile>, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        Ok(repos::agent_profiles::list(&db.0)?)
    })
    .await??;
    rows.into_iter().map(AgentProfileDto::try_from).collect()
}

/// `name` is the idempotency key: an existing profile with the same name is
/// updated in place (keeping its `id`/`created_at`), otherwise inserted fresh.
pub async fn impl_upsert_agent_profile(
    state: &AppState,
    profile: AgentProfileInput,
) -> Result<AgentProfileDto, IpcError> {
    profile.validate()?;
    let path = state.db_path.clone();
    let entity = tokio::task::spawn_blocking(move || -> Result<AgentProfile, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        let now = now_ms();
        let existing = repos::agent_profiles::list(&db.0)?
            .into_iter()
            .find(|p| p.name == profile.name);
        match existing {
            Some(mut prev) => {
                prev.flavor = flavor_from_dto(profile.flavor);
                prev.command = profile.command;
                prev.args = serde_json::json!(profile.args);
                prev.env = serde_json::json!(profile.env);
                prev.working_dir = profile.working_dir;
                prev.enabled = profile.enabled;
                prev.model_id = profile.model_id;
                prev.resume_args = profile.resume_args;
                prev.resume_prefix_args = profile.resume_prefix_args;
                prev.btw_args = profile.btw_args;
                prev.btw_env = profile.btw_env;
                prev.updated_at = now;
                repos::agent_profiles::update(&db.0, &prev)?;
                Ok(prev)
            }
            None => {
                let fresh = profile.into_entity(nuomi_core::domain::new_id(), now, now);
                repos::agent_profiles::insert(&db.0, &fresh)?;
                Ok(fresh)
            }
        }
    })
    .await??;
    AgentProfileDto::try_from(entity)
}

pub async fn impl_delete_agent_profile(
    state: &AppState,
    profile_id: String,
) -> Result<(), IpcError> {
    let path = state.db_path.clone();
    tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        if !repos::agent_profiles::delete(&db.0, &profile_id)? {
            return Err(IpcError::new(
                "agent_profile.not_found",
                format!("agent_profile#{profile_id} not found"),
            ));
        }
        Ok(())
    })
    .await?
}

/// Availability probe: runs the stored command with `--version` (argv array,
/// no allowlist — the check exists precisely to confirm executability).
/// The child is `kill_on_drop(true)` with stdin nulled and the whole run is
/// capped at [`CLI_PROBE_TIMEOUT`]; failures surface as `ok:false` results,
/// never as IPC errors (except unknown profile ids).
pub async fn impl_check_cli_agent(
    state: &AppState,
    profile_id: String,
) -> Result<CliAgentCheckDto, IpcError> {
    let path = state.db_path.clone();
    let profile = tokio::task::spawn_blocking(move || -> Result<AgentProfile, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        match repos::agent_profiles::get(&db.0, &profile_id) {
            Ok(p) => Ok(p),
            Err(StoreError::NotFound { .. }) => Err(IpcError::new(
                "agent_profile.not_found",
                format!("agent_profile#{profile_id} not found"),
            )),
            Err(e) => Err(e.into()),
        }
    })
    .await??;

    // On Windows a bare name like `codebuddy` may resolve to an extensionless
    // `#!/bin/sh` shim that `CreateProcess` cannot execute; retry PATHEXT
    // variants (`.cmd`/`.bat`/`.exe`) before giving up.
    let candidates = nuomi_core::adapters::spawn_candidates(&profile.command);
    let mut child = None;
    let mut last_err = None;
    for candidate in &candidates {
        let mut cmd = tokio::process::Command::new(candidate);
        cmd.arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        match cmd.spawn() {
            Ok(c) => {
                child = Some(c);
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    let mut child = match child {
        Some(c) => c,
        None => {
            let err = last_err.unwrap_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::NotFound, "no spawn candidates")
            });
            return Ok(failed_check(format!(
                "failed to spawn {}: {err}",
                profile.command
            )));
        }
    };
    // Drain pipes concurrently so a chatty process cannot deadlock `wait()`.
    let reader = tokio::spawn(collect_probe_output(
        child.stdout.take(),
        child.stderr.take(),
    ));

    match tokio::time::timeout(CLI_PROBE_TIMEOUT, child.wait()).await {
        Err(_elapsed) => {
            let _ = child.kill().await;
            reader.abort();
            Ok(failed_check(format!(
                "timeout after {}s",
                CLI_PROBE_TIMEOUT.as_secs()
            )))
        }
        Ok(Err(e)) => {
            reader.abort();
            Ok(failed_check(format!("wait failed: {e}")))
        }
        Ok(Ok(status)) => {
            let (version_line, stderr_text) = reader.await.unwrap_or((None, String::new()));
            if !status.success() {
                return Ok(failed_check(format!(
                    "{} exited with {status}; stderr: {stderr_text}",
                    profile.command
                )));
            }
            match version_line {
                Some(line) => Ok(CliAgentCheckDto {
                    ok: true,
                    version_line: Some(line),
                    error: None,
                }),
                None => Ok(failed_check(format!(
                    "no version output on stdout; stderr: {stderr_text}"
                ))),
            }
        }
    }
}

// ---------- roles / teams / whiteboard (SPEC team-shell-m1 T4) ----------

/// Whether the role director binds to a Provider or a CLI Agent profile.
#[derive(Debug, Clone, Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub enum RoleDirectorBindingModeDto {
    Provider,
    Cli,
}

/// Self-binding of the role director (the model it uses to orchestrate).
/// NOT inherited by generated roles.
#[derive(Debug, Clone, Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct RoleDirectorBindingDto {
    pub binding_mode: RoleDirectorBindingModeDto,
    pub provider_id: Option<String>,
    pub agent_profile_id: Option<String>,
}

impl RoleDirectorBindingDto {
    fn into_entity(self) -> nuomi_core::services::RoleDirectorBinding {
        use nuomi_core::services::RoleDirectorBindingMode as M;
        nuomi_core::services::RoleDirectorBinding {
            binding_mode: match self.binding_mode {
                RoleDirectorBindingModeDto::Provider => M::Provider,
                RoleDirectorBindingModeDto::Cli => M::Cli,
            },
            provider_id: self.provider_id,
            agent_profile_id: self.agent_profile_id,
        }
    }
}

impl From<nuomi_core::services::RoleDirectorBinding> for RoleDirectorBindingDto {
    fn from(b: nuomi_core::services::RoleDirectorBinding) -> Self {
        use nuomi_core::services::RoleDirectorBindingMode as M;
        Self {
            binding_mode: match b.binding_mode {
                M::Provider => RoleDirectorBindingModeDto::Provider,
                M::Cli => RoleDirectorBindingModeDto::Cli,
            },
            provider_id: b.provider_id,
            agent_profile_id: b.agent_profile_id,
        }
    }
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct RoleDto {
    pub id: String,
    pub name: String,
    pub provider_id: Option<String>,
    pub provider_ids: Vec<String>,
    pub system_prompt_override: Option<String>,
    pub tool_allowlist: Vec<String>,
    pub required_capabilities: Vec<CapabilityDto>,
    pub temperature: Option<f64>,
    pub max_tokens: Option<i64>,
    pub params: serde_json::Value,
    pub builtin: bool,
    pub generated: bool,
    pub ephemeral: bool,
    pub source: serde_json::Value,
    pub created_at: i64,
    pub updated_at: i64,
}

impl From<Role> for RoleDto {
    fn from(r: Role) -> Self {
        Self {
            id: r.id,
            name: r.name,
            provider_id: r.provider_id,
            provider_ids: r.provider_ids,
            system_prompt_override: r.system_prompt_override,
            tool_allowlist: r.tool_allowlist,
            required_capabilities: caps_to_dto(&r.required_capabilities),
            temperature: r.temperature,
            max_tokens: r.max_tokens,
            params: r.params,
            builtin: r.builtin,
            generated: r.generated,
            ephemeral: r.ephemeral,
            source: r.source.unwrap_or(serde_json::Value::Null),
            created_at: r.created_at,
            updated_at: r.updated_at,
        }
    }
}

#[derive(Debug, Clone, Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct RoleInput {
    pub name: String,
    pub provider_id: Option<String>,
    /// Multi-provider bindings (Agent = Role + Provider); merged with
    /// `provider_id` when both are supplied.
    #[serde(default)]
    pub provider_ids: Vec<String>,
    pub system_prompt_override: Option<String>,
    pub tool_allowlist: Vec<String>,
    #[serde(default)]
    pub required_capabilities: Vec<CapabilityDto>,
    pub temperature: Option<f64>,
    pub max_tokens: Option<i64>,
    /// Free-form extras; the `agent_profile_id` key binds a CLI agent
    /// profile (SPEC team-shell-m1 D2b).
    pub params: serde_json::Value,
}

impl RoleInput {
    fn validate(&self) -> Result<(), IpcError> {
        if self.name.trim().is_empty() {
            return Err(IpcError::new("role.invalid", "role name must not be empty"));
        }
        Ok(())
    }
}

pub async fn impl_list_roles(state: &AppState) -> Result<Vec<RoleDto>, IpcError> {
    let path = state.db_path.clone();
    let rows = tokio::task::spawn_blocking(move || -> Result<Vec<Role>, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        Ok(repos::roles::list(&db.0)?)
    })
    .await??;
    Ok(rows.into_iter().map(RoleDto::from).collect())
}

/// Merges `patch` onto `base` (ADR-0049 D10): unknown keys in `base` are
/// preserved, keys present in `patch` overwrite, and a `null` patch value
/// deletes the key (the explicit-clear marker the settings panels send).
fn merge_role_params(base: serde_json::Value, patch: serde_json::Value) -> serde_json::Value {
    if !base.is_object() || !patch.is_object() {
        return patch;
    }
    let mut merged = base.as_object().cloned().unwrap_or_default();
    if let Some(patch_obj) = patch.as_object() {
        for (key, value) in patch_obj {
            if value.is_null() {
                merged.remove(key);
            } else {
                merged.insert(key.clone(), value.clone());
            }
        }
    }
    serde_json::Value::Object(merged)
}

/// Write-time mirror of [`nuomi_core::services::role_binding::resolve`]:
/// provider candidates are tried in `provider_ids` order and the FIRST one
/// that would resolve successfully makes the binding valid — matching runtime
/// execution, where a later candidate only runs when earlier ones fail.
///
/// Per candidate:
/// - provider missing → `role.binding_target_missing`;
/// - pinned (`params.model_id`): free-form provider (no model list) accepts the
///   pin without a capability check; otherwise the pin must be listed
///   (`role.binding_model_not_found`) and cover `required_capabilities`
///   (`role.capability_mismatch`);
/// - unpinned: the provider's resolved model (`resolve_model`) must exist
///   (`role.binding_no_model`; covers a stale `default_model` and an empty
///   model list) and, for providers declaring models, cover
///   `required_capabilities`.
///
/// Free-form providers (no model list) carry no per-model capability metadata
/// and are exempt from the capability check (mirrors the runtime resolver).
/// When every candidate fails, the error aggregates all candidate reasons.
fn validate_role_binding(
    conn: &rusqlite::Connection,
    role_name: &str,
    provider_ids: &[String],
    params: &serde_json::Value,
    required: &[nuomi_core::domain::Capability],
) -> Result<(), IpcError> {
    use nuomi_core::services::role_binding::BindingError;
    if provider_ids.is_empty() {
        return Ok(());
    }
    let pin = params
        .get("model_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mut failures: Vec<BindingError> = Vec::new();
    for pid in provider_ids {
        let provider = match repos::providers::get_provider(conn, pid) {
            Ok(p) => p,
            Err(StoreError::NotFound { .. }) => {
                failures.push(BindingError::TargetMissing(pid.clone()));
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        let settings =
            nuomi_core::domain::entities::ProviderSettings::from_params(&provider.params);
        let missing_for = |model: &str| -> Vec<nuomi_core::domain::Capability> {
            let caps = provider.model_capabilities(model).unwrap_or_default();
            required
                .iter()
                .filter(|c| !caps.contains(c))
                .copied()
                .collect()
        };
        let evaluated: Result<(), BindingError> = match &pin {
            Some(model) => {
                if settings.models.is_empty() {
                    Ok(())
                } else if !settings.models.iter().any(|m| &m.id == model) {
                    Err(BindingError::ModelNotFound {
                        provider: pid.clone(),
                        model: model.clone(),
                    })
                } else {
                    let missing = missing_for(model);
                    if missing.is_empty() {
                        Ok(())
                    } else {
                        Err(BindingError::CapabilityMismatch {
                            provider: pid.clone(),
                            model: model.clone(),
                            missing,
                        })
                    }
                }
            }
            None => match settings.resolve_model() {
                None => Err(BindingError::NoModel(pid.clone())),
                Some(_) if settings.models.is_empty() => Ok(()),
                Some(model) => {
                    let missing = missing_for(&model);
                    if missing.is_empty() {
                        Ok(())
                    } else {
                        Err(BindingError::CapabilityMismatch {
                            provider: pid.clone(),
                            model,
                            missing,
                        })
                    }
                }
            },
        };
        match evaluated {
            Ok(()) => return Ok(()),
            Err(error) => failures.push(error),
        }
    }
    let error = if failures.len() == 1 {
        failures
            .into_iter()
            .next()
            .unwrap_or(BindingError::NotBound)
    } else {
        BindingError::CandidatesFailed(failures)
    };
    // Keep the historical write-time code for a top-level capability mismatch
    // so existing callers/tests keep matching; runtime errors use the stable
    // `role.binding_*` family.
    match &error {
        BindingError::CapabilityMismatch {
            provider,
            model,
            missing,
        } => {
            let missing: Vec<String> = missing.iter().map(|c| c.as_str().to_string()).collect();
            Err(IpcError::with_details(
                "role.capability_mismatch",
                format!(
                    "model '{model}' on provider '{provider}' does not cover the capabilities required by role '{role_name}': {}",
                    missing.join(", ")
                ),
                serde_json::json!({
                    "providerId": provider,
                    "modelId": model,
                    "missingCapabilities": missing,
                }),
            ))
        }
        _ => Err(IpcError::with_details(
            error.code(),
            error.to_string(),
            error.details(),
        )),
    }
}

/// `name` is the idempotency key: an existing role with the same name is
/// updated in place (keeping its `id`/`created_at`), otherwise inserted.
/// Builtin flags (`builtin`/`generated`/`ephemeral`) are system-owned and
/// never settable from the input.
pub async fn impl_upsert_role(state: &AppState, role: RoleInput) -> Result<RoleDto, IpcError> {
    role.validate()?;
    let path = state.db_path.clone();
    let entity = tokio::task::spawn_blocking(move || -> Result<Role, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        let now = now_ms();
        let mut provider_ids = role.provider_ids;
        if let Some(pid) = role.provider_id.as_ref() {
            if !provider_ids.contains(pid) {
                provider_ids.insert(0, pid.clone());
            }
        }
        let required = caps_from_dto(&role.required_capabilities);
        // ADR-0049 D8/D9: mirror the runtime resolver — first candidate that
        // resolves wins; capability coverage is per resolved model.
        validate_role_binding(
            &db.0,
            role.name.trim(),
            &provider_ids,
            &role.params,
            &required,
        )?;
        // A CLI agent profile bound through params must exist and be enabled
        // (same K13 rule as the steward binding). Only validated when supplied
        // in this input so editing unrelated fields of a legacy row is not
        // blocked here (the runtime resolver still reports its exact error).
        if let Some(profile_id) = role
            .params
            .get("agent_profile_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            match repos::agent_profiles::get(&db.0, profile_id) {
                Ok(profile) if !profile.enabled => {
                    return Err(IpcError::with_details(
                        "role.binding_disabled",
                        format!("agent profile '{}' is disabled in Settings", profile.name),
                        serde_json::json!({ "providerId": profile_id }),
                    ));
                }
                Ok(_) => {}
                Err(StoreError::NotFound { .. }) => {
                    return Err(IpcError::with_details(
                        "role.binding_target_missing",
                        format!("agent profile '{profile_id}' not found"),
                        serde_json::json!({ "providerId": profile_id }),
                    ));
                }
                Err(e) => return Err(e.into()),
            }
        }
        let existing = repos::roles::list(&db.0)?
            .into_iter()
            .find(|r| r.name == role.name);
        match existing {
            Some(mut prev) => {
                // ADR-0049 D10 (Q3=A): a same-name "create" (no binding info
                // and no explicit binding-clear marker) must not silently
                // unbind an existing bound role. An explicit edit through the
                // binding panel sends `agent_profile_id: null` (clear marker)
                // or a concrete binding, so intentional unbind still works.
                let existing_bound = prev.provider_id.is_some()
                    || !prev.provider_ids.is_empty()
                    || prev
                        .params
                        .get("agent_profile_id")
                        .and_then(|v| v.as_str())
                        .is_some();
                let input_has_binding = !provider_ids.is_empty()
                    || role
                        .params
                        .get("agent_profile_id")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .is_some_and(|s| !s.is_empty());
                let input_has_clear_marker = role
                    .params
                    .get("agent_profile_id")
                    .is_some_and(|v| {
                        v.is_null() || v.as_str().is_some_and(|s| s.trim().is_empty())
                    });
                if existing_bound && !input_has_binding && !input_has_clear_marker {
                    return Err(IpcError::new(
                        "role.name_conflict",
                        format!(
                            "role '{}' already exists with a provider binding; edit it instead of creating a role with the same name",
                            role.name.trim()
                        ),
                    ));
                }
                prev.provider_id = provider_ids.first().cloned();
                prev.provider_ids = provider_ids;
                prev.system_prompt_override = role.system_prompt_override;
                prev.tool_allowlist = role.tool_allowlist;
                prev.required_capabilities = required;
                prev.temperature = role.temperature;
                prev.max_tokens = role.max_tokens;
                prev.params = merge_role_params(prev.params.clone(), role.params);
                prev.updated_at = now;
                repos::roles::update(&db.0, &prev)?;
                Ok(prev)
            }
            None => {
                let fresh = Role {
                    id: nuomi_core::domain::new_id(),
                    name: role.name,
                    provider_id: provider_ids.first().cloned(),
                    provider_ids,
                    system_prompt_override: role.system_prompt_override,
                    tool_allowlist: role.tool_allowlist,
                    required_capabilities: required,
                    temperature: role.temperature,
                    max_tokens: role.max_tokens,
                    // Strip null clear-markers on creation (an explicit null
                    // is a merge-time delete marker, not persisted data).
                    params: merge_role_params(serde_json::json!({}), role.params),
                    builtin: false,
                    generated: false,
                    ephemeral: false,
                    source: None,
                    created_at: now,
                    updated_at: now,
                };
                repos::roles::insert(&db.0, &fresh)?;
                Ok(fresh)
            }
        }
    })
    .await??;
    Ok(RoleDto::from(entity))
}

pub async fn impl_delete_role(
    state: &AppState,
    role_id: String,
    force: bool,
) -> Result<(), IpcError> {
    let path = state.db_path.clone();
    tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
        let mut db = Db::open(&path)?;
        migrations::run(&db.0)?;
        // Built-in preset roles are protected from deletion (disable/rebind
        // instead); everything else deletes normally.
        if let Ok(role) = repos::roles::get(&db.0, &role_id) {
            if role.builtin {
                return Err(IpcError::new(
                    "role.builtin_protected",
                    format!("role#{role_id} is a built-in preset and cannot be deleted"),
                ));
            }
        } else {
            return Err(IpcError::new(
                "role.not_found",
                format!("role#{role_id} not found"),
            ));
        }

        // Two-phase delete (ADR 0011 D5): phase one — check refs.
        let refs = check_role_refs(&db.0, &role_id)?;
        if !refs.is_empty() && !force {
            return Err(IpcError::with_details(
                "entity.referenced",
                format!(
                    "role#{role_id} is referenced by {} team(s) and {} session(s)",
                    refs.teams.len(),
                    refs.sessions.len()
                ),
                serde_json::to_value(&refs).unwrap_or_default(),
            ));
        }

        // Phase two (force=true or no refs): delete + nullify in one tx.
        delete_and_nullify_role_refs(&mut db.0, &role_id)?;
        Ok(())
    })
    .await?
}

// ---------- role capability system (presets / director / routing) ----------

/// Outcome counts of a preset seeding pass.
#[derive(Debug, Clone, Copy, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct SeedRolesDto {
    pub inserted: u64,
    pub updated: u64,
    pub skipped: u64,
}

/// Idempotently seeds the built-in preset roles ("restore presets").
pub async fn impl_seed_builtin_roles(state: &AppState) -> Result<SeedRolesDto, IpcError> {
    let path = state.db_path.clone();
    let report = tokio::task::spawn_blocking(move || -> Result<SeedReport, IpcError> {
        let mut db = Db::open(&path)?;
        Ok(nuomi_core::services::presets::seed_builtin_roles(
            &mut db.0,
        )?)
    })
    .await??;
    Ok(SeedRolesDto {
        inserted: report.inserted as u64,
        updated: report.updated as u64,
        skipped: report.skipped as u64,
    })
}

/// Role Director: LLM-generates a structured role from a plain-language
/// description, validates it and persists it (`generated = true`).
pub async fn impl_generate_role(
    state: &AppState,
    description: String,
    binding: RoleDirectorBindingDto,
) -> Result<RoleDto, IpcError> {
    if description.trim().is_empty() {
        return Err(IpcError::new(
            "role.director_invalid",
            "description must not be empty",
        ));
    }
    let role = nuomi_core::services::role_director::generate_role(
        state.db_path.clone(),
        state.secrets.clone(),
        Some(state.current_workspace()),
        &description,
        binding.into_entity(),
    )
    .await
    .map_err(|e| match e {
        nuomi_core::services::role_director::RoleDirectorError::NoProvider => IpcError::new(
            "role.no_provider",
            "no provider available to generate a role",
        ),
        nuomi_core::services::role_director::RoleDirectorError::NoBinding => IpcError::new(
            "role.no_binding",
            "role director has no self-binding configured",
        ),
        nuomi_core::services::role_director::RoleDirectorError::Rejected(msg) => {
            IpcError::new("role.director_invalid", msg)
        }
        other => IpcError::new("role.director_failed", other.to_string()),
    })?;
    Ok(RoleDto::from(role))
}

pub async fn impl_get_role_director_binding(
    state: &AppState,
) -> Result<Option<RoleDirectorBindingDto>, IpcError> {
    let path = state.db_path.clone();
    let binding = tokio::task::spawn_blocking(
        move || -> Result<Option<RoleDirectorBindingDto>, IpcError> {
            let db = Db::open(&path)?;
            migrations::run(&db.0)?;
            nuomi_core::services::role_director::get_role_director_binding(&db.0)
                .map(|opt| opt.map(RoleDirectorBindingDto::from))
                .map_err(|e| IpcError::new("role.director_binding_failed", e.to_string()))
        },
    )
    .await??;
    Ok(binding)
}

pub async fn impl_set_role_director_binding(
    state: &AppState,
    binding: RoleDirectorBindingDto,
) -> Result<(), IpcError> {
    let path = state.db_path.clone();
    let entity = binding.into_entity();
    tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        nuomi_core::services::role_director::set_role_director_binding(&db.0, &entity)
            .map_err(|e| IpcError::new("role.director_binding_failed", e.to_string()))
    })
    .await?
}

/// Routing rules mirrored from `nuomi_core::services::RoutingRules`
/// (persisted in `app_settings`).
#[derive(Debug, Clone, Default, Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct RoutingRulesDto {
    #[serde(default)]
    pub prefer_local: bool,
    #[serde(default)]
    pub capability_overrides: BTreeMap<CapabilityDto, String>,
}

impl RoutingRulesDto {
    fn into_entity(self) -> nuomi_core::services::RoutingRules {
        nuomi_core::services::RoutingRules {
            prefer_local: self.prefer_local,
            capability_overrides: self
                .capability_overrides
                .into_iter()
                .map(|(k, v)| (k.into(), v))
                .collect(),
        }
    }

    fn from_entity(rules: nuomi_core::services::RoutingRules) -> Self {
        Self {
            prefer_local: rules.prefer_local,
            capability_overrides: rules
                .capability_overrides
                .into_iter()
                .map(|(k, v)| (CapabilityDto::from(k), v))
                .collect(),
        }
    }
}

pub async fn impl_get_routing_rules(state: &AppState) -> Result<RoutingRulesDto, IpcError> {
    let path = state.db_path.clone();
    let rules = tokio::task::spawn_blocking(move || -> Result<RoutingRulesDto, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        nuomi_core::services::capability_router::load_routing_rules(&db.0)
            .map(RoutingRulesDto::from_entity)
            .map_err(|e| IpcError::new("route.failed", e.to_string()))
    })
    .await??;
    Ok(rules)
}

pub async fn impl_set_routing_rules(
    state: &AppState,
    rules: RoutingRulesDto,
) -> Result<(), IpcError> {
    let path = state.db_path.clone();
    tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        nuomi_core::services::capability_router::save_routing_rules(&db.0, &rules.into_entity())
            .map_err(|e| IpcError::new("route.failed", e.to_string()))
    })
    .await?
}

/// A capability-routing probe: resolves a role for the required capability
/// set (optionally creating + immediately cleaning an ephemeral temp role
/// when `dryRun` is false and only a provider can serve).
#[derive(Debug, Clone, Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct RouteRequestDto {
    pub required_capabilities: Vec<CapabilityDto>,
    pub prefer_role_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct RouteResultDto {
    pub role: RoleDto,
    /// True when the router created an ephemeral temp role for the request.
    pub created_temp: bool,
}

pub async fn impl_route_capability(
    state: &AppState,
    request: RouteRequestDto,
) -> Result<RouteResultDto, IpcError> {
    use nuomi_core::services::capability_router::{route, RouteRequest};
    let path = state.db_path.clone();
    let req = RouteRequest {
        required_capabilities: caps_from_dto(&request.required_capabilities),
        prefer_role_id: request.prefer_role_id,
    };
    let outcome = tokio::task::spawn_blocking(move || -> Result<RouteOutcome, IpcError> {
        let mut db = Db::open(&path)?;
        route(&mut db.0, &req).map_err(map_routing_error)
    })
    .await??;
    Ok(RouteResultDto {
        role: RoleDto::from(outcome.role),
        created_temp: outcome.created_temp,
    })
}

/// Maps capability-router failures onto stable IPC codes.
fn map_routing_error(e: nuomi_core::services::RoutingError) -> IpcError {
    match e {
        nuomi_core::services::RoutingError::NoCapability(caps) => IpcError::with_details(
            "route.no_capability",
            format!("no provider/role covers capabilities: {caps}"),
            serde_json::json!({ "requiredCapabilities": caps }),
        ),
        other => IpcError::new("route.failed", other.to_string()),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum TeamTopologyDto {
    Pipeline,
    Router,
    GroupChat,
}

fn topology_to_dto(t: TeamTopology) -> TeamTopologyDto {
    match t {
        TeamTopology::Pipeline => TeamTopologyDto::Pipeline,
        TeamTopology::Router => TeamTopologyDto::Router,
        TeamTopology::GroupChat => TeamTopologyDto::GroupChat,
    }
}

fn topology_from_dto(t: TeamTopologyDto) -> TeamTopology {
    match t {
        TeamTopologyDto::Pipeline => TeamTopology::Pipeline,
        TeamTopologyDto::Router => TeamTopology::Router,
        TeamTopologyDto::GroupChat => TeamTopology::GroupChat,
    }
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct TeamDto {
    pub id: String,
    pub name: String,
    pub topology: TeamTopologyDto,
    pub member_role_ids: Vec<String>,
    pub config: serde_json::Value,
    pub created_at: i64,
    pub updated_at: i64,
}

impl From<Team> for TeamDto {
    fn from(t: Team) -> Self {
        Self {
            id: t.id,
            name: t.name,
            topology: topology_to_dto(t.topology),
            member_role_ids: t.member_role_ids,
            config: t.config,
            created_at: t.created_at,
            updated_at: t.updated_at,
        }
    }
}

#[derive(Debug, Clone, Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct TeamInput {
    pub name: String,
    pub topology: TeamTopologyDto,
    pub member_role_ids: Vec<String>,
    /// Topology-specific config (`max_rounds`, selector settings, ...).
    pub config: serde_json::Value,
}

impl TeamInput {
    fn validate(&self) -> Result<(), IpcError> {
        if self.name.trim().is_empty() {
            return Err(IpcError::new("team.invalid", "team name must not be empty"));
        }
        if self.member_role_ids.is_empty() {
            return Err(IpcError::new(
                "team.member_missing",
                "team needs at least one member role",
            ));
        }
        Ok(())
    }

    fn into_entity(self, id: String, created_at: i64, updated_at: i64) -> Team {
        Team {
            id,
            name: self.name,
            topology: topology_from_dto(self.topology),
            member_role_ids: self.member_role_ids,
            config: self.config,
            created_at,
            updated_at,
        }
    }
}

pub async fn impl_list_teams(state: &AppState) -> Result<Vec<TeamDto>, IpcError> {
    let path = state.db_path.clone();
    let rows = tokio::task::spawn_blocking(move || -> Result<Vec<Team>, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        Ok(repos::teams::list(&db.0)?)
    })
    .await??;
    Ok(rows.into_iter().map(TeamDto::from).collect())
}

/// `name` is the idempotency key; every `memberRoleIds` entry must exist in
/// `roles` or the whole upsert fails with `"team.member_missing"`.
pub async fn impl_upsert_team(state: &AppState, team: TeamInput) -> Result<TeamDto, IpcError> {
    team.validate()?;
    let path = state.db_path.clone();
    let entity = tokio::task::spawn_blocking(move || -> Result<Team, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        let missing: Vec<String> = team
            .member_role_ids
            .iter()
            .filter(|rid| repos::roles::get(&db.0, rid).is_err())
            .cloned()
            .collect();
        if !missing.is_empty() {
            return Err(IpcError::with_details(
                "team.member_missing",
                format!("unknown member roles: {}", missing.join(", ")),
                serde_json::json!({ "missing": missing }),
            ));
        }
        let now = now_ms();
        let existing = repos::teams::list(&db.0)?
            .into_iter()
            .find(|t| t.name == team.name);
        match existing {
            Some(mut prev) => {
                prev.topology = topology_from_dto(team.topology);
                prev.member_role_ids = team.member_role_ids;
                prev.config = team.config;
                prev.updated_at = now;
                repos::teams::update(&db.0, &prev)?;
                Ok(prev)
            }
            None => {
                let fresh = team.into_entity(nuomi_core::domain::new_id(), now, now);
                repos::teams::insert(&db.0, &fresh)?;
                Ok(fresh)
            }
        }
    })
    .await??;
    Ok(TeamDto::from(entity))
}

pub async fn impl_delete_team(state: &AppState, team_id: String) -> Result<(), IpcError> {
    let path = state.db_path.clone();
    tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        if !repos::teams::delete(&db.0, &team_id)? {
            return Err(IpcError::new(
                "team.not_found",
                format!("team#{team_id} not found"),
            ));
        }
        Ok(())
    })
    .await?
}

// ---------- team formation (SPEC auto-team-m1 F3) ----------

/// Member ceiling handed to the planner (SPEC auto-team-m1 §5: parameterized,
/// default 5; the UI entry point uses the default). Shared with the schedule
/// dispatcher's spontaneous-formation path (P2-F 组 3).
pub(crate) const FORM_TEAM_MAX_MEMBERS: usize = 5;

/// Maps [`services::team_former`] failures onto stable IPC codes.
///
/// Deliberately separate from [`map_orchestrator_error`]: that one must keep
/// mapping every `InvalidTeam` of `run_team` onto `"team.invalid_config"`,
/// while formation refines the same error type into planner-specific codes
/// (SPEC auto-team-m1 D6/§5).
fn map_form_error(e: OrchestratorError) -> IpcError {
    match e {
        OrchestratorError::InvalidTeam(msg) => {
            if msg.contains("no planner") {
                IpcError::new("team.no_planner", msg)
            } else if msg.contains("plan invalid")
                || msg.contains("unknown members")
                || msg.contains("member(s)")
            {
                IpcError::with_details(
                    "team.plan_invalid",
                    msg.clone(),
                    serde_json::json!({ "reason": msg }),
                )
            } else {
                IpcError::new("team.invalid_config", msg)
            }
        }
        OrchestratorError::Binding(err) => {
            IpcError::with_details(err.code(), err.to_string(), err.details())
        }
        other => IpcError::new("team.form_failed", other.to_string()),
    }
}

/// LLM-planned team formation for a raw task text: asks the default provider
/// (master first) to compose a plan from the live catalog, validates it
/// before any write, then persists new member roles + the team row and
/// returns the persisted [`TeamDto`]; its `id` feeds `run_team_on_task`
/// directly (two-step UI flow, SPEC auto-team-m1 D7).
pub async fn impl_form_team(
    state: &AppState,
    task: String,
    session_id: Option<String>,
) -> Result<TeamDto, IpcError> {
    if task.trim().is_empty() {
        return Err(IpcError::new("task.invalid", "task must not be empty"));
    }
    let formed = nuomi_core::services::form_team(
        state.db_path.clone(),
        Some(state.kernel.context().bus()),
        state.secrets.clone(),
        Some(state.current_workspace()),
        session_id.as_deref(),
        &task,
        FORM_TEAM_MAX_MEMBERS,
    )
    .await
    .map_err(map_form_error)?;

    // Read back through the repository so the DTO mirrors the persisted row.
    let path = state.db_path.clone();
    let team_id = formed.team.id;
    let team = tokio::task::spawn_blocking(move || -> Result<Team, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        Ok(repos::teams::get(&db.0, &team_id)?)
    })
    .await??;
    Ok(TeamDto::from(team))
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct TeamPlanMemberDto {
    pub kind: String,
    pub ref_id: String,
    pub name: String,
    pub will_create_role: bool,
}

/// Dry-run projection of a validated formation plan: what a commit would
/// build, without touching roles/teams/events (打磨③a).
#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct TeamPlanDto {
    pub topology: TeamTopologyDto,
    pub members: Vec<TeamPlanMemberDto>,
    pub max_rounds: Option<u32>,
    pub required: Vec<String>,
    pub rationale: String,
}

impl From<nuomi_core::services::TeamPlan> for TeamPlanDto {
    fn from(plan: nuomi_core::services::TeamPlan) -> Self {
        Self {
            topology: topology_to_dto(plan.topology),
            members: plan
                .members
                .into_iter()
                .map(|m| TeamPlanMemberDto {
                    kind: m.kind,
                    ref_id: m.ref_id,
                    name: m.name,
                    will_create_role: m.will_create_role,
                })
                .collect(),
            max_rounds: plan.max_rounds,
            required: plan.required,
            rationale: plan.rationale,
        }
    }
}

/// Zero-write formation preview: identical task validation and error codes as
/// [`impl_form_team`] (`task.invalid`, then the `map_form_error` family), but
/// no bus is attached and nothing is persisted.
pub async fn impl_preview_team(state: &AppState, task: String) -> Result<TeamPlanDto, IpcError> {
    if task.trim().is_empty() {
        return Err(IpcError::new("task.invalid", "task must not be empty"));
    }
    let plan = nuomi_core::services::preview_team(
        state.db_path.clone(),
        state.secrets.clone(),
        Some(state.current_workspace()),
        &task,
        FORM_TEAM_MAX_MEMBERS,
    )
    .await
    .map_err(map_form_error)?;
    Ok(TeamPlanDto::from(plan))
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct WhiteBoardNoteDto {
    pub id: String,
    pub session_id: String,
    pub author_role_id: Option<String>,
    pub note_type: String,
    pub body: String,
    pub refs: serde_json::Value,
    pub seq: i64,
    pub created_at: i64,
}

impl From<WhiteBoardNote> for WhiteBoardNoteDto {
    fn from(n: WhiteBoardNote) -> Self {
        Self {
            id: n.id,
            session_id: n.session_id,
            author_role_id: n.author_role_id,
            note_type: n.note_type,
            body: n.body,
            refs: n.refs,
            seq: n.seq,
            created_at: n.created_at,
        }
    }
}

pub async fn impl_list_whiteboard_notes(
    state: &AppState,
    session_id: String,
) -> Result<Vec<WhiteBoardNoteDto>, IpcError> {
    let path = state.db_path.clone();
    let notes = tokio::task::spawn_blocking(move || -> Result<Vec<WhiteBoardNote>, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        Ok(repos::whiteboard::list_by_session(&db.0, &session_id)?)
    })
    .await??;
    Ok(notes.into_iter().map(WhiteBoardNoteDto::from).collect())
}

/// Starts a supervised background team run for a board task:
/// validates task + team, creates the Run row and drives queued→running
/// (persisting each `state_changed` first — iron rule), then spawns the
/// executor. Terminal state settles asynchronously via `event://domain`.
pub async fn impl_run_team_on_task(
    state: &AppState,
    task_id: String,
    team_id: String,
) -> Result<RunDto, IpcError> {
    #[derive(Debug)]
    struct PreparedTeamRun {
        run: nuomi_core::domain::Run,
        task_text: String,
    }

    let fallback_session = state.kernel.ensure_session_id().await?;
    let path = state.db_path.clone();
    let tid = task_id;
    let team = team_id.clone();
    let prepared = tokio::task::spawn_blocking(move || -> Result<PreparedTeamRun, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        let task = match repos::tasks_runs::get_task(&db.0, &tid) {
            Ok(task) => task,
            Err(StoreError::NotFound { .. }) => {
                return Err(IpcError::new(
                    "task.not_found",
                    format!("task#{tid} not found"),
                ))
            }
            Err(e) => return Err(e.into()),
        };
        if !matches!(task.status, TaskStatus::Backlog | TaskStatus::Queued) {
            return Err(IpcError::new(
                "task.invalid_status",
                format!(
                    "task {} is '{}'; only backlog/queued tasks can start a team run",
                    task.id,
                    task.status.as_str()
                ),
            ));
        }
        if let Err(StoreError::NotFound { .. }) = repos::teams::get(&db.0, &team) {
            return Err(IpcError::new(
                "team.not_found",
                format!("team#{team} not found"),
            ));
        }
        let task_text = if task.description.is_empty() {
            task.title.clone()
        } else {
            format!("{}\n{}", task.title, task.description)
        };
        let now = now_ms();
        let run = nuomi_core::domain::Run {
            id: nuomi_core::domain::new_id(),
            task_id: tid,
            session_id: task.session_id.unwrap_or(fallback_session),
            status: RunState::Queued,
            heartbeat_at: now,
            created_at: now,
            updated_at: now,
        };
        repos::tasks_runs::insert_run(&db.0, &run)?;
        if let Some(ws) = repos::workspace_open_state::find_focused(&db.0)? {
            repos::tasks_runs::bind_run_workspace(&db.0, &run.id, &ws.workspace_id)?;
        }
        // Iron rule: persist queued→running BEFORE spawning any executor.
        transition_run(&db.0, &run.id, RunState::Queued, RunEvent::Start)?;
        Ok(PreparedTeamRun { run, task_text })
    })
    .await??;

    spawn_team_run(
        state,
        prepared.run.id.clone(),
        prepared.run.task_id.clone(),
        prepared.run.session_id.clone(),
        team_id,
        prepared.task_text,
    );
    let mut dto = RunDto::from(prepared.run);
    dto.kind = "team".to_string();
    Ok(dto)
}

enum TeamSettlement {
    Succeeded(TeamRunOutcome),
    Failed(String),
    Cancelled,
}

/// Supervised background execution of one team run: races the executor
/// against the run's cancellation token and settles the terminal state with
/// the persisted-event-first iron rule. Panics/join failures inside the
/// executor degrade to `failed` instead of leaving the run stuck running.
fn spawn_team_run(
    state: &AppState,
    run_id: String,
    task_id: String,
    session_id: String,
    team_id: String,
    task_text: String,
) {
    let token = CancellationToken::new();
    state.run_cancels.register(&run_id, &task_id, token.clone());

    let db_path = state.db_path.clone();
    let secrets = state.secrets.clone();
    let cwd = Some(state.current_workspace());
    let bus = state.kernel.context().bus();
    let registry = state.run_cancels.clone();
    let ws_id = focused_workspace_id(&db_path);

    tokio::spawn(async move {
        let mut exec = tokio::spawn({
            let db_path = db_path.clone();
            async move {
                core_run_team(
                    db_path,
                    Some(bus),
                    &team_id,
                    &session_id,
                    &task_text,
                    secrets,
                    cwd,
                    ws_id,
                )
                .await
            }
        });

        // Finished executors win over a simultaneous cancellation.
        let settlement: TeamSettlement = tokio::select! {
            biased;
            joined = &mut exec => match joined {
                Ok(Ok(outcome)) => TeamSettlement::Succeeded(outcome),
                Ok(Err(e)) => TeamSettlement::Failed(e.to_string()),
                Err(join_err) => {
                    TeamSettlement::Failed(format!("team run executor join failed: {join_err}"))
                }
            },
            _ = token.cancelled() => {
                exec.abort();
                TeamSettlement::Cancelled
            }
        };

        let rid = run_id.clone();
        if let TeamSettlement::Succeeded(outcome) = &settlement {
            tracing::info!(
                run = %run_id,
                rounds = outcome.rounds,
                converged = outcome.converged,
                "team run finished"
            );
        }
        let settled = tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
            let db = Db::open(&db_path)?;
            migrations::run(&db.0)?;
            let current = repos::tasks_runs::get_run(&db.0, &rid)?.status;
            match settlement {
                TeamSettlement::Succeeded(_) => {
                    transition_run(&db.0, &rid, current, RunEvent::Succeed).map(|_| ())
                }
                TeamSettlement::Failed(message) => {
                    transition_run_with_detail(&db.0, &rid, current, RunEvent::Fail, Some(&message))
                        .map(|_| ())
                }
                TeamSettlement::Cancelled => {
                    transition_run(&db.0, &rid, current, RunEvent::Cancel).map(|_| ())
                }
            }?;
            // Run-end GC for ephemeral temp roles lives inside
            // services::team_runner::run_team (single wiring point — covers
            // this entry, session team turns, and future CLI team runs).
            Ok(())
        })
        .await;
        match settled {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::warn!(error = %e, run = %run_id, "failed to settle team run"),
            Err(e) => tracing::warn!(error = %e, run = %run_id, "team run settle join failed"),
        }
        registry.remove(&run_id);
    });
}

/// Session-level team execution entry (REPL / no-task scenario): runs
/// synchronously and returns the outcome directly; no `tasks_runs` row is
/// created (SPEC D5).
pub async fn impl_run_team_session(
    state: &AppState,
    session_id: String,
    team_id: String,
    task: String,
) -> Result<TeamRunResultDto, IpcError> {
    let outcome = core_run_team(
        state.db_path.clone(),
        Some(state.kernel.context().bus()),
        &team_id,
        &session_id,
        &task,
        state.secrets.clone(),
        Some(state.current_workspace()),
        focused_workspace_id(&state.db_path),
    )
    .await
    .map_err(map_orchestrator_error)?;
    Ok(TeamRunResultDto {
        final_output: outcome.final_output,
        converged: outcome.converged,
        rounds: outcome.rounds,
    })
}

fn map_orchestrator_error(e: OrchestratorError) -> IpcError {
    match e {
        OrchestratorError::MemberNotFound { .. } => {
            IpcError::new("team.member_missing", e.to_string())
        }
        OrchestratorError::InvalidTeam(_) => IpcError::new("team.invalid_config", e.to_string()),
        // ADR-0049 D2: a member binding failure keeps its stable
        // `role.binding_*` code + details so the UI can show the actionable
        // i18n message instead of the generic team failure.
        OrchestratorError::Binding(err) => {
            IpcError::with_details(err.code(), err.to_string(), err.details())
        }
        other => IpcError::new("team.run_failed", other.to_string()),
    }
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct TeamRunResultDto {
    pub final_output: String,
    pub converged: bool,
    pub rounds: usize,
}

// ---------- integrations (SPEC bots-telemetry-m1 B4) ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum IntegrationKindDto {
    FeishuBot,
    QqWebhook,
    Telemetry,
}

fn kind_to_dto(kind: IntegrationKind) -> IntegrationKindDto {
    match kind {
        IntegrationKind::FeishuBot => IntegrationKindDto::FeishuBot,
        IntegrationKind::QqWebhook => IntegrationKindDto::QqWebhook,
        IntegrationKind::Telemetry => IntegrationKindDto::Telemetry,
    }
}

fn kind_from_dto(kind: IntegrationKindDto) -> IntegrationKind {
    match kind {
        IntegrationKindDto::FeishuBot => IntegrationKind::FeishuBot,
        IntegrationKindDto::QqWebhook => IntegrationKind::QqWebhook,
        IntegrationKindDto::Telemetry => IntegrationKind::Telemetry,
    }
}

/// IPC-safe integration view. The webhook URL crosses the boundary masked
/// only (write-only field: stored raw in SQLite per SPEC D5, never read
/// back); the secret never leaves the process at all.
#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct IntegrationDto {
    pub id: String,
    pub name: String,
    pub kind: IntegrationKindDto,
    pub webhook_url_masked: String,
    pub events: Vec<String>,
    pub enabled: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

impl IntegrationDto {
    fn from_entity(integration: Integration) -> Self {
        let raw = webhook_url_of(&integration);
        Self {
            id: integration.id,
            name: integration.name,
            kind: kind_to_dto(integration.kind),
            webhook_url_masked: mask_webhook_url(&raw),
            events: integration.events,
            enabled: integration.enabled,
            created_at: integration.created_at,
            updated_at: integration.updated_at,
        }
    }
}

#[derive(Debug, Clone, Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct IntegrationInput {
    pub name: String,
    pub kind: IntegrationKindDto,
    pub webhook_url: String,
    /// Feishu signing secret; persisted into `config.secret` for
    /// `feishu_bot` rows only.
    pub secret: Option<String>,
    /// Optional extra headers for generic webhook/telemetry endpoints.
    pub headers: Option<BTreeMap<String, String>>,
    /// Trigger-topic whitelist (empty = all domain topics on dispatch).
    pub events: Vec<String>,
    pub enabled: bool,
}

impl IntegrationInput {
    fn validate(&self) -> Result<(), IpcError> {
        if self.name.trim().is_empty() {
            return Err(IpcError::with_details(
                "integration.invalid",
                "integration name must not be empty",
                serde_json::json!({ "reason": "name" }),
            ));
        }
        if !(self.webhook_url.starts_with("http://") || self.webhook_url.starts_with("https://")) {
            return Err(IpcError::with_details(
                "integration.invalid",
                "webhook url must start with http:// or https://",
                serde_json::json!({ "reason": "webhook_url" }),
            ));
        }
        Ok(())
    }

    fn build_config(&self) -> serde_json::Value {
        let mut config = serde_json::json!({ "webhook_url": self.webhook_url });
        if matches!(self.kind, IntegrationKindDto::FeishuBot) {
            if let Some(secret) = &self.secret {
                config["secret"] = serde_json::json!(secret);
            }
        }
        if let Some(headers) = &self.headers {
            config["headers"] = serde_json::json!(headers);
        }
        config
    }
}

/// Bumps the notifier's integration generation so the dispatcher
/// re-materializes its sinks without an app restart. The send result is
/// deliberately ignored: it fails only when the notifier already dropped its
/// receiver (dispatcher exited / process shutting down) — there is nothing
/// left to reload, and the DB write itself has already succeeded.
fn notify_integrations_changed(state: &AppState) {
    let next = state.integrations_reload_tx.borrow().wrapping_add(1);
    let _ = state.integrations_reload_tx.send(next);
}

/// `name` is the idempotency key: an existing integration with the same
/// name is updated in place (keeping its `id`/`created_at`), otherwise
/// inserted fresh with a uuid v7 id. The response masks the URL like every
/// other outbound surface (SPEC D5).
pub async fn impl_upsert_integration(
    state: &AppState,
    input: IntegrationInput,
) -> Result<IntegrationDto, IpcError> {
    input.validate()?;
    let path = state.db_path.clone();
    let entity = tokio::task::spawn_blocking(move || -> Result<Integration, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        let now = now_ms();
        let existing = repos::integrations::list(&db.0)?
            .into_iter()
            .find(|i| i.name == input.name);
        let config = input.build_config();
        match existing {
            Some(mut prev) => {
                prev.kind = kind_from_dto(input.kind);
                prev.config = config;
                prev.events = input.events;
                prev.enabled = input.enabled;
                prev.updated_at = now;
                repos::integrations::update(&db.0, &prev)?;
                Ok(prev)
            }
            None => {
                let fresh = Integration {
                    id: nuomi_core::domain::new_id(),
                    name: input.name,
                    kind: kind_from_dto(input.kind),
                    config,
                    events: input.events,
                    enabled: input.enabled,
                    created_at: now,
                    updated_at: now,
                };
                repos::integrations::insert(&db.0, &fresh)?;
                Ok(fresh)
            }
        }
    })
    .await??;
    notify_integrations_changed(state);
    Ok(IntegrationDto::from_entity(entity))
}

pub async fn impl_list_integrations(state: &AppState) -> Result<Vec<IntegrationDto>, IpcError> {
    let path = state.db_path.clone();
    let rows = tokio::task::spawn_blocking(move || -> Result<Vec<Integration>, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        Ok(repos::integrations::list(&db.0)?)
    })
    .await??;
    Ok(rows.into_iter().map(IntegrationDto::from_entity).collect())
}

pub async fn impl_delete_integration(
    state: &AppState,
    integration_id: String,
) -> Result<(), IpcError> {
    let path = state.db_path.clone();
    tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        if !repos::integrations::delete(&db.0, &integration_id)? {
            return Err(IpcError::new(
                "integration.not_found",
                format!("integration#{integration_id} not found"),
            ));
        }
        Ok(())
    })
    .await??;
    notify_integrations_changed(state);
    Ok(())
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct TestIntegrationDto {
    pub ok: bool,
    pub error: Option<String>,
}

/// Budget for the `test_integration` probe; mirrors the sink-level HTTP
/// timeout so a wedged endpoint surfaces as `ok:false`, never a hang.
const INTEGRATION_TEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Sends ("nuomi test", "integration check") through the row's sink inside
/// the timeout budget. Failures come back as `ok:false` results — the only
/// IPC error is an unknown id — and the error text is scrubbed of the full
/// webhook URL (masked form only, SPEC D5).
pub async fn impl_test_integration(
    state: &AppState,
    integration_id: String,
) -> Result<TestIntegrationDto, IpcError> {
    let path = state.db_path.clone();
    let row = tokio::task::spawn_blocking(move || -> Result<Integration, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        match repos::integrations::get(&db.0, &integration_id) {
            Ok(row) => Ok(row),
            Err(StoreError::NotFound { .. }) => Err(IpcError::new(
                "integration.not_found",
                format!("integration#{integration_id} not found"),
            )),
            Err(e) => Err(e.into()),
        }
    })
    .await??;

    let sink = build_shell_sink(&row)?;
    let raw_url = webhook_url_of(&row);
    let outcome = tokio::time::timeout(
        INTEGRATION_TEST_TIMEOUT,
        sink.send("nuomi test", "integration check"),
    )
    .await;
    match outcome {
        Ok(Ok(())) => Ok(TestIntegrationDto {
            ok: true,
            error: None,
        }),
        Ok(Err(e)) => Ok(TestIntegrationDto {
            ok: false,
            error: Some(redact_url(&e.to_string(), &raw_url)),
        }),
        Err(_elapsed) => Ok(TestIntegrationDto {
            ok: false,
            error: Some(format!(
                "timed out after {}s",
                INTEGRATION_TEST_TIMEOUT.as_secs()
            )),
        }),
    }
}

/// Shell-side reconstruction of the core sink dispatch (the core builder is
/// private): feishu rows carry the optional signing secret from
/// `config.secret`; generic rows carry optional extra headers.
fn build_shell_sink(row: &Integration) -> Result<Arc<dyn OutboundSink>, IpcError> {
    use nuomi_core::integrations::feishu::FeishuSink;
    use nuomi_core::integrations::webhook::GenericWebhookSink;

    let url = row
        .config
        .get("webhook_url")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            IpcError::with_details(
                "integration.invalid",
                "integration has no webhook_url configured",
                serde_json::json!({ "reason": "webhook_url" }),
            )
        })?;
    Ok(match row.kind {
        IntegrationKind::FeishuBot => Arc::new(FeishuSink::new(
            url,
            row.config
                .get("secret")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string),
        )),
        IntegrationKind::QqWebhook | IntegrationKind::Telemetry => {
            let mut headers = BTreeMap::new();
            if let Some(obj) = row
                .config
                .get("headers")
                .and_then(serde_json::Value::as_object)
            {
                for (key, value) in obj {
                    if let Some(s) = value.as_str() {
                        headers.insert(key.clone(), s.to_string());
                    }
                }
            }
            Arc::new(GenericWebhookSink::new(row.kind, url, headers))
        }
    })
}

fn webhook_url_of(integration: &Integration) -> String {
    integration
        .config
        .get("webhook_url")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// Keeps the full webhook URL out of IPC-boundary error text (SPEC D5).
fn redact_url(message: &str, raw_url: &str) -> String {
    if raw_url.is_empty() {
        return message.to_string();
    }
    message.replace(raw_url, &mask_webhook_url(raw_url))
}

/// Masks a webhook URL across the IPC boundary (SPEC D5): `scheme://host`
/// is kept verbatim, every path segment collapses to its first character
/// plus `…`, and the last segment additionally keeps its final four
/// characters — e.g. `https://open.feishu.cn/open-apis/bot/v2/hook/a1b2c3d4x9z8`
/// → `https://open.feishu.cn/o…/b…/v…/h…/a…x9z8`.
fn mask_webhook_url(raw: &str) -> String {
    let Some((scheme, rest)) = raw.split_once("://") else {
        return String::new();
    };
    let (host, path) = match rest.split_once('/') {
        Some((host, path)) => (host, Some(path)),
        None => (rest, None),
    };
    let base = format!("{scheme}://{host}");
    let Some(path) = path else {
        return base;
    };
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if segments.is_empty() {
        return base;
    }
    let last = segments.len() - 1;
    let mut masked = base;
    for (idx, segment) in segments.iter().enumerate() {
        masked.push('/');
        let chars: Vec<char> = segment.chars().collect();
        let Some(first) = chars.first() else {
            continue;
        };
        masked.push(*first);
        masked.push('…');
        // Keep the tail-4 only when it cannot overlap the leading char.
        if idx == last && chars.len() > 6 {
            let tail: String = chars[chars.len() - 4..].iter().collect();
            masked.push_str(&tail);
        }
    }
    masked
}

// ---------- DTOs ----------

fn now_ms() -> i64 {
    nuomi_core::domain::now_ms()
}

// ---------------------------------------------------------------- conversations

/// chat_rich_bind 6.3 — turn cwd resolution: the session's bound work
/// directory (when available) wins; legacy/unbound sessions fall back to the
/// global current workspace. Snapshot semantics: resolved ONCE at turn
/// start (mid-turn directory changes are not chased — the same stability
/// rule CLI handles follow, design §2.1.3.6).
async fn session_cwd(state: &AppState, session_id: &str) -> std::path::PathBuf {
    let db_path = state.db_path.clone();
    let sid = session_id.to_string();
    let resolved = tokio::task::spawn_blocking(move || -> Option<std::path::PathBuf> {
        let db = Db::open(&db_path).ok()?;
        let binding = nuomi_core::store::repos::sessions::get_work_directory_binding(&db.0, &sid)
            .ok()
            .flatten();
        if let Some(binding) = binding {
            if binding.available {
                if let Some(dir) = binding.directory {
                    return Some(std::path::PathBuf::from(dir.abs_path));
                }
            }
        }
        // ADR-0050: fall back to the session's own registered workspace root
        // so a cross-workspace turn never runs in the focused workspace.
        session_workspace_root(&db.0, &sid)
    })
    .await
    .ok()
    .flatten();
    resolved.unwrap_or_else(|| state.current_workspace())
}

pub async fn impl_create_conversation(
    state: &AppState,
    input: ConversationInput,
) -> Result<ConversationDto, IpcError> {
    let kind = ConversationKind::parse(&input.kind).ok_or_else(|| {
        IpcError::new(
            "conversation.invalid_kind",
            format!("unknown kind: {}", input.kind),
        )
    })?;
    let agent = input
        .agent
        .as_ref()
        .and_then(|a| AgentRefKind::parse(&a.kind).map(|k| (k, a.id.clone())));
    let title = input.title.clone();
    let team_id = input.team_id.clone();
    let workspace_id = input.workspace_id.clone();
    let work_directory_id = input.work_directory_id.clone();
    let path = state.db_path.clone();
    let (session, workspace_id) =
        tokio::task::spawn_blocking(move || -> Result<(Session, String), IpcError> {
            let db = Db::open(&path)?;
            migrations::run(&db.0)?;
            // ADR 0013: agent 透传为 participants 写入 conversation_participants。
            let participants: Vec<(AgentRefKind, &str)> = agent
                .as_ref()
                .map(|(k, id)| vec![(*k, id.as_str())])
                .unwrap_or_default();
            let session = nuomi_core::services::create_conversation(
                &db.0,
                kind,
                title.as_deref().unwrap_or(""),
                &participants,
                team_id.as_deref(),
                None,
                &workspace_id,
                work_directory_id.as_deref(),
            )
            .map_err(|e| match e {
                nuomi_core::store::repos::sessions::BindingError::InvalidDirectory { .. } => {
                    IpcError::new("session.invalid_directory", e.to_string())
                }
                nuomi_core::store::repos::sessions::BindingError::Store(err) => IpcError::from(err),
            })?;
            let workspace_id = repos::sessions::workspace_id_of(&db.0, &session.id)?;
            Ok((session, workspace_id))
        })
        .await
        .map_err(join_err)??;
    Ok(ConversationDto::from(session).with_workspace(workspace_id))
}

pub async fn impl_list_conversations(
    state: &AppState,
    kind: Option<String>,
    workspace_id: Option<String>,
) -> Result<Vec<ConversationDto>, IpcError> {
    let path = state.db_path.clone();
    let filter = kind.clone();
    let rows = tokio::task::spawn_blocking(move || -> Result<Vec<ConversationDto>, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        let sessions = match &workspace_id {
            None => repos::sessions::list_all(&db.0, 200)?,
            Some(id) => repos::sessions::list_by_workspace(&db.0, id, 200)?,
        };
        let mut out = Vec::with_capacity(sessions.len());
        for session in &sessions {
            if filter
                .as_ref()
                .is_some_and(|k| session.kind.as_str() != k.as_str())
            {
                continue;
            }
            let workspace_id = repos::sessions::workspace_id_of(&db.0, &session.id)?;
            let mut dto = ConversationDto::from(session.clone()).with_workspace(workspace_id);
            // ADR 0013: 参与者从 conversation_participants 读取，填充真实 name。
            let participants = repos::sessions::list_participants(&db.0, &session.id)?;
            let mut agent_refs = Vec::with_capacity(participants.len());
            for (kind, id) in &participants {
                let name = nuomi_core::services::name_agent_ref(&db.0, Some(&(*kind, id.clone())))?
                    .map(|r| r.name)
                    .unwrap_or_default();
                agent_refs.push(AgentRefDto {
                    kind: kind.as_str().to_string(),
                    id: id.clone(),
                    name,
                });
            }
            dto.participant_agents = agent_refs;
            out.push(dto);
        }
        Ok(out)
    })
    .await
    .map_err(join_err)??;
    Ok(rows)
}

pub async fn impl_get_conversation(
    state: &AppState,
    session_id: String,
) -> Result<ConversationDto, IpcError> {
    let path = state.db_path.clone();
    let sid = session_id.clone();
    type ConvRow = (
        Session,
        Vec<AgentRefDto>,
        Vec<nuomi_core::domain::TodoItem>,
        Option<String>,
        String,
    );
    let (session, participant_agents, todos, work_directory_id, workspace_id) =
        tokio::task::spawn_blocking(move || -> Result<ConvRow, IpcError> {
            let db = Db::open(&path)?;
            migrations::run(&db.0)?;
            let session = repos::sessions::get(&db.0, &sid)?;
            let workspace_id = repos::sessions::workspace_id_of(&db.0, &sid)?;
            let participants = repos::sessions::list_participants(&db.0, &sid)?;
            // ADR 0013: 参与者填充真实 name（决策 10）。
            let agent_refs: Vec<AgentRefDto> = participants
                .into_iter()
                .map(|(k, id)| {
                    let name = nuomi_core::services::name_agent_ref(&db.0, Some(&(k, id.clone())))
                        .ok()
                        .flatten()
                        .map(|r| r.name)
                        .unwrap_or_default();
                    AgentRefDto {
                        kind: k.as_str().to_string(),
                        id,
                        name,
                    }
                })
                .collect();
            let todos = repos::sessions::list_todos(&db.0, &sid)?;
            // 会话绑定的工目录 id（spec 5.4/6.4）；未绑定或目录行已
            // 删除时 binding 为 None，前端回退到不显示。
            let work_directory_id = repos::sessions::get_work_directory_binding(&db.0, &sid)?
                .map(|b| b.work_directory_id);
            Ok((session, agent_refs, todos, work_directory_id, workspace_id))
        })
        .await
        .map_err(join_err)??;
    let mut dto = ConversationDto::from(session).with_workspace(workspace_id);
    dto.participant_agents = participant_agents;
    dto.work_directory_id = work_directory_id;
    dto.todo_list = todos
        .into_iter()
        .map(|t| TodoItemDto {
            id: t.id,
            description: t.description,
            completed: t.completed,
        })
        .collect();
    Ok(dto)
}

pub async fn impl_set_conversation_agent(
    state: &AppState,
    session_id: String,
    agent: Option<AgentRefInput>,
) -> Result<ConversationDto, IpcError> {
    let agent_owned = agent
        .as_ref()
        .and_then(|a| AgentRefKind::parse(&a.kind).map(|k| (k, a.id.clone())));
    let path = state.db_path.clone();
    let sid = session_id.clone();
    let (session, workspace_id) =
        tokio::task::spawn_blocking(move || -> Result<(Session, String), IpcError> {
            let db = Db::open(&path)?;
            migrations::run(&db.0)?;
            // ADR 0013: 整体替换参与者列表（单聊切 Role Agent = 替换为 1 人）。
            repos::sessions::clear_participants(&db.0, &sid)?;
            if let Some((kind, id)) = &agent_owned {
                repos::sessions::add_participant(
                    &db.0,
                    &sid,
                    *kind,
                    id,
                    nuomi_core::domain::now_ms(),
                )?;
            }
            let session = repos::sessions::get(&db.0, &sid)?;
            let workspace_id = repos::sessions::workspace_id_of(&db.0, &sid)?;
            Ok((session, workspace_id))
        })
        .await
        .map_err(join_err)??;
    Ok(ConversationDto::from(session).with_workspace(workspace_id))
}

// ----------------------------------------------- update_conversation

pub async fn impl_update_conversation(
    state: &AppState,
    session_id: String,
    input: ConversationUpdateInput,
) -> Result<ConversationDto, IpcError> {
    if let Some(ref title) = input.title {
        if title.chars().count() > 100 {
            return Err(IpcError::new(
                "validation",
                "title must be at most 100 characters",
            ));
        }
    }
    if let Some(ref goal) = input.goal {
        if goal.chars().count() > 500 {
            return Err(IpcError::new(
                "validation",
                "goal must be at most 500 characters",
            ));
        }
    }
    let path = state.db_path.clone();
    let sid = session_id.clone();
    tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        if let Some(ref title) = input.title {
            repos::sessions::update_title(&db.0, &sid, title)?;
        }
        if input.goal.is_some() {
            let session = repos::sessions::get(&db.0, &sid)?;
            repos::sessions::update_meta(
                &db.0,
                &sid,
                input.goal.as_deref(),
                session.main_agent_id.as_deref(),
                session.route_mode.as_deref(),
                session.whiteboard_route_mode.as_deref(),
            )?;
        }
        Ok(())
    })
    .await
    .map_err(join_err)??;
    impl_get_conversation(state, session_id).await
}

// ----------------------------------------------- add_conversation_agent

pub async fn impl_add_conversation_agent(
    state: &AppState,
    session_id: String,
    agent: AgentRefInput,
) -> Result<ConversationDto, IpcError> {
    let agent_kind = AgentRefKind::parse(&agent.kind).ok_or_else(|| {
        IpcError::new("validation", format!("unknown agent kind: {}", agent.kind))
    })?;
    let path = state.db_path.clone();
    let sid = session_id.clone();
    let agent_id = agent.id.clone();
    tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        let session = repos::sessions::get(&db.0, &sid)?;
        if repos::sessions::is_participant(&db.0, &sid, agent_kind, &agent_id)? {
            return Err(IpcError::new(
                "already_exists",
                "agent already in conversation",
            ));
        }
        let now = nuomi_core::domain::now_ms();
        repos::sessions::add_participant(&db.0, &sid, agent_kind, &agent_id, now)?;
        // Single chat → group chat upgrade.
        if session.kind == nuomi_core::domain::ConversationKind::Chat {
            repos::sessions::update_kind(&db.0, &sid, nuomi_core::domain::ConversationKind::Group)?;
        }
        Ok(())
    })
    .await
    .map_err(join_err)??;
    impl_get_conversation(state, session_id).await
}

/// ADR 0013: Removes a participant from a conversation. Group chat → single
/// chat downgrade when participants drop to 1. Single chat's only participant
/// cannot be removed.
pub async fn impl_remove_conversation_agent(
    state: &AppState,
    session_id: String,
    agent: AgentRefInput,
) -> Result<ConversationDto, IpcError> {
    let agent_kind = AgentRefKind::parse(&agent.kind).ok_or_else(|| {
        IpcError::new("validation", format!("unknown agent kind: {}", agent.kind))
    })?;
    let path = state.db_path.clone();
    let sid = session_id.clone();
    let agent_id = agent.id.clone();
    tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        let participants = repos::sessions::list_participants(&db.0, &sid)?;
        if participants.len() <= 1 {
            return Err(IpcError::new(
                "validation",
                "cannot remove the last participant",
            ));
        }
        repos::sessions::remove_participant(&db.0, &sid, agent_kind, &agent_id)?;
        // Group chat → single chat downgrade when only 1 participant remains.
        let remaining = repos::sessions::list_participants(&db.0, &sid)?;
        if remaining.len() == 1 {
            let session = repos::sessions::get(&db.0, &sid)?;
            if session.kind == nuomi_core::domain::ConversationKind::Group {
                repos::sessions::update_kind(
                    &db.0,
                    &sid,
                    nuomi_core::domain::ConversationKind::Chat,
                )?;
            }
        }
        Ok(())
    })
    .await
    .map_err(join_err)??;
    impl_get_conversation(state, session_id).await
}

pub async fn impl_delete_conversation(
    state: &AppState,
    session_id: String,
) -> Result<(), IpcError> {
    let path = state.db_path.clone();
    let sid = session_id.clone();
    tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        repos::sessions::delete(&db.0, &sid)?;
        // P1-2: cascade — clear any queued messages so the drainer does
        // not consume them for a now-deleted session.
        let _ = repos::message_queue::clear_queued(&db.0, &sid);
        Ok(())
    })
    .await
    .map_err(join_err)??;
    // chat_rich_bind 5.4.3-1: void every PENDING authorization of the
    // deleted session (event + state row first, then wake any waiting
    // loop) so the in-bubble requests never outlive their conversation.
    let db_path = state.db_path.to_string();
    let hub = nuomi_core::services::authorization::global_hub().clone();
    let void_sid = session_id.clone();
    let pending = tokio::task::spawn_blocking(move || -> Result<Vec<String>, IpcError> {
        let db = Db::open(db_path.as_str())?;
        let rows = nuomi_core::store::repos::file_authorizations::list_by_session(&db.0, &void_sid)
            .map_err(|e| IpcError::new("authorization.void_failed", e.to_string()))?;
        Ok(rows
            .into_iter()
            .filter(|r| {
                r.state
                    == nuomi_core::store::repos::file_authorizations::AuthorizationState::Pending
            })
            .map(|r| r.id)
            .collect())
    })
    .await
    .map_err(join_err)??;
    for authorization_id in pending {
        let _ = nuomi_core::services::authorization::void_authorization(
            state.db_path.as_ref(),
            &hub,
            &authorization_id,
            "session deleted",
        )
        .await;
    }
    // P1-2: cancel any in-flight turn for this session so a running
    // reply does not keep writing into a deleted conversation.
    state.session_cancels.cancel(&session_id);
    // Session-scoped grant/denial caches die with the session.
    hub.forget_session(&session_id);
    Ok(())
}

pub async fn impl_clear_conversations(
    state: &AppState,
    workspace_id: Option<String>,
) -> Result<usize, IpcError> {
    let path = state.db_path.clone();
    let sids = tokio::task::spawn_blocking(move || -> Result<(usize, Vec<String>), IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        let (count, to_delete) = match &workspace_id {
            None => {
                let ids: Vec<String> = repos::sessions::list_all(&db.0, 100_000)?
                    .into_iter()
                    .map(|s| s.id)
                    .collect();
                let n = repos::sessions::delete_all(&db.0)?;
                (n, ids)
            }
            Some(ws_id) => {
                let ws = if ws_id.is_empty() {
                    "__migrated__"
                } else {
                    ws_id.as_str()
                };
                let ids: Vec<String> = repos::sessions::list(&db.0, ws, 100_000)?
                    .into_iter()
                    .map(|s| s.id)
                    .collect();
                let n = repos::sessions::delete_all_for_workspace(&db.0, ws)?;
                (n, ids)
            }
        };
        for sid in &to_delete {
            let _ = repos::message_queue::clear_queued(&db.0, sid);
        }
        Ok((count, to_delete))
    })
    .await
    .map_err(join_err)??;
    for sid in &sids.1 {
        state.session_cancels.cancel(sid);
    }
    Ok(sids.0)
}

/// Result of restoring an archived conversation (migration 0047).
#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct RestoreArchivedResult {
    pub session_id: String,
    pub workspace_id: String,
    pub work_directory_id: Option<String>,
}

/// Lists archived conversations (migration 0047) — sessions whose workspace was
/// deleted. Most recently archived first. Excludes soft-deleted and steward
/// sessions. Returned DTOs carry `archivedAt`/`archivedWorkspacePath`/
/// `archivedDirectoryPath` snapshots for the restore-by-path-matching UI.
pub async fn impl_list_archived_conversations(
    state: &AppState,
) -> Result<Vec<ConversationDto>, IpcError> {
    let path = state.db_path.clone();
    let rows = tokio::task::spawn_blocking(move || -> Result<Vec<ConversationDto>, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        let sessions = repos::sessions::list_archived(&db.0, 200)?;
        let mut out = Vec::with_capacity(sessions.len());
        for session in &sessions {
            let workspace_id = repos::sessions::workspace_id_of(&db.0, &session.id)?;
            let mut dto = ConversationDto::from(session.clone()).with_workspace(workspace_id);
            let participants = repos::sessions::list_participants(&db.0, &session.id)?;
            let mut agent_refs = Vec::with_capacity(participants.len());
            for (kind, id) in &participants {
                let name = nuomi_core::services::name_agent_ref(&db.0, Some(&(*kind, id.clone())))?
                    .map(|r| r.name)
                    .unwrap_or_default();
                agent_refs.push(AgentRefDto {
                    kind: kind.as_str().to_string(),
                    id: id.clone(),
                    name,
                });
            }
            dto.participant_agents = agent_refs;
            out.push(dto);
        }
        Ok(out)
    })
    .await
    .map_err(join_err)??;
    Ok(rows)
}

/// Restores an archived conversation by path-matching its snapshot to a current
/// workspace (and optionally a mounted work directory). The workspace must
/// exist with the same `root_path` as the snapshot; the directory is restored
/// only if a mounted directory with the same `abs_path` exists in that workspace
/// — otherwise the session is rebound to the workspace with no directory.
pub async fn impl_restore_archived_conversation(
    state: &AppState,
    session_id: String,
) -> Result<RestoreArchivedResult, IpcError> {
    let path = state.db_path.clone();
    let sid = session_id.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<RestoreArchivedResult, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        let conn = &db.0;
        let session = repos::sessions::get(conn, &sid)?;
        if session.archived_at.is_none() {
            return Err(StoreError::Conflict {
                entity: "session",
                id: sid.clone(),
                expected: "archived session".to_string(),
            }
            .into());
        }
        let Some(ws_path) = session.archived_workspace_path.as_deref() else {
            return Err(StoreError::Conflict {
                entity: "session",
                id: sid.clone(),
                expected: "archived workspace path snapshot".to_string(),
            }
            .into());
        };
        let ws = repos::workspaces::list(conn)?
            .into_iter()
            .find(|w| w.root_path == ws_path)
            .ok_or_else(|| StoreError::Conflict {
                entity: "workspace",
                id: ws_path.to_string(),
                expected: "current workspace with matching root_path".to_string(),
            })?;
        let new_dir_id = if let Some(dir_path) = session.archived_directory_path.as_deref() {
            repos::work_directories::find_by_path(conn, dir_path)?
                .filter(|d| d.workspace_id == ws.id && d.mounted)
                .map(|d| d.id)
        } else {
            None
        };
        repos::sessions::restore_from_archive(conn, &sid, &ws.id, new_dir_id.as_deref())?;
        Ok(RestoreArchivedResult {
            session_id: sid,
            workspace_id: ws.id,
            work_directory_id: new_dir_id,
        })
    })
    .await
    .map_err(join_err)??;
    Ok(result)
}

/// Permanently removes an archived conversation from the archive view (soft-
/// deletes via `deleted_at`; the events append-only invariant is preserved).
/// Cancels any in-flight turn and clears queued messages.
pub async fn impl_delete_archived_conversation(
    state: &AppState,
    session_id: String,
) -> Result<(), IpcError> {
    let path = state.db_path.clone();
    let sid = session_id.clone();
    tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        repos::sessions::delete(&db.0, &sid)?;
        let _ = repos::message_queue::clear_queued(&db.0, &sid);
        Ok(())
    })
    .await
    .map_err(join_err)??;
    state.session_cancels.cancel(&session_id);
    Ok(())
}

// ----------------------------------------------- get_agent_detail

/// 从 Role.params JSON 中读取 `agent_profile_id`（CLI Agent 绑定）。
fn read_role_agent_profile_id(params: &serde_json::Value) -> Option<String> {
    params
        .get("agent_profile_id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

/// CliFlavor → snake_case 字符串，供 DTO 的 String 字段使用。
fn flavor_to_string(f: CliFlavor) -> String {
    match f {
        CliFlavor::ClaudeCode => "claude_code".to_string(),
        CliFlavor::Codex => "codex".to_string(),
        CliFlavor::Plain => "plain".to_string(),
    }
}

/// Truncates a string to at most `limit` Unicode characters (not bytes),
/// avoiding panics on multi-byte UTF-8 boundaries.
fn truncate_chars(s: &str, limit: usize) -> String {
    if s.chars().count() > limit {
        s.chars().take(limit).collect()
    } else {
        s.to_string()
    }
}

pub async fn impl_get_agent_detail(
    state: &AppState,
    agent_kind: String,
    agent_id: String,
) -> Result<AgentDetailDto, IpcError> {
    let path = state.db_path.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<AgentDetailDto, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        match agent_kind.as_str() {
            "cli" => {
                let p = repos::agent_profiles::get(&db.0, &agent_id)?;
                Ok(AgentDetailDto {
                    kind: "cli".to_string(),
                    id: p.id.clone(),
                    name: p.name.clone(),
                    avatar_url: None,
                    role: Some(p.adapter.clone()),
                    responsibility: None,
                    bound_model: p.model_id.clone(),
                    provider: None,
                    binding_kind: Some("cli".to_string()),
                    cli_agent_name: Some(p.name.clone()),
                    cli_agent_flavor: Some(flavor_to_string(p.flavor)),
                    cli_agent_model: p.model_id.clone(),
                    enabled: p.enabled,
                })
            }
            "role" => {
                let r = repos::roles::get(&db.0, &agent_id)?;
                let agent_profile_id = read_role_agent_profile_id(&r.params);

                // Resolve the bound CLI agent profile. If it has been
                // deleted (NotFound) or any store error occurs, fall back
                // to the provider-binding branch so the detail page still
                // opens with the Role's basic info.
                let cli_profile = agent_profile_id
                    .as_deref()
                    .and_then(|pid| repos::agent_profiles::get(&db.0, pid).ok());

                let responsibility = r
                    .system_prompt_override
                    .as_deref()
                    .map(|s| truncate_chars(s, 200));

                if let Some(p) = cli_profile {
                    Ok(AgentDetailDto {
                        kind: "role".to_string(),
                        id: r.id.clone(),
                        name: r.name.clone(),
                        avatar_url: None,
                        role: Some("role".to_string()),
                        responsibility,
                        bound_model: p.model_id.clone(),
                        provider: None,
                        binding_kind: Some("cli".to_string()),
                        cli_agent_name: Some(p.name.clone()),
                        cli_agent_flavor: Some(flavor_to_string(p.flavor)),
                        cli_agent_model: p.model_id.clone(),
                        enabled: true,
                    })
                } else {
                    Ok(AgentDetailDto {
                        kind: "role".to_string(),
                        id: r.id.clone(),
                        name: r.name.clone(),
                        avatar_url: None,
                        role: Some("role".to_string()),
                        responsibility,
                        // Role 未指定具体 model；model 由 Provider 配置决定。
                        bound_model: None,
                        provider: r.provider_ids.first().cloned(),
                        binding_kind: r.provider_ids.first().map(|_| "provider".to_string()),
                        cli_agent_name: None,
                        cli_agent_flavor: None,
                        cli_agent_model: None,
                        enabled: true,
                    })
                }
            }
            _ => Err(IpcError::new(
                "validation",
                format!("unknown agent kind: {agent_kind}"),
            )),
        }
    })
    .await
    .map_err(join_err)??;
    Ok(result)
}

pub async fn impl_list_agent_options(state: &AppState) -> Result<Vec<AgentOptionDto>, IpcError> {
    let path = state.db_path.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Vec<AgentOptionDto>, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        let mut options = Vec::new();
        for p in repos::agent_profiles::list(&db.0)? {
            options.push(AgentOptionDto {
                kind: "cli".to_string(),
                id: p.id.clone(),
                name: p.name.clone(),
                enabled: p.enabled,
                builtin: false,
                role: Some(p.adapter.clone()),
                responsibility: None,
                bound_model: None,
                provider: None,
            });
        }
        for r in repos::roles::list(&db.0)? {
            if nuomi_core::services::is_hidden_infrastructure_role(&r.id) {
                continue;
            }
            options.push(AgentOptionDto {
                kind: "role".to_string(),
                id: r.id.clone(),
                name: r.name.clone(),
                enabled: true,
                builtin: r.builtin,
                role: Some("role".to_string()),
                responsibility: r.system_prompt_override.as_deref().map(|s| {
                    if s.len() > 200 {
                        s[..200].to_string()
                    } else {
                        s.to_string()
                    }
                }),
                bound_model: r.provider_id.clone(),
                provider: r.provider_ids.first().cloned(),
            });
        }
        Ok(options)
    })
    .await
    .map_err(join_err)??;
    Ok(result)
}

// ---------------------------------------------------------------- attachments

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentDto {
    pub id: String,
    pub session_id: String,
    pub seq: Option<i64>,
    pub kind: String,
    pub name: String,
    pub mime: String,
    pub rel_path: String,
    pub size_bytes: i64,
    pub sha256: String,
    pub created_at: i64,
}

impl From<nuomi_core::domain::Attachment> for AttachmentDto {
    fn from(a: nuomi_core::domain::Attachment) -> Self {
        Self {
            id: a.id,
            session_id: a.session_id,
            seq: a.seq,
            kind: a.kind.as_str().to_string(),
            name: a.name,
            mime: a.mime,
            rel_path: a.rel_path,
            size_bytes: a.size_bytes,
            sha256: a.sha256,
            created_at: a.created_at,
        }
    }
}

// ---------------------------------------------------------------- schedule input

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleInput {
    pub name: String,
    pub cron_expr: String,
    pub target_kind: String,
    pub agent: Option<AgentRefInput>,
    pub team_id: Option<String>,
    pub session_mode: String,
    pub session_id: Option<String>,
    pub auto_dispatch: bool,
    pub task_title: String,
    pub task_description: String,
}

fn parse_schedule_input(input: ScheduleInput) -> Result<Schedule, IpcError> {
    parse_schedule(&input.cron_expr)
        .map_err(|e| IpcError::new("scheduler.bad_expression", e.to_string()))?;
    let target_kind = ScheduleTargetKind::parse(&input.target_kind).ok_or_else(|| {
        IpcError::new(
            "schedule.invalid_target_kind",
            format!("unknown target_kind: {}", input.target_kind),
        )
    })?;
    let session_mode = ScheduleSessionMode::parse(&input.session_mode).ok_or_else(|| {
        IpcError::new(
            "schedule.invalid_session_mode",
            format!("unknown session_mode: {}", input.session_mode),
        )
    })?;
    let agent = input
        .agent
        .as_ref()
        .and_then(|a| AgentRefKind::parse(&a.kind).map(|k| (k, a.id.clone())));
    let now = now_ms();
    Ok(Schedule {
        id: nuomi_core::domain::new_id(),
        name: input.name,
        cron_expr: input.cron_expr,
        task_title: input.task_title,
        task_description: input.task_description,
        enabled: true,
        last_triggered_at: None,
        next_trigger_at: None,
        created_at: now,
        updated_at: now,
        target_kind,
        agent,
        team_id: input.team_id,
        session_mode,
        session_id: input.session_id,
        auto_dispatch: input.auto_dispatch,
        workspace_id: "__migrated__".to_string(),
    })
}

// ---------------------------------------------------------------- submit_message

pub async fn impl_submit_message(
    state: &AppState,
    session_id: String,
    text: String,
    attachment_ids: Vec<String>,
    route_target_agent_ids: Option<Vec<String>>,
    _context_injection_ids: Option<Vec<String>>,
    quoted_event_seq: Option<i64>,
) -> Result<RunResultDto, IpcError> {
    // Validate @route targets: all must be participants in the current conversation.
    if let Some(ref targets) = route_target_agent_ids {
        if !targets.is_empty() {
            let path = state.db_path.clone();
            let sid = session_id.clone();
            let targets_clone = targets.clone();
            tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
                let db = Db::open(&path)?;
                migrations::run(&db.0)?;
                let participants = repos::sessions::list_participants(&db.0, &sid)?;
                let participant_ids: std::collections::HashSet<&str> =
                    participants.iter().map(|(_, id)| id.as_str()).collect();
                for target in &targets_clone {
                    if !participant_ids.contains(target.as_str()) {
                        return Err(IpcError::new(
                            "invalid_route_target",
                            format!("agent '{target}' is not a participant in this conversation"),
                        ));
                    }
                }
                Ok(())
            })
            .await
            .map_err(join_err)??;
        }
    }
    // Attachments ride along as inline references; the model sees the path
    // inside the workspace and reads it with the normal file tools.
    let composed = compose_with_attachments(state, &session_id, &text, &attachment_ids).await?;
    let result = run_conversation_turn(state, &session_id, &composed, quoted_event_seq).await?;
    bind_attachments_to_user_message(state, &session_id, &attachment_ids).await?;
    Ok(result)
}

/// Loads the referenced attachments and appends `[name](rel_path)` refs to
/// the outgoing message. Unknown ids are ignored (the message still sends).
async fn compose_with_attachments(
    state: &AppState,
    session_id: &str,
    text: &str,
    attachment_ids: &[String],
) -> Result<String, IpcError> {
    if attachment_ids.is_empty() {
        return Ok(text.to_string());
    }
    let path = state.db_path.clone();
    let ids = attachment_ids.to_vec();
    let sid = session_id.to_string();
    let refs = tokio::task::spawn_blocking(move || -> Result<Vec<(String, String)>, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        let own = repos::attachments::list_by_session(&db.0, &sid)?;
        Ok(own
            .into_iter()
            .filter(|a| ids.contains(&a.id))
            .map(|a| (a.name, a.rel_path))
            .collect())
    })
    .await
    .map_err(join_err)??;

    let borrowed: Vec<(&str, &str)> = refs
        .iter()
        .map(|(name, rel)| (name.as_str(), rel.as_str()))
        .collect();
    Ok(nuomi_core::services::compose_user_message(text, &borrowed))
}

/// Stamps `attachments.seq` with the `events.seq` of the user message this
/// turn just persisted, so an attachment can be traced back to its message.
async fn bind_attachments_to_user_message(
    state: &AppState,
    session_id: &str,
    attachment_ids: &[String],
) -> Result<(), IpcError> {
    if attachment_ids.is_empty() {
        return Ok(());
    }
    let path = state.db_path.clone();
    let ids = attachment_ids.to_vec();
    let sid = session_id.to_string();
    tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        let events = repos::events::list_by_aggregate(&db.0, "session", &sid, None)?;
        let user_seq = events.iter().rev().find_map(|e| {
            (e.kind == "message"
                && e.payload
                    .get("role")
                    .and_then(|r| r.as_str())
                    .map(|r| r == "user")
                    .unwrap_or(false))
            .then_some(e.seq)
        });
        match user_seq {
            Some(seq) => {
                for id in &ids {
                    // A stale id is not an error: the message is already sent.
                    let _ = repos::attachments::update_seq(&db.0, id, seq);
                }
                Ok(())
            }
            None => Ok(()),
        }
    })
    .await
    .map_err(join_err)?
}

// ----------------------------------------------- context injection

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ContextInjectionDto {
    pub id: String,
    pub session_id: String,
    pub r#type: String,
    pub ref_id: Option<String>,
    pub text: Option<String>,
    pub status: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ContextInjectionInput {
    pub r#type: String,
    pub ref_id: Option<String>,
    pub text: Option<String>,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct InjectableSessionDto {
    pub id: String,
    pub title: String,
    pub kind: String,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct InjectableRuleDto {
    pub id: String,
    pub name: String,
    pub system_prompt: Option<String>,
}

pub async fn impl_inject_context(
    state: &AppState,
    session_id: String,
    input: ContextInjectionInput,
) -> Result<ContextInjectionDto, IpcError> {
    let path = state.db_path.clone();
    let sid = session_id.clone();
    tokio::task::spawn_blocking(move || -> Result<ContextInjectionDto, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        let now = now_ms();
        let id = nuomi_core::domain::new_id();
        db.0.execute(
            "INSERT INTO context_injections (id, session_id, type, ref_id, text, status, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 'active', ?6)",
            rusqlite::params![id, sid, input.r#type, input.ref_id, input.text, now],
        ).map_err(nuomi_core::store::StoreError::from)?;
        Ok(ContextInjectionDto {
            id,
            session_id: sid,
            r#type: input.r#type,
            ref_id: input.ref_id,
            text: input.text,
            status: "active".to_string(),
            created_at: now,
        })
    })
    .await
    .map_err(join_err)?
}

pub async fn impl_list_injectable_sessions(
    state: &AppState,
) -> Result<Vec<InjectableSessionDto>, IpcError> {
    let path = state.db_path.clone();
    tokio::task::spawn_blocking(move || -> Result<Vec<InjectableSessionDto>, IpcError> {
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
        let sessions = repos::sessions::list(&db.0, filter_ws, 50)?;
        Ok(sessions
            .into_iter()
            .map(|s| InjectableSessionDto {
                id: s.id,
                title: s.title,
                kind: s.kind.as_str().to_string(),
                updated_at: s.updated_at,
            })
            .collect())
    })
    .await
    .map_err(join_err)?
}

pub async fn impl_list_injectable_rules(
    state: &AppState,
) -> Result<Vec<InjectableRuleDto>, IpcError> {
    let path = state.db_path.clone();
    tokio::task::spawn_blocking(move || -> Result<Vec<InjectableRuleDto>, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        let roles = repos::roles::list(&db.0)?;
        Ok(roles
            .into_iter()
            .filter(|r| !nuomi_core::services::is_hidden_infrastructure_role(&r.id))
            .map(|r| InjectableRuleDto {
                id: r.id,
                name: r.name,
                system_prompt: r.system_prompt_override,
            })
            .collect())
    })
    .await
    .map_err(join_err)?
}

// ----------------------------------------------- voice recognition

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct VoiceAsrConfigDto {
    pub model_source: String, // "builtin" | "custom"
    pub custom_model_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct AsrModelDto {
    pub id: String,
    pub name: String,
    pub provider: String,
    pub builtin: bool,
}

pub async fn impl_transcribe_audio(
    _state: &AppState,
    _audio_base64: String,
    _model_source: Option<String>,
) -> Result<String, IpcError> {
    // Stub: actual ASR engine integration is deferred to the voice input
    // frontend module. Returns an error so the frontend can show a message.
    Err(IpcError::new(
        "asr_not_available",
        "voice recognition is not yet configured; please set up a model in settings",
    ))
}

pub async fn impl_list_asr_models(_state: &AppState) -> Result<Vec<AsrModelDto>, IpcError> {
    // Return the builtin model plus any provider models that support audio.
    Ok(vec![AsrModelDto {
        id: "builtin".to_string(),
        name: "Built-in ASR".to_string(),
        provider: "builtin".to_string(),
        builtin: true,
    }])
}

// ---------------------------------------------------------------- stop / cancel

pub async fn impl_stop_conversation(state: &AppState, session_id: String) -> Result<(), IpcError> {
    // Chat runs have no `runs` row — they are supervised under the session
    // id, so this is the only handle that can actually stop the loop.
    state.session_cancels.cancel(&session_id);
    let path = state.db_path.clone();
    let sid = session_id.clone();
    let run_cancels = state.run_cancels.clone();
    let bus = state.kernel.context().bus();
    tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        let runs = repos::tasks_runs::list_active_runs_by_session(&db.0, &sid)?;
        for run in runs {
            // Team/background runs of this session are supervised by run id.
            run_cancels.cancel_by_run(&run.id);
            let current = run.status;
            if transition_run_and_notify(
                &db.0,
                Some(&bus),
                &run.id,
                current,
                RunEvent::Cancel,
                None,
            )
            .is_ok()
            {
                let _ = append_domain_event(
                    &db.0,
                    "run.cancelled",
                    serde_json::json!({ "runId": run.id, "sessionId": sid }),
                    now_ms(),
                );
            }
        }
        Ok(())
    })
    .await
    .map_err(join_err)??;
    Ok(())
}

pub async fn impl_list_active_runs(state: &AppState) -> Result<Vec<RunDto>, IpcError> {
    let path = state.db_path.clone();
    let runs = tokio::task::spawn_blocking(move || -> Result<Vec<RunDto>, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        let mut all = Vec::new();
        for s in [
            RunState::Running,
            RunState::Queued,
            RunState::AwaitingApproval,
        ] {
            for r in repos::tasks_runs::list_runs_by_status(&db.0, s)? {
                all.push(RunDto::from(r));
            }
        }
        Ok(all)
    })
    .await
    .map_err(join_err)??;
    Ok(runs)
}

pub async fn impl_cancel_run(state: &AppState, run_id: String) -> Result<(), IpcError> {
    // Signal the supervised executor first: without this the DB row flips to
    // `cancelled` while the loop keeps streaming and later overwrites the
    // terminal state with `succeeded`.
    state.run_cancels.cancel_by_run(&run_id);
    let path = state.db_path.clone();
    let rid = run_id.clone();
    let bus = state.kernel.context().bus();
    tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        let run = repos::tasks_runs::get_run(&db.0, &rid)?;
        transition_run_and_notify(&db.0, Some(&bus), &rid, run.status, RunEvent::Cancel, None)?;
        let _ = append_domain_event(
            &db.0,
            "run.cancelled",
            serde_json::json!({ "runId": rid }),
            now_ms(),
        );
        Ok(())
    })
    .await
    .map_err(join_err)??;
    Ok(())
}

// ---------------------------------------------------------------- attachments CRUD

/// Max accepted attachment size (25 MB), mirrored by the frontend
/// (`lib/conversation/attachmentModel.ts`).
const MAX_ATTACHMENT_BYTES: usize = 25 * 1024 * 1024;
/// Same budget expressed in base64 characters (4/3 of the byte size).
const MAX_ATTACHMENT_BASE64_LEN: usize = MAX_ATTACHMENT_BYTES / 3 * 4;

/// True for a single path segment safe to embed in a filesystem path:
/// alphanumeric plus `-`/`_`, no separators and no `.` (blocks `..`).
fn is_safe_path_segment(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// MIME allowlist (mirror of the frontend whitelist): the value is used to
/// derive a file extension, so it must not carry arbitrary characters.
fn is_allowed_mime(mime: &str) -> bool {
    const EXACT: &[&str] = &[
        "application/pdf",
        "application/json",
        "application/x-yaml",
        "application/yaml",
        "application/javascript",
        "application/typescript",
        "application/x-sh",
        "application/x-python",
        "application/x-rust",
        "application/x-go",
        "application/x-toml",
        "application/xml",
        "application/csv",
    ];
    if EXACT.contains(&mime) {
        return true;
    }
    mime.starts_with("image/") || mime.starts_with("text/")
}

/// File extension for a whitelisted MIME type. Anything unrecognised falls
/// back to `bin` — never the raw MIME substring.
fn file_ext_for_mime(mime: &str) -> &'static str {
    match mime.rsplit('/').next().unwrap_or("") {
        "png" => "png",
        "jpeg" | "jpg" => "jpg",
        "gif" => "gif",
        "webp" => "webp",
        "svg+xml" => "svg",
        "plain" => "txt",
        "markdown" => "md",
        "json" => "json",
        "pdf" => "pdf",
        "csv" => "csv",
        "xml" => "xml",
        "yaml" | "x-yaml" => "yaml",
        "javascript" | "typescript" | "x-python" | "x-rust" | "x-go" | "x-sh" | "x-toml" => "txt",
        _ => "bin",
    }
}

pub async fn impl_save_attachment(
    state: &AppState,
    session_id: String,
    name: String,
    mime: String,
    data_base64: String,
) -> Result<AttachmentDto, IpcError> {
    use base64::Engine;
    // Session ids are generated by `domain::new_id` — anything else is a
    // forged id, and it lands in a filesystem path below.
    if !is_safe_path_segment(&session_id) {
        return Err(IpcError::new(
            "attachment.invalid_session",
            "session id must be a plain id",
        ));
    }
    if !is_allowed_mime(&mime) {
        return Err(IpcError::new(
            "attachment.invalid_mime",
            format!("mime not allowed: {mime}"),
        ));
    }
    // 4/3 of the base64 length is the decoded size — check before decoding
    // so a huge payload never lands in memory.
    if data_base64.len() > MAX_ATTACHMENT_BASE64_LEN {
        return Err(IpcError::new(
            "attachment.too_large",
            format!("attachment exceeds {} bytes", MAX_ATTACHMENT_BYTES),
        ));
    }
    let data = base64::engine::general_purpose::STANDARD
        .decode(&data_base64)
        .map_err(|e| IpcError::new("attachment.invalid_base64", e.to_string()))?;
    if data.is_empty() {
        return Err(IpcError::new("attachment.empty", "decoded data is empty"));
    }
    if data.len() > MAX_ATTACHMENT_BYTES {
        return Err(IpcError::new(
            "attachment.too_large",
            format!("attachment exceeds {} bytes", MAX_ATTACHMENT_BYTES),
        ));
    }
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(&data);
    let hash = hasher.finalize();
    let sha256 = format!("{:x}", hash);

    let kind = if mime.starts_with("image/") {
        nuomi_core::domain::AttachmentKind::Image
    } else {
        nuomi_core::domain::AttachmentKind::File
    };
    let ext = file_ext_for_mime(&mime);
    let rel_path = format!(".nuomi/attachments/{}/{}.{}", session_id, sha256, ext);
    let size_bytes = data.len() as i64;
    let now = now_ms();
    let id = nuomi_core::domain::new_id();
    let ws = state.current_workspace().to_path_buf();
    let attachment = nuomi_core::domain::Attachment {
        id: id.clone(),
        session_id: session_id.clone(),
        seq: None,
        kind,
        name: name.clone(),
        mime: mime.clone(),
        rel_path: rel_path.clone(),
        size_bytes,
        sha256: sha256.clone(),
        created_at: now,
    };
    let path = state.db_path.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<AttachmentDto, IpcError> {
        let disk_dir = ws.join(format!(".nuomi/attachments/{}", session_id));
        std::fs::create_dir_all(&disk_dir)
            .map_err(|e| IpcError::new("attachment.io_error", e.to_string()))?;
        let disk_path = ws.join(&rel_path);
        // Defence in depth: the write must stay inside the session dir even
        // if a future refactor lets an unsanitised segment through.
        if !disk_path.starts_with(&disk_dir) {
            return Err(IpcError::new(
                "attachment.invalid_path",
                "attachment path escapes the session directory",
            ));
        }
        std::fs::write(&disk_path, &data)
            .map_err(|e| IpcError::new("attachment.io_error", e.to_string()))?;
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        repos::attachments::insert(&db.0, &attachment)?;
        Ok(AttachmentDto::from(attachment))
    })
    .await
    .map_err(join_err)??;
    Ok(result)
}

pub async fn impl_list_attachments(
    state: &AppState,
    session_id: String,
) -> Result<Vec<AttachmentDto>, IpcError> {
    let path = state.db_path.clone();
    let rows = tokio::task::spawn_blocking(move || -> Result<Vec<AttachmentDto>, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        Ok(repos::attachments::list_by_session(&db.0, &session_id)?
            .into_iter()
            .map(AttachmentDto::from)
            .collect())
    })
    .await
    .map_err(join_err)??;
    Ok(rows)
}

pub async fn impl_delete_attachment(
    state: &AppState,
    attachment_id: String,
) -> Result<(), IpcError> {
    let path = state.db_path.clone();
    let ws = state.current_workspace().to_path_buf();
    let aid = attachment_id.clone();
    tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        let att = repos::attachments::get(&db.0, &aid)?;
        repos::attachments::delete(&db.0, &aid)?;
        let disk_path = ws.join(&att.rel_path);
        let _ = std::fs::remove_file(&disk_path);
        Ok(())
    })
    .await
    .map_err(join_err)??;
    Ok(())
}

// ---------------------------------------------------------------- schedule upsert/update

pub async fn impl_upsert_schedule(
    state: &AppState,
    input: ScheduleInput,
) -> Result<ScheduleDto, IpcError> {
    let mut schedule = parse_schedule_input(input)?;
    let path = state.db_path.clone();
    let created = tokio::task::spawn_blocking(move || -> Result<Schedule, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        let ws = repos::workspace_open_state::find_focused(&db.0)?.ok_or_else(|| {
            IpcError::new(
                "scheduler.no_focused_workspace",
                "请先开启工作区后再创建定时任务",
            )
        })?;
        schedule.workspace_id = ws.workspace_id;
        repos::tasks_runs::insert_schedule(&db.0, &schedule)?;
        append_domain_event(
            &db.0,
            "schedule.created",
            serde_json::json!({ "scheduleId": schedule.id }),
            schedule.created_at,
        )?;
        Ok(schedule)
    })
    .await
    .map_err(join_err)??;
    Ok(ScheduleDto::from(created))
}

pub async fn impl_update_schedule(
    state: &AppState,
    schedule_id: String,
    input: ScheduleInput,
) -> Result<ScheduleDto, IpcError> {
    let mut schedule = parse_schedule_input(input)?;
    schedule.id = schedule_id.clone();
    schedule.updated_at = now_ms();
    let clone = schedule.clone();
    let path = state.db_path.clone();
    let updated = tokio::task::spawn_blocking(move || -> Result<Schedule, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        repos::tasks_runs::update_schedule(&db.0, &schedule)?;
        append_domain_event(
            &db.0,
            "schedule.updated",
            serde_json::json!({ "scheduleId": clone.id }),
            clone.updated_at,
        )?;
        Ok(clone)
    })
    .await
    .map_err(join_err)??;
    Ok(ScheduleDto::from(updated))
}

/// Revoke a confirmed user preference (ADR-0025 §2.3 Slice 3 soft-undo).
///
/// Marks the `user_preference_profiles` row as `revoked` (logical delete,
/// append-only preserved) and appends an `evolution.asset_revoked` domain
/// event for audit. The Toast UI calls this when the user clicks "撤回"
/// within the 30-second soft-undo window.
pub async fn impl_revoke_preference(
    state: &AppState,
    preference_id: String,
) -> Result<(), IpcError> {
    let path = state.db_path.clone();
    let pid = preference_id.clone();
    tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        let now = now_ms();
        repos::user_preference_profiles::revoke(&db.0, &pid, now)?;
        append_domain_event(
            &db.0,
            "evolution.asset_revoked",
            serde_json::json!({
                "artifactType": "preference",
                "preferenceId": pid,
                "revokedAt": now
            }),
            now,
        )?;
        Ok(())
    })
    .await?
}

/// Reload the frontend from a new build artifact directory (ADR-0025 §3 L2 Slice 4).
///
/// Called after the evolution engine builds a new frontend bundle in the
/// sandbox. Emits a `evolution://reload_frontend` event to the WebView,
/// which the frontend listens for and calls `window.location.reload()`.
/// Also appends a domain event for audit.
pub async fn impl_evolution_reload_frontend(
    app_handle: tauri::AppHandle,
    state: &AppState,
    artifact_dir: String,
) -> Result<(), IpcError> {
    let path = state.db_path.clone();
    let dir = artifact_dir.clone();
    tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        let now = now_ms();
        append_domain_event(
            &db.0,
            "evolution.frontend_reloaded",
            serde_json::json!({ "artifactDir": dir, "reloadedAt": now }),
            now,
        )?;
        Ok(())
    })
    .await??;
    app_handle
        .emit("evolution://reload_frontend", &artifact_dir)
        .map_err(|e| IpcError::new("evolution.emit_failed", format!("emit failed: {e}")))?;
    Ok(())
}

fn append_domain_event(
    conn: &rusqlite::Connection,
    topic: &str,
    payload: serde_json::Value,
    at: i64,
) -> Result<(), IpcError> {
    repos::events::append(conn, "domain", "global", topic, &payload, at)?;
    Ok(())
}

fn task_id_payload(id: &str) -> serde_json::Value {
    serde_json::json!({ "taskId": id })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "snake_case")]
pub enum ProviderProtocolDto {
    OpenAiCompatible,
    AnthropicCompatible,
    SenseNova,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ProviderDto {
    pub id: String,
    pub name: String,
    pub protocol: ProviderProtocolDto,
    pub base_url: String,
    pub has_key: bool,
    pub capabilities: Vec<String>,
    pub is_master: bool,
    pub settings: ProviderSettingsDto,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct RunDto {
    pub id: String,
    pub task_id: String,
    pub session_id: String,
    pub status: String,
    pub heartbeat_at: i64,
    pub kind: String,
    pub cancelable: bool,
}

impl From<nuomi_core::domain::Run> for RunDto {
    fn from(r: nuomi_core::domain::Run) -> Self {
        let cancelable = matches!(
            r.status,
            nuomi_core::domain::RunState::Running
                | nuomi_core::domain::RunState::Queued
                | nuomi_core::domain::RunState::AwaitingApproval
        );
        Self {
            id: r.id,
            task_id: r.task_id,
            session_id: r.session_id,
            status: r.status.as_str().to_string(),
            heartbeat_at: r.heartbeat_at,
            // Default is a single-agent run; team runs override it (see
            // `impl_run_team_on_task`) — the domain `Run` carries no kind.
            kind: "single".to_string(),
            cancelable,
        }
    }
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalDto {
    pub id: String,
    pub run_id: String,
    pub tool_name: String,
    pub arguments_json: String,
    pub workspace_id: String,
    pub workspace_label: Option<String>,
}

impl From<nuomi_core::domain::Approval> for ApprovalDto {
    fn from(a: nuomi_core::domain::Approval) -> Self {
        Self {
            id: a.id,
            run_id: a.run_id,
            tool_name: a.tool_name,
            arguments_json: a.arguments_json,
            workspace_id: String::new(),
            workspace_label: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct FileEntryDto {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct GitStatusDto {
    pub index_status: String,
    pub worktree_status: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct GitCommitDto {
    pub hash: String,
    pub subject: String,
    pub author: String,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct GitWorktreeDto {
    pub path: String,
    pub head: Option<String>,
    pub branch: Option<String>,
    pub is_current: bool,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleDto {
    pub id: String,
    pub name: String,
    pub cron_expr: String,
    pub task_title: String,
    pub task_description: String,
    pub enabled: bool,
    pub target_kind: String,
    pub agent: Option<AgentRefDto>,
    pub team_id: Option<String>,
    pub session_mode: String,
    pub session_id: Option<String>,
    pub auto_dispatch: bool,
    pub last_triggered_at: Option<i64>,
    pub next_trigger_at: Option<i64>,
    pub workspace_id: String,
    pub workspace_label: Option<String>,
}

impl From<Schedule> for ScheduleDto {
    fn from(s: Schedule) -> Self {
        Self {
            id: s.id,
            name: s.name,
            cron_expr: s.cron_expr,
            task_title: s.task_title,
            task_description: s.task_description,
            enabled: s.enabled,
            target_kind: s.target_kind.as_str().to_string(),
            agent: s.agent.map(|(k, id)| AgentRefDto {
                kind: k.as_str().to_string(),
                id,
                name: String::new(),
            }),
            team_id: s.team_id,
            session_mode: s.session_mode.as_str().to_string(),
            session_id: s.session_id,
            auto_dispatch: s.auto_dispatch,
            last_triggered_at: s.last_triggered_at,
            next_trigger_at: s.next_trigger_at,
            workspace_id: s.workspace_id,
            workspace_label: None,
        }
    }
}

// ---------- workspace registry ----------

/// Workspace contract: the active sandbox root plus whether the workspace has
/// been configured (`app_settings` row exists or `NUOMI_WORKSPACE_ROOT` env
/// was set at boot). `configured=false` gates first-launch setup in the UI.
#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceInfo {
    pub root: String,
    pub configured: bool,
}

/// A registered workspace entry as seen by the frontend. `directory_present`
/// means the workspace has at least one work directory that exists on disk
/// (two-level model; the legacy root-dir probe folded into it).
#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceEntryDto {
    pub id: String,
    pub root_path: String,
    pub color_tag: String,
    pub created_at: i64,
    pub is_active: bool,
    pub directory_present: bool,
    /// User-provided name (ADR-0024 Part A). `None` for legacy/unnamed
    /// workspaces — display falls back to `label` then `id`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Pinned flag (always restored on startup).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_pinned: Option<bool>,
    /// Whether this workspace is in the open set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_open: Option<bool>,
    /// Whether this workspace is currently focused.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_focused: Option<bool>,
    /// When the workspace was opened (unix-ms), if open.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opened_at: Option<i64>,
    /// When the workspace was last focused (unix-ms), if open.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_focused_at: Option<i64>,
    /// Truncated workspace label: up to 4 directory display names joined
    /// with `-` plus `...` when truncated (ADR-0021, derived — never stored).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Full workspace label (tooltip variant of `label`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label_full: Option<String>,
    /// The workspace's work directories with availability flags.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub directories: Option<Vec<WorkDirectoryDto>>,
    /// Whether a `migration_report` event flags this workspace (skipped
    /// during the 0036 correction) — anomalous workspaces are surfaced
    /// disabled in switch/recent lists (spec 5.5.3-2c).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anomaly: Option<bool>,
    /// Unread task completions/failures and pending approvals since
    /// `last_focused_at` — open workspaces only, `None` when zero/closed
    /// (the unread indicator the retired `get_open_set` shim carried).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unread_count: Option<i64>,
}

/// A work directory of a workspace (two-level model, ADR-0021).
#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct WorkDirectoryDto {
    pub id: String,
    pub abs_path: String,
    pub display_name: String,
    pub mounted: bool,
    pub added_at: i64,
    /// The path currently exists and is a directory; `false` marks a stale
    /// directory (row kept, UI renders it disabled).
    pub available: bool,
    /// Whether this directory is the workspace's active (focused) one — the
    /// FileTree root and sandbox root point at it (session state, ADR-0021).
    pub is_active: bool,
}

/// Result of removing a work directory: whether the workspace auto-closed
/// because its last directory was removed (empty state; registry row,
/// sessions and on-disk files stay untouched).
#[derive(Debug, Clone, Copy, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct RemoveDirectoryResultDto {
    pub workspace_closed: bool,
}

/// Layout snapshot DTO for persistence/restoration.
#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct LayoutSnapshotDto {
    pub mode: String,
    pub split_workspace_ids: Option<[String; 2]>,
    pub focused_workspace_id: Option<String>,
    pub captured_at: i64,
}

/// A recent workspace entry.
#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct RecentWorkspaceDto {
    pub workspace_id: String,
    pub last_used_at: i64,
    pub is_pinned: bool,
    /// User-provided name (ADR-0024 Part A). `None` for legacy/unnamed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Derived workspace label (same derivation as `list_workspaces`,
    /// ADR-0021 — display names joined with `-`, truncated at 4).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Full label (tooltip variant).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label_full: Option<String>,
    /// Migration-anomaly flag: the workspace carries a `migration_report`
    /// event and should render disabled in the recent list (spec 5.5.3-2c).
    pub anomaly: bool,
}

/// A cross-workspace search result group.
#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct CrossSearchGroupDto {
    pub workspace_id: String,
    pub workspace_name: String,
    pub matches: Vec<FileMatchDto>,
}

/// A single file match.
#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct FileMatchDto {
    pub relative_path: String,
    pub match_type: String,
}

/// Cross-workspace search outcome.
#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct CrossSearchOutcomeDto {
    pub groups: Vec<CrossSearchGroupDto>,
    pub skipped_workspace_ids: Vec<String>,
}

/// File reference DTO (read-only snapshot from another workspace).
#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct FileReferenceDto {
    pub source_workspace_id: String,
    pub source_relative_path: String,
    pub content_snapshot: String,
}

/// Diff result DTO for cross-workspace file comparison.
#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct DiffResultDto {
    pub workspace_a_id: String,
    pub workspace_b_id: String,
    pub file_a_path: String,
    pub file_b_path: String,
    pub content_a: String,
    pub content_b: String,
    pub is_identical: bool,
}

/// Result of removing a workspace: the removed id plus the new active id
/// (None when the registry is now empty).
#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct RemoveWorkspaceResult {
    pub removed_id: String,
    pub new_active_id: Option<String>,
}

/// A session whose `workspace_id` points to a removed workspace.
#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct OrphanSessionDto {
    pub session_id: String,
    pub workspace_id: String,
    pub title: String,
    pub updated_at: i64,
}

/// A workspace isolation violation: a run whose workspace_id differs from
/// its parent task's workspace_id (cross-workspace data leakage).
#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct IsolationViolationDto {
    pub run_id: String,
    pub task_id: String,
    pub run_workspace_id: Option<String>,
    pub task_workspace_id: Option<String>,
}

pub async fn impl_list_workspaces(state: &AppState) -> Result<Vec<WorkspaceEntryDto>, IpcError> {
    let reg = state.workspace_registry.clone();
    let db_path = state.db_path.clone();
    let active_slot = state.active_directory();
    let entries =
        tokio::task::spawn_blocking(move || -> Result<Vec<WorkspaceEntryDto>, IpcError> {
            let list = reg.list()?;
            let db = Db::open(&db_path)?;
            let open_state: std::collections::HashMap<
                String,
                repos::workspace_open_state::WorkspaceOpenStateRow,
            > = repos::workspace_open_state::list(&db.0)?
                .into_iter()
                .map(|r| (r.workspace_id.clone(), r))
                .collect();
            let anomaly_ids: std::collections::HashSet<String> =
                repos::events::list_aggregate_ids_of_kind(&db.0, "workspace", "migration_report")?
                    .into_iter()
                    .collect();
            list.into_iter()
                .map(|wp| {
                    let os = open_state.get(&wp.entry.id);
                    let dirs = repos::work_directories::list_by_workspace_with_availability(
                        &db.0,
                        &wp.entry.id,
                    )?;
                    let dir_entries: Vec<_> = dirs.iter().map(|d| d.directory.clone()).collect();
                    let label = nuomi_core::services::derive_label(&dir_entries);
                    let anomaly = anomaly_ids.contains(&wp.entry.id);
                    // Unread indicator (open workspaces only): count failures
                    // are tolerated, mirroring the retired get_open_set shim.
                    let unread_count = os.and_then(|r| {
                        repos::tasks_runs::count_unread_since(
                            &db.0,
                            &wp.entry.id,
                            r.last_focused_at,
                        )
                        .ok()
                        .filter(|&c| c > 0)
                    });
                    // Active-directory marking only for the open workspace —
                    // the resolver chain (slotted, else first mounted+available).
                    let active_id = os.and_then(|_| {
                        slotted_active_directory_id(&active_slot, &wp.entry.id)
                            .filter(|id| {
                                dirs.iter().any(|d| {
                                    d.directory.id == *id && d.available && d.directory.mounted
                                })
                            })
                            .or_else(|| {
                                dirs.iter()
                                    .find(|d| d.available && d.directory.mounted)
                                    .map(|d| d.directory.id.clone())
                            })
                    });
                    Ok(WorkspaceEntryDto {
                        id: wp.entry.id,
                        root_path: wp.entry.root_path,
                        color_tag: wp.entry.color_tag,
                        created_at: wp.entry.created_at,
                        is_active: wp.entry.is_active,
                        directory_present: dirs.iter().any(|d| d.available),
                        name: wp.entry.name,
                        is_pinned: Some(wp.entry.is_pinned),
                        is_open: Some(os.is_some()),
                        is_focused: Some(os.map(|r| r.is_focused).unwrap_or(false)),
                        opened_at: os.map(|r| r.opened_at),
                        last_focused_at: os.map(|r| r.last_focused_at),
                        label: optional_label(&label.label),
                        label_full: optional_label(&label.label_full),
                        directories: Some(work_directory_dtos(&dirs, active_id.as_deref())),
                        anomaly: Some(anomaly),
                        unread_count,
                    })
                })
                .collect()
        })
        .await
        .map_err(join_err)??;
    Ok(entries)
}

/// Maps an empty derivation to `None` (no usable label — the UI falls back).
fn optional_label(label: &str) -> Option<String> {
    if label.is_empty() {
        None
    } else {
        Some(label.to_string())
    }
}

fn work_directory_dtos(
    dirs: &[repos::work_directories::WorkDirectoryStatus],
    active_directory_id: Option<&str>,
) -> Vec<WorkDirectoryDto> {
    dirs.iter()
        .map(|d| WorkDirectoryDto {
            id: d.directory.id.clone(),
            abs_path: d.directory.abs_path.clone(),
            display_name: d.directory.display_name.clone(),
            mounted: d.directory.mounted,
            added_at: d.directory.added_at,
            available: d.available,
            is_active: active_directory_id == Some(d.directory.id.as_str()),
        })
        .collect()
}

/// The active-directory slot's directory id when it belongs to
/// `workspace_id` (session state, single-open).
fn slotted_active_directory_id(
    slot: &Option<(String, String)>,
    workspace_id: &str,
) -> Option<String> {
    slot.as_ref()
        .and_then(|(ws, dir)| (ws == workspace_id).then_some(dir.clone()))
}

/// The effective active directory of a workspace as the resolver chain
/// ([`crate::state::AppState::resolve_workspace_root`]) would pick it: the
/// slotted directory when still mounted+available, else the first
/// mounted+available directory (added_at order). Mirrors the DTO marking
/// onto what the FileTree actually shows.
fn effective_active_directory_id(
    state: &AppState,
    workspace_id: &str,
    dirs: &[repos::work_directories::WorkDirectoryStatus],
) -> Option<String> {
    if let Some(slot) = slotted_active_directory_id(&state.active_directory(), workspace_id) {
        if dirs
            .iter()
            .any(|d| d.directory.id == slot && d.available && d.directory.mounted)
        {
            return Some(slot);
        }
    }
    dirs.iter()
        .find(|d| d.available && d.directory.mounted)
        .map(|d| d.directory.id.clone())
}

/// Maps a v2 `WorkspaceView` (the open workspace) to the wire DTO with its
/// derived label and directories.
fn workspace_view_to_dto(
    view: &nuomi_core::services::WorkspaceView,
    active_directory_id: Option<&str>,
) -> WorkspaceEntryDto {
    let dir_entries: Vec<_> = view
        .directories
        .iter()
        .map(|d| d.directory.clone())
        .collect();
    let label = nuomi_core::services::derive_label(&dir_entries);
    WorkspaceEntryDto {
        id: view.entry.id.clone(),
        root_path: view.entry.root_path.clone(),
        color_tag: view.entry.color_tag.clone(),
        created_at: view.entry.created_at,
        is_active: view.entry.is_active,
        directory_present: view.directories.iter().any(|d| d.available),
        name: view.entry.name.clone(),
        is_pinned: Some(view.entry.is_pinned),
        is_open: Some(true),
        is_focused: Some(true),
        opened_at: None,
        last_focused_at: None,
        label: optional_label(&label.label),
        label_full: optional_label(&label.label_full),
        directories: Some(work_directory_dtos(&view.directories, active_directory_id)),
        // The open workspace passed the v2 open gate (directories exist), so
        // migration anomalies only surface via list/recent views.
        anomaly: None,
        unread_count: None,
    }
}

/// Best-effort sync of the in-memory sandbox root to the workspace's active
/// work directory when still available, else to the first available
/// directory (added_at order). Interim single-root semantics under the
/// two-level model — per-directory sandbox authorization lands with the
/// sandbox task group (ADR-0022).
fn sync_root_to_view(state: &AppState, view: &nuomi_core::services::WorkspaceView) {
    let active = slotted_active_directory_id(&state.active_directory(), &view.entry.id);
    let pick = active
        .as_deref()
        .and_then(|dir_id| {
            view.directories
                .iter()
                .find(|d| d.directory.id == dir_id && d.available && d.directory.mounted)
        })
        .or_else(|| {
            view.directories
                .iter()
                .find(|d| d.available && d.directory.mounted)
        });
    if let Some(dir) = pick {
        state.set_workspace_root(PathBuf::from(&dir.directory.abs_path));
    }
}

pub async fn impl_add_workspace(
    state: &AppState,
    path: String,
) -> Result<WorkspaceEntryDto, IpcError> {
    let reg = state.workspace_registry.clone();
    let entry = tokio::task::spawn_blocking(move || reg.register(std::path::Path::new(&path)))
        .await
        .map_err(join_err)??;
    // If this was the first workspace (auto-activated), sync the in-memory root.
    if entry.is_active {
        let _ = state.switch_workspace(PathBuf::from(&entry.root_path));
    }
    let directory_present = PathBuf::from(&entry.root_path).is_dir();
    Ok(WorkspaceEntryDto {
        id: entry.id,
        root_path: entry.root_path,
        color_tag: entry.color_tag,
        created_at: entry.created_at,
        is_active: entry.is_active,
        directory_present,
        name: entry.name,
        is_pinned: Some(entry.is_pinned),
        is_open: Some(entry.is_active),
        is_focused: Some(entry.is_active),
        opened_at: if entry.is_active {
            Some(nuomi_core::domain::now_ms())
        } else {
            None
        },
        last_focused_at: if entry.is_active {
            Some(nuomi_core::domain::now_ms())
        } else {
            None
        },
        label: None,
        label_full: None,
        directories: None,
        anomaly: None,
        unread_count: None,
    })
}

pub async fn impl_remove_workspace(
    state: &AppState,
    id: String,
) -> Result<RemoveWorkspaceResult, IpcError> {
    let reg = state.workspace_registry.clone();
    let result = tokio::task::spawn_blocking(move || reg.remove(&id))
        .await
        .map_err(join_err)??;
    // If activation transferred, sync the in-memory root.
    if result.new_active_id.is_some() {
        let reg2 = state.workspace_registry.clone();
        let new_entry = tokio::task::spawn_blocking(move || reg2.current_active())
            .await
            .map_err(join_err)??;
        if let Some(active) = new_entry {
            let _ = state.switch_workspace(PathBuf::from(&active.root_path));
        }
    }
    Ok(RemoveWorkspaceResult {
        removed_id: result.removed_id,
        new_active_id: result.new_active_id,
    })
}

pub async fn impl_activate_workspace(
    state: &AppState,
    id: String,
) -> Result<WorkspaceEntryDto, IpcError> {
    let reg = state.workspace_registry.clone();
    let entry = tokio::task::spawn_blocking(move || reg.activate(&id))
        .await
        .map_err(join_err)??;
    // Update the in-memory workspace root.
    let root = PathBuf::from(&entry.root_path);
    let _ = state.switch_workspace(root.clone());
    // Append a workspace.activated event for audit.
    let db_path = state.db_path.clone();
    let entry_id = entry.id.clone();
    let entry_root = entry.root_path.clone();
    tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
        let db = Db::open(&db_path)?;
        repos::events::append(
            &db.0,
            "domain",
            "global",
            "workspace.activated",
            &serde_json::json!({ "workspaceId": entry_id, "rootPath": entry_root }),
            nuomi_core::domain::now_ms(),
        )?;
        Ok(())
    })
    .await
    .map_err(join_err)??;
    Ok(WorkspaceEntryDto {
        id: entry.id,
        root_path: entry.root_path,
        color_tag: entry.color_tag,
        created_at: entry.created_at,
        is_active: true,
        directory_present: root.is_dir(),
        name: entry.name,
        is_pinned: Some(entry.is_pinned),
        is_open: Some(true),
        is_focused: Some(true),
        opened_at: Some(nuomi_core::domain::now_ms()),
        last_focused_at: Some(nuomi_core::domain::now_ms()),
        label: None,
        label_full: None,
        directories: None,
        anomaly: None,
        unread_count: None,
    })
}

pub async fn impl_get_active_workspace(
    state: &AppState,
) -> Result<Option<WorkspaceEntryDto>, IpcError> {
    let reg = state.workspace_registry.clone();
    let active = tokio::task::spawn_blocking(move || reg.current_active())
        .await
        .map_err(join_err)??;
    Ok(active.map(|entry| {
        let directory_present = PathBuf::from(&entry.root_path).is_dir();
        WorkspaceEntryDto {
            id: entry.id,
            root_path: entry.root_path,
            color_tag: entry.color_tag,
            created_at: entry.created_at,
            is_active: entry.is_active,
            directory_present,
            name: entry.name,
            is_pinned: Some(entry.is_pinned),
            is_open: Some(entry.is_active),
            is_focused: Some(entry.is_active),
            opened_at: None,
            last_focused_at: None,
            label: None,
            label_full: None,
            directories: None,
            anomaly: None,
            unread_count: None,
        }
    }))
}

// ---- Two-level workspace commands (ADR-0021) ----

/// ADR-0024 Part A-c: create a named workspace (optionally with an initial
/// directory). The workspace is **not** auto-opened — the caller switches to
/// it explicitly after creation.
pub async fn impl_workspace_create(
    state: &AppState,
    name: String,
    initial_path: Option<String>,
) -> Result<WorkspaceEntryDto, IpcError> {
    let db_path = state.db_path.clone();
    let view = tokio::task::spawn_blocking(
        move || -> Result<nuomi_core::services::WorkspaceView, IpcError> {
            let svc =
                nuomi_core::services::WorkspaceRegistryV2::new(PathBuf::from(db_path.as_ref()));
            let initial = initial_path.as_deref().map(std::path::Path::new);
            Ok(svc.create(&name, initial)?)
        },
    )
    .await
    .map_err(join_err)??;
    sync_root_to_view(state, &view);
    let active = effective_active_directory_id(state, &view.entry.id, &view.directories);
    Ok(workspace_view_to_dto(&view, active.as_deref()))
}

pub async fn impl_workspace_add_directory(
    state: &AppState,
    path: String,
) -> Result<WorkspaceEntryDto, IpcError> {
    let db_path = state.db_path.clone();
    let add_path = path.clone();
    let view = tokio::task::spawn_blocking(
        move || -> Result<nuomi_core::services::WorkspaceView, IpcError> {
            let svc =
                nuomi_core::services::WorkspaceRegistryV2::new(PathBuf::from(db_path.as_ref()));
            Ok(svc.add_directory(std::path::Path::new(&add_path))?)
        },
    )
    .await
    .map_err(join_err)??;
    // Auto-focus the directory this call touched (spec 5.5.1-3b): match the
    // canonical input path against the view's directories; a mismatch (race,
    // exotic path form) falls back to the plain root sync.
    let canonical = nuomi_core::services::guard_canonicalize(std::path::Path::new(&path))
        .map(|p| p.to_string_lossy().to_string())
        .ok();
    let focused = canonical
        .as_deref()
        .and_then(|c| view.directories.iter().find(|d| d.directory.abs_path == c));
    if let Some(dir) = focused {
        state.set_active_directory(&view.entry.id, &dir.directory.id, &dir.directory.abs_path);
    } else {
        sync_root_to_view(state, &view);
    }
    let active = effective_active_directory_id(state, &view.entry.id, &view.directories);
    Ok(workspace_view_to_dto(&view, active.as_deref()))
}

pub async fn impl_workspace_remove_directory(
    state: &AppState,
    workspace_id: String,
    directory_id: String,
) -> Result<RemoveDirectoryResultDto, IpcError> {
    let db_path = state.db_path.clone();
    let (remove_ws, remove_dir) = (workspace_id.clone(), directory_id.clone());
    let result = tokio::task::spawn_blocking(
        move || -> Result<nuomi_core::services::RemoveDirectoryResult, IpcError> {
            let svc =
                nuomi_core::services::WorkspaceRegistryV2::new(PathBuf::from(db_path.as_ref()));
            Ok(svc.remove_directory(&remove_ws, &remove_dir)?)
        },
    )
    .await
    .map_err(join_err)??;
    // Drop the slot when the removed directory (or its whole workspace) was
    // the active one, then keep the in-memory root on a still-available
    // directory while the workspace stays open.
    state.clear_active_directory(&workspace_id, Some(&directory_id));
    if !result.workspace_closed {
        let db_path = state.db_path.clone();
        let view = tokio::task::spawn_blocking(
            move || -> Result<Option<nuomi_core::services::WorkspaceView>, IpcError> {
                let svc =
                    nuomi_core::services::WorkspaceRegistryV2::new(PathBuf::from(db_path.as_ref()));
                Ok(svc.get_open()?)
            },
        )
        .await
        .map_err(join_err)??;
        if let Some(view) = view {
            sync_root_to_view(state, &view);
        }
    }
    Ok(RemoveDirectoryResultDto {
        workspace_closed: result.workspace_closed,
    })
}

pub async fn impl_workspace_mount_directory(
    state: &AppState,
    workspace_id: String,
    directory_id: String,
) -> Result<(), IpcError> {
    let db_path = state.db_path.clone();
    let (mount_ws, mount_dir) = (workspace_id.clone(), directory_id.clone());
    let view = tokio::task::spawn_blocking(
        move || -> Result<Option<nuomi_core::services::WorkspaceView>, IpcError> {
            let svc =
                nuomi_core::services::WorkspaceRegistryV2::new(PathBuf::from(db_path.as_ref()));
            svc.mount_directory(&mount_ws, &mount_dir)?;
            Ok(svc.get_open()?)
        },
    )
    .await
    .map_err(join_err)??;
    // Auto-focus the freshly mounted directory when it belongs to the open
    // workspace and is available (spec 5.5.1-3a).
    if let Some(view) = view {
        if view.entry.id == workspace_id {
            if let Some(dir) = view
                .directories
                .iter()
                .find(|d| d.directory.id == directory_id && d.available)
            {
                state.set_active_directory(&view.entry.id, &directory_id, &dir.directory.abs_path);
            }
        }
    }
    Ok(())
}

pub async fn impl_workspace_unmount_directory(
    state: &AppState,
    workspace_id: String,
    directory_id: String,
) -> Result<(), IpcError> {
    let db_path = state.db_path.clone();
    tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
        let svc = nuomi_core::services::WorkspaceRegistryV2::new(PathBuf::from(db_path.as_ref()));
        svc.unmount_directory(&workspace_id, &directory_id)?;
        Ok(())
    })
    .await
    .map_err(join_err)?
}

pub async fn impl_workspace_reorder_directories(
    state: &AppState,
    workspace_id: String,
    directory_ids: Vec<String>,
) -> Result<(), IpcError> {
    let db_path = state.db_path.clone();
    tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
        let svc = nuomi_core::services::WorkspaceRegistryV2::new(PathBuf::from(db_path.as_ref()));
        svc.reorder_directories(&workspace_id, &directory_ids)?;
        Ok(())
    })
    .await
    .map_err(join_err)?
}

/// Closes the open workspace (ADR-0021 single-open): the registry row and
/// its directories stay intact — reopening restores the workspace. The v2
/// replacement for the retired `close_workspace` shim. Idempotent; returns
/// whether the workspace was open.
///
/// Without `force` an open workspace with active runs refuses with the
/// `workspace.close_needs_confirm` IPC error — the frontend normally guards
/// via `workspace_close_preview` first, so this is the backend backstop.
/// Unsaved editor edits are guarded client-side (frontend ephemeral state).
pub async fn impl_workspace_close(
    state: &AppState,
    workspace_id: String,
    force: Option<bool>,
) -> Result<bool, IpcError> {
    let db_path = state.db_path.clone();
    let id_for_close = workspace_id.clone();
    let force = force.unwrap_or(false);
    let was_open = tokio::task::spawn_blocking(move || -> Result<bool, IpcError> {
        let svc = nuomi_core::services::WorkspaceRegistryV2::new(PathBuf::from(db_path.as_ref()));
        Ok(svc.close(&id_for_close, force)?)
    })
    .await
    .map_err(join_err)??;
    // Empty state: drop the active-directory slot so the resolver chain
    // starts clean when the next workspace opens.
    state.clear_active_directory(&workspace_id, None);
    Ok(was_open)
}

/// One active run as shown by the close-confirm dialog.
#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct RunningTaskSummaryDto {
    pub run_id: String,
    pub task_title: String,
    /// Run state string (RunState::as_str — same shape as RunDto.status).
    pub status: String,
}

/// Read-only close preview: the workspace's active runs with task titles —
/// what the frontend guard dialog shows before a guarded close. Zero side
/// effects.
pub async fn impl_workspace_close_preview(
    state: &AppState,
    workspace_id: String,
) -> Result<Vec<RunningTaskSummaryDto>, IpcError> {
    let db_path = state.db_path.clone();
    let summaries =
        tokio::task::spawn_blocking(move || -> Result<Vec<RunningTaskSummaryDto>, IpcError> {
            let svc =
                nuomi_core::services::WorkspaceRegistryV2::new(PathBuf::from(db_path.as_ref()));
            Ok(svc
                .close_preview(&workspace_id)?
                .into_iter()
                .map(|s| RunningTaskSummaryDto {
                    run_id: s.run_id,
                    task_title: s.task_title,
                    status: s.status.as_str().to_string(),
                })
                .collect())
        })
        .await
        .map_err(join_err)??;
    Ok(summaries)
}

pub async fn impl_workspace_switch(
    state: &AppState,
    workspace_id: String,
) -> Result<WorkspaceEntryDto, IpcError> {
    let db_path = state.db_path.clone();
    let view = tokio::task::spawn_blocking(
        move || -> Result<nuomi_core::services::WorkspaceView, IpcError> {
            let svc =
                nuomi_core::services::WorkspaceRegistryV2::new(PathBuf::from(db_path.as_ref()));
            Ok(svc.switch(&workspace_id)?)
        },
    )
    .await
    .map_err(join_err)??;
    // The slot still references the outgoing workspace (kept for free
    // per-workspace memory) — the sync falls through to the target's first
    // available directory.
    sync_root_to_view(state, &view);
    let active = effective_active_directory_id(state, &view.entry.id, &view.directories);
    Ok(workspace_view_to_dto(&view, active.as_deref()))
}

pub async fn impl_workspace_get_open(
    state: &AppState,
) -> Result<Option<WorkspaceEntryDto>, IpcError> {
    let db_path = state.db_path.clone();
    let view = tokio::task::spawn_blocking(
        move || -> Result<Option<nuomi_core::services::WorkspaceView>, IpcError> {
            let svc =
                nuomi_core::services::WorkspaceRegistryV2::new(PathBuf::from(db_path.as_ref()));
            Ok(svc.get_open()?)
        },
    )
    .await
    .map_err(join_err)??;
    Ok(view.as_ref().map(|view| {
        let active = effective_active_directory_id(state, &view.entry.id, &view.directories);
        workspace_view_to_dto(view, active.as_deref())
    }))
}

/// Focuses (activates) a work directory of the open workspace: the sandbox
/// root and FileTree root re-point to it and `workspace_for` resolves
/// through it (spec 5.5.1-3). Rejects unknown workspaces/directories and
/// directories missing on disk.
pub async fn impl_workspace_focus_directory(
    state: &AppState,
    workspace_id: String,
    directory_id: String,
) -> Result<WorkspaceEntryDto, IpcError> {
    let db_path = state.db_path.clone();
    let (focus_ws, focus_dir) = (workspace_id.clone(), directory_id.clone());
    let (view, abs_path) = tokio::task::spawn_blocking(
        move || -> Result<(nuomi_core::services::WorkspaceView, String), IpcError> {
            let svc =
                nuomi_core::services::WorkspaceRegistryV2::new(PathBuf::from(db_path.as_ref()));
            let view = svc
                .get_open()?
                .filter(|v| v.entry.id == focus_ws)
                .ok_or_else(|| {
                    IpcError::from(nuomi_core::services::RegistryV2Error::NotFound(
                        focus_ws.clone(),
                    ))
                })?;
            let dir = view
                .directories
                .iter()
                .find(|d| d.directory.id == focus_dir && d.directory.mounted)
                .ok_or_else(|| {
                    IpcError::from(nuomi_core::services::RegistryV2Error::DirectoryNotFound(
                        focus_dir.clone(),
                    ))
                })?;
            if !dir.available {
                return Err(IpcError::from(
                    nuomi_core::services::RegistryV2Error::DirectoryMissing(
                        dir.directory.abs_path.clone(),
                    ),
                ));
            }
            let abs_path = dir.directory.abs_path.clone();
            Ok((view, abs_path))
        },
    )
    .await
    .map_err(join_err)??;
    state.set_active_directory(&view.entry.id, &directory_id, &abs_path);
    let active = effective_active_directory_id(state, &view.entry.id, &view.directories);
    // A3-2 (ADR-0033): focus switch → live servers re-declare their folder
    // set (add new focus dir / remove the old one). Best-effort.
    let new_root = state.workspace_root.read().unwrap().clone();
    state
        .lsp_manager
        .on_workspace_folders_changed(
            &nuomi_core::lsp::uri::path_to_uri(&new_root).unwrap_or_default(),
        )
        .await;
    Ok(workspace_view_to_dto(&view, active.as_deref()))
}

// ---- Pin/unpin commands ----

pub async fn impl_pin_workspace(state: &AppState, id: String) -> Result<(), IpcError> {
    let reg = state.workspace_registry.clone();
    tokio::task::spawn_blocking(move || reg.pin(&id))
        .await
        .map_err(join_err)??;
    Ok(())
}

pub async fn impl_unpin_workspace(state: &AppState, id: String) -> Result<(), IpcError> {
    let reg = state.workspace_registry.clone();
    tokio::task::spawn_blocking(move || reg.unpin(&id))
        .await
        .map_err(join_err)??;
    Ok(())
}

// ---- Recent workspace list cleanup commands (spec: recent_ws_cleanup) ----

pub async fn impl_remove_recent_workspace(
    state: &AppState,
    workspace_id: String,
) -> Result<(), IpcError> {
    let reg = state.workspace_registry.clone();
    tokio::task::spawn_blocking(move || reg.remove_recent(&workspace_id))
        .await
        .map_err(join_err)??;
    Ok(())
}

pub async fn impl_clear_recent_workspaces(state: &AppState) -> Result<(), IpcError> {
    let reg = state.workspace_registry.clone();
    tokio::task::spawn_blocking(move || reg.clear_recent())
        .await
        .map_err(join_err)??;
    Ok(())
}

// ---- Authorization commands (chat_rich_bind spec 5.4/6.2/6.3) ----

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ResolveAuthorizationInputDto {
    pub authorization_id: String,
    /// `grant_once` | `grant_session` | `deny`.
    pub decision: String,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct PendingAuthorizationDto {
    pub authorization_id: String,
    pub session_id: String,
    pub role_id: String,
    pub role_display_name: String,
    /// `write` | `delete`.
    pub op: String,
    pub target_path: String,
    /// Row state: `pending` | `granted_once` | `granted_session` | `denied`
    /// | `timeout_default` | `voided` (the timeout-reminder UI state derives
    /// from the `authorization.timeout_notified` event, not the row).
    pub state: String,
    pub requested_at: i64,
    pub expires_at: i64,
}

/// Resolves a pending (or timeout-notified) authorization — the in-bubble
/// three-option submit entry. State transition + event land in one
/// transaction before the waiting loop wakes (iron rule).
pub async fn impl_resolve_authorization(
    state: &AppState,
    input: ResolveAuthorizationInputDto,
) -> Result<(), IpcError> {
    use nuomi_core::services::authorization as authz;
    let decision = match input.decision.as_str() {
        "grant_once" => authz::AuthorizationDecision::GrantOnce,
        "grant_session" => authz::AuthorizationDecision::GrantSession,
        "deny" => authz::AuthorizationDecision::Deny,
        other => {
            return Err(IpcError::new(
                "authorization.invalid_decision",
                format!("unknown decision: {other}"),
            ));
        }
    };
    let db_path = state.db_path.to_string();
    let hub = authz::global_hub().clone();
    authz::resolve_authorization(&db_path, &hub, &input.authorization_id, decision)
        .await
        .map_err(|e| match e {
            authz::ResolveError::NotFound(id) => IpcError::new(
                "authorization.not_found",
                format!("authorization {id} not found"),
            ),
            authz::ResolveError::AlreadyResolved(id) => IpcError::new(
                "authorization.already_resolved",
                format!("authorization {id} already resolved"),
            ),
            authz::ResolveError::Store(err) => {
                IpcError::new("authorization.resolve_failed", err.to_string())
            }
        })
}

/// Sets a RoleAgent's default authorization policy (the sweeper timeout
/// fallback). `unset` removes the row.
pub async fn impl_set_agent_auth_policy(
    state: &AppState,
    role_id: String,
    policy: String,
) -> Result<(), IpcError> {
    use nuomi_core::services::authorization as authz;
    use nuomi_core::store::repos::agent_auth_policies::AgentAuthPolicyValue;
    let value = match policy.as_str() {
        "authorize" => Some(AgentAuthPolicyValue::Authorize),
        "deny" => Some(AgentAuthPolicyValue::Deny),
        "unset" => None,
        other => {
            return Err(IpcError::new(
                "authorization.invalid_policy",
                format!("unknown policy: {other}"),
            ));
        }
    };
    // Role existence pre-check surfaces a distinct error code.
    let db_path = state.db_path.clone();
    let role_id_for_check = role_id.clone();
    let role_exists = tokio::task::spawn_blocking(move || -> Result<bool, IpcError> {
        let db = Db::open(&db_path)?;
        let exists: bool =
            db.0.query_row(
                "SELECT EXISTS(SELECT 1 FROM roles WHERE id = ?1)",
                [&role_id_for_check],
                |r| r.get(0),
            )
            .map_err(|e| IpcError::new("authorization.policy_save_failed", e.to_string()))?;
        Ok(exists)
    })
    .await
    .map_err(|e| IpcError::new("authorization.policy_save_failed", e.to_string()))??;
    if !role_exists {
        return Err(IpcError::new(
            "role.not_found",
            format!("role {role_id} not found"),
        ));
    }
    let db_path = state.db_path.to_string();
    authz::set_policy(&db_path, &role_id, value)
        .await
        .map_err(|e| IpcError::new("authorization.policy_save_failed", e.to_string()))
}

/// Lists a session's authorizations (pending + terminal) so the conversation
/// view can rebuild authorization bubbles on open/restore.
pub async fn impl_list_pending_authorizations(
    state: &AppState,
    session_id: String,
) -> Result<Vec<PendingAuthorizationDto>, IpcError> {
    let db_path = state.db_path.clone();
    tokio::task::spawn_blocking(move || -> Result<Vec<PendingAuthorizationDto>, IpcError> {
        let db = Db::open(&db_path)?;
        let conn = &db.0;
        let rows =
            nuomi_core::store::repos::file_authorizations::list_by_session(conn, &session_id)
                .map_err(|e| IpcError::new("authorization.list_failed", e.to_string()))?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            // Display name: the Role's name, falling back to the raw id.
            let role_display_name: String = conn
                .query_row(
                    "SELECT name FROM roles WHERE id = ?1",
                    [&row.role_id],
                    |r| r.get(0),
                )
                .unwrap_or_else(|_| row.role_id.clone());
            out.push(PendingAuthorizationDto {
                authorization_id: row.id,
                session_id: row.session_id,
                role_id: row.role_id,
                role_display_name,
                op: row.op.as_str().to_string(),
                target_path: row.target_path,
                state: row.state.as_str().to_string(),
                requested_at: row.requested_at,
                expires_at: row.expires_at,
            });
        }
        Ok(out)
    })
    .await
    .map_err(|e| IpcError::new("authorization.list_failed", e.to_string()))?
}

// ---- Conversation detail (chat_rich_bind spec 5.5.1-2 / 6.4-3) ----

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ConversationDetailWorkspaceDto {
    pub id: String,
    /// User-provided name (ADR-0024 Part A). `None` for legacy/unnamed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ConversationDetailDirectoryDto {
    pub id: String,
    pub display_name: String,
    pub abs_path: String,
    /// Derived availability (directory row exists AND is mounted).
    pub available: bool,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ConversationParticipantDto {
    /// `role` | `cli`.
    pub kind: String,
    pub id: String,
    pub name: String,
    /// `authorize` | `deny` | `unset` (row absence).
    pub auth_policy: String,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ConversationDetailDto {
    pub session_id: String,
    pub title: Option<String>,
    pub kind: String,
    pub workspace: Option<ConversationDetailWorkspaceDto>,
    pub work_directory: Option<ConversationDetailDirectoryDto>,
    pub participants: Vec<ConversationParticipantDto>,
}

/// One-shot detail payload for the conversation-detail panel: session info +
/// binding (with derived availability) + participants + each participant's
/// default authorization policy. Per-agent deep detail (role/provider/CLI
/// specifics) stays on the existing `getAgentDetail` for on-demand loading.
pub async fn impl_get_conversation_detail(
    state: &AppState,
    session_id: String,
) -> Result<ConversationDetailDto, IpcError> {
    let db_path = state.db_path.clone();
    let detail = tokio::task::spawn_blocking(move || -> Result<ConversationDetailDto, IpcError> {
        let db = Db::open(&db_path)?;
        let conn = &db.0;
        let session = repos::sessions::get(conn, &session_id).map_err(|_| {
            IpcError::new(
                "session.not_found",
                format!("session {session_id} not found"),
            )
        })?;
        let workspace = {
            let ws_id: Option<String> = conn
                .query_row(
                    "SELECT workspace_id FROM sessions WHERE id = ?1",
                    [&session_id],
                    |r| r.get(0),
                )
                .ok();
            ws_id.and_then(|id| {
                let ws_entry = repos::workspaces::find_by_id(conn, &id).ok().flatten();
                let name = ws_entry.as_ref().and_then(|w| w.name.clone());
                let label: Option<String> = conn
                    .query_row("SELECT label FROM workspaces WHERE id = ?1", [&id], |r| {
                        r.get(0)
                    })
                    .ok();
                let root: Option<String> = conn
                    .query_row(
                        "SELECT root_path FROM workspaces WHERE id = ?1",
                        [&id],
                        |r| r.get(0),
                    )
                    .ok();
                label
                    .or(root)
                    .map(|l| ConversationDetailWorkspaceDto { id, name, label: l })
            })
        };
        let work_directory = repos::sessions::get_work_directory_binding(conn, &session_id)
            .map_err(|e| IpcError::new("session.detail_failed", e.to_string()))?
            .and_then(|binding| {
                binding.directory.map(|d| ConversationDetailDirectoryDto {
                    id: binding.work_directory_id,
                    display_name: d.display_name,
                    abs_path: d.abs_path,
                    available: binding.available,
                })
            });
        let participants = {
            let rows = repos::sessions::list_participants(conn, &session_id)
                .map_err(|e| IpcError::new("session.detail_failed", e.to_string()))?;
            let role_ids: Vec<String> = rows
                .iter()
                .filter(|(kind, _)| matches!(kind, nuomi_core::domain::AgentRefKind::Role))
                .map(|(_, id)| id.clone())
                .collect();
            let policies =
                nuomi_core::store::repos::agent_auth_policies::find_by_roles(conn, &role_ids)
                    .map_err(|e| IpcError::new("session.detail_failed", e.to_string()))?;
            let mut out = Vec::with_capacity(rows.len());
            for (kind, id) in rows {
                let (name, policy) = match kind {
                    nuomi_core::domain::AgentRefKind::Role => {
                        let name: String = conn
                            .query_row("SELECT name FROM roles WHERE id = ?1", [&id], |r| r.get(0))
                            .unwrap_or_else(|_| id.clone());
                        let policy = policies
                            .iter()
                            .find(|(rid, _)| rid == &id)
                            .and_then(|(_, p)| p.as_ref().map(|v| v.as_str().to_string()))
                            .unwrap_or_else(|| "unset".to_string());
                        (name, policy)
                    }
                    nuomi_core::domain::AgentRefKind::Cli => {
                        let name: String = conn
                            .query_row(
                                "SELECT name FROM agent_profiles WHERE id = ?1",
                                [&id],
                                |r| r.get(0),
                            )
                            .unwrap_or_else(|_| id.clone());
                        (name, "unset".to_string())
                    }
                };
                out.push(ConversationParticipantDto {
                    kind: kind.as_str().to_string(),
                    id,
                    name,
                    auth_policy: policy,
                });
            }
            out
        };
        Ok(ConversationDetailDto {
            session_id: session.id,
            title: Some(session.title).filter(|t| !t.is_empty()),
            kind: session.kind.as_str().to_string(),
            workspace,
            work_directory,
            participants,
        })
    })
    .await
    .map_err(join_err)??;
    Ok(detail)
}

// ---- Source navigation commands (chat_rich_bind spec 5.2) ----

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct SourceProbeResultDto {
    /// `workspace_file` | `external_file` | `web_url` | `unavailable`.
    pub kind: String,
    pub workspace_id: Option<String>,
    pub directory_id: Option<String>,
    pub relative_path: Option<String>,
    pub normalized_target: Option<String>,
    pub available: bool,
}

/// Probes a source-evidence target (path or URL) for the three-branch jump
/// routing. Probe misses are business results (`kind=unavailable`), not
/// IPC errors; only DB failures map to `source.probe_failed`.
pub async fn impl_probe_source_path(
    state: &AppState,
    target: String,
) -> Result<SourceProbeResultDto, IpcError> {
    let db_path = state.db_path.clone();
    tokio::task::spawn_blocking(move || -> Result<SourceProbeResultDto, IpcError> {
        let db =
            Db::open(&db_path).map_err(|e| IpcError::new("source.probe_failed", e.to_string()))?;
        let r = nuomi_core::services::source_probe::probe_source_path(&db.0, &target)
            .map_err(|e| IpcError::new("source.probe_failed", e.to_string()))?;
        Ok(SourceProbeResultDto {
            kind: r.kind,
            workspace_id: r.workspace_id,
            directory_id: r.directory_id,
            relative_path: r.relative_path,
            normalized_target: r.normalized_target,
            available: r.available,
        })
    })
    .await
    .map_err(join_err)?
}

/// Read-only viewer cap for external files (chat_rich_bind temp tab):
/// absolute paths outside every sandbox are never writable here, and
/// oversized/binary files degrade to an explicit error instead of hanging
/// the editor.
const EXTERNAL_READ_CAP: u64 = 2 * 1024 * 1024;

/// Reads an EXTERNAL file (absolute path outside every workspace sandbox)
/// for the one-shot temp tab. Read-only, 2MB cap, UTF-8 only — the sandbox
/// `read_file` command keeps its escape protection; this dedicated channel
/// serves the source-navigation "external file" branch only.
pub async fn impl_read_external_file(abs_path: String) -> Result<String, IpcError> {
    tokio::task::spawn_blocking(move || -> Result<String, IpcError> {
        let path = std::path::PathBuf::from(&abs_path);
        let meta = std::fs::metadata(&path)
            .map_err(|e| IpcError::new("source.external_read_failed", e.to_string()))?;
        if meta.is_dir() {
            return Err(IpcError::new(
                "source.external_read_failed",
                "target is a directory",
            ));
        }
        if meta.len() > EXTERNAL_READ_CAP {
            return Err(IpcError::new(
                "source.external_too_large",
                format!("{} bytes exceeds the 2MB viewer cap", meta.len()),
            ));
        }
        std::fs::read_to_string(&path)
            .map_err(|e| IpcError::new("source.external_read_failed", e.to_string()))
    })
    .await
    .map_err(join_err)?
}

// ---- Layout snapshot commands ----

pub async fn impl_get_layout_snapshot(
    state: &AppState,
) -> Result<Option<LayoutSnapshotDto>, IpcError> {
    let db_path = state.db_path.clone();
    tokio::task::spawn_blocking(move || -> Result<Option<LayoutSnapshotDto>, IpcError> {
        let db = Db::open(&db_path)?;
        let snap = repos::workspace_layout_snapshot::get(&db.0)?;
        Ok(snap.map(|s| {
            // Normalise legacy `split` rows to `single` (task 6.8): the
            // split layout is retired under ADR-0021 single-open, so the
            // read side must not hand a dead mode (or a meaningless split
            // pair) to consumers. Stored rows keep their original value
            // — only this DTO maps it.
            let mode = if s.mode == nuomi_core::services::LayoutMode::Split {
                "single".to_string()
            } else {
                s.mode.as_str().to_string()
            };
            LayoutSnapshotDto {
                mode,
                split_workspace_ids: None,
                focused_workspace_id: s.focused_workspace_id,
                captured_at: s.captured_at,
            }
        }))
    })
    .await
    .map_err(join_err)?
}

pub async fn impl_set_layout_snapshot(
    state: &AppState,
    mode: String,
    _split_workspace_ids: Option<[String; 2]>,
) -> Result<(), IpcError> {
    let db_path = state.db_path.clone();
    tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
        let svc =
            nuomi_core::services::WorkspaceLayoutService::new(PathBuf::from(db_path.as_ref()));
        // `split` is retired (task 6.8, ADR-0021 single-open): any split
        // input (or unknown value) falls through to `single`, and the split
        // pair is never persisted.
        let layout_mode = match mode.as_str() {
            "overview" => nuomi_core::services::LayoutMode::Overview,
            _ => nuomi_core::services::LayoutMode::Single,
        };
        svc.capture_snapshot(layout_mode, None)
            .map_err(|e| IpcError::new("internal", format!("{e}")))?;
        Ok(())
    })
    .await
    .map_err(join_err)?
}

pub async fn impl_get_recent_workspaces(
    state: &AppState,
    limit: u32,
) -> Result<Vec<RecentWorkspaceDto>, IpcError> {
    let db_path = state.db_path.clone();
    tokio::task::spawn_blocking(move || -> Result<Vec<RecentWorkspaceDto>, IpcError> {
        let db = Db::open(&db_path)?;
        let entries = repos::workspace_recent::list(&db.0, limit as usize)?;
        let anomaly_ids: std::collections::HashSet<String> =
            repos::events::list_aggregate_ids_of_kind(&db.0, "workspace", "migration_report")?
                .into_iter()
                .collect();
        Ok(entries
            .into_iter()
            .map(|e| {
                // Same label derivation as list_workspaces: directory
                // display names joined with `-` (ADR-0021, derived). Empty
                // when the recent row's workspace has no directory rows.
                let dirs = repos::work_directories::list_by_workspace_with_availability(
                    &db.0,
                    &e.workspace_id,
                )
                .unwrap_or_default();
                let dir_entries: Vec<_> = dirs.iter().map(|d| d.directory.clone()).collect();
                let label = nuomi_core::services::derive_label(&dir_entries);
                let anomaly = anomaly_ids.contains(&e.workspace_id);
                let ws_name = repos::workspaces::find_by_id(&db.0, &e.workspace_id)
                    .ok()
                    .flatten()
                    .and_then(|w| w.name);
                RecentWorkspaceDto {
                    workspace_id: e.workspace_id,
                    last_used_at: e.last_used_at,
                    is_pinned: e.is_pinned,
                    name: ws_name,
                    label: optional_label(&label.label),
                    label_full: optional_label(&label.label_full),
                    anomaly,
                }
            })
            .collect())
    })
    .await
    .map_err(join_err)?
}

// ---- Cross-workspace commands ----

pub async fn impl_cross_workspace_search(
    state: &AppState,
    query: String,
    match_content: bool,
) -> Result<CrossSearchOutcomeDto, IpcError> {
    let db_path = state.db_path.clone();
    tokio::task::spawn_blocking(move || -> Result<CrossSearchOutcomeDto, IpcError> {
        let svc = nuomi_core::services::CrossWorkspaceService::new(PathBuf::from(db_path.as_ref()));
        let outcome = svc
            .search_all_open(&query, match_content)
            .map_err(|e| IpcError::new("internal", format!("{e}")))?;
        svc.persist_search_result(&outcome, &query);
        Ok(CrossSearchOutcomeDto {
            groups: outcome
                .groups
                .into_iter()
                .map(|g| CrossSearchGroupDto {
                    workspace_id: g.workspace_id,
                    workspace_name: g.workspace_name,
                    matches: g
                        .matches
                        .into_iter()
                        .map(|m| FileMatchDto {
                            relative_path: m.relative_path,
                            match_type: match m.match_type {
                                nuomi_core::services::MatchType::FileName => "fileName".into(),
                                nuomi_core::services::MatchType::FileContent => {
                                    "fileContent".into()
                                }
                            },
                        })
                        .collect(),
                })
                .collect(),
            skipped_workspace_ids: outcome.skipped_workspace_ids,
        })
    })
    .await
    .map_err(join_err)?
}

pub async fn impl_cross_workspace_reference(
    state: &AppState,
    source_workspace_id: String,
    file_path: String,
) -> Result<FileReferenceDto, IpcError> {
    let db_path = state.db_path.clone();
    tokio::task::spawn_blocking(move || -> Result<FileReferenceDto, IpcError> {
        let svc = nuomi_core::services::CrossWorkspaceService::new(PathBuf::from(db_path.as_ref()));
        let ref_ = svc
            .create_file_reference(&source_workspace_id, &file_path)
            .map_err(|e| IpcError::new("internal", format!("{e}")))?;
        Ok(FileReferenceDto {
            source_workspace_id: ref_.source_workspace_id,
            source_relative_path: ref_.source_relative_path,
            content_snapshot: ref_.content_snapshot,
        })
    })
    .await
    .map_err(join_err)?
}

pub async fn impl_cross_workspace_compare(
    state: &AppState,
    workspace_a: String,
    file_a: String,
    workspace_b: String,
    file_b: String,
) -> Result<DiffResultDto, IpcError> {
    let db_path = state.db_path.clone();
    tokio::task::spawn_blocking(move || -> Result<DiffResultDto, IpcError> {
        let svc = nuomi_core::services::CrossWorkspaceService::new(PathBuf::from(db_path.as_ref()));
        let diff = svc
            .compare_files(&workspace_a, &file_a, &workspace_b, &file_b)
            .map_err(|e| IpcError::new("internal", format!("{e}")))?;
        Ok(DiffResultDto {
            workspace_a_id: diff.workspace_a_id,
            workspace_b_id: diff.workspace_b_id,
            file_a_path: diff.file_a_path,
            file_b_path: diff.file_b_path,
            content_a: diff.content_a,
            content_b: diff.content_b,
            is_identical: diff.is_identical,
        })
    })
    .await
    .map_err(join_err)?
}

pub async fn impl_list_orphan_sessions(
    state: &AppState,
) -> Result<Vec<OrphanSessionDto>, IpcError> {
    let db_path = state.db_path.clone();
    let orphans =
        tokio::task::spawn_blocking(move || -> Result<Vec<OrphanSessionDto>, IpcError> {
            let db = Db::open(&db_path)?;
            let mut stmt = db.0.prepare(
                "SELECT s.id, s.workspace_id, s.title, s.updated_at
             FROM sessions s
             WHERE s.workspace_id NOT IN (SELECT id FROM workspaces)
               AND s.deleted_at IS NULL
             ORDER BY s.updated_at DESC",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok(OrphanSessionDto {
                    session_id: row.get(0)?,
                    workspace_id: row.get(1)?,
                    title: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    updated_at: row.get(3)?,
                })
            })?;
            let collected: Result<Vec<_>, rusqlite::Error> = rows.collect();
            Ok(collected.map_err(StoreError::Sqlite)?)
        })
        .await
        .map_err(join_err)??;
    Ok(orphans)
}

pub async fn impl_detect_isolation_violations(
    state: &AppState,
) -> Result<Vec<IsolationViolationDto>, IpcError> {
    let db_path = state.db_path.clone();
    let violations =
        tokio::task::spawn_blocking(move || -> Result<Vec<IsolationViolationDto>, IpcError> {
            let db = Db::open(&db_path)?;
            let raw = repos::tasks_runs::detect_isolation_violations(&db.0)?;
            Ok(raw
                .into_iter()
                .map(|v| IsolationViolationDto {
                    run_id: v.run_id,
                    task_id: v.task_id,
                    run_workspace_id: v.run_workspace_id,
                    task_workspace_id: v.task_workspace_id,
                })
                .collect())
        })
        .await
        .map_err(join_err)??;
    Ok(violations)
}

pub async fn impl_reclaim_orphan_sessions(
    state: &AppState,
    workspace_id: String,
) -> Result<u64, IpcError> {
    let db_path = state.db_path.clone();
    let target_id = workspace_id.clone();
    // Verify the target workspace exists.
    let check_path = state.db_path.clone();
    let check_id = workspace_id.clone();
    tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
        let db = Db::open(&check_path)?;
        if repos::workspaces::find_by_id(&db.0, &check_id)?.is_none() {
            return Err(IpcError::new(
                "workspace.not_found",
                format!("workspace #{check_id} not found"),
            ));
        }
        Ok(())
    })
    .await
    .map_err(join_err)??;
    let count = tokio::task::spawn_blocking(move || -> Result<u64, IpcError> {
        let db = Db::open(&db_path)?;
        let n = db.0.execute(
            "UPDATE sessions SET workspace_id = ?1
             WHERE workspace_id NOT IN (SELECT id FROM workspaces)",
            rusqlite::params![target_id],
        )?;
        Ok(n as u64)
    })
    .await
    .map_err(join_err)??;
    Ok(count)
}

// ---------- workspace switch (legacy compat) ----------

pub async fn impl_get_workspace(state: &AppState) -> Result<WorkspaceInfo, IpcError> {
    // Compose from the new registry: `root` is the focused work directory's
    // absolute path (the in-memory root maintained by `sync_root_to_view` at
    // boot / switch / add / focus — see ADR-0021). It must NOT come from the
    // registry `root_path` column: v2 workspaces store a uuid placeholder
    // there, which would hand LSP/terminal/drag-drop a non-path root.
    // `configured` = registry non-empty OR env pinned.
    let active = impl_get_active_workspace(state).await?;
    let root = state.current_workspace().to_string_lossy().to_string();
    let configured =
        active.is_some() || state.workspace_env_configured || workspace_persisted(state)?;
    Ok(WorkspaceInfo { root, configured })
}

pub async fn impl_set_workspace(state: &AppState, path: String) -> Result<WorkspaceInfo, IpcError> {
    // Legacy compat: if the path is already registered, just activate it.
    // Otherwise register (which auto-activates if first) then activate.
    let reg = state.workspace_registry.clone();
    let existing = {
        let p = path.clone();
        tokio::task::spawn_blocking(move || reg.find_by_path(std::path::Path::new(&p)))
            .await
            .map_err(join_err)??
    };
    let target_id = if let Some(entry) = existing {
        entry.id
    } else {
        let ws = impl_add_workspace(state, path.clone()).await?;
        ws.id
    };
    impl_activate_workspace(state, target_id).await?;
    Ok(WorkspaceInfo {
        root: state.current_workspace().to_string_lossy().to_string(),
        configured: true,
    })
}

/// Whether a persisted workspace root row exists (blocking call context).
fn workspace_persisted(state: &AppState) -> Result<bool, IpcError> {
    let db = Db::open(&state.db_path)?;
    Ok(repos::settings::get(&db.0, repos::settings::WORKSPACE_ROOT)?.is_some())
}

/// Time-travel rollback of a Harness Journal `Applied` entry. The journal is
/// reloaded from its conventional root (`<db_parent>/evolution-journal`) and
/// the before-snapshot carried by the entry is restored through the
/// versioning manager — a fresh manager suffices because the snapshot travels
/// inside the journal entry payload.
pub async fn impl_journal_rollback(state: &AppState, seq: u64) -> Result<(), IpcError> {
    use nuomi_core::evolution::journal::EvolutionJournal;
    use nuomi_core::evolution::versioning::PromptVersionManager;

    let db_path = state.db_path.clone();
    let root = std::path::Path::new(&*db_path)
        .parent()
        .map(|p| p.join("evolution-journal"))
        .unwrap_or_else(|| std::path::PathBuf::from("evolution-journal"));
    let journal = tokio::task::spawn_blocking(move || EvolutionJournal::new(root, Some(db_path)))
        .await
        .map_err(IpcError::from)?;
    let versions = PromptVersionManager::new(state.db_path.clone());
    journal
        .rollback_to(seq, &versions)
        .await
        .map(|_| ())
        .map_err(|e| IpcError::new("journal.rollback_failed", e.to_string()))
}

// ---------- plugins panel (ADR 0009 §4 addendum) ----------

/// One `[[editor.commands]]` entry (ADR 0010).
#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct EditorCommandDto {
    name: String,
    title: String,
    tool: String,
}

/// One `[[editor.overlays]]` entry (ADR 0010): URL rendered in a sandboxed
/// iframe overlay by the shell.
#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct EditorOverlayDto {
    id: String,
    title: String,
    url: String,
    width: u32,
    height: u32,
}

/// The plugin manifest's `[editor]` section (ADR 0010). Present only when the
/// plugin declares editor contributions.
#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct EditorContributionDto {
    /// Monaco language ids served; `["*"]` = all.
    languages: Vec<String>,
    /// Plugin implements the `editor/hover` NPP method.
    hover: bool,
    /// Plugin implements the `editor/symbols` NPP method.
    symbols: bool,
    commands: Vec<EditorCommandDto>,
    overlays: Vec<EditorOverlayDto>,
}

impl EditorContributionDto {
    fn from_manifest(editor: &nuomi_core::harness::sideload::manifest::EditorSection) -> Self {
        Self {
            languages: editor.languages.clone(),
            hover: editor.hover,
            symbols: editor.symbols,
            commands: editor
                .commands
                .iter()
                .map(|c| EditorCommandDto {
                    name: c.name.clone(),
                    title: c.title.clone(),
                    tool: c.tool.clone(),
                })
                .collect(),
            overlays: editor
                .overlays
                .iter()
                .map(|o| EditorOverlayDto {
                    id: o.id.clone(),
                    title: o.title.clone(),
                    url: o.url.clone(),
                    width: o.width,
                    height: o.height,
                })
                .collect(),
        }
    }
}

/// Declared permission surface of one plugin (panel display only, v1).
#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct PluginPermissionsDto {
    fs_read: Vec<String>,
    fs_write: Vec<String>,
    network: Vec<String>,
    shell: bool,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct PluginInfoDto {
    id: String,
    name: String,
    version: String,
    api_version: u32,
    description: Option<String>,
    /// env | config | user | workspace (loader SourceKind label).
    source: String,
    /// Absolute plugin directory (display + "reveal" affordances).
    dir: String,
    /// True when the panel may uninstall it (source = user config dir).
    uninstallable: bool,
    /// Fully-qualified tool names (`<id>.<tool>`).
    tools: Vec<String>,
    hooks: Vec<String>,
    events: Vec<String>,
    /// Editor contributions (ADR 0010); `None` when the manifest has no
    /// `[editor]` section.
    editor: Option<EditorContributionDto>,
    /// True when the manifest declares a `[config]` section (ADR 0036).
    has_config: bool,
    permissions: PluginPermissionsDto,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct PluginListResultDto {
    plugins: Vec<PluginInfoDto>,
    skipped: Vec<String>,
    failed: Vec<String>,
}

fn plugin_info_from_manifest(
    manifest: &nuomi_core::harness::sideload::PluginManifest,
    source: &str,
    dir: &std::path::Path,
) -> PluginInfoDto {
    PluginInfoDto {
        id: manifest.id.clone(),
        name: manifest.name.clone(),
        version: manifest.version.clone(),
        api_version: manifest.api_version,
        description: manifest.description.clone(),
        source: source.to_string(),
        dir: dir.display().to_string(),
        uninstallable: source == "user",
        tools: manifest
            .tools
            .iter()
            .map(|t| format!("{}.{}", manifest.id, t.name))
            .collect(),
        hooks: manifest.hooks.iter().map(|h| h.point.clone()).collect(),
        events: manifest.events.iter().map(|e| e.topic.clone()).collect(),
        editor: manifest
            .editor
            .as_ref()
            .map(EditorContributionDto::from_manifest),
        has_config: manifest.config.is_some(),
        permissions: PluginPermissionsDto {
            fs_read: manifest.permissions.fs.read.clone(),
            fs_write: manifest.permissions.fs.write.clone(),
            network: manifest.permissions.network.clone(),
            shell: manifest.permissions.shell,
        },
    }
}

/// Disk scan of every side-load location — what the NEXT boot would load.
/// Pure read; no kernel or database involved.
pub fn impl_plugin_list() -> PluginListResultDto {
    let outcomes = nuomi_core::harness::sideload::scan(&[]);
    let mut plugins = Vec::new();
    let mut skipped = Vec::new();
    let mut failed = Vec::new();
    for outcome in outcomes {
        match outcome {
            nuomi_core::harness::sideload::LoadOutcome::Loaded {
                source,
                dir,
                manifest,
            } => {
                plugins.push(plugin_info_from_manifest(&manifest, source.label(), &dir));
            }
            nuomi_core::harness::sideload::LoadOutcome::Skipped { dir, reason } => {
                skipped.push(format!("{}: {reason}", dir.display()));
            }
            nuomi_core::harness::sideload::LoadOutcome::Failed { dir, reason } => {
                failed.push(format!("{}: {reason}", dir.display()));
            }
        }
    }
    PluginListResultDto {
        plugins,
        skipped,
        failed,
    }
}

/// Installs from a plugin directory or `.zip` into the user plugin dir.
/// Takes effect on next app boot (the running kernel keeps its process set).
pub fn impl_plugin_install_from_path(path: String) -> Result<PluginInfoDto, IpcError> {
    let plugins_dir = nuomi_core::harness::sideload::user_plugins_dir()
        .map_err(|e| IpcError::new("plugin.install_failed", e.to_string()))?;
    let manifest =
        nuomi_core::harness::sideload::install_into(&plugins_dir, std::path::Path::new(&path))
            .map_err(|e| IpcError::new("plugin.install_failed", e.to_string()))?;
    let dir = plugins_dir.join(&manifest.id);
    Ok(plugin_info_from_manifest(&manifest, "user", &dir))
}

/// Uninstalls a user-managed plugin by id (removes its directory).
pub fn impl_plugin_uninstall(plugin_id: String) -> Result<(), IpcError> {
    let plugins_dir = nuomi_core::harness::sideload::user_plugins_dir()
        .map_err(|e| IpcError::new("plugin.uninstall_failed", e.to_string()))?;
    nuomi_core::harness::sideload::uninstall_from(&plugins_dir, &plugin_id)
        .map_err(|e| IpcError::new("plugin.uninstall_failed", e.to_string()))?;
    Ok(())
}

/// Reveals the user plugin directory in the OS file manager (fallback-free
/// convenience so users can hand-edit without hunting for the path).
pub fn impl_plugin_open_dir() -> Result<(), IpcError> {
    let dir = nuomi_core::harness::sideload::user_plugins_dir()
        .map_err(|e| IpcError::new("plugin.open_dir_failed", e.to_string()))?;
    #[cfg(target_os = "windows")]
    let result = std::process::Command::new("explorer").arg(&dir).spawn();
    #[cfg(target_os = "macos")]
    let result = std::process::Command::new("open").arg(&dir).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let result = std::process::Command::new("xdg-open").arg(&dir).spawn();
    result.map_err(|e| IpcError::new("plugin.open_dir_failed", e.to_string()))?;
    Ok(())
}

/// Forwards one editor RPC to a side-loaded plugin's process over NPP
/// (ADR 0010). Requires a booted kernel and a live plugin; structured errors
/// (`kernel_not_ready` / `plugin_not_loaded`) let the frontend degrade
/// gracefully instead of wedging editor providers.
pub async fn impl_plugin_editor_call(
    state: &AppState,
    plugin_id: String,
    method: String,
    params: serde_json::Value,
) -> Result<serde_json::Value, IpcError> {
    let bridge = state
        .kernel
        .context()
        .service::<nuomi_core::harness::EditorBridgeRegistry>("editor_bridge")
        .await
        .ok_or_else(|| IpcError::new("kernel_not_ready", "kernel is not booted yet"))?;
    bridge
        .call(&plugin_id, &method, params)
        .await
        .map_err(|e| IpcError::new("plugin_not_loaded", e.to_string()))
}

/// Forwards one config RPC to a side-loaded plugin's process over NPP
/// (ADR 0036). Requires a booted kernel and a live plugin with [config]
/// section; structured errors (`kernel_not_ready` / `plugin_not_loaded`)
/// let the frontend degrade gracefully.
pub async fn impl_plugin_config_call(
    state: &AppState,
    plugin_id: String,
    method: String,
    params: serde_json::Value,
) -> Result<serde_json::Value, IpcError> {
    let bridge = state
        .kernel
        .context()
        .service::<nuomi_core::harness::ConfigBridgeRegistry>("config_bridge")
        .await
        .ok_or_else(|| IpcError::new("kernel_not_ready", "kernel is not booted yet"))?;
    bridge
        .call(&plugin_id, &method, params)
        .await
        .map_err(|e| IpcError::new("plugin_not_loaded", e.to_string()))
}

/// Reads one app_settings key (ADR 0010 extension enable state et al).
pub async fn impl_app_setting_get(
    state: &AppState,
    key: String,
) -> Result<Option<String>, IpcError> {
    let path = state.db_path.clone();
    tokio::task::spawn_blocking(move || -> Result<Option<String>, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        repos::settings::get(&db.0, &key)
            .map_err(|e| IpcError::new("settings.get_failed", e.to_string()))
    })
    .await
    .map_err(|e| IpcError::new("settings.get_failed", e.to_string()))?
}

/// Upserts one app_settings key.
pub async fn impl_app_setting_set(
    state: &AppState,
    key: String,
    value: String,
) -> Result<(), IpcError> {
    let path = state.db_path.clone();
    tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        repos::settings::set(&db.0, &key, &value)
            .map_err(|e| IpcError::new("settings.set_failed", e.to_string()))
    })
    .await
    .map_err(|e| IpcError::new("settings.set_failed", e.to_string()))?
}

fn view_scope_key(surface: &str) -> Result<&'static str, IpcError> {
    match surface {
        "board" => Ok(repos::settings::VIEW_SCOPE_BOARD),
        "approvals" => Ok(repos::settings::VIEW_SCOPE_APPROVALS),
        "scheduler" => Ok(repos::settings::VIEW_SCOPE_SCHEDULER),
        _ => Err(IpcError::new(
            "view_scope.invalid_surface",
            format!("unknown surface: {surface}"),
        )),
    }
}

/// Reads the view scope preference for a surface. Returns "focused" or "all"
/// (default "all" when unset — backward compatible).
pub async fn impl_get_view_scope(state: &AppState, surface: String) -> Result<String, IpcError> {
    let key = view_scope_key(&surface)?;
    let path = state.db_path.clone();
    tokio::task::spawn_blocking(move || -> Result<String, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        Ok(repos::settings::get(&db.0, key)
            .map_err(|e| IpcError::new("settings.get_failed", e.to_string()))?
            .unwrap_or_else(|| "all".to_string()))
    })
    .await
    .map_err(|e| IpcError::new("settings.get_failed", e.to_string()))?
}

/// Persists the view scope preference and emits a `view_scope.changed` event.
pub async fn impl_set_view_scope(
    state: &AppState,
    surface: String,
    scope: String,
) -> Result<(), IpcError> {
    let key = view_scope_key(&surface)?;
    if scope != "focused" && scope != "all" {
        return Err(IpcError::new(
            "view_scope.invalid_scope",
            format!("unknown scope: {scope}"),
        ));
    }
    let path = state.db_path.clone();
    let surface_for_event = surface.clone();
    tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        let from = repos::settings::get(&db.0, key)
            .map_err(|e| IpcError::new("settings.get_failed", e.to_string()))?
            .unwrap_or_else(|| "all".to_string());
        repos::settings::set(&db.0, key, &scope)
            .map_err(|e| IpcError::new("settings.set_failed", e.to_string()))?;
        append_domain_event(
            &db.0,
            "view_scope.changed",
            serde_json::json!({ "surface": surface_for_event, "from": from, "to": scope }),
            now_ms(),
        )?;
        Ok(())
    })
    .await
    .map_err(|e| IpcError::new("settings.set_failed", e.to_string()))?
}

// ---------- steward ----------

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct StewardSessionDto {
    pub id: String,
    pub steward_id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub todo_list: Option<Vec<TodoItemDto>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_status: Option<StewardRunStatusDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StewardRunStatusStateDto {
    Idle,
    Running,
    AwaitingApproval,
    Failed,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct StewardRunStatusDto {
    pub state: StewardRunStatusStateDto,
    pub label: String,
}

impl From<nuomi_core::domain::StewardSession> for StewardSessionDto {
    fn from(s: nuomi_core::domain::StewardSession) -> Self {
        Self {
            id: s.id,
            steward_id: s.steward_id,
            title: s.title,
            goal: s.goal,
            created_at: s.created_at,
            updated_at: s.updated_at,
            todo_list: None,
            run_status: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum StewardReplyDto {
    Text {
        content: String,
    },
    ConfigProposal {
        proposal_id: String,
        diff: String,
        confirm_handle: String,
    },
    TaskDispatchPending {
        task_id: String,
        team_id: String,
        confirm_handle: String,
    },
    TeamProposalPending {
        proposal_id: String,
        confirm_handle: String,
    },
    ConversationMessagePending {
        pending_id: String,
        target_session_id: String,
        target_title: String,
        target_workspace_label: Option<String>,
        text: String,
        confirm_handle: String,
    },
    EvolutionAccepted {
        cycle_id: String,
        progress_subscribe_handle: String,
    },
    Clarify {
        candidates: Vec<StewardIntentDto>,
    },
    Refused {
        reason: String,
    },
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum StewardIntentDto {
    ConfigChange {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<String>,
        description: String,
    },
    Evolution {
        instruction: String,
    },
    Scheduling {
        description: String,
    },
    Diagnosis {
        question: String,
    },
    Freeform {
        message: String,
    },
}

impl From<nuomi_core::steward::intent::StewardIntent> for StewardIntentDto {
    fn from(i: nuomi_core::steward::intent::StewardIntent) -> Self {
        use nuomi_core::steward::intent::StewardIntent as I;
        match i {
            I::ConfigChange {
                target,
                description,
            } => Self::ConfigChange {
                target,
                description,
            },
            I::Evolution { instruction } => Self::Evolution { instruction },
            I::Scheduling { description } => Self::Scheduling { description },
            I::Diagnosis { question } => Self::Diagnosis { question },
            I::Freeform { message } => Self::Freeform { message },
        }
    }
}

impl From<nuomi_core::steward::kernel::StewardReply> for StewardReplyDto {
    fn from(r: nuomi_core::steward::kernel::StewardReply) -> Self {
        use nuomi_core::steward::kernel::StewardReply as R;
        match r {
            R::Text { content } => Self::Text { content },
            R::ConfigProposal {
                proposal_id,
                diff,
                confirm_handle,
            } => Self::ConfigProposal {
                proposal_id,
                diff,
                confirm_handle,
            },
            R::TaskDispatchPending {
                task_id,
                team_id,
                confirm_handle,
            } => Self::TaskDispatchPending {
                task_id,
                team_id,
                confirm_handle,
            },
            R::TeamProposalPending {
                proposal_id,
                confirm_handle,
            } => Self::TeamProposalPending {
                proposal_id,
                confirm_handle,
            },
            R::ConversationMessagePending(payload) => Self::ConversationMessagePending {
                pending_id: payload.pending_id,
                target_session_id: payload.target_session_id,
                target_title: payload.target_title,
                target_workspace_label: payload.target_workspace_label,
                text: payload.text,
                confirm_handle: payload.confirm_handle,
            },
            R::EvolutionAccepted {
                cycle_id,
                progress_subscribe_handle,
            } => Self::EvolutionAccepted {
                cycle_id,
                progress_subscribe_handle,
            },
            R::Clarify { candidates } => Self::Clarify {
                candidates: candidates.into_iter().map(Into::into).collect(),
            },
            R::Refused { reason } => Self::Refused { reason },
        }
    }
}

/// Steward message role — "user" or "steward".
#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "lowercase")]
pub enum StewardMessageRoleDto {
    User,
    Steward,
}

/// A persisted steward message for history recovery.
#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct StewardMessageDto {
    pub id: String,
    /// Event seq — the BTW anchor for this bubble.
    pub seq: i64,
    pub role: StewardMessageRoleDto,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply: Option<StewardReplyDto>,
    pub created_at: i64,
}

impl From<nuomi_core::steward::kernel::StewardMessage> for StewardMessageDto {
    fn from(m: nuomi_core::steward::kernel::StewardMessage) -> Self {
        use nuomi_core::steward::kernel::StewardMessageRole as R;
        Self {
            id: m.id,
            seq: m.seq,
            role: match m.role {
                R::User => StewardMessageRoleDto::User,
                R::Steward => StewardMessageRoleDto::Steward,
            },
            text: m.text,
            reply: m.reply.map(Into::into),
            created_at: m.created_at,
        }
    }
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct AppStateSnapshotDto {
    pub providers: Vec<ProviderSummaryDto>,
    pub roles: Vec<RoleSummaryDto>,
    pub teams: Vec<TeamSummaryDto>,
    pub agent_profiles: Vec<AgentProfileSummaryDto>,
    pub sessions: Vec<SessionSummaryDto>,
    pub recent_events: Vec<EventSummaryDto>,
    pub memory_entries: Vec<MemorySummaryDto>,
    pub prompt_versions: Vec<PromptVersionSummaryDto>,
    pub evolution_cycles: Vec<CycleSummaryDto>,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ProviderSummaryDto {
    pub id: String,
    pub name: String,
    pub protocol: String,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct RoleSummaryDto {
    pub id: String,
    pub name: String,
    pub builtin: bool,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct TeamSummaryDto {
    pub id: String,
    pub name: String,
    pub topology: String,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct AgentProfileSummaryDto {
    pub id: String,
    pub name: String,
    pub kind: String,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct SessionSummaryDto {
    pub id: String,
    pub title: String,
    pub kind: String,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct EventSummaryDto {
    pub id: i64,
    pub kind: String,
    pub aggregate_type: String,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct MemorySummaryDto {
    pub id: String,
    pub content: String,
    pub tags: Vec<String>,
    pub kind: String,
    pub user_profile: bool,
    pub role_id: Option<String>,
    pub source_session_id: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct MemoryEntryDto {
    pub id: String,
    pub content: String,
    pub source_session_id: Option<String>,
    pub tags: Vec<String>,
    pub kind: String,
    pub user_profile: bool,
    pub created_at: i64,
    pub updated_at: i64,
    pub role_id: Option<String>,
    /// Visibility scope (ADR-0048): global | project | session.
    pub scope: String,
    pub workspace_id: Option<String>,
    pub session_id: Option<String>,
}

impl From<nuomi_core::domain::MemoryEntry> for MemoryEntryDto {
    fn from(m: nuomi_core::domain::MemoryEntry) -> Self {
        Self {
            id: m.id,
            content: m.content,
            source_session_id: m.source_session_id,
            tags: m.tags,
            kind: m.kind,
            user_profile: m.user_profile,
            created_at: m.created_at,
            updated_at: m.updated_at,
            role_id: m.role_id,
            scope: m.scope.as_str().to_string(),
            workspace_id: m.workspace_id,
            session_id: m.session_id,
        }
    }
}

/// A pending memory-scope grant awaiting a human decision (ADR-0048 §3).
#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct MemoryGrantDto {
    pub id: String,
    pub kind: String,
    pub content: String,
    pub requested_by: String,
    pub status: String,
    pub target_workspace_id: Option<String>,
    pub origin_memory_id: Option<String>,
    pub created_at: i64,
    pub decided_by: Option<String>,
    pub decided_at: Option<i64>,
}

impl From<nuomi_core::domain::MemoryGrant> for MemoryGrantDto {
    fn from(g: nuomi_core::domain::MemoryGrant) -> Self {
        Self {
            id: g.id,
            kind: g.kind.as_str().to_string(),
            content: g.content,
            requested_by: g.requested_by,
            status: g.status.as_str().to_string(),
            target_workspace_id: g.target_workspace_id,
            origin_memory_id: g.origin_memory_id,
            created_at: g.created_at,
            decided_by: g.decided_by,
            decided_at: g.decided_at,
        }
    }
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct PromptVersionSummaryDto {
    pub id: String,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct CycleSummaryDto {
    pub id: String,
    pub phase: String,
    pub status: String,
}

impl From<nuomi_core::steward::snapshot::AppStateSnapshot> for AppStateSnapshotDto {
    fn from(s: nuomi_core::steward::snapshot::AppStateSnapshot) -> Self {
        Self {
            providers: s
                .providers
                .into_iter()
                .map(|p| ProviderSummaryDto {
                    id: p.id,
                    name: p.name,
                    protocol: p.protocol,
                })
                .collect(),
            roles: s
                .roles
                .into_iter()
                .map(|r| RoleSummaryDto {
                    id: r.id,
                    name: r.name,
                    builtin: r.builtin,
                })
                .collect(),
            teams: s
                .teams
                .into_iter()
                .map(|t| TeamSummaryDto {
                    id: t.id,
                    name: t.name,
                    topology: t.topology,
                })
                .collect(),
            agent_profiles: s
                .agent_profiles
                .into_iter()
                .map(|a| AgentProfileSummaryDto {
                    id: a.id,
                    name: a.name,
                    kind: a.kind,
                })
                .collect(),
            sessions: s
                .sessions
                .into_iter()
                .map(|s| SessionSummaryDto {
                    id: s.id,
                    title: s.title,
                    kind: s.kind,
                })
                .collect(),
            recent_events: s
                .recent_events
                .into_iter()
                .map(|e| EventSummaryDto {
                    id: e.id,
                    kind: e.kind,
                    aggregate_type: e.aggregate_type,
                })
                .collect(),
            memory_entries: s
                .memory_entries
                .into_iter()
                .map(|m| MemorySummaryDto {
                    id: m.id,
                    content: m.content,
                    tags: m.tags,
                    kind: m.kind,
                    user_profile: m.user_profile,
                    role_id: m.role_id,
                    source_session_id: m.source_session_id,
                    created_at: m.created_at,
                    updated_at: m.updated_at,
                })
                .collect(),
            prompt_versions: s
                .prompt_versions
                .into_iter()
                .map(|p| PromptVersionSummaryDto {
                    id: p.id,
                    status: p.status,
                })
                .collect(),
            evolution_cycles: s
                .evolution_cycles
                .into_iter()
                .map(|c| CycleSummaryDto {
                    id: c.id,
                    phase: c.phase,
                    status: c.status,
                })
                .collect(),
        }
    }
}

pub async fn impl_steward_create_session(
    state: &AppState,
    title: String,
) -> Result<StewardSessionDto, IpcError> {
    let ws_id = focused_workspace_id(&state.db_path).unwrap_or_default();
    let session =
        nuomi_core::steward::kernel::create_steward_session(state.db_path.clone(), &title, &ws_id)
            .await?;
    Ok(session.into())
}

pub async fn impl_steward_list_sessions(
    state: &AppState,
) -> Result<Vec<StewardSessionDto>, IpcError> {
    let ws_id = focused_workspace_id(&state.db_path).unwrap_or_default();
    let sessions =
        nuomi_core::steward::kernel::list_steward_sessions(state.db_path.clone(), &ws_id).await?;
    Ok(sessions.into_iter().map(Into::into).collect())
}

pub async fn impl_steward_ensure_singleton_session(
    state: &AppState,
) -> Result<StewardSessionDto, IpcError> {
    let ws_id = focused_workspace_id(&state.db_path).unwrap_or_default();
    let session =
        nuomi_core::steward::kernel::ensure_singleton_session(state.db_path.clone(), &ws_id)
            .await
            .map_err(|e| match e {
                nuomi_core::steward::StewardError::Store(msg) => {
                    IpcError::new("steward.store_unavailable", msg)
                }
                nuomi_core::steward::StewardError::NotFound { entity, id } => {
                    IpcError::new("steward.session_not_found", format!("{entity}#{id}"))
                }
                other => IpcError::new("steward.error", other.to_string()),
            })?;

    let mut dto: StewardSessionDto = session.into();
    enrich_steward_session_dto(&state.db_path, &mut dto).await;
    Ok(dto)
}

/// Best-effort enrichment of a `StewardSessionDto` with `todo_list` and `run_status`.
/// Fields are set to `None` on failure (non-blocking).
async fn enrich_steward_session_dto(db_path: &std::sync::Arc<str>, dto: &mut StewardSessionDto) {
    let session_id = dto.id.clone();
    let db_path = db_path.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<(Vec<TodoItemDto>, Option<StewardRunStatusDto>), nuomi_core::store::StoreError> {
        let db = nuomi_core::store::Db::open(&db_path)?;
        let conn = &db.0;

        // Read todos (best-effort)
        let todos = nuomi_core::store::repos::sessions::list_todos(conn, &session_id)
            .unwrap_or_default()
            .into_iter()
            .map(|t| TodoItemDto {
                id: t.id,
                description: t.description,
                completed: t.completed,
            })
            .collect::<Vec<_>>();

        // Derive run status (best-effort, degrades to Idle)
        let run_status = {
            let cycles = nuomi_core::store::repos::steward::list_cycles(conn, 1).unwrap_or_default();
            if let Some(cycle) = cycles.first() {
                use nuomi_core::domain::steward_enums::{CyclePhase, CycleStatus};
                use nuomi_core::steward::settings::StewardRunStatusState;
                let state = if cycle.status == CycleStatus::Running {
                    if cycle.phase == CyclePhase::Gate {
                        StewardRunStatusState::AwaitingApproval
                    } else {
                        StewardRunStatusState::Running
                    }
                } else if cycle.status == CycleStatus::Failed {
                    StewardRunStatusState::Failed
                } else {
                    StewardRunStatusState::Idle
                };
                let label = match state {
                    StewardRunStatusState::Idle => "idle",
                    StewardRunStatusState::Running => "running",
                    StewardRunStatusState::AwaitingApproval => "awaiting_approval",
                    StewardRunStatusState::Failed => "failed",
                }.to_string();
                Some(StewardRunStatusDto {
                    state: match state {
                        StewardRunStatusState::Idle => StewardRunStatusStateDto::Idle,
                        StewardRunStatusState::Running => StewardRunStatusStateDto::Running,
                        StewardRunStatusState::AwaitingApproval => StewardRunStatusStateDto::AwaitingApproval,
                        StewardRunStatusState::Failed => StewardRunStatusStateDto::Failed,
                    },
                    label,
                })
            } else {
                Some(StewardRunStatusDto {
                    state: StewardRunStatusStateDto::Idle,
                    label: "idle".into(),
                })
            }
        };

        Ok((todos, run_status))
    })
    .await;

    if let Ok(Ok((todos, run_status))) = result {
        dto.todo_list = Some(todos);
        dto.run_status = run_status;
    }
}

// ---------- steward settings ----------

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum BindingModeDto {
    None,
    Provider,
    Cli,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct SoulConfigDto {
    pub content: Option<String>,
    pub max_length: u32,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct BindingConfigDto {
    pub mode: BindingModeDto,
    pub provider_id: Option<String>,
    /// The model id pinned for the Provider binding (`params.model_id`);
    /// `None` means the provider's default/first model applies.
    pub model_id: Option<String>,
    pub agent_profile_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct MessageStatsDto {
    pub total: u64,
    pub cleared_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct StewardSettingsDto {
    pub soul: Option<SoulConfigDto>,
    pub binding: BindingConfigDto,
    pub run_status: StewardRunStatusDto,
    pub todo_list: Vec<TodoItemDto>,
    pub message_stats: MessageStatsDto,
}

/// The configured per-file steward attachment cap
/// (`steward_attachment_max_bytes`, default 10 MB) — the value the composer's
/// client-side pre-check mirrors (the backend save stays authoritative).
pub async fn impl_steward_get_attachment_limit(state: &AppState) -> Result<i64, IpcError> {
    let db_path = state.db_path.clone();
    tokio::task::spawn_blocking(move || -> Result<i64, IpcError> {
        let db = Db::open(&db_path)?;
        Ok(nuomi_core::steward::attachments::load_max_bytes(&db.0) as i64)
    })
    .await
    .map_err(join_err)?
}

pub async fn impl_steward_get_settings(
    state: &AppState,
    session_id: String,
) -> Result<StewardSettingsDto, IpcError> {
    let settings = nuomi_core::steward::settings::get_settings(state.db_path.clone(), &session_id)
        .await
        .map_err(|e| match e {
            nuomi_core::steward::settings::SettingsError::SessionNotFound(id) => {
                IpcError::new("steward.session_not_found", id)
            }
            nuomi_core::steward::settings::SettingsError::Store(msg) => {
                IpcError::new("steward.store_unavailable", msg)
            }
            other => IpcError::new("steward.error", other.to_string()),
        })?;

    Ok(StewardSettingsDto {
        soul: settings.soul.map(|s| SoulConfigDto {
            content: s.content,
            max_length: s.max_length,
        }),
        binding: BindingConfigDto {
            mode: match settings.binding.mode {
                nuomi_core::steward::settings::BindingMode::None => BindingModeDto::None,
                nuomi_core::steward::settings::BindingMode::Provider => BindingModeDto::Provider,
                nuomi_core::steward::settings::BindingMode::Cli => BindingModeDto::Cli,
            },
            provider_id: settings.binding.provider_id,
            model_id: settings.binding.model_id,
            agent_profile_id: settings.binding.agent_profile_id,
        },
        run_status: StewardRunStatusDto {
            state: match settings.run_status.state {
                nuomi_core::steward::settings::StewardRunStatusState::Idle => {
                    StewardRunStatusStateDto::Idle
                }
                nuomi_core::steward::settings::StewardRunStatusState::Running => {
                    StewardRunStatusStateDto::Running
                }
                nuomi_core::steward::settings::StewardRunStatusState::AwaitingApproval => {
                    StewardRunStatusStateDto::AwaitingApproval
                }
                nuomi_core::steward::settings::StewardRunStatusState::Failed => {
                    StewardRunStatusStateDto::Failed
                }
            },
            label: settings.run_status.label,
        },
        todo_list: settings
            .todo_list
            .into_iter()
            .map(|t| TodoItemDto {
                id: t.id,
                description: t.description,
                completed: t.completed,
            })
            .collect(),
        message_stats: MessageStatsDto {
            total: settings.message_stats.total,
            cleared_at: settings.message_stats.cleared_at,
        },
    })
}

pub async fn impl_steward_update_soul(
    state: &AppState,
    session_id: String,
    content: String,
) -> Result<(), IpcError> {
    nuomi_core::steward::settings::update_soul(state.db_path.clone(), &session_id, &content)
        .await
        .map_err(|e| match e {
            nuomi_core::steward::settings::SettingsError::SoulTooLong(len) => IpcError::new(
                "steward.soul_too_long",
                format!("content length {len} exceeds max"),
            ),
            nuomi_core::steward::settings::SettingsError::SessionNotFound(id) => {
                IpcError::new("steward.session_not_found", id)
            }
            nuomi_core::steward::settings::SettingsError::Store(msg) => {
                IpcError::new("steward.store_unavailable", msg)
            }
            other => IpcError::new("steward.error", other.to_string()),
        })?;
    Ok(())
}

pub async fn impl_steward_update_binding(
    state: &AppState,
    session_id: String,
    mode: BindingModeDto,
    provider_id: Option<String>,
    model_id: Option<String>,
    agent_profile_id: Option<String>,
) -> Result<(), IpcError> {
    // ADR-0049 K13: verify the stored credential is actually readable before
    // saving a Provider binding (a stale keyring_ref passes the syntactic
    // check in core but fails with NoCredential at run time).
    if let BindingModeDto::Provider = &mode {
        if let Some(pid) = provider_id.as_deref() {
            let path = state.db_path.clone();
            let pid = pid.to_string();
            let provider =
                tokio::task::spawn_blocking(move || -> Result<Option<ProviderConfig>, IpcError> {
                    let db = Db::open(&path)?;
                    migrations::run(&db.0)?;
                    match repos::providers::get_provider(&db.0, &pid) {
                        Ok(row) => Ok(Some(row)),
                        Err(StoreError::NotFound { .. }) => Ok(None),
                        Err(e) => Err(e.into()),
                    }
                })
                .await??;
            if let Some(row) = provider {
                let settings =
                    nuomi_core::domain::entities::ProviderSettings::from_params(&row.params);
                if settings.auth_mode != nuomi_core::domain::AuthMode::None {
                    if let Some(reference) = row.keyring_ref.as_deref() {
                        if state.secrets.get(reference).await.is_err() {
                            return Err(IpcError::new(
                                "steward.binding_unusable",
                                format!(
                                    "provider#{} API key is not readable from the keyring",
                                    row.id
                                ),
                            ));
                        }
                    }
                }
            }
        }
    }
    let core_mode = match mode {
        BindingModeDto::None => nuomi_core::steward::settings::BindingMode::None,
        BindingModeDto::Provider => nuomi_core::steward::settings::BindingMode::Provider,
        BindingModeDto::Cli => nuomi_core::steward::settings::BindingMode::Cli,
    };
    nuomi_core::steward::settings::update_binding(
        state.db_path.clone(),
        &session_id,
        core_mode,
        provider_id.as_deref(),
        model_id.as_deref(),
        agent_profile_id.as_deref(),
    )
    .await
    .map_err(|e| match e {
        nuomi_core::steward::settings::SettingsError::BindingTargetNotFound(msg) => {
            IpcError::new("steward.binding_target_not_found", msg)
        }
        nuomi_core::steward::settings::SettingsError::BindingUnusable(msg) => {
            IpcError::new("steward.binding_unusable", msg)
        }
        nuomi_core::steward::settings::SettingsError::SessionNotFound(id) => {
            IpcError::new("steward.session_not_found", id)
        }
        nuomi_core::steward::settings::SettingsError::Store(msg) => {
            IpcError::new("steward.store_unavailable", msg)
        }
        other => IpcError::new("steward.error", other.to_string()),
    })?;
    Ok(())
}

pub async fn impl_steward_clear_messages(
    state: &AppState,
    session_id: String,
) -> Result<(), IpcError> {
    nuomi_core::steward::settings::clear_messages(state.db_path.clone(), &session_id)
        .await
        .map_err(|e| match e {
            nuomi_core::steward::settings::SettingsError::SessionNotFound(id) => {
                IpcError::new("steward.session_not_found", id)
            }
            nuomi_core::steward::settings::SettingsError::Store(msg) => {
                IpcError::new("steward.store_unavailable", msg)
            }
            other => IpcError::new("steward.error", other.to_string()),
        })?;
    Ok(())
}

pub async fn impl_steward_batch_delete_messages(
    state: &AppState,
    session_id: String,
    message_ids: Vec<String>,
) -> Result<(), IpcError> {
    nuomi_core::steward::settings::batch_delete_messages(
        state.db_path.clone(),
        &session_id,
        &message_ids,
    )
    .await
    .map_err(|e| match e {
        nuomi_core::steward::settings::SettingsError::SessionNotFound(id) => {
            IpcError::new("steward.session_not_found", id)
        }
        nuomi_core::steward::settings::SettingsError::Store(msg) => {
            IpcError::new("steward.store_unavailable", msg)
        }
        other => IpcError::new("steward.error", other.to_string()),
    })?;
    Ok(())
}

pub async fn impl_steward_list_session_messages(
    state: &AppState,
    session_id: String,
    limit: u32,
) -> Result<Vec<StewardMessageDto>, IpcError> {
    let messages = nuomi_core::steward::kernel::list_session_messages(
        state.db_path.clone(),
        &session_id,
        limit,
    )
    .await
    .map_err(|e| match e {
        nuomi_core::steward::StewardError::NotFound { entity, id } => {
            IpcError::new("steward.session_not_found", format!("{entity}#{id}"))
        }
        nuomi_core::steward::StewardError::Store(msg) => {
            IpcError::new("steward.store_unavailable", msg)
        }
        other => IpcError::new("steward.error", other.to_string()),
    })?;
    Ok(messages.into_iter().map(Into::into).collect())
}

pub async fn impl_steward_send_message(
    state: &AppState,
    session_id: String,
    text: String,
    attachment_ids: Option<Vec<String>>,
) -> Result<StewardReplyDto, IpcError> {
    // Streaming deltas flow to the frontend over the event bridge
    // (`steward.delta` on `event://session/{id}`) while this call runs; the
    // returned reply is the authoritative conclusion (design §2.2.2-A1).
    // Attachments are validated and assembled inside the kernel (task 4.3,
    // design §2.1.3.2): an unusable attachment aborts the send naming the
    // file (`steward.attachment_invalid`).
    let attachment_ids = attachment_ids.unwrap_or_default();
    let ws_id = focused_workspace_id(&state.db_path).unwrap_or_default();
    let ws_root = state.current_workspace();
    let bus = state.kernel.context().bus();
    let reply = nuomi_core::steward::kernel::handle_message(
        state.db_path.clone(),
        state.secrets.clone(),
        &session_id,
        &text,
        &ws_id,
        Some(ws_root),
        &attachment_ids,
        Some(bus),
    )
    .await
    .map_err(|e| match e {
        nuomi_core::steward::StewardError::AttachmentInvalid { name, reason } => IpcError::new(
            "steward.attachment_invalid",
            format!("附件 {name}不可用：{reason}，请移除后重试"),
        ),
        other => IpcError::new("steward.error", other.to_string()),
    })?;
    Ok(reply.into())
}

// ---------- steward attachments ----------

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct StewardAttachmentDto {
    pub id: String,
    pub session_id: String,
    pub seq: Option<i64>,
    pub kind: String,
    pub name: String,
    pub mime: String,
    pub rel_path: String,
    pub size_bytes: i64,
    pub sha256: String,
    pub created_at: i64,
}

impl From<nuomi_core::domain::Attachment> for StewardAttachmentDto {
    fn from(a: nuomi_core::domain::Attachment) -> Self {
        Self {
            id: a.id,
            session_id: a.session_id,
            seq: a.seq,
            kind: a.kind.as_str().to_string(),
            name: a.name,
            mime: a.mime,
            rel_path: a.rel_path,
            size_bytes: a.size_bytes,
            sha256: a.sha256,
            created_at: a.created_at,
        }
    }
}

pub async fn impl_steward_save_attachment(
    state: &AppState,
    session_id: String,
    name: String,
    mime: String,
    base64: String,
) -> Result<StewardAttachmentDto, IpcError> {
    use base64::Engine;
    // Session ids are generated by `domain::new_id` — anything else is a
    // forged id, and it lands in a filesystem path below.
    if !is_safe_path_segment(&session_id) {
        return Err(IpcError::new(
            "steward.attachment_session_invalid",
            format!("附件 {name} 的会话 id 非法"),
        ));
    }
    // Absolute pre-decode guard (25 MB base64 budget, mirroring the chat
    // composer): a huge payload must never be decoded into memory even when
    // `steward_attachment_max_bytes` is configured higher.
    if base64.len() > MAX_ATTACHMENT_BASE64_LEN {
        return Err(IpcError::new(
            "steward.attachment_too_large",
            format!("附件 {name} 超过 {} 字节上限", MAX_ATTACHMENT_BYTES),
        ));
    }
    let data = base64::engine::general_purpose::STANDARD
        .decode(&base64)
        .map_err(|e| IpcError::new("steward.attachment_invalid_base64", e.to_string()))?;
    let ws = state.current_workspace();
    let attachment = nuomi_core::steward::attachments::save_steward_attachment(
        state.db_path.clone(),
        ws,
        &session_id,
        &name,
        &mime,
        data,
    )
    .await
    .map_err(|e| match e {
        nuomi_core::steward::attachments::StewardAttachmentError::MimeRejected { .. } => {
            IpcError::new("steward.attachment_mime_rejected", e.to_string())
        }
        nuomi_core::steward::attachments::StewardAttachmentError::TooLarge { .. } => {
            IpcError::new("steward.attachment_too_large", e.to_string())
        }
        nuomi_core::steward::attachments::StewardAttachmentError::Empty { .. } => {
            IpcError::new("steward.attachment_empty", e.to_string())
        }
        nuomi_core::steward::attachments::StewardAttachmentError::SessionInvalid { .. } => {
            IpcError::new("steward.attachment_session_invalid", e.to_string())
        }
        nuomi_core::steward::attachments::StewardAttachmentError::Store(msg) => {
            IpcError::new("steward.store_unavailable", msg)
        }
        nuomi_core::steward::attachments::StewardAttachmentError::Io(msg) => {
            IpcError::new("steward.error", msg)
        }
    })?;
    Ok(attachment.into())
}

// ---------- steward context usage (task 4.5, design §2.2.2-A3) ----------

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct StewardContextUsageSectionDto {
    /// `SystemPrompt` | `History` | `ToolResults`.
    pub name: String,
    pub tokens: i64,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct StewardPruneRecordDto {
    pub occurred_at: i64,
    pub budget_tokens: i64,
    pub approx_tokens: i64,
    pub duplicates_collapsed: i64,
    pub results_summarized: i64,
    pub folded_messages: i64,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct StewardContextUsageDto {
    pub sections: Vec<StewardContextUsageSectionDto>,
    pub total_tokens: i64,
    pub budget_tokens: i64,
    pub prune_records: Vec<StewardPruneRecordDto>,
    /// Provider-reported prompt-cache hit ratio (ADR-0043); `null` until the
    /// first LLM usage event for this session.
    pub cache_hit_ratio: Option<f64>,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub cache_sampled_calls: i64,
}

pub async fn impl_steward_get_context_usage(
    state: &AppState,
    session_id: String,
) -> Result<StewardContextUsageDto, IpcError> {
    let usage =
        nuomi_core::steward::context_usage::get_context_usage(state.db_path.clone(), &session_id)
            .await
            .map_err(|e| match e {
                nuomi_core::steward::StewardError::NotFound { entity, id } => {
                    IpcError::new("steward.session_not_found", format!("{entity}#{id}"))
                }
                nuomi_core::steward::StewardError::Store(msg) => {
                    IpcError::new("steward.store_unavailable", msg)
                }
                other => IpcError::new("steward.error", other.to_string()),
            })?;
    Ok(StewardContextUsageDto {
        sections: usage
            .sections
            .into_iter()
            .map(|s| StewardContextUsageSectionDto {
                name: s.name,
                tokens: s.tokens,
            })
            .collect(),
        total_tokens: usage.total_tokens,
        budget_tokens: usage.budget_tokens,
        prune_records: usage
            .prune_records
            .into_iter()
            .map(|r| StewardPruneRecordDto {
                occurred_at: r.occurred_at,
                budget_tokens: r.budget_tokens,
                approx_tokens: r.approx_tokens,
                duplicates_collapsed: r.duplicates_collapsed,
                results_summarized: r.results_summarized,
                folded_messages: r.folded_messages,
            })
            .collect(),
        cache_hit_ratio: usage.cache_hit_ratio,
        cache_read_tokens: usage.cache_read_tokens,
        cache_write_tokens: usage.cache_write_tokens,
        cache_sampled_calls: usage.cache_sampled_calls,
    })
}

// ---------- steward prompt optimizer (task 4.7, design §2.2.2-A4) ----------

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct StewardPromptOptimizeResultDto {
    pub optimized: String,
}

pub async fn impl_steward_optimize_prompt(
    state: &AppState,
    session_id: String,
    draft: String,
) -> Result<StewardPromptOptimizeResultDto, IpcError> {
    let optimized = nuomi_core::steward::prompt_optimizer::optimize_prompt(
        state.db_path.clone(),
        state.secrets.clone(),
        &session_id,
        &draft,
    )
    .await
    .map_err(|e| match e {
        nuomi_core::steward::prompt_optimizer::OptimizeError::Timeout => {
            IpcError::new("steward.optimize_timeout", e.to_string())
        }
        nuomi_core::steward::prompt_optimizer::OptimizeError::Failed(msg) => {
            IpcError::new("steward.optimize_failed", msg)
        }
        // Steward-chat optimize keeps the steward-scoped code family; the
        // binding nudge surfaces identically to the session-generic path.
        nuomi_core::steward::prompt_optimizer::OptimizeError::StewardUnbound => {
            IpcError::new("steward.optimize_unbound", e.to_string())
        }
        nuomi_core::steward::prompt_optimizer::OptimizeError::Binding(err) => {
            IpcError::with_details(err.code(), err.to_string(), err.details())
        }
    })?;
    Ok(StewardPromptOptimizeResultDto { optimized })
}

// ---------- session-generic composer services (composer alignment) ----------
// Works for every conversation surface: ordinary RoleAgent chats, group
// chats, and the steward chat (steward sessions keep their established
// semantics via delegation inside nuomi-core).

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ContextUsageSectionDto {
    pub name: String,
    pub tokens: i64,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct PruneRecordDto {
    pub occurred_at: i64,
    pub budget_tokens: i64,
    pub approx_tokens: i64,
    pub duplicates_collapsed: i64,
    pub results_summarized: i64,
    pub folded_messages: i64,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ContextUsageDto {
    pub sections: Vec<ContextUsageSectionDto>,
    pub total_tokens: i64,
    pub budget_tokens: i64,
    pub prune_records: Vec<PruneRecordDto>,
    /// Provider-reported prompt-cache hit ratio (ADR-0043); `null` for
    /// sessions without reported LLM usage yet.
    pub cache_hit_ratio: Option<f64>,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub cache_sampled_calls: i64,
}

pub async fn impl_get_context_usage(
    state: &AppState,
    session_id: String,
) -> Result<ContextUsageDto, IpcError> {
    let usage = nuomi_core::services::get_session_context_usage(state.db_path.clone(), &session_id)
        .await
        .map_err(|e| match e {
            nuomi_core::services::SessionContextError::NotFound(id) => {
                IpcError::new("session.not_found", id)
            }
            nuomi_core::services::SessionContextError::Store(msg) => {
                IpcError::new("session.store_unavailable", msg)
            }
        })?;
    Ok(ContextUsageDto {
        sections: usage
            .sections
            .into_iter()
            .map(|s| ContextUsageSectionDto {
                name: s.name,
                tokens: s.tokens,
            })
            .collect(),
        total_tokens: usage.total_tokens,
        budget_tokens: usage.budget_tokens,
        prune_records: usage
            .prune_records
            .into_iter()
            .map(|r| PruneRecordDto {
                occurred_at: r.occurred_at,
                budget_tokens: r.budget_tokens,
                approx_tokens: r.approx_tokens,
                duplicates_collapsed: r.duplicates_collapsed,
                results_summarized: r.results_summarized,
                folded_messages: r.folded_messages,
            })
            .collect(),
        cache_hit_ratio: usage.cache_hit_ratio,
        cache_read_tokens: usage.cache_read_tokens,
        cache_write_tokens: usage.cache_write_tokens,
        cache_sampled_calls: usage.cache_sampled_calls,
    })
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct PromptOptimizeResultDto {
    pub optimized: String,
}

pub async fn impl_optimize_prompt(
    state: &AppState,
    session_id: String,
    draft: String,
) -> Result<PromptOptimizeResultDto, IpcError> {
    let cwd = Some(state.current_workspace());
    let optimized = nuomi_core::services::optimize_session_prompt(
        state.db_path.clone(),
        state.secrets.clone(),
        cwd,
        &session_id,
        &draft,
    )
    .await
    .map_err(|e| match e {
        nuomi_core::steward::prompt_optimizer::OptimizeError::Timeout => {
            IpcError::new("prompt.optimize_timeout", e.to_string())
        }
        nuomi_core::steward::prompt_optimizer::OptimizeError::Failed(msg) => {
            IpcError::new("prompt.optimize_failed", msg)
        }
        // chat_rich_bind 5.6.1-3 (D9): stable code the frontend routes to
        // the "bind the steward agent first" guidance.
        nuomi_core::steward::prompt_optimizer::OptimizeError::StewardUnbound => {
            IpcError::new("prompt.steward_unbound", e.to_string())
        }
        nuomi_core::steward::prompt_optimizer::OptimizeError::Binding(err) => {
            IpcError::with_details(err.code(), err.to_string(), err.details())
        }
    })?;
    Ok(PromptOptimizeResultDto { optimized })
}

pub async fn impl_steward_get_app_snapshot(
    state: &AppState,
) -> Result<AppStateSnapshotDto, IpcError> {
    let ws_id = focused_workspace_id(&state.db_path).unwrap_or_default();
    // Snapshot for the intent hint: no session binding at this call site.
    let snapshot = nuomi_core::steward::snapshot::read(state.db_path.clone(), &ws_id, None).await?;
    Ok(snapshot.into())
}

// ---------- steward config change ----------

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ConfigTargetInput {
    pub target_type: String,
    pub target_id: String,
}

impl TryFrom<ConfigTargetInput> for nuomi_core::steward::config_change::ConfigTarget {
    type Error = IpcError;
    fn try_from(input: ConfigTargetInput) -> Result<Self, Self::Error> {
        match input.target_type.as_str() {
            "provider" => Ok(Self::Provider {
                id: input.target_id,
            }),
            "role" => Ok(Self::Role {
                id: input.target_id,
            }),
            "team" => Ok(Self::Team {
                id: input.target_id,
            }),
            "agent_profile" => Ok(Self::AgentProfile {
                id: input.target_id,
            }),
            _ => Err(IpcError::new(
                "steward.invalid_target",
                format!("unknown target_type: {}", input.target_type),
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ConfigProposalDto {
    pub proposal_id: String,
    pub target_type: String,
    pub target_id: String,
    pub diff_preview: String,
    pub created_at: i64,
}

impl From<nuomi_core::steward::config_change::ConfigChangeProposal> for ConfigProposalDto {
    fn from(p: nuomi_core::steward::config_change::ConfigChangeProposal) -> Self {
        Self {
            proposal_id: p.proposal_id,
            target_type: p.target_type,
            target_id: p.target_id,
            diff_preview: p.diff_preview,
            created_at: p.created_at,
        }
    }
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ConfigChangeResultDto {
    pub proposal_id: String,
    pub snapshot_id: String,
    pub target_type: String,
    pub target_id: String,
}

impl From<nuomi_core::steward::config_change::ConfigChangeResult> for ConfigChangeResultDto {
    fn from(r: nuomi_core::steward::config_change::ConfigChangeResult) -> Self {
        Self {
            proposal_id: r.proposal_id,
            snapshot_id: r.snapshot_id,
            target_type: r.target_type,
            target_id: r.target_id,
        }
    }
}

pub async fn impl_steward_propose_config_change(
    state: &AppState,
    target: ConfigTargetInput,
    intent: String,
) -> Result<ConfigProposalDto, IpcError> {
    let target: nuomi_core::steward::config_change::ConfigTarget = target.try_into()?;
    let proposal =
        nuomi_core::steward::config_change::propose(state.db_path.clone(), target, &intent).await?;
    Ok(proposal.into())
}

pub async fn impl_steward_confirm_config_change(
    state: &AppState,
    proposal_id: String,
) -> Result<ConfigChangeResultDto, IpcError> {
    // With-event variant: confirmation must also record the
    // `steward.config_confirmed` audit event (spec 5.1.1-3a).
    let result = nuomi_core::steward::config_change::confirm_config_change_with_event(
        state.db_path.clone(),
        &proposal_id,
    )
    .await?;
    Ok(result.into())
}

pub async fn impl_steward_cancel_config_change(
    state: &AppState,
    session_id: String,
    proposal_id: String,
) -> Result<(), IpcError> {
    nuomi_core::steward::config_change::cancel_config_change_with_event(
        state.db_path.clone(),
        &session_id,
        &proposal_id,
    )
    .await?;
    Ok(())
}

pub async fn impl_steward_rollback_config_change(
    state: &AppState,
    snapshot_id: String,
) -> Result<(), IpcError> {
    nuomi_core::steward::config_change::rollback_config_change(state.db_path.clone(), &snapshot_id)
        .await?;
    Ok(())
}

// ---------- steward dev team ----------

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct DevTeamDto {
    pub team_id: String,
    pub steward_id: String,
    pub created_at: i64,
    pub bindings: Vec<DevRoleBindingDto>,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct DevRoleBindingDto {
    pub role_kind: String,
    pub agent_kind: String,
    pub agent_ref_id: String,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct DevRoleBindingInput {
    pub role_kind: String,
    pub agent_kind: String,
    pub agent_ref_id: String,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct EvolutionTaskDto {
    pub id: String,
    pub cycle_id: String,
    pub phase: String,
    pub dev_role: String,
    pub depends_on: Vec<String>,
    pub status: String,
    pub acceptance_criteria: String,
    pub trigger_source: String,
    pub created_at: i64,
    pub updated_at: i64,
}

pub async fn impl_steward_get_dev_team(state: &AppState) -> Result<DevTeamDto, IpcError> {
    let result = nuomi_core::steward::dev_team::get_dev_team(state.db_path.clone()).await?;
    Ok(DevTeamDto {
        team_id: result.team.id,
        steward_id: result.team.steward_id,
        created_at: result.team.created_at,
        bindings: result
            .bindings
            .into_iter()
            .map(|b| DevRoleBindingDto {
                role_kind: b.role_kind.as_str().into(),
                agent_kind: b.agent_kind.as_str().into(),
                agent_ref_id: b.agent_ref_id,
                updated_at: b.updated_at,
            })
            .collect(),
    })
}

pub async fn impl_steward_set_dev_role_binding(
    state: &AppState,
    binding: DevRoleBindingInput,
) -> Result<(), IpcError> {
    let role_kind = parse_dev_role_kind(&binding.role_kind)?;
    let agent_kind = parse_agent_ref_kind(&binding.agent_kind)?;
    let dev_binding = nuomi_core::domain::DevRoleBinding {
        role_kind,
        agent_kind,
        agent_ref_id: binding.agent_ref_id,
        updated_at: nuomi_core::domain::now_ms(),
    };
    nuomi_core::steward::dev_team::set_dev_role_binding(
        state.db_path.clone(),
        role_kind,
        dev_binding,
    )
    .await?;
    Ok(())
}

pub async fn impl_steward_list_cycle_tasks(
    state: &AppState,
    cycle_id: String,
) -> Result<Vec<EvolutionTaskDto>, IpcError> {
    let db_path = state.db_path.clone();
    let tasks = tokio::task::spawn_blocking(
        move || -> Result<Vec<nuomi_core::domain::EvolutionTask>, IpcError> {
            let db = Db::open(&db_path)?;
            migrations::run(&db.0)?;
            let tasks = repos::steward::list_tasks_by_cycle(&db.0, &cycle_id)?;
            Ok(tasks)
        },
    )
    .await??;
    Ok(tasks
        .into_iter()
        .map(|t| EvolutionTaskDto {
            id: t.id,
            cycle_id: t.cycle_id,
            phase: t.phase.as_str().into(),
            dev_role: t.dev_role.as_str().into(),
            depends_on: t.depends_on,
            status: t.status.as_str().into(),
            acceptance_criteria: t.acceptance_criteria,
            trigger_source: t.trigger_source,
            created_at: t.created_at,
            updated_at: t.updated_at,
        })
        .collect())
}

fn parse_dev_role_kind(s: &str) -> Result<nuomi_core::domain::DevRoleKind, IpcError> {
    nuomi_core::domain::DevRoleKind::parse(s).ok_or_else(|| {
        IpcError::new(
            "steward.invalid_role_kind",
            format!("unknown role_kind: {s}"),
        )
    })
}

fn parse_agent_ref_kind(s: &str) -> Result<nuomi_core::domain::AgentRefKind, IpcError> {
    match s {
        "cli" => Ok(nuomi_core::domain::AgentRefKind::Cli),
        "role" => Ok(nuomi_core::domain::AgentRefKind::Role),
        _ => Err(IpcError::new(
            "steward.invalid_agent_kind",
            format!("unknown agent_kind: {s}"),
        )),
    }
}

// ---------- steward cleanse ----------

#[derive(Debug, Clone, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct CleanseScopeInput {
    pub time_range: [i64; 2],
    #[serde(default)]
    pub include_kinds: Vec<String>,
    #[serde(default)]
    pub include_memory_kinds: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct CleanseRulesInput {
    pub redact_patterns: Vec<RedactPatternInput>,
    pub aggregation: AggregationConfigInput,
}

#[derive(Debug, Clone, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct RedactPatternInput {
    pub pattern: String,
    pub replacement: String,
}

#[derive(Debug, Clone, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct AggregationConfigInput {
    #[serde(default = "default_batch_size_ts")]
    pub batch_size: usize,
    #[serde(default = "default_true_ts")]
    pub by_session: bool,
    #[serde(default = "default_true_ts")]
    pub by_behavior: bool,
    #[serde(default = "default_true_ts")]
    pub by_time_window: bool,
}

fn default_batch_size_ts() -> usize {
    5000
}
fn default_true_ts() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct CleanseReportDto {
    pub pool_id: String,
    pub input_count: usize,
    pub output_count: usize,
    pub duration_ms: i64,
    pub uncovered_kinds: Vec<String>,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct EvolutionDataPoolDto {
    pub id: String,
    pub created_at: i64,
}

pub async fn impl_steward_cleanse_data(
    state: &AppState,
    scope: CleanseScopeInput,
    rules: CleanseRulesInput,
) -> Result<CleanseReportDto, IpcError> {
    let scope = nuomi_core::steward::cleanse::CleanseScope {
        time_range: (scope.time_range[0], scope.time_range[1]),
        include_kinds: scope.include_kinds,
        include_memory_kinds: scope.include_memory_kinds,
    };
    let rules = nuomi_core::steward::cleanse::CleanseRules {
        redact_patterns: rules
            .redact_patterns
            .into_iter()
            .map(|p| nuomi_core::steward::cleanse::RedactPattern {
                pattern: p.pattern,
                replacement: p.replacement,
            })
            .collect(),
        aggregation: nuomi_core::steward::cleanse::AggregationConfig {
            batch_size: rules.aggregation.batch_size,
            by_session: rules.aggregation.by_session,
            by_behavior: rules.aggregation.by_behavior,
            by_time_window: rules.aggregation.by_time_window,
        },
    };
    let cleanser = nuomi_core::steward::cleanse::DefaultCleanser;
    let report = nuomi_core::steward::cleanse::DataCleanser::cleanse(
        &cleanser,
        state.db_path.clone(),
        &scope,
        &rules,
    )
    .await
    .map_err(|e| IpcError::new("steward.cleanse_failed", e.to_string()))?;
    Ok(CleanseReportDto {
        pool_id: report.pool_id,
        input_count: report.input_count,
        output_count: report.output_count,
        duration_ms: report.duration_ms,
        uncovered_kinds: report.uncovered_kinds,
    })
}

pub async fn impl_steward_list_data_pools(
    state: &AppState,
) -> Result<Vec<EvolutionDataPoolDto>, IpcError> {
    let db_path = state.db_path.clone();
    let pools = tokio::task::spawn_blocking(
        move || -> Result<Vec<nuomi_core::domain::EvolutionDataPool>, IpcError> {
            let db = Db::open(&db_path)?;
            migrations::run(&db.0)?;
            let pools = repos::steward::list_data_pools(&db.0, 100)?;
            Ok(pools)
        },
    )
    .await??;
    Ok(pools
        .into_iter()
        .map(|p| EvolutionDataPoolDto {
            id: p.id,
            created_at: p.created_at,
        })
        .collect())
}

// ---------- steward evolution cycle ----------

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct EvolutionCycleDto {
    pub id: String,
    pub trigger_source: String,
    pub trigger_context: String,
    pub phase: String,
    pub status: String,
    pub created_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<i64>,
}

impl From<nuomi_core::domain::EvolutionCycle> for EvolutionCycleDto {
    fn from(c: nuomi_core::domain::EvolutionCycle) -> Self {
        Self {
            id: c.id,
            trigger_source: c.trigger_source.as_str().into(),
            trigger_context: c.trigger_context,
            phase: c.phase.as_str().into(),
            status: c.status.as_str().into(),
            created_at: c.created_at,
            ended_at: c.ended_at,
        }
    }
}

impl From<nuomi_core::domain::EvolutionTask> for EvolutionTaskDto {
    fn from(t: nuomi_core::domain::EvolutionTask) -> Self {
        Self {
            id: t.id,
            cycle_id: t.cycle_id,
            phase: t.phase.as_str().into(),
            dev_role: t.dev_role.as_str().into(),
            depends_on: t.depends_on,
            status: t.status.as_str().into(),
            acceptance_criteria: t.acceptance_criteria,
            trigger_source: t.trigger_source,
            created_at: t.created_at,
            updated_at: t.updated_at,
        }
    }
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct EvolutionArtifactDto {
    pub id: String,
    pub task_id: String,
    pub produced_by_role: String,
    pub artifact_type: String,
    pub content: serde_json::Value,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollback_plan: Option<serde_json::Value>,
    pub created_at: i64,
}

impl From<nuomi_core::domain::EvolutionArtifact> for EvolutionArtifactDto {
    fn from(a: nuomi_core::domain::EvolutionArtifact) -> Self {
        Self {
            id: a.id,
            task_id: a.task_id,
            produced_by_role: a.produced_by_role,
            artifact_type: a.artifact_type.as_str().into(),
            content: a.content,
            status: a.status.as_str().into(),
            diff_preview: a.diff_preview,
            rollback_plan: a.rollback_plan,
            created_at: a.created_at,
        }
    }
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct CycleDetailDto {
    pub cycle: EvolutionCycleDto,
    pub tasks: Vec<EvolutionTaskDto>,
    pub artifacts: Vec<EvolutionArtifactDto>,
}

impl From<nuomi_core::steward::cycle::CycleDetail> for CycleDetailDto {
    fn from(d: nuomi_core::steward::cycle::CycleDetail) -> Self {
        Self {
            cycle: d.cycle.into(),
            tasks: d.tasks.into_iter().map(Into::into).collect(),
            artifacts: d.artifacts.into_iter().map(Into::into).collect(),
        }
    }
}

pub async fn impl_steward_trigger_evolution(
    state: &AppState,
    instruction: String,
) -> Result<EvolutionCycleDto, IpcError> {
    let bus = state.kernel.context().bus();
    let trigger = nuomi_core::steward::cycle::EvolutionTrigger::UserExplicit {
        session_id: String::new(),
        instruction,
    };
    let cycle = nuomi_core::steward::cycle::trigger_evolution(
        state.db_path.clone(),
        state.secrets.clone(),
        trigger,
        Some(bus),
    )
    .await?;
    Ok(cycle.into())
}

pub async fn impl_steward_list_cycles(
    state: &AppState,
    status: Option<String>,
) -> Result<Vec<EvolutionCycleDto>, IpcError> {
    let status_filter = match status.as_deref() {
        Some("running") => Some(nuomi_core::domain::CycleStatus::Running),
        Some("completed") => Some(nuomi_core::domain::CycleStatus::Completed),
        Some("cancelled") => Some(nuomi_core::domain::CycleStatus::Cancelled),
        Some("failed") => Some(nuomi_core::domain::CycleStatus::Failed),
        _ => None,
    };
    let cycles =
        nuomi_core::steward::cycle::list_cycles(state.db_path.clone(), status_filter, 100).await?;
    Ok(cycles.into_iter().map(Into::into).collect())
}

pub async fn impl_steward_get_cycle(
    state: &AppState,
    cycle_id: String,
) -> Result<CycleDetailDto, IpcError> {
    let detail = nuomi_core::steward::cycle::get_cycle(state.db_path.clone(), &cycle_id).await?;
    Ok(detail.into())
}

pub async fn impl_steward_cancel_cycle(state: &AppState, cycle_id: String) -> Result<(), IpcError> {
    nuomi_core::steward::cycle::cancel_cycle(state.db_path.clone(), &cycle_id).await?;
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct GateDecisionDto {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feedback: Option<String>,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ResolveOutcomeDto {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollback_handle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl From<nuomi_core::steward::gate::ResolveOutcome> for ResolveOutcomeDto {
    fn from(o: nuomi_core::steward::gate::ResolveOutcome) -> Self {
        match o {
            nuomi_core::steward::gate::ResolveOutcome::Merged { rollback_handle } => Self {
                kind: "merged".into(),
                rollback_handle: Some(rollback_handle),
                new_task_id: None,
                detail: None,
            },
            nuomi_core::steward::gate::ResolveOutcome::Rejected => Self {
                kind: "rejected".into(),
                rollback_handle: None,
                new_task_id: None,
                detail: None,
            },
            nuomi_core::steward::gate::ResolveOutcome::ReturnedForRevision { new_task_id } => {
                Self {
                    kind: "returned_for_revision".into(),
                    rollback_handle: None,
                    new_task_id: Some(new_task_id),
                    detail: None,
                }
            }
            nuomi_core::steward::gate::ResolveOutcome::Conflict { detail } => Self {
                kind: "conflict".into(),
                rollback_handle: None,
                new_task_id: None,
                detail: Some(detail),
            },
        }
    }
}

fn parse_gate_decision(
    dto: &GateDecisionDto,
) -> Result<nuomi_core::steward::gate::GateDecision, IpcError> {
    match dto.kind.as_str() {
        "approve" => Ok(nuomi_core::steward::gate::GateDecision::Approve),
        "reject" => Ok(nuomi_core::steward::gate::GateDecision::Reject),
        "request_changes" => Ok(nuomi_core::steward::gate::GateDecision::RequestChanges {
            feedback: dto.feedback.clone().unwrap_or_default(),
        }),
        other => Err(IpcError::new(
            "invalid_argument",
            format!("unknown gate decision: {other}"),
        )),
    }
}

pub async fn impl_steward_list_artifacts(
    state: &AppState,
    cycle_id: Option<String>,
    status: Option<String>,
) -> Result<Vec<EvolutionArtifactDto>, IpcError> {
    if let Some(cid) = cycle_id {
        let artifacts = nuomi_core::steward::artifact::ArtifactRepository::list_by_cycle(
            state.db_path.clone(),
            &cid,
        )
        .await?;
        return Ok(artifacts.into_iter().map(Into::into).collect());
    }
    if let Some(s) = status {
        let status_filter = match s.as_str() {
            "pending_review" => nuomi_core::domain::ArtifactStatus::PendingReview,
            "approved" => nuomi_core::domain::ArtifactStatus::Approved,
            "rejected" => nuomi_core::domain::ArtifactStatus::Rejected,
            "needs_revision" => nuomi_core::domain::ArtifactStatus::NeedsRevision,
            _ => {
                return Err(IpcError::new(
                    "invalid_argument",
                    format!("unknown artifact status: {s}"),
                ))
            }
        };
        let artifacts = nuomi_core::steward::artifact::ArtifactRepository::list_by_status(
            state.db_path.clone(),
            status_filter,
        )
        .await?;
        return Ok(artifacts.into_iter().map(Into::into).collect());
    }
    let artifacts = nuomi_core::steward::artifact::ArtifactRepository::list_by_status(
        state.db_path.clone(),
        nuomi_core::domain::ArtifactStatus::PendingReview,
    )
    .await?;
    Ok(artifacts.into_iter().map(Into::into).collect())
}

pub async fn impl_steward_get_artifact(
    state: &AppState,
    artifact_id: String,
) -> Result<EvolutionArtifactDto, IpcError> {
    let artifact =
        nuomi_core::steward::artifact::ArtifactRepository::get(state.db_path.clone(), &artifact_id)
            .await?;
    Ok(artifact.into())
}

pub async fn impl_steward_resolve_gate(
    state: &AppState,
    artifact_id: String,
    decision: GateDecisionDto,
) -> Result<ResolveOutcomeDto, IpcError> {
    use nuomi_core::steward::gate::EvolutionGate;
    let gate = nuomi_core::steward::gate::DefaultEvolutionGate;
    let outcome = gate
        .resolve(
            state.db_path.clone(),
            &artifact_id,
            parse_gate_decision(&decision)?,
            decision.feedback.as_deref(),
        )
        .await?;
    Ok(outcome.into())
}

pub async fn impl_steward_resolve_gate_batch(
    state: &AppState,
    cycle_id: String,
    decision: GateDecisionDto,
) -> Result<Vec<ResolveOutcomeDto>, IpcError> {
    use nuomi_core::steward::gate::EvolutionGate;
    let gate = nuomi_core::steward::gate::DefaultEvolutionGate;
    let outcomes = gate
        .resolve_batch(
            state.db_path.clone(),
            &cycle_id,
            parse_gate_decision(&decision)?,
        )
        .await?;
    Ok(outcomes.into_iter().map(Into::into).collect())
}

pub async fn impl_steward_list_gate_pending(
    state: &AppState,
) -> Result<Vec<EvolutionArtifactDto>, IpcError> {
    let artifacts = nuomi_core::steward::artifact::ArtifactRepository::list_by_status(
        state.db_path.clone(),
        nuomi_core::domain::ArtifactStatus::PendingReview,
    )
    .await?;
    Ok(artifacts.into_iter().map(Into::into).collect())
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct StewardEventDto {
    pub id: i64,
    pub aggregate_id: String,
    pub kind: String,
    pub payload: serde_json::Value,
    pub seq: i64,
    pub created_at: i64,
}

impl From<nuomi_core::domain::EventRecord> for StewardEventDto {
    fn from(e: nuomi_core::domain::EventRecord) -> Self {
        Self {
            id: e.id,
            aggregate_id: e.aggregate_id,
            kind: e.kind,
            payload: e.payload,
            seq: e.seq,
            created_at: e.created_at,
        }
    }
}

pub async fn impl_steward_list_events(
    state: &AppState,
    aggregate_id: Option<String>,
    kind_prefix: Option<String>,
    limit: Option<u32>,
) -> Result<Vec<StewardEventDto>, IpcError> {
    let db_path = state.db_path.clone();
    let limit = limit.unwrap_or(100).min(1000);
    let events = tokio::task::spawn_blocking(move || {
        let db = nuomi_core::store::Db::open(&db_path)?;
        nuomi_core::steward::events::list(
            &db.0,
            aggregate_id.as_deref(),
            kind_prefix.as_deref(),
            limit,
        )
    })
    .await
    .map_err(|e| IpcError::new("join_error", e.to_string()))??;
    Ok(events.into_iter().map(Into::into).collect())
}

pub async fn impl_steward_set_online_authorization(
    state: &AppState,
    authorized: bool,
) -> Result<(), IpcError> {
    let db_path = state.db_path.clone();
    tokio::task::spawn_blocking(move || {
        let db = nuomi_core::store::Db::open(&db_path)?;
        nuomi_core::store::repos::settings::set(
            &db.0,
            "steward.online_authorized",
            if authorized { "true" } else { "false" },
        )
    })
    .await
    .map_err(|e| IpcError::new("join_error", e.to_string()))??;
    Ok(())
}

// ---------- message rollback ----------

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct RollbackResultDto {
    pub rolled_back_count: i64,
    pub contains_tool_calls: bool,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct RollbackPointDto {
    pub seq: i64,
    pub content_preview: String,
}

/// Rolls back session events after `to_seq` (soft-hide via `event_rollbacks`).
/// If the agent is busy, cancels the in-flight turn first (D4).
pub async fn impl_rollback_session_events(
    state: &AppState,
    session_id: String,
    to_seq: i64,
) -> Result<RollbackResultDto, IpcError> {
    let db_path = state.db_path.clone();
    let sid = session_id.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<RollbackResultDto, IpcError> {
        let db = Db::open(&db_path)?;
        migrations::run(&db.0)?;
        repos::sessions::get(&db.0, &sid)?;

        let events = repos::events::list_by_aggregate(&db.0, "session", &sid, None)?;
        let target = events.iter().find(|e| e.seq == to_seq);
        let target = target.ok_or_else(|| {
            IpcError::new("rollback.invalid_seq", "event not found at the given seq")
        })?;
        if target.kind != "message"
            || target.payload.get("role") != Some(&serde_json::json!("user"))
        {
            return Err(IpcError::new(
                "rollback.not_user_message",
                "rollback point must be a user message",
            ));
        }

        let max_seq = events.last().map(|e| e.seq).unwrap_or(0);
        if max_seq <= to_seq {
            return Ok(RollbackResultDto {
                rolled_back_count: 0,
                contains_tool_calls: false,
            });
        }

        let in_range: Vec<&EventRecord> = events.iter().filter(|e| e.seq > to_seq).collect();
        let rolled_back_count = in_range.len() as i64;
        let contains_tool_calls = in_range.iter().any(|e| e.kind == "tool_call");

        repos::event_rollbacks::insert(
            &db.0,
            "session",
            &sid,
            to_seq + 1,
            max_seq,
            now_ms(),
            Some("user rollback"),
        )?;

        Ok(RollbackResultDto {
            rolled_back_count,
            contains_tool_calls,
        })
    })
    .await
    .map_err(|e| IpcError::new("join_error", e.to_string()))??;

    let busy = {
        let path = state.db_path.clone();
        let sid = session_id.clone();
        tokio::task::spawn_blocking(move || -> Result<bool, StoreError> {
            let db = Db::open(&path)?;
            repos::sessions::get_busy(&db.0, &sid)
        })
        .await
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or(false)
    };
    if busy {
        state.session_cancels.cancel(&session_id);
    }

    state
        .kernel
        .context()
        .publish(nuomi_core::harness::Event::new(
            "session.events_rolled_back",
            serde_json::json!({
                "sessionId": session_id,
                "rolledBackCount": result.rolled_back_count,
                "containsToolCalls": result.contains_tool_calls,
            }),
        ));

    Ok(result)
}

/// Returns user-message rollback points (seq + content preview) for the session.
pub async fn impl_list_rollback_points(
    state: &AppState,
    session_id: String,
) -> Result<Vec<RollbackPointDto>, IpcError> {
    let path = state.db_path.clone();
    let sid = session_id.clone();
    let points = tokio::task::spawn_blocking(move || -> Result<Vec<RollbackPointDto>, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        repos::sessions::get(&db.0, &sid)?;
        let events = repos::events::list_by_aggregate(&db.0, "session", &sid, None)?;
        Ok(events
            .iter()
            .filter(|e| {
                e.kind == "message" && e.payload.get("role") == Some(&serde_json::json!("user"))
            })
            .map(|e| {
                let content = e
                    .payload
                    .get("content")
                    .and_then(|c| c.as_str())
                    .unwrap_or("");
                let preview: String = content.chars().take(80).collect();
                RollbackPointDto {
                    seq: e.seq,
                    content_preview: preview,
                }
            })
            .collect())
    })
    .await
    .map_err(|e| IpcError::new("join_error", e.to_string()))??;
    Ok(points)
}

// ---- sandbox (ADR-0022 task 7.6) -----------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct SandboxLimitsDto {
    pub timeout_secs: u64,
    pub cpu_percent: Option<u32>,
    pub memory_mb: Option<u32>,
    pub network_enabled: bool,
}

impl From<nuomi_core::sandbox::types::SandboxLimits> for SandboxLimitsDto {
    fn from(l: nuomi_core::sandbox::types::SandboxLimits) -> Self {
        Self {
            timeout_secs: l.timeout_secs,
            cpu_percent: l.cpu_percent,
            memory_mb: l.memory_mb,
            network_enabled: l.network_enabled,
        }
    }
}

impl From<SandboxLimitsDto> for nuomi_core::sandbox::types::SandboxLimits {
    fn from(l: SandboxLimitsDto) -> Self {
        Self {
            timeout_secs: l.timeout_secs,
            cpu_percent: l.cpu_percent,
            memory_mb: l.memory_mb,
            network_enabled: l.network_enabled,
        }
    }
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct SandboxResourceUsageDto {
    pub cpu_time_ms: Option<u64>,
    pub peak_memory_mb: Option<u64>,
}

impl From<nuomi_core::sandbox::types::SandboxResourceUsage> for SandboxResourceUsageDto {
    fn from(u: nuomi_core::sandbox::types::SandboxResourceUsage) -> Self {
        Self {
            cpu_time_ms: u.cpu_time_ms,
            peak_memory_mb: u.peak_memory_mb,
        }
    }
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct SandboxTaskDto {
    pub id: String,
    pub task_type: String,
    pub runtime: String,
    pub status: String,
    pub source: String,
    /// Submitter / source identifier (ADR-0026 §1, spec 5.7.1-5).
    pub submitter: Option<String>,
    pub authorized_dirs: Vec<String>,
    pub limits: SandboxLimitsDto,
    pub stdout: String,
    pub stderr: String,
    /// Host-local path of the full stdout when `stdout_truncated` is true
    /// (ADR-0026 §4 / ADR-0022 §6).
    pub stdout_ref: Option<String>,
    pub stderr_ref: Option<String>,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub artifact_ref: Option<String>,
    pub artifact_retryable: bool,
    pub exit_info: Option<String>,
    pub duration_ms: Option<u64>,
    /// Executor-reported terminal usage (spec 5.7.1-5); `None` when the
    /// executor never reported.
    pub usage: Option<SandboxResourceUsageDto>,
    pub created_at: i64,
    pub finished_at: Option<i64>,
}

impl From<nuomi_core::store::repos::sandbox_tasks::SandboxTaskRecord> for SandboxTaskDto {
    fn from(r: nuomi_core::store::repos::sandbox_tasks::SandboxTaskRecord) -> Self {
        Self {
            id: r.id,
            task_type: r.task_type.as_str().to_string(),
            runtime: r.runtime,
            status: r.status.as_str().to_string(),
            source: r.source,
            submitter: r.submitter,
            authorized_dirs: r.authorized_dirs,
            limits: r.limits.into(),
            stdout: r.stdout,
            stderr: r.stderr,
            stdout_ref: r.stdout_ref,
            stderr_ref: r.stderr_ref,
            stdout_truncated: r.stdout_truncated,
            stderr_truncated: r.stderr_truncated,
            artifact_ref: r.artifact_ref,
            artifact_retryable: r.artifact_retryable,
            exit_info: r.exit_info,
            duration_ms: r.duration_ms,
            usage: r.usage.map(Into::into),
            created_at: r.created_at,
            finished_at: r.finished_at,
        }
    }
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct SandboxRuntimeDto {
    pub id: String,
    pub name: String,
    pub isolation: String,
}

impl From<nuomi_core::sandbox::types::SandboxRuntimeInfo> for SandboxRuntimeDto {
    fn from(r: nuomi_core::sandbox::types::SandboxRuntimeInfo) -> Self {
        Self {
            id: r.id,
            name: r.name,
            isolation: r.isolation,
        }
    }
}

#[derive(Debug, Clone, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct SandboxRunCodeRequest {
    pub runtime: String,
    pub source: String,
    pub authorized_dirs: Vec<String>,
    pub limits: Option<SandboxLimitsDto>,
}

#[derive(Debug, Clone, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct SandboxBuildAppRequest {
    pub runtime: String,
    /// Build script executed inside the sandbox.
    pub source: String,
    pub limits: Option<SandboxLimitsDto>,
}

/// `sandbox_run_code`: submission pre-checks and error mapping live in the
/// core service (`sandbox.unavailable` / `sandbox.dir_not_authorized` /
/// `sandbox.runtime_unknown` / `sandbox.limit_invalid`).
pub async fn impl_sandbox_run_code(
    state: &AppState,
    request: SandboxRunCodeRequest,
) -> Result<SandboxTaskDto, IpcError> {
    let limits = request.limits.map(Into::into).unwrap_or_default();
    let spec = nuomi_core::sandbox::types::SandboxTaskSpec {
        task_type: nuomi_core::sandbox::types::SandboxTaskType::RunCode,
        submitter: "workbench".to_string(),
        runtime: request.runtime,
        source: request.source,
        authorized_dirs: request.authorized_dirs,
        app_temp_dirs: vec![],
        profile: Default::default(),
        limits,
    };
    let record = state.kernel.sandbox().submit(spec).await?;
    Ok(record.into())
}

/// `sandbox_build_app`: the build target is the active workspace's mounted
/// directories (the kernel converges authorization onto them). Signing
/// keys stay in the host keyring — they never enter the sandbox; any
/// signing is a host-side step after the artifact returns.
pub async fn impl_sandbox_build_app(
    state: &AppState,
    request: SandboxBuildAppRequest,
) -> Result<SandboxTaskDto, IpcError> {
    let db_path = state.db_path.clone();
    let authorized_dirs = tokio::task::spawn_blocking(move || -> Result<Vec<String>, IpcError> {
        let db = nuomi_core::store::Db::open(&db_path)?;
        let workspace = nuomi_core::store::repos::workspaces::find_active(&db.0)
            .map_err(|e| IpcError::new("store.failed", e.to_string()))?
            .ok_or_else(|| {
                IpcError::new(
                    "sandbox.unavailable",
                    "no active workspace: the build target resolves against it",
                )
            })?;
        Ok(
            nuomi_core::store::repos::work_directories::list_by_workspace(&db.0, &workspace.id)
                .map_err(|e| IpcError::new("store.failed", e.to_string()))?
                .into_iter()
                .filter(|dir| dir.mounted)
                .map(|dir| dir.abs_path)
                .collect(),
        )
    })
    .await
    .map_err(|e| IpcError::new("join_error", e.to_string()))??;
    if authorized_dirs.is_empty() {
        return Err(IpcError::new(
            "sandbox.dir_not_authorized",
            "the active workspace has no mounted work directories to build against",
        ));
    }
    let limits = resolve_build_limits(request.limits);
    let spec = nuomi_core::sandbox::types::SandboxTaskSpec {
        task_type: nuomi_core::sandbox::types::SandboxTaskType::BuildApp,
        submitter: "workbench".to_string(),
        runtime: request.runtime,
        source: request.source,
        authorized_dirs,
        app_temp_dirs: vec![],
        profile: Default::default(),
        limits,
    };
    let record = state.kernel.sandbox().submit(spec).await?;
    Ok(record.into())
}

#[derive(Debug, Clone, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct SandboxRunWorkbenchTargetRequest {
    /// Absolute path of the file or directory to run.
    pub target_path: String,
    /// True = run the whole project (BuildApp); false = run a single file (RunCode).
    pub is_project: bool,
    /// Sandbox runtime id (e.g. "python", "node").
    pub runtime: String,
    pub limits: Option<SandboxLimitsDto>,
}

/// `sandbox_run_workbench_target` (ADR-0025 scene A): run the workbench's
/// current file or project in the sandbox. Authorized dirs are forced to
/// the active workspace's mounted directories; the target path must lie
/// within one of them. For a single file the source is read host-side
/// (not passed by the frontend) so submission cannot inject arbitrary code.
pub async fn impl_sandbox_run_workbench_target(
    state: &AppState,
    request: SandboxRunWorkbenchTargetRequest,
) -> Result<SandboxTaskDto, IpcError> {
    let db_path = state.db_path.clone();
    let target_path = request.target_path.clone();
    let is_project = request.is_project;
    let (authorized_dirs, source) =
        tokio::task::spawn_blocking(move || -> Result<(Vec<String>, String), IpcError> {
            let db = nuomi_core::store::Db::open(&db_path)?;
            let workspace = nuomi_core::store::repos::workspaces::find_active(&db.0)
                .map_err(|e| IpcError::new("store.failed", e.to_string()))?
                .ok_or_else(|| IpcError::new("sandbox.unavailable", "no active workspace"))?;
            let mounted: Vec<String> =
                nuomi_core::store::repos::work_directories::list_by_workspace(&db.0, &workspace.id)
                    .map_err(|e| IpcError::new("store.failed", e.to_string()))?
                    .into_iter()
                    .filter(|d| d.mounted)
                    .map(|d| d.abs_path)
                    .collect();
            if mounted.is_empty() {
                return Err(IpcError::new(
                    "sandbox.dir_not_authorized",
                    "no mounted work directories",
                ));
            }
            let target_canon = dunce::canonicalize(&target_path)
                .map_err(|e| IpcError::new("sandbox.dir_not_authorized", e.to_string()))?;
            let within = mounted.iter().any(|dir| {
                dunce::canonicalize(dir)
                    .ok()
                    .is_some_and(|c| target_canon.starts_with(&c))
            });
            if !within {
                return Err(IpcError::new(
                    "sandbox.dir_not_authorized",
                    "target path is outside the mounted work directories",
                ));
            }
            let source = if is_project {
                String::new()
            } else {
                std::fs::read_to_string(&target_path)
                    .map_err(|e| IpcError::new("sandbox.dir_not_authorized", e.to_string()))?
            };
            Ok((mounted, source))
        })
        .await
        .map_err(|e| IpcError::new("join_error", e.to_string()))??;

    let limits = request.limits.map(Into::into).unwrap_or_default();
    let task_type = if request.is_project {
        nuomi_core::sandbox::types::SandboxTaskType::BuildApp
    } else {
        nuomi_core::sandbox::types::SandboxTaskType::RunCode
    };
    let spec = nuomi_core::sandbox::types::SandboxTaskSpec {
        task_type,
        submitter: "workbench".to_string(),
        runtime: request.runtime,
        source,
        authorized_dirs,
        app_temp_dirs: vec![],
        profile: Default::default(),
        limits,
    };
    let record = state.kernel.sandbox().submit(spec).await?;
    Ok(record.into())
}

/// `sandbox_list_tasks`: recent tasks, newest first.
pub async fn impl_sandbox_list_tasks(
    state: &AppState,
    limit: Option<u32>,
) -> Result<Vec<SandboxTaskDto>, IpcError> {
    let limit = limit.unwrap_or(50).min(200);
    let records = state.kernel.sandbox().list_tasks(limit).await?;
    Ok(records.into_iter().map(Into::into).collect())
}

/// `sandbox_get_task`: one task with persisted outputs and the artifact
/// location (retryable flag when the return transfer failed).
pub async fn impl_sandbox_get_task(
    state: &AppState,
    task_id: String,
) -> Result<SandboxTaskDto, IpcError> {
    let record = state.kernel.sandbox().get_task(&task_id).await?;
    Ok(record.into())
}

/// `sandbox_cancel_task`: requests cancellation; the `cancelled` status
/// lands on the next audited transition.
pub async fn impl_sandbox_cancel_task(state: &AppState, task_id: String) -> Result<(), IpcError> {
    state.kernel.sandbox().cancel_task(&task_id).await?;
    Ok(())
}

/// `sandbox_retry_artifact`: retries the artifact return for a task
/// marked `artifact_retryable` (idempotent otherwise).
pub async fn impl_sandbox_retry_artifact(
    state: &AppState,
    task_id: String,
) -> Result<SandboxTaskDto, IpcError> {
    let record = state.kernel.sandbox().retry_artifact(&task_id).await?;
    Ok(record.into())
}

/// How the sandbox endpoint was resolved: env var > persisted > default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, specta::Type)]
#[serde(rename_all = "lowercase")]
pub enum SandboxEndpointSource {
    EnvVar,
    Persisted,
    Default,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
pub struct SandboxEndpointInfo {
    pub url: String,
    pub source: SandboxEndpointSource,
}

const DEFAULT_SANDBOX_CUBE_URL: &str = "http://127.0.0.1:8819";
const SANDBOX_CUBE_URL_SETTING: &str = "sandbox_cube_url";
/// Build-app专属默认墙钟超时（秒）。显著高于 `run_code` 默认 120 秒
/// （`SandboxLimits::default().timeout_secs`），足以完成一次 Rust + Tauri
/// 全量构建；可由调用方经 `limits.timeout_secs` 覆盖。仅用于
/// `impl_sandbox_build_app` 的 `None` 分支，不改变 `SandboxLimits::default()`
/// 的全局语义（`run_code` 等复用 `default()` 的路径不受影响）。
const SANDBOX_BUILD_DEFAULT_TIMEOUT_SECS: u64 = 1800;

/// 解析 `build_app` 任务的生效 limits。调用方未提供 limits（`None`）时，
/// `timeout_secs` 取 `SANDBOX_BUILD_DEFAULT_TIMEOUT_SECS`，其余字段取
/// `SandboxLimits::default()`；调用方提供 limits 时原样采用（既有覆盖
/// 能力不变）。提取为纯函数以便在不依赖外部执行服务的前提下单测。
fn resolve_build_limits(
    limits: Option<SandboxLimitsDto>,
) -> nuomi_core::sandbox::types::SandboxLimits {
    match limits {
        Some(l) => l.into(),
        None => nuomi_core::sandbox::types::SandboxLimits {
            timeout_secs: SANDBOX_BUILD_DEFAULT_TIMEOUT_SECS,
            ..Default::default()
        },
    }
}

/// Returns the effective sandbox endpoint and where it came from, so the
/// settings UI can show "env var override" and disable editing.
pub async fn impl_get_sandbox_endpoint_info(
    state: &AppState,
) -> Result<SandboxEndpointInfo, IpcError> {
    if let Ok(url) = std::env::var("NUOMI_SANDBOX_CUBE_URL") {
        let url = url.trim().to_string();
        if !url.is_empty() {
            return Ok(SandboxEndpointInfo {
                url,
                source: SandboxEndpointSource::EnvVar,
            });
        }
    }
    let db_path = state.db_path.clone();
    let persisted = tokio::task::spawn_blocking(move || {
        let db = Db::open(&db_path)?;
        repos::settings::get(&db.0, SANDBOX_CUBE_URL_SETTING)
    })
    .await;
    if let Ok(Ok(Some(raw))) = persisted {
        let raw = raw.trim().to_string();
        if !raw.is_empty() {
            return Ok(SandboxEndpointInfo {
                url: raw,
                source: SandboxEndpointSource::Persisted,
            });
        }
    }
    Ok(SandboxEndpointInfo {
        url: DEFAULT_SANDBOX_CUBE_URL.to_string(),
        source: SandboxEndpointSource::Default,
    })
}

/// `sandbox_list_runtimes`: the plugin's declared runtime list with the
/// isolation description.
pub async fn impl_sandbox_list_runtimes(
    state: &AppState,
) -> Result<Vec<SandboxRuntimeDto>, IpcError> {
    Ok(state
        .kernel
        .sandbox()
        .runtimes()
        .into_iter()
        .map(Into::into)
        .collect())
}

// ---- Terminal commands (ADR-0024 Part B) ----

/// Resolves the current user's home directory: `$HOME` on Unix,
/// `%USERPROFILE%` on Windows. Used by the frontend terminal cwd
/// fallback when no workspace is open.
pub async fn impl_resolve_home_dir() -> Result<String, IpcError> {
    resolve_home_dir()
}

fn resolve_home_dir() -> Result<String, IpcError> {
    let var_name = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var(var_name)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            IpcError::new(
                "terminal.home_unresolved",
                "cannot determine user home directory",
            )
        })
}

/// Returns true when `path` is an OS root directory: `/` on Unix or a
/// drive root like `C:\` on Windows. Terminals must not start in these.
pub fn is_sensitive_dir(path: &std::path::Path) -> bool {
    match path.parent() {
        None => true,
        Some(parent) => parent.as_os_str().is_empty(),
    }
}

/// How the terminal's working directory was chosen. Mirrored to the
/// frontend via tauri-specta bindings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, specta::Type)]
#[serde(rename_all = "lowercase")]
pub enum TerminalCwdSource {
    Workspace,
    Home,
    Explicit,
}

/// Result of creating a terminal: the id, the resolved cwd actually used
/// by the PTY, and how it was chosen.
#[derive(Debug, Clone, Serialize, specta::Type)]
pub struct TerminalCreateResult {
    pub id: String,
    pub cwd: String,
    pub cwd_source: TerminalCwdSource,
}

/// Tauri-backed emitter: pumps terminal output to the frontend via the
/// `terminal-output` event. The payload is `{ id, data }` where `data` is
/// a UTF-8 string (xterm.js writes strings).
pub struct TauriTerminalEmitter {
    pub app: tauri::AppHandle,
}

impl nuomi_core::services::terminal_manager::TerminalEventEmitter for TauriTerminalEmitter {
    fn emit_output(&self, terminal_id: &str, data: &[u8]) {
        // xterm.js expects a string; lossy conversion is fine for terminal
        // output (invalid UTF-8 bytes render as replacement chars).
        let payload = serde_json::json!({
            "id": terminal_id,
            "data": String::from_utf8_lossy(data).to_string(),
        });
        if let Err(e) = self.app.emit("terminal-output", payload) {
            tracing::warn!(error = %e, terminal_id, "terminal output emit failed");
        }
    }
}

/// Spawns a new interactive terminal. When `cwd` is `None` or points to a
/// non-existent / sensitive directory, falls back to the user home dir and
/// records a warning. Returns the terminal id alongside the resolved cwd
/// and its source so the frontend can display it.
pub async fn impl_terminal_create(
    state: &AppState,
    cwd: Option<String>,
) -> Result<TerminalCreateResult, IpcError> {
    let (resolved_path, cwd_source) = match cwd.as_deref() {
        Some(raw) if !raw.trim().is_empty() => {
            let path = std::path::Path::new(raw);
            if path.is_dir() && !is_sensitive_dir(path) {
                (path.to_path_buf(), TerminalCwdSource::Explicit)
            } else {
                let home = resolve_home_dir()?;
                if is_sensitive_dir(path) {
                    tracing::warn!(requested = raw, home = %home, "terminal cwd is a sensitive dir, falling back to home");
                } else {
                    tracing::warn!(requested = raw, home = %home, "terminal cwd is not a valid dir, falling back to home");
                }
                (std::path::PathBuf::from(home), TerminalCwdSource::Home)
            }
        }
        _ => {
            let home = resolve_home_dir()?;
            tracing::warn!(home = %home, "terminal cwd not provided, falling back to home");
            (std::path::PathBuf::from(home), TerminalCwdSource::Home)
        }
    };

    let db_path = state.db_path.clone();
    let ws_id = focused_workspace_id(&db_path);
    let log_path = ws_id.as_ref().and_then(|_ws| {
        let db = Db::open(&db_path).ok()?;
        migrations::run(&db.0).ok()?;
        let ws_entry = repos::workspaces::find_active(&db.0).ok().flatten()?;
        // The v2 workspace's `root_path` is a uuid placeholder (P1-C): a path
        // built from it resolves *relatively* against the process cwd, which
        // under `tauri dev` is `src-tauri/` — the terminal log then lands
        // inside the dev watcher's watched directory and every line of shell
        // output triggers "Rebuilding application" (the app "crashes" and
        // restarts on first terminal use). Derive the real work directory
        // via the compat_roots pattern instead, and refuse relative paths.
        let root = nuomi_core::services::workspace_registry_v2::compat_roots(&db.0, &ws_entry)
            .ok()?
            .into_iter()
            .next()?;
        if !root.is_absolute() {
            return None;
        }
        let producer = nuomi_core::services::product_dir::Producer::new(
            nuomi_core::services::product_dir::ProducerModule::Terminal,
            "pending",
        );
        Some(nuomi_core::services::product_dir::product_path(
            &root,
            nuomi_core::services::product_dir::ProductKind::TerminalLog,
            &producer,
            "output.log",
        ))
    });

    let id = {
        let guard = state.terminal_manager.read().unwrap();
        let mgr = guard.as_ref().ok_or_else(|| {
            IpcError::new("terminal.not_ready", "terminal manager not initialized")
        })?;
        mgr.create(
            Some(resolved_path.as_path()),
            ws_id.clone(),
            log_path.clone(),
        )?
    };

    if let (Some(path), Some(ws)) = (log_path, ws_id) {
        let db_path = state.db_path.clone();
        let term_id = id.clone();
        tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
            let db = Db::open(&db_path)?;
            migrations::run(&db.0)?;
            let producer = nuomi_core::services::product_dir::Producer::new(
                nuomi_core::services::product_dir::ProducerModule::Terminal,
                &term_id,
            );
            let now = now_ms();
            let ttl = nuomi_core::services::product_dir::default_ttl_ms(
                nuomi_core::services::product_dir::ProductKind::TerminalLog,
            );
            repos::product_registry::insert(
                &db.0,
                &repos::product_registry::InsertParams {
                    kind: nuomi_core::services::product_dir::ProductKind::TerminalLog,
                    producer,
                    workspace_id: Some(ws),
                    session_id: None,
                    run_id: None,
                    key: "output.log".into(),
                    abs_path: path.to_string_lossy().to_string(),
                    size_bytes: 0,
                    sha256: None,
                    created_at: now,
                    expires_at: ttl.map(|t| now + t),
                    metadata: None,
                },
            )?;
            Ok(())
        })
        .await
        .map_err(join_err)??;
    }

    Ok(TerminalCreateResult {
        id,
        cwd: resolved_path.to_string_lossy().to_string(),
        cwd_source,
    })
}

/// Writes data to the terminal's stdin.
pub async fn impl_terminal_write(
    state: &AppState,
    id: String,
    data: String,
) -> Result<(), IpcError> {
    let mgr = state.terminal_manager.read().unwrap();
    let mgr = mgr
        .as_ref()
        .ok_or_else(|| IpcError::new("terminal.not_ready", "terminal manager not initialized"))?;
    mgr.write(&id, data.as_bytes())?;
    Ok(())
}

/// Resizes the terminal.
pub async fn impl_terminal_resize(
    state: &AppState,
    id: String,
    cols: u16,
    rows: u16,
) -> Result<(), IpcError> {
    let mgr = state.terminal_manager.read().unwrap();
    let mgr = mgr
        .as_ref()
        .ok_or_else(|| IpcError::new("terminal.not_ready", "terminal manager not initialized"))?;
    mgr.resize(&id, cols, rows)?;
    Ok(())
}

/// Kills the terminal.
pub async fn impl_terminal_kill(state: &AppState, id: String) -> Result<(), IpcError> {
    let mgr = state.terminal_manager.read().unwrap();
    let mgr = mgr
        .as_ref()
        .ok_or_else(|| IpcError::new("terminal.not_ready", "terminal manager not initialized"))?;
    mgr.kill(&id)?;
    Ok(())
}

// ---------- evolution dry-run preview (ADR-0025 E3, Slice 1c skeleton) ----------

#[derive(Debug, Clone, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct EvolutionDryRunPreviewRequest {
    /// Evolution tier override (e.g. "L0".."L3"); defaults to L0.
    pub tier: Option<String>,
    /// Optional natural-language goal steering the dry-run.
    pub prompt: Option<String>,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct EvolutionDryRunDiffDto {
    /// Repository-relative path of the file the patch applies to.
    pub file_path: String,
    /// Unified-diff patch text.
    pub patch: String,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct EvolutionDryRunDto {
    /// Resolved tier that was simulated.
    pub tier: String,
    /// Generated diff patches (empty in skeleton).
    pub diffs: Vec<EvolutionDryRunDiffDto>,
    /// Affected component/module names (empty in skeleton).
    pub affected_components: Vec<String>,
    /// Human-readable summary of the dry-run.
    pub summary: String,
}

/// `evolution_dry_run_preview` (ADR-0025 E3): simulate an evolution step in
/// the sandbox — generate diff patches + affected-component list + static AST
/// scan, without compiling or replacing anything. Slice 1c ships the IPC
/// skeleton only; the real diff/impact generation lands in Slice 4/6.
pub async fn impl_evolution_dry_run_preview(
    _state: &AppState,
    request: EvolutionDryRunPreviewRequest,
) -> Result<EvolutionDryRunDto, IpcError> {
    let tier = request.tier.unwrap_or_else(|| "L0".to_string());
    Ok(EvolutionDryRunDto {
        tier,
        diffs: Vec::new(),
        affected_components: Vec::new(),
        summary: "dry-run preview skeleton — diff generation lands in Slice 4 (ADR-0025)"
            .to_string(),
    })
}

// ---------- product registry (Slice β: cross-module product sharing) ----------

#[derive(Debug, Clone, Serialize, specta::Type)]
pub struct ProductRecordDto {
    pub id: i64,
    pub kind: String,
    pub producer: String,
    pub workspace_id: Option<String>,
    pub session_id: Option<String>,
    pub run_id: Option<String>,
    pub key: String,
    pub abs_path: String,
    pub size_bytes: i64,
    pub sha256: Option<String>,
    pub created_at: i64,
    pub expires_at: Option<i64>,
}

impl From<repos::product_registry::ProductRecord> for ProductRecordDto {
    fn from(r: repos::product_registry::ProductRecord) -> Self {
        Self {
            id: r.id,
            kind: r.kind.as_str().to_string(),
            producer: r.producer.as_string(),
            workspace_id: r.workspace_id,
            session_id: r.session_id,
            run_id: r.run_id,
            key: r.key,
            abs_path: r.abs_path,
            size_bytes: r.size_bytes,
            sha256: r.sha256,
            created_at: r.created_at,
            expires_at: r.expires_at,
        }
    }
}

pub async fn impl_product_list(
    state: &AppState,
    kind: Option<String>,
    workspace_id: Option<String>,
    session_id: Option<String>,
) -> Result<Vec<ProductRecordDto>, IpcError> {
    let db_path = state.db_path.clone();
    tokio::task::spawn_blocking(move || -> Result<Vec<ProductRecordDto>, IpcError> {
        let db = Db::open(&db_path)?;
        migrations::run(&db.0)?;
        let filter = repos::product_registry::ProductFilter {
            kind: kind
                .as_deref()
                .and_then(nuomi_core::services::product_dir::ProductKind::parse),
            producer_module: None,
            workspace_id,
            session_id,
            run_id: None,
        };
        let records = repos::product_registry::list(&db.0, &filter)?;
        Ok(records.into_iter().map(Into::into).collect())
    })
    .await
    .map_err(join_err)?
}

pub async fn impl_product_read(state: &AppState, product_id: i64) -> Result<String, IpcError> {
    let db_path = state.db_path.clone();
    tokio::task::spawn_blocking(move || -> Result<String, IpcError> {
        let db = Db::open(&db_path)?;
        migrations::run(&db.0)?;
        let record = repos::product_registry::get(&db.0, product_id)?.ok_or_else(|| {
            IpcError::new("store.not_found", format!("product#{product_id} not found"))
        })?;
        std::fs::read_to_string(&record.abs_path)
            .map_err(|e| IpcError::new("product.io", format!("failed to read product file: {e}")))
    })
    .await
    .map_err(join_err)?
}

// ---------------------------------------------------------------- ADR 0045 MCP

/// Wire shape of the stored transport JSON.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, specta::Type)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum McpTransportDto {
    Stdio {
        program: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        envs: Vec<McpKeyValueDto>,
    },
    Http {
        url: String,
        #[serde(default)]
        headers: Vec<McpKeyValueDto>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct McpKeyValueDto {
    pub key: String,
    pub value: String,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct McpServerDto {
    pub id: String,
    pub name: String,
    pub transport: McpTransportDto,
    pub enabled: bool,
    pub approval_state: String,
    pub tools_hash: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct McpServerInput {
    pub id: Option<String>,
    pub name: String,
    pub transport: McpTransportDto,
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct McpToolDto {
    pub server_id: String,
    pub name: String,
    pub description: String,
    pub approved: bool,
}

fn pairs_to_object(pairs: &[McpKeyValueDto]) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    for pair in pairs {
        if !pair.key.trim().is_empty() {
            map.insert(
                pair.key.clone(),
                serde_json::Value::String(pair.value.clone()),
            );
        }
    }
    serde_json::Value::Object(map)
}

fn object_to_pairs(value: Option<&serde_json::Value>) -> Vec<McpKeyValueDto> {
    match value.and_then(|value| value.as_object()) {
        Some(map) => map
            .iter()
            .map(|(key, value)| McpKeyValueDto {
                key: key.clone(),
                value: value.as_str().unwrap_or_default().to_string(),
            })
            .collect(),
        None => Vec::new(),
    }
}

fn transport_to_json(transport: &McpTransportDto) -> serde_json::Value {
    match transport {
        McpTransportDto::Stdio {
            program,
            args,
            envs,
        } => serde_json::json!({
            "kind": "stdio",
            "program": program,
            "args": args,
            "envs": pairs_to_object(envs),
        }),
        McpTransportDto::Http { url, headers } => serde_json::json!({
            "kind": "http",
            "url": url,
            "headers": pairs_to_object(headers),
        }),
    }
}

fn parse_transport(raw: &str) -> McpTransportDto {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) else {
        return McpTransportDto::Http {
            url: String::new(),
            headers: Vec::new(),
        };
    };
    let kind = value.get("kind").and_then(|v| v.as_str()).unwrap_or("http");
    if kind == "stdio" {
        McpTransportDto::Stdio {
            program: value
                .get("program")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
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
            envs: object_to_pairs(value.get("envs")),
        }
    } else {
        McpTransportDto::Http {
            url: value
                .get("url")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
            headers: object_to_pairs(value.get("headers")),
        }
    }
}

fn server_dto(row: nuomi_core::store::repos::mcp_servers::McpServerEntry) -> McpServerDto {
    McpServerDto {
        id: row.id,
        name: row.name,
        transport: parse_transport(&row.transport),
        enabled: row.enabled,
        approval_state: row.approval_state,
        tools_hash: row.tools_hash,
        created_at: row.created_at,
        updated_at: row.updated_at,
    }
}

fn validate_mcp_input(input: &McpServerInput) -> Result<(), IpcError> {
    if input.name.trim().is_empty() {
        return Err(IpcError::new(
            "mcp.invalid_name",
            "server name must not be empty",
        ));
    }
    match &input.transport {
        McpTransportDto::Stdio { program, .. } if program.trim().is_empty() => Err(IpcError::new(
            "mcp.invalid_transport",
            "stdio server needs a program",
        )),
        McpTransportDto::Http { url, .. } if url.trim().is_empty() => Err(IpcError::new(
            "mcp.invalid_transport",
            "http server needs a url",
        )),
        _ => Ok(()),
    }
}

pub async fn impl_list_mcp_servers(state: &AppState) -> Result<Vec<McpServerDto>, IpcError> {
    let path = state.db_path.clone();
    tokio::task::spawn_blocking(move || -> Result<Vec<McpServerDto>, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        let rows = repos::mcp_servers::list(&db.0)
            .map_err(|e| IpcError::new("mcp.list_failed", e.to_string()))?;
        Ok(rows.into_iter().map(server_dto).collect())
    })
    .await
    .map_err(join_err)?
}

pub async fn impl_upsert_mcp_server(
    state: &AppState,
    input: McpServerInput,
) -> Result<McpServerDto, IpcError> {
    validate_mcp_input(&input)?;
    let path = state.db_path.clone();
    tokio::task::spawn_blocking(move || -> Result<McpServerDto, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        let now = nuomi_core::domain::now_ms();
        let transport = transport_to_json(&input.transport).to_string();
        let existing = match &input.id {
            Some(id) => repos::mcp_servers::find(&db.0, id)
                .map_err(|e| IpcError::new("mcp.read_failed", e.to_string()))?,
            None => None,
        };
        let id = input
            .id
            .clone()
            .unwrap_or_else(|| uuid::Uuid::now_v7().to_string());
        let created_at = existing.as_ref().map(|row| row.created_at).unwrap_or(now);
        let entry = repos::mcp_servers::McpServerEntry {
            id: id.clone(),
            name: input.name.trim().to_string(),
            transport,
            enabled: input.enabled,
            tools_hash: existing.as_ref().and_then(|row| row.tools_hash.clone()),
            approval_state: existing
                .as_ref()
                .map(|row| row.approval_state.clone())
                .unwrap_or_else(|| repos::mcp_servers::PENDING.to_string()),
            created_at,
            updated_at: now,
        };
        let transport_changed = existing
            .as_ref()
            .map(|row| row.transport != entry.transport)
            .unwrap_or(true);
        repos::mcp_servers::upsert(&db.0, &entry)
            .map_err(|e| IpcError::new("mcp.upsert_failed", e.to_string()))?;
        if transport_changed {
            // A new or re-pointed server must be approved again, and its
            // cached tools no longer count as reviewed.
            repos::mcp_servers::reset_approval(&db.0, &id)
                .map_err(|e| IpcError::new("mcp.upsert_failed", e.to_string()))?;
        }
        let saved = repos::mcp_servers::find(&db.0, &id)
            .map_err(|e| IpcError::new("mcp.read_failed", e.to_string()))?
            .ok_or_else(|| IpcError::new("mcp.read_failed", "server vanished after upsert"))?;
        Ok(server_dto(saved))
    })
    .await
    .map_err(join_err)?
}

pub async fn impl_delete_mcp_server(state: &AppState, id: String) -> Result<(), IpcError> {
    let path = state.db_path.clone();
    tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        repos::mcp_servers::delete(&db.0, &id)
            .map_err(|e| IpcError::new("mcp.delete_failed", e.to_string()))
    })
    .await
    .map_err(join_err)?
}

pub async fn impl_set_mcp_server_enabled(
    state: &AppState,
    id: String,
    enabled: bool,
) -> Result<(), IpcError> {
    let path = state.db_path.clone();
    tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        repos::mcp_servers::set_enabled(&db.0, &id, enabled)
            .map_err(|e| IpcError::new("mcp.update_failed", e.to_string()))
    })
    .await
    .map_err(join_err)?
}

/// Approval covers the cached tool set; takes effect on the next launch.
pub async fn impl_approve_mcp_server(state: &AppState, id: String) -> Result<(), IpcError> {
    let path = state.db_path.clone();
    tokio::task::spawn_blocking(move || -> Result<(), IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        let server = repos::mcp_servers::find(&db.0, &id)
            .map_err(|e| IpcError::new("mcp.read_failed", e.to_string()))?
            .ok_or_else(|| IpcError::new("mcp.not_found", format!("server {id} not found")))?;
        repos::mcp_servers::approve_tools(&db.0, &id)
            .map_err(|e| IpcError::new("mcp.approve_failed", e.to_string()))?;
        repos::mcp_servers::set_approval(
            &db.0,
            &id,
            repos::mcp_servers::APPROVED,
            server.tools_hash.as_deref(),
        )
        .map_err(|e| IpcError::new("mcp.approve_failed", e.to_string()))
    })
    .await
    .map_err(join_err)?
}

pub async fn impl_list_mcp_tools(
    state: &AppState,
    server_id: String,
) -> Result<Vec<McpToolDto>, IpcError> {
    let path = state.db_path.clone();
    tokio::task::spawn_blocking(move || -> Result<Vec<McpToolDto>, IpcError> {
        let db = Db::open(&path)?;
        migrations::run(&db.0)?;
        let rows = repos::mcp_servers::list_tools(&db.0, &server_id)
            .map_err(|e| IpcError::new("mcp.list_tools_failed", e.to_string()))?;
        Ok(rows
            .into_iter()
            .map(|row| McpToolDto {
                server_id: row.server_id,
                name: row.name,
                description: row.description,
                approved: row.approved,
            })
            .collect())
    })
    .await
    .map_err(join_err)?
}

#[cfg(test)]
mod tests {
    use super::{
        cancel_pending_conversation_message, confirm_pending_conversation_message,
        is_sensitive_dir, mask_webhook_url, resolve_build_limits, session_workspace_root, IpcError,
        SandboxLimitsDto, SANDBOX_BUILD_DEFAULT_TIMEOUT_SECS,
    };

    fn ipc_code(error: &IpcError) -> &'static str {
        match error {
            IpcError::Generic { code, .. } => code,
        }
    }

    fn conversation_control_db() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        nuomi_core::store::migrations::run(&conn).unwrap();
        nuomi_core::store::repos::workspaces::insert(
            &conn,
            &nuomi_core::store::repos::workspaces::WorkspaceEntry {
                id: "ws-1".to_string(),
                root_path: "/tmp/ws-1".to_string(),
                color_tag: String::new(),
                created_at: 1,
                is_active: false,
                is_pinned: false,
                name: Some("Alpha".to_string()),
            },
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions (id, title, created_at, updated_at, workspace_id)
             VALUES ('s-1', 'Fix login', 1, 1, 'ws-1')",
            [],
        )
        .unwrap();
        conn
    }

    fn seed_pending(conn: &rusqlite::Connection, id: &str, target: &str) {
        nuomi_core::store::repos::steward_pending_messages::insert(
            conn,
            &nuomi_core::store::repos::steward_pending_messages::PendingConversationMessage {
                id: id.to_string(),
                steward_session_id: "steward-1".to_string(),
                target_session_id: target.to_string(),
                target_title: "Fix login".to_string(),
                target_workspace_label: Some("Alpha".to_string()),
                text: "run the tests".to_string(),
                status: nuomi_core::store::repos::steward_pending_messages::STATUS_PENDING
                    .to_string(),
                created_at: 1,
                resolved_at: None,
            },
        )
        .unwrap();
    }

    #[test]
    fn confirm_pending_message_claims_and_enqueues_once() {
        let conn = conversation_control_db();
        seed_pending(&conn, "p-1", "s-1");
        let (entry, target) = confirm_pending_conversation_message(&conn, "p-1").unwrap();
        assert_eq!(target, "s-1");
        assert_eq!(entry.text, "run the tests");
        assert_eq!(
            nuomi_core::store::repos::message_queue::count_queued(&conn, "s-1").unwrap(),
            1
        );
        let row = nuomi_core::store::repos::steward_pending_messages::get(&conn, "p-1")
            .unwrap()
            .unwrap();
        assert_eq!(
            row.status,
            nuomi_core::store::repos::steward_pending_messages::STATUS_SENT
        );

        // Duplicate / replayed confirmation cannot enqueue twice.
        let err = confirm_pending_conversation_message(&conn, "p-1").unwrap_err();
        assert_eq!(ipc_code(&err), "steward.conversation_message_not_pending");
        assert_eq!(
            nuomi_core::store::repos::message_queue::count_queued(&conn, "s-1").unwrap(),
            1
        );
    }

    #[test]
    fn cancel_pending_message_is_idempotent_and_blocks_confirm() {
        let conn = conversation_control_db();
        seed_pending(&conn, "p-1", "s-1");
        cancel_pending_conversation_message(&conn, "p-1").unwrap();
        cancel_pending_conversation_message(&conn, "p-1").unwrap();
        let err = confirm_pending_conversation_message(&conn, "p-1").unwrap_err();
        assert_eq!(ipc_code(&err), "steward.conversation_message_not_pending");
        assert_eq!(
            nuomi_core::store::repos::message_queue::count_queued(&conn, "s-1").unwrap(),
            0
        );
    }

    #[test]
    fn confirm_invalid_target_cancels_pending_and_errors() {
        let conn = conversation_control_db();
        seed_pending(&conn, "p-1", "s-1");
        conn.execute("UPDATE sessions SET archived_at = 9 WHERE id = 's-1'", [])
            .unwrap();
        let err = confirm_pending_conversation_message(&conn, "p-1").unwrap_err();
        assert_eq!(ipc_code(&err), "steward.conversation_target_invalid");
        let row = nuomi_core::store::repos::steward_pending_messages::get(&conn, "p-1")
            .unwrap()
            .unwrap();
        assert_eq!(
            row.status,
            nuomi_core::store::repos::steward_pending_messages::STATUS_CANCELLED
        );
        assert_eq!(
            nuomi_core::store::repos::message_queue::count_queued(&conn, "s-1").unwrap(),
            0
        );
    }

    #[test]
    fn session_workspace_root_prefers_target_workspace() {
        let conn = conversation_control_db();
        assert_eq!(
            session_workspace_root(&conn, "s-1"),
            Some(std::path::PathBuf::from("/tmp/ws-1"))
        );
        conn.execute(
            "UPDATE sessions SET workspace_id = '__migrated__' WHERE id = 's-1'",
            [],
        )
        .unwrap();
        assert_eq!(session_workspace_root(&conn, "s-1"), None);
    }

    /// SPEC D5 shape: scheme+host kept, per-segment first char, tail-4 of
    /// the last segment; the raw URL is never recoverable from the result.
    #[test]
    fn webhook_url_masking_keeps_host_and_truncates_segments() {
        let raw = "https://open.feishu.cn/open-apis/bot/v2/hook/a1b2c3d4e5f6x9z8";
        let masked = mask_webhook_url(raw);
        assert_eq!(masked, "https://open.feishu.cn/o…/b…/v…/h…/a…x9z8");
        assert!(!masked.contains("open-apis"));
        assert!(!masked.contains("a1b2c3d4"));

        // Short last segment: no overlapping tail duplication.
        assert_eq!(
            mask_webhook_url("https://qq.test/gateway/hook"),
            "https://qq.test/g…/h…"
        );
        // No path: host only.
        assert_eq!(
            mask_webhook_url("http://localhost:9000"),
            "http://localhost:9000"
        );
        // Trailing slash only: still just the base.
        assert_eq!(mask_webhook_url("https://x.test/"), "https://x.test");
        // Non-http scheme (pre-validation) still masks deterministically.
        assert_eq!(
            mask_webhook_url("ftp://f.test/a1b2c3d4"),
            "ftp://f.test/a…c3d4"
        );
        // Missing scheme: nothing sensible to reveal.
        assert_eq!(mask_webhook_url("not-a-url"), "");
    }

    #[test]
    fn is_sensitive_dir_detects_unix_root() {
        assert!(is_sensitive_dir(std::path::Path::new("/")));
    }

    #[test]
    fn is_sensitive_dir_rejects_unix_subdir() {
        assert!(!is_sensitive_dir(std::path::Path::new("/home/user")));
    }

    #[cfg(windows)]
    #[test]
    fn is_sensitive_dir_detects_windows_drive_root() {
        assert!(is_sensitive_dir(std::path::Path::new("C:\\")));
        assert!(!is_sensitive_dir(std::path::Path::new("C:\\Users")));
    }

    /// `build_app` 在调用方未提供 limits 时使用专属默认超时
    /// `SANDBOX_BUILD_DEFAULT_TIMEOUT_SECS`（1800 秒），其余字段取
    /// `SandboxLimits::default()`。
    #[test]
    fn build_app_default_timeout_when_limits_none() {
        let limits = resolve_build_limits(None);
        assert_eq!(limits.timeout_secs, SANDBOX_BUILD_DEFAULT_TIMEOUT_SECS);
        assert_eq!(limits.timeout_secs, 1800);
        assert_eq!(limits.cpu_percent, None);
        assert_eq!(limits.memory_mb, None);
        assert!(!limits.network_enabled);
    }

    /// `build_app` 在调用方提供 limits 时原样采用，用户覆盖生效。
    #[test]
    fn build_app_user_timeout_when_limits_some() {
        let dto = SandboxLimitsDto {
            timeout_secs: 60,
            cpu_percent: None,
            memory_mb: None,
            network_enabled: false,
        };
        let limits = resolve_build_limits(Some(dto));
        assert_eq!(limits.timeout_secs, 60);
    }
}
