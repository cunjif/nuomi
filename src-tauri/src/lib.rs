//! Nuomi desktop shell: thin Tauri layer over nuomi-core.
//!
//! - Commands: `#[tauri::command]` wrappers that delegate to `commands::*`
//!   free functions (testable without a Tauri runtime).
//! - Contracts: single tauri-specta builder; TS bindings exported to
//!   `../src/lib/ipc/bindings.gen.ts`.
//! - Events: kernel bus → ADR-0002 multi-channel emit (see `events.rs`).

pub mod commands;
mod events;
mod ipc_error;
pub mod lsp_commands;
pub mod notifier;
pub mod schedule_dispatcher;
pub mod shell_resilience;
pub mod state;
mod tauri_cmds;

pub use ipc_error::{codes, IpcError};

use std::sync::Arc;

use tauri::{Emitter, Manager};
use tauri_specta::{collect_commands, Builder};

use nuomi_core::facade::ProviderSource;
use state::AppState;

/// Emitted once the kernel is booted, managed into Tauri and all background
/// services (event bridge / scheduler / notifier) are running. The frontend
/// gates IPC-dependent views on this event (with a query-poll fallback in
/// case the webview loads after the event fired).
pub const KERNEL_READY_EVENT: &str = "kernel-ready";
/// Emitted when the async kernel boot failed; payload is the error string.
pub const KERNEL_FAILED_EVENT: &str = "kernel-failed";

// ---------- contracts ----------

// The single specta collection point (ipc-contract rule).
pub fn specta_builder() -> Builder<tauri::Wry> {
    Builder::<tauri::Wry>::new().commands(collect_commands![
        tauri_cmds::create_session,
        tauri_cmds::list_sessions,
        tauri_cmds::resume_session,
        tauri_cmds::list_events,
        tauri_cmds::rollback_session_events,
        tauri_cmds::list_rollback_points,
        tauri_cmds::submit_task,
        tauri_cmds::ask_side_question,
        tauri_cmds::ask_editor_question,
        tauri_cmds::cancel_editor_question,
        tauri_cmds::steer_session,
        tauri_cmds::enqueue_message,
        tauri_cmds::list_message_queue,
        tauri_cmds::cancel_message_queue_item,
        tauri_cmds::clear_message_queue,
        tauri_cmds::create_task,
        tauri_cmds::list_tasks,
        tauri_cmds::update_task_status,
        tauri_cmds::delete_task,
        tauri_cmds::get_run,
        tauri_cmds::list_runs_by_task,
        tauri_cmds::list_pending_approvals,
        tauri_cmds::resolve_approval,
        tauri_cmds::list_proposals,
        tauri_cmds::resolve_proposal,
        tauri_cmds::idle_check,
        tauri_cmds::get_idle_proposal_settings,
        tauri_cmds::set_idle_proposal_settings,
        tauri_cmds::list_dir,
        tauri_cmds::read_file,
        tauri_cmds::probe_source_path,
        tauri_cmds::read_external_file,
        tauri_cmds::resolve_authorization,
        tauri_cmds::set_agent_auth_policy,
        tauri_cmds::list_pending_authorizations,
        tauri_cmds::get_conversation_detail,
        tauri_cmds::write_file,
        tauri_cmds::create_file,
        tauri_cmds::create_dir,
        tauri_cmds::delete,
        tauri_cmds::rename,
        tauri_cmds::copy,
        tauri_cmds::git_status,
        tauri_cmds::git_log,
        tauri_cmds::git_stage,
        tauri_cmds::git_commit,
        tauri_cmds::git_push,
        tauri_cmds::git_worktrees,
        tauri_cmds::git_diff,
        tauri_cmds::git_staged_diff,
        tauri_cmds::list_commit_agents,
        tauri_cmds::ai_commit_generate,
        tauri_cmds::ai_commit_cancel,
        tauri_cmds::create_schedule,
        tauri_cmds::list_schedules,
        tauri_cmds::toggle_schedule,
        tauri_cmds::delete_schedule,
        tauri_cmds::upsert_provider,
        tauri_cmds::list_providers,
        tauri_cmds::delete_provider,
        tauri_cmds::test_provider_connection,
        tauri_cmds::list_provider_models,
        tauri_cmds::set_sensitive_tools,
        tauri_cmds::get_sensitive_tools,
        tauri_cmds::set_online_authorized,
        tauri_cmds::get_online_authorized,
        tauri_cmds::get_evolution_settings,
        tauri_cmds::set_evolution_settings,
        tauri_cmds::get_workspace,
        tauri_cmds::set_workspace,
        tauri_cmds::list_workspaces,
        tauri_cmds::add_workspace,
        tauri_cmds::remove_workspace,
        tauri_cmds::activate_workspace,
        tauri_cmds::get_active_workspace,
        tauri_cmds::workspace_create,
        tauri_cmds::workspace_add_directory,
        tauri_cmds::workspace_remove_directory,
        tauri_cmds::workspace_mount_directory,
        tauri_cmds::workspace_unmount_directory,
        tauri_cmds::workspace_reorder_directories,
        tauri_cmds::workspace_close,
        tauri_cmds::workspace_close_preview,
        tauri_cmds::workspace_switch,
        tauri_cmds::workspace_get_open,
        tauri_cmds::workspace_focus_directory,
        tauri_cmds::pin_workspace,
        tauri_cmds::unpin_workspace,
        tauri_cmds::remove_recent_workspace,
        tauri_cmds::clear_recent_workspaces,
        tauri_cmds::get_layout_snapshot,
        tauri_cmds::set_layout_snapshot,
        tauri_cmds::get_recent_workspaces,
        tauri_cmds::cross_workspace_search,
        tauri_cmds::cross_workspace_reference,
        tauri_cmds::cross_workspace_compare,
        tauri_cmds::list_orphan_sessions,
        tauri_cmds::detect_isolation_violations,
        tauri_cmds::reclaim_orphan_sessions,
        tauri_cmds::list_agent_profiles,
        tauri_cmds::upsert_agent_profile,
        tauri_cmds::delete_agent_profile,
        tauri_cmds::check_cli_agent,
        tauri_cmds::check_command_available,
        tauri_cmds::list_roles,
        tauri_cmds::upsert_role,
        tauri_cmds::delete_role,
        tauri_cmds::seed_builtin_roles,
        tauri_cmds::generate_role,
        tauri_cmds::get_role_director_binding,
        tauri_cmds::set_role_director_binding,
        tauri_cmds::get_routing_rules,
        tauri_cmds::set_routing_rules,
        tauri_cmds::route_capability,
        tauri_cmds::journal_rollback,
        tauri_cmds::list_teams,
        tauri_cmds::upsert_team,
        tauri_cmds::delete_team,
        tauri_cmds::list_whiteboard_notes,
        tauri_cmds::form_team,
        tauri_cmds::preview_team,
        tauri_cmds::run_team_on_task,
        tauri_cmds::steward_confirm_task_dispatch,
        tauri_cmds::steward_confirm_conversation_message,
        tauri_cmds::run_team_session,
        tauri_cmds::list_integrations,
        tauri_cmds::upsert_integration,
        tauri_cmds::delete_integration,
        tauri_cmds::test_integration,
        tauri_cmds::plugin_list,
        tauri_cmds::plugin_install_from_path,
        tauri_cmds::plugin_uninstall,
        tauri_cmds::plugin_open_dir,
        tauri_cmds::plugin_editor_call,
        tauri_cmds::plugin_config_call,
        tauri_cmds::app_setting_get,
        tauri_cmds::app_setting_set,
        tauri_cmds::list_mcp_servers,
        tauri_cmds::upsert_mcp_server,
        tauri_cmds::delete_mcp_server,
        tauri_cmds::set_mcp_server_enabled,
        tauri_cmds::approve_mcp_server,
        tauri_cmds::list_mcp_tools,
        tauri_cmds::get_view_scope,
        tauri_cmds::set_view_scope,
        tauri_cmds::create_conversation,
        tauri_cmds::list_conversations,
        tauri_cmds::get_conversation,
        tauri_cmds::set_conversation_agent,
        tauri_cmds::list_agent_options,
        tauri_cmds::update_conversation,
        tauri_cmds::add_conversation_agent,
        tauri_cmds::remove_conversation_agent,
        tauri_cmds::delete_conversation,
        tauri_cmds::clear_conversations,
        tauri_cmds::list_archived_conversations,
        tauri_cmds::restore_archived_conversation,
        tauri_cmds::delete_archived_conversation,
        tauri_cmds::get_agent_detail,
        tauri_cmds::submit_message,
        tauri_cmds::stop_conversation,
        tauri_cmds::remember_memory,
        tauri_cmds::recall_memory,
        tauri_cmds::memory_embedding_coverage,
        tauri_cmds::list_memory,
        tauri_cmds::list_memory_grants,
        tauri_cmds::decide_memory_grant,
        tauri_cmds::delete_memory,
        tauri_cmds::revoke_preference,
        tauri_cmds::evolution_reload_frontend,
        tauri_cmds::list_active_runs,
        tauri_cmds::cancel_run,
        tauri_cmds::save_attachment,
        tauri_cmds::list_attachments,
        tauri_cmds::delete_attachment,
        tauri_cmds::upsert_schedule,
        tauri_cmds::update_schedule,
        tauri_cmds::inject_context,
        tauri_cmds::list_injectable_sessions,
        tauri_cmds::list_injectable_rules,
        tauri_cmds::transcribe_audio,
        tauri_cmds::list_asr_models,
        tauri_cmds::steward_create_session,
        tauri_cmds::steward_list_sessions,
        tauri_cmds::steward_ensure_singleton_session,
        tauri_cmds::steward_list_session_messages,
        tauri_cmds::steward_send_message,
        tauri_cmds::steward_save_attachment,
        tauri_cmds::steward_get_context_usage,
        tauri_cmds::steward_optimize_prompt,
        tauri_cmds::get_context_usage,
        tauri_cmds::optimize_prompt,
        tauri_cmds::steward_get_attachment_limit,
        tauri_cmds::steward_get_settings,
        tauri_cmds::steward_update_soul,
        tauri_cmds::steward_update_binding,
        tauri_cmds::steward_clear_messages,
        tauri_cmds::steward_batch_delete_messages,
        tauri_cmds::steward_get_app_snapshot,
        tauri_cmds::steward_propose_config_change,
        tauri_cmds::steward_confirm_config_change,
        tauri_cmds::steward_cancel_config_change,
        tauri_cmds::steward_rollback_config_change,
        tauri_cmds::steward_get_dev_team,
        tauri_cmds::steward_set_dev_role_binding,
        tauri_cmds::steward_list_cycle_tasks,
        tauri_cmds::steward_cleanse_data,
        tauri_cmds::steward_list_data_pools,
        tauri_cmds::steward_trigger_evolution,
        tauri_cmds::steward_list_cycles,
        tauri_cmds::steward_get_cycle,
        tauri_cmds::steward_cancel_cycle,
        tauri_cmds::steward_list_artifacts,
        tauri_cmds::steward_get_artifact,
        tauri_cmds::steward_resolve_gate,
        tauri_cmds::steward_resolve_gate_batch,
        tauri_cmds::steward_list_gate_pending,
        tauri_cmds::steward_list_events,
        tauri_cmds::steward_set_online_authorization,
        tauri_cmds::sandbox_run_code,
        tauri_cmds::sandbox_build_app,
        tauri_cmds::sandbox_run_workbench_target,
        tauri_cmds::sandbox_list_tasks,
        tauri_cmds::sandbox_get_task,
        tauri_cmds::sandbox_cancel_task,
        tauri_cmds::sandbox_retry_artifact,
        tauri_cmds::sandbox_list_runtimes,
        tauri_cmds::get_sandbox_endpoint_info,
        tauri_cmds::resolve_home_dir,
        tauri_cmds::terminal_create,
        tauri_cmds::terminal_write,
        tauri_cmds::terminal_resize,
        tauri_cmds::terminal_kill,
        tauri_cmds::evolution_dry_run_preview,
        tauri_cmds::product_list,
        tauri_cmds::product_read,
        tauri_cmds::lsp_get_configs,
        tauri_cmds::lsp_set_config,
        tauri_cmds::lsp_get_statuses,
        tauri_cmds::lsp_redetect,
        tauri_cmds::lsp_config_source,
        tauri_cmds::lsp_start,
        tauri_cmds::lsp_stop,
        tauri_cmds::lsp_restart,
        tauri_cmds::lsp_log_tail,
        tauri_cmds::lsp_install,
        tauri_cmds::lsp_install_status,
        tauri_cmds::lsp_index,
        tauri_cmds::lsp_plugins_list,
        tauri_cmds::lsp_prepare_call_hierarchy,
        tauri_cmds::lsp_incoming_calls,
        tauri_cmds::lsp_outgoing_calls,
        tauri_cmds::lsp_prepare_type_hierarchy,
        tauri_cmds::lsp_supertypes,
        tauri_cmds::lsp_subtypes,
        tauri_cmds::lsp_open_virtual,
        tauri_cmds::lsp_cancel,
        tauri_cmds::lsp_completion,
        tauri_cmds::lsp_hover,
        tauri_cmds::lsp_definition,
        tauri_cmds::lsp_class_file_contents,
        tauri_cmds::lsp_declaration,
        tauri_cmds::lsp_references,
        tauri_cmds::lsp_references_stream,
        tauri_cmds::lsp_signature_help,
        tauri_cmds::lsp_formatting,
        tauri_cmds::lsp_document_symbols,
        tauri_cmds::lsp_prepare_rename,
        tauri_cmds::lsp_rename,
        tauri_cmds::lsp_workspace_symbols,
        tauri_cmds::lsp_type_definition,
        tauri_cmds::lsp_implementation,
        tauri_cmds::lsp_code_action,
        tauri_cmds::lsp_did_open,
        tauri_cmds::lsp_did_change,
        tauri_cmds::lsp_did_close,
        tauri_cmds::lsp_did_save,
        tauri_cmds::sdk_list_configs,
        tauri_cmds::sdk_list_builds,
        tauri_cmds::__nuomi_heartbeat,
    ])
}

/// Standalone bindings export (`pnpm contracts:gen`).
pub fn export_bindings() -> Result<(), Box<dyn std::error::Error>> {
    let ts = specta_typescript::Typescript::default()
        .bigint(specta_typescript::BigIntExportBehavior::Number)
        .header("// @ts-nocheck\n// GENERATED BY `pnpm contracts:gen` — DO NOT EDIT.");
    // Render to a string first and skip the file write when the content is
    // unchanged: rewriting on every debug launch would bump the mtime and
    // make the `tauri dev` file watcher restart the app in an endless loop.
    let rendered = specta_builder().export_str(&ts)?;
    // Anchor at the repo root via CARGO_MANIFEST_DIR (`src-tauri/`): a plain
    // relative path resolves against the process cwd, which is `src-tauri/`
    // under `tauri dev` but the repo root under `pnpm contracts:gen` — that
    // mismatch once wrote the bindings into the wrong tree on every launch
    // and made the dev watcher restart the app in an endless loop.
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../src/lib/ipc/bindings.gen.ts");
    if std::fs::read_to_string(&path)
        .map(|current| current == rendered)
        .unwrap_or(true)
    {
        return Ok(());
    }
    std::fs::write(&path, rendered)?;
    ts.format(&path).ok();
    Ok(())
}

/// Forwards one kernel event onto the right Tauri channel(s).
async fn forward_event(
    app: tauri::AppHandle,
    mut rx: tokio::sync::broadcast::Receiver<nuomi_core::harness::Event>,
) {
    loop {
        match rx.recv().await {
            Ok(ev) => {
                for (channel, wire) in events::partition_event(&ev) {
                    if let Err(e) = app.emit(&channel, wire) {
                        tracing::warn!(error = %e, channel = %channel, "emit failed");
                    }
                }
            }
            Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                tracing::warn!(skipped = n, "event bridge lagged");
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
        }
    }
}

/// Spawns a background loop that tails `change_log` and publishes
/// `change.<table>` domain events so the frontend can invalidate queries
/// in real time (plan §5.2 — CDC tail bridge).
fn spawn_change_stream(bus: nuomi_core::harness::EventBus, db_path: std::sync::Arc<str>) {
    tauri::async_runtime::spawn(async move {
        // One connection for the loop's whole life — it polls twice a second
        // for as long as the app runs.
        let mut conn = match open_tail_conn(&db_path).await {
            Ok(db) => Some(db),
            Err(e) => {
                tracing::warn!(error = %e, "change_stream failed to open the database");
                None
            }
        };
        // Start at the current high-water mark: replaying the whole history
        // on every boot would flood the frontend with stale `change.*` events
        // (the table is never pruned).
        let mut cursor = match conn.as_ref() {
            Some(db) => latest_change_seq(db),
            None => 0,
        };
        loop {
            let path = db_path.clone();
            let taken = conn.take();
            let polled = tokio::task::spawn_blocking(move || {
                let db = match taken {
                    Some(db) => db,
                    None => match nuomi_core::store::Db::open(&path) {
                        Ok(db) => db,
                        Err(e) => return (None, Err(e)),
                    },
                };
                let entries = nuomi_core::store::repos::change_log::tail_after(&db.0, cursor, 200);
                (Some(db), entries)
            })
            .await;

            match polled {
                Ok((db, Ok(entries))) => {
                    conn = db;
                    if entries.is_empty() {
                        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                        continue;
                    }
                    for entry in &entries {
                        let topic = format!("change.{}", entry.table_name);
                        let payload = serde_json::json!({
                            "rowId": entry.row_id,
                            "op": entry.op.as_str(),
                        });
                        bus.publish(nuomi_core::harness::Event::new(topic, payload));
                    }
                    cursor = entries.last().map(|e| e.seq).unwrap_or(cursor);
                    // Yield between batches: a large backlog must not starve
                    // the async runtime (or the webview) while it drains.
                    tokio::task::yield_now().await;
                }
                Ok((db, Err(e))) => {
                    conn = db;
                    tracing::warn!(error = %e, "change_stream tail failed");
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                }
                Err(e) => {
                    tracing::warn!(error = %e, "change_stream join failed");
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                }
            }
        }
    });
}

async fn open_tail_conn(
    db_path: &std::sync::Arc<str>,
) -> Result<nuomi_core::store::Db, nuomi_core::store::StoreError> {
    let path = db_path.clone();
    tokio::task::spawn_blocking(move || {
        let db = nuomi_core::store::Db::open(&path)?;
        nuomi_core::store::migrations::run(&db.0)?;
        Ok::<_, nuomi_core::store::StoreError>(db)
    })
    .await
    .unwrap_or_else(|e| {
        Err(nuomi_core::store::StoreError::Sqlite(
            rusqlite::Error::ToSqlConversionFailure(Box::new(e)),
        ))
    })
}

/// High-water mark of `change_log`: the stream only publishes changes made
/// after boot.
fn latest_change_seq(db: &nuomi_core::store::Db) -> i64 {
    db.0.query_row("SELECT COALESCE(MAX(seq), 0) FROM change_log", [], |row| {
        row.get(0)
    })
    .unwrap_or(0)
}

/// Log file retention: daily-rolled files older than this are removed at boot.
const LOG_RETENTION_DAYS: u64 = 14;

/// Installs the tracing subscriber with two layers sharing one filter:
/// console (honoring `RUST_LOG`, default `info`) and a non-blocking daily
/// file under `log_dir` (`nuomi.log.<date>`) so plugin/LSP/install errors are
/// forensically available in packaged GUI runs — the console nobody watches.
/// Must be called from `setup` (needs the app-data dir); a second install is
/// a no-op. The worker guard is deliberately leaked: the writer thread lives
/// as long as the process, which is exactly the log's lifetime.
fn init_tracing(log_dir: &std::path::Path) {
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let file_appender = tracing_appender::rolling::daily(log_dir, "nuomi.log");
    let (writer, guard) = tracing_appender::non_blocking(file_appender);
    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer())
        .with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(writer),
        )
        .try_init();
    std::mem::forget(guard);
}

/// Removes rolled log files older than `LOG_RETENTION_DAYS` from `log_dir`.
/// Matches the `nuomi.log.<date>` naming the daily appender produces;
/// best-effort (individual failures are ignored — a locked file on Windows
/// must not block boot).
pub fn cleanup_old_logs(log_dir: &std::path::Path, keep_days: u64) -> usize {
    let cutoff =
        std::time::SystemTime::now() - std::time::Duration::from_secs(keep_days * 24 * 60 * 60);
    let Ok(entries) = std::fs::read_dir(log_dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("nuomi.log.") {
            continue;
        }
        let expired = entry
            .metadata()
            .and_then(|m| m.modified())
            .map(|mtime| mtime < cutoff)
            .unwrap_or(false);
        if expired && std::fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Persists every panic (any thread) to `%TEMP%\nuomi-panic.log` before the
/// default handler prints it. A vanishing window with no console attached
/// loses the panic text otherwise — the log is the only forensic trail left.
/// Strip characters Tauri rejects in event names (anything outside
/// alphanumeric, `-`, `/`, `:`, `_`). LSP methods like `$/progress` carry a
/// `$` which makes `app.emit` fail for every notification — the sanitized
/// tail rides as the event name while the original method stays in the
/// payload for consumers that need to filter on it.
///
/// A leading `/` is trimmed after filtering because the caller prefixes
/// `lsp://`: keeping it would emit `lsp:///progress`, whose empty authority
/// segment Tauri rejects. Inner slashes (`textDocument/publishDiagnostics`)
/// stay, as the prefix needs exactly one separator.
fn event_name_part(method: &str) -> String {
    let filtered: String = method
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '/' | ':' | '_'))
        .collect();
    filtered.trim_start_matches('/').to_string()
}

fn install_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "unknown payload".to_string()
        };
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown location".to_string());
        let msg = format!("panic at {location}: {payload}\n");
        eprintln!("{msg}");
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(std::env::temp_dir().join("nuomi-panic.log"))
        {
            use std::io::Write as _;
            let _ = f.write_all(msg.as_bytes());
        }
        default_hook(info);
    }));
}

/// Bootstraps the kernel off the window-critical path: runs inside a task on
/// the Tauri async runtime while the main thread returns to the event loop
/// and the (config-defined) window paints immediately. Once the state is
/// ready it is managed into Tauri, background services start, `kernel-ready`
/// is emitted and provider warming is kicked off as a detached task.
async fn boot_and_wire(
    app: tauri::AppHandle,
    db_path: std::path::PathBuf,
    provider: ProviderSource,
    default_workspace: std::path::PathBuf,
) {
    let started = std::time::Instant::now();
    match AppState::boot(db_path, provider, default_workspace).await {
        Ok(state) => {
            let boot_ms = started.elapsed().as_millis() as u64;

            // Event bridge: kernel bus → ADR-0002 channels.
            let rx = state.kernel.context().subscribe();
            tauri::async_runtime::spawn(forward_event(app.clone(), rx));

            // CDC change stream: tail change_log → domain events (plan §5.2).
            spawn_change_stream(state.kernel.context().bus(), state.db_path.clone());

            // Scheduler background runner + notification dispatcher. Both
            // spawn tokio tasks internally — we are already inside the
            // async runtime context here (no block_on needed).
            let runner = nuomi_core::services::SchedulerRunner::new(
                state.db_path.clone(),
                std::time::Duration::from_secs(5),
            )
            .with_bus(state.kernel.context().bus())
            .spawn();
            app.manage(runner);
            notifier::spawn(&state);
            schedule_dispatcher::spawn(&state);

            let seed_db = state.db_path.clone();
            let warm_db = state.db_path.clone();

            // Terminal manager (ADR-0024 Part B): construct with a Tauri
            // emitter so terminal output flows to the frontend via events.
            let emitter = std::sync::Arc::new(commands::TauriTerminalEmitter { app: app.clone() });
            let terminal_mgr =
                nuomi_core::services::terminal_manager::TerminalManager::new(emitter);
            *state.terminal_manager.write().unwrap() = Some(terminal_mgr);

            app.manage(state);

            // First-launch preset seeding: idempotent upsert of the built-in
            // role catalog. Off the critical path; failures are logged only.
            tauri::async_runtime::spawn_blocking(move || {
                match nuomi_core::store::Db::open(&seed_db) {
                    Ok(mut db) => {
                        match nuomi_core::services::presets::seed_builtin_roles(&mut db.0) {
                            Ok(report) => tracing::info!(
                                inserted = report.inserted,
                                updated = report.updated,
                                skipped = report.skipped,
                                "preset roles seeded"
                            ),
                            Err(e) => tracing::warn!(error = %e, "preset role seeding failed"),
                        }
                    }
                    Err(e) => tracing::warn!(error = %e, "preset seeding db open failed"),
                }
            });

            if let Err(e) = app.emit(KERNEL_READY_EVENT, ()) {
                tracing::warn!(error = %e, "failed to emit kernel-ready");
            }

            // Provider connection warming: DNS/TLS pre-connect against every
            // enabled base URL. Deliberately off the critical path; failures
            // are logged and never propagate.
            tauri::async_runtime::spawn(async move {
                let warm_started = std::time::Instant::now();
                let results = nuomi_core::providers::warm_from_store(warm_db).await;
                for r in &results {
                    tracing::info!(
                        base_url = %r.base_url,
                        ok = r.ok,
                        latency_ms = r.latency_ms,
                        "provider warm probe"
                    );
                }
                tracing::info!(
                    count = results.len(),
                    elapsed_ms = warm_started.elapsed().as_millis() as u64,
                    "provider warming finished"
                );
            });

            tracing::info!(
                boot_ms,
                ready_ms = started.elapsed().as_millis() as u64,
                "kernel ready (window shown independently of boot)"
            );

            // LSP diagnostic forwarder (ADR-0027 L5): drains server notifications
            // from all running LS processes and emits them as Tauri events for the
            // frontend to consume (textDocument/publishDiagnostics → Monaco markers).
            let lsp_app = app.clone();
            tauri::async_runtime::spawn(async move {
                let state = lsp_app.state::<AppState>();
                let manager = Arc::clone(&state.lsp_manager);
                loop {
                    let notifications = manager.drain_notifications().await;
                    for (lang, notif) in notifications {
                        let event_name = format!("lsp://{}", event_name_part(&notif.method));
                        let payload = serde_json::json!({
                            "language": lang.as_str(),
                            "method": notif.method,
                            "params": notif.params,
                        });
                        if let Err(e) = lsp_app.emit(&event_name, &payload) {
                            tracing::warn!(error = %e, event = %event_name, "LSP event emit failed");
                        }
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            });
        }
        Err(e) => {
            tracing::error!(
                error = %e,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "kernel boot failed"
            );
            let _ = app.emit(KERNEL_FAILED_EVENT, e.to_string());
        }
    }
}

pub fn run() {
    install_panic_hook();
    let builder = specta_builder();
    #[cfg(debug_assertions)]
    if let Err(e) = export_bindings() {
        eprintln!("bindings export failed: {e}");
    }

    let app = tauri::Builder::default()
        // OS folder picker for the 切换工作区 dialog (WorkspaceDialog.tsx).
        .plugin(tauri_plugin_dialog::init())
        // System-browser opening for source links (chat_rich_bind spec 5.2.3).
        .plugin(tauri_plugin_opener::init())
        .invoke_handler(builder.invoke_handler())
        .setup(move |app| {
            builder.mount_events(app);
            // File logging before anything else logs: the app-data dir is
            // available here (run() runs before setup, where it is not).
            let logs_dir = app
                .path()
                .app_data_dir()
                .unwrap_or_else(|_| std::path::PathBuf::from("."))
                .join("logs");
            let _ = std::fs::create_dir_all(&logs_dir);
            cleanup_old_logs(&logs_dir, LOG_RETENTION_DAYS);
            init_tracing(&logs_dir);
            // OS-level fallbacks for white-screen recovery (tray + shortcut +
            // watchdog). Installed before kernel boot so they are active even
            // if boot_and_wire never completes.
            shell_resilience::install(app.handle().clone())?;
            let db_path = std::env::var_os("NUOMI_DB_PATH")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| {
                    app.path()
                        .app_data_dir()
                        .unwrap_or_else(|_| std::path::PathBuf::from("."))
                        .join("nuomi.db")
                });
            // Editor sandbox defaults under the app data dir — never the
            // process cwd (see `AppState::boot_with_secrets` docs).
            let default_workspace = app
                .path()
                .app_data_dir()
                .unwrap_or_else(|_| std::path::PathBuf::from("."))
                .join("sandbox");
            let _ = std::fs::create_dir_all(&default_workspace);
            let api_key = std::env::var("NUOMI_API_KEY").unwrap_or_default();
            let base_url = std::env::var("NUOMI_BASE_URL")
                .unwrap_or_else(|_| "https://api.openai.com/v1".to_string());
            let model = std::env::var("NUOMI_MODEL").unwrap_or_else(|_| "gpt-4o-mini".to_string());
            let provider = nuomi_core::facade::ProviderSource::Endpoint(
                nuomi_core::facade::ProviderEndpoint {
                    protocol: nuomi_core::domain::ProviderProtocol::OpenAiCompatible,
                    base_url,
                    api_key,
                    model,
                },
            );

            // Kernel boot moved OFF the setup hook: the setup hook runs on
            // the main thread before the event loop pumps, so any blocking
            // here (SQLite migrations, fs IO) delays window paint for the
            // whole duration. Only cheap path computation stays synchronous;
            // everything else happens in `boot_and_wire` on the async
            // runtime while the window appears immediately.
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(boot_and_wire(
                handle,
                db_path.clone(),
                provider,
                default_workspace,
            ));
            // Authorization sweeper (chat_rich_bind spec 5.4.1-7/8, D5): a
            // 5s scan resolves timed-out pending requests by the RoleAgent's
            // default policy (or emits the one-shot reminder event when no
            // policy exists). Frontend timers would die with tab switches —
            // the sweeper must outlive the UI.
            tauri::async_runtime::spawn(async move {
                let hub = nuomi_core::services::authorization::global_hub().clone();
                let db_path = db_path.to_string_lossy().to_string();
                let mut ticker = tokio::time::interval(std::time::Duration::from_millis(
                    nuomi_core::services::authorization::SWEEP_INTERVAL_MS,
                ));
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    ticker.tick().await;
                    if let Err(e) =
                        nuomi_core::services::authorization::sweep_once(&db_path, &hub).await
                    {
                        tracing::warn!(error = %e, "authorization sweep failed");
                    }
                }
            });
            Ok(())
        })
        .build(tauri::generate_context!())
        .map_err(|err| {
            // A window that disappears along with the process is usually this
            // path: the event loop surfaced a fatal error (most often the
            // WebView2 process going away). Persist it before the panic so the
            // cause survives the process.
            let msg = format!("nuomi shell run() error: {err}");
            eprintln!("{msg}");
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(std::env::temp_dir().join("nuomi-shell-crash.log"))
            {
                use std::io::Write as _;
                let _ = writeln!(f, "{msg}");
            }
            err
        })
        .expect("error while building nuomi shell");

    // LSP graceful shutdown (ADR-0032 R1): on app exit send shutdown/exit to
    // every running server (each bounded by 2s) instead of leaking children.
    app.run(|app_handle, event| {
        if let tauri::RunEvent::Exit = event {
            let state = app_handle.state::<AppState>();
            let manager = Arc::clone(&state.lsp_manager);
            tauri::async_runtime::block_on(manager.stop_all());
        }
    });
}

#[cfg(test)]
mod log_cleanup_tests {
    use super::*;

    #[test]
    fn cleanup_keeps_fresh_and_removes_expired_log_files() {
        let dir = tempfile::tempdir().unwrap();
        let fresh = dir.path().join("nuomi.log.2099-01-01");
        let stale = dir.path().join("nuomi.log.2000-01-01");
        let other = dir.path().join("nuomi.db");
        for p in [&fresh, &stale, &other] {
            std::fs::write(p, b"x").unwrap();
        }
        // Backdate the stale file beyond the retention window.
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(30 * 24 * 60 * 60);
        let file = std::fs::File::options().write(true).open(&stale).unwrap();
        file.set_times(std::fs::FileTimes::new().set_modified(old))
            .unwrap();
        drop(file);

        let removed = cleanup_old_logs(dir.path(), LOG_RETENTION_DAYS);
        assert_eq!(removed, 1, "only the stale rolled log is removed");
        assert!(fresh.is_file(), "fresh log survives");
        assert!(other.is_file(), "non-log files are never touched");
        assert!(!stale.exists(), "stale log is gone");
    }

    #[test]
    fn cleanup_is_tolerant_of_missing_dir_and_unparsable_names() {
        // Nonexistent dir → zero removals, no panic.
        let missing = std::env::temp_dir().join("nuomi_no_such_logs_dir_12345");
        assert_eq!(cleanup_old_logs(&missing, 14), 0);
        // A directory entry named like a log (directory, not file) is skipped.
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("nuomi.log.not-a-date");
        std::fs::create_dir(&fake).unwrap();
        assert_eq!(cleanup_old_logs(dir.path(), 14), 0);
        assert!(fake.is_dir());
    }
}

#[cfg(test)]
mod event_name_tests {
    use super::*;

    #[test]
    fn event_name_strips_chars_tauri_rejects() {
        assert_eq!(event_name_part("$/progress"), "progress");
        assert_eq!(
            event_name_part("textDocument/publishDiagnostics"),
            "textDocument/publishDiagnostics"
        );
        assert_eq!(event_name_part("window/showMessage"), "window/showMessage");
        assert_eq!(event_name_part(""), "");
        assert_eq!(event_name_part("$$$"), "");
        assert_eq!(event_name_part("a$b_c-d/e:f"), "ab_c-d/e:f");
    }
}
