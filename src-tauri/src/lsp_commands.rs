//! LSP IPC commands (ADR-0027 L2 / ADR-0032 R1): thin validation + forwarding
//! to LspManager.
//!
//! All commands follow the same pattern as commands.rs: `impl_*` free functions
//! testable without a Tauri runtime, returning `Result<T, IpcError>`.
//!
//! ADR-0032 R1 contract:
//! - Every query carries `id` (frontend-generated, drives `lsp_cancel`) and
//!   `seq` (the document sync the frontend has last sent). Queries wait up to
//!   500ms for `seq` to be applied before hitting the server (`ContentModified`
//!   on timeout), and can be cancelled via the manager's token table.
//! - `did_change` carries incremental `contentChanges` + `seq`; the DocStore
//!   applies them in seq order and mirrors the text (reorder-safe).

use serde::{Deserialize, Serialize};
use std::future::Future;
use std::sync::Arc;

use nuomi_core::lsp::{
    docstore::ContentChange,
    types::{LspLanguageId, LspServerConfig, LspServerStatus},
    ConfigSource, LspClient, LspError, LspManager,
};

use crate::ipc_error::IpcError;
use crate::state::AppState;

// ---------- DTOs ----------

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
pub struct LspServerConfigDto {
    pub language: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub env: Vec<(String, String)>,
    #[serde(default)]
    pub working_dir: Option<String>,
    #[serde(default = "default_init_timeout")]
    pub init_timeout_secs: u64,
}

fn default_true() -> bool {
    true
}

fn default_init_timeout() -> u64 {
    30
}

impl From<LspServerConfig> for LspServerConfigDto {
    fn from(cfg: LspServerConfig) -> Self {
        Self {
            language: cfg.language.as_str().to_string(),
            command: cfg.command,
            args: cfg.args,
            enabled: cfg.enabled,
            env: cfg.env,
            working_dir: cfg.working_dir,
            init_timeout_secs: cfg.init_timeout_secs,
        }
    }
}

impl From<LspServerConfigDto> for LspServerConfig {
    fn from(dto: LspServerConfigDto) -> Self {
        Self {
            language: LspLanguageId::new(dto.language),
            command: dto.command,
            args: dto.args,
            enabled: dto.enabled,
            env: dto.env,
            working_dir: dto.working_dir,
            init_timeout_secs: dto.init_timeout_secs,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
pub struct LspServerStatusDto {
    pub language: String,
    pub status: String,
}

impl From<(LspLanguageId, LspServerStatus)> for LspServerStatusDto {
    fn from((lang, status): (LspLanguageId, LspServerStatus)) -> Self {
        Self {
            language: lang.as_str().to_string(),
            status: status.to_string(),
        }
    }
}

/// One incremental content change. `range = [startLine, startCharacter,
/// endLine, endCharacter]` (0-based, UTF-16); `null` range = full-text
/// replacement.
#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
pub struct LspContentChangeDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<[u32; 4]>,
    pub text: String,
}

impl From<LspContentChangeDto> for ContentChange {
    fn from(dto: LspContentChangeDto) -> Self {
        ContentChange {
            range: dto.range.map(|[sl, sc, el, ec]| (sl, sc, el, ec)),
            text: dto.text,
        }
    }
}

// ---------- config commands ----------

pub async fn impl_lsp_get_configs(state: &AppState) -> Result<Vec<LspServerConfigDto>, IpcError> {
    let manager = &state.lsp_manager;
    let languages = manager.known_languages().await;
    let mut configs = Vec::new();
    for lang in languages {
        if let Some(cfg) = manager.effective_config(&lang).await {
            configs.push(cfg.into());
        }
    }
    Ok(configs)
}

pub async fn impl_lsp_set_config(
    state: &AppState,
    config: LspServerConfigDto,
) -> Result<(), IpcError> {
    state.lsp_manager.set_user_config(config.into()).await;
    Ok(())
}

pub async fn impl_lsp_get_statuses(state: &AppState) -> Result<Vec<LspServerStatusDto>, IpcError> {
    let statuses = state.lsp_manager.all_statuses().await;
    Ok(statuses.into_iter().map(Into::into).collect())
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
pub struct ConfigSourceDto {
    pub language: String,
    pub source: String,
}

impl From<(LspLanguageId, ConfigSource)> for ConfigSourceDto {
    fn from((lang, source): (LspLanguageId, ConfigSource)) -> Self {
        let source = match source {
            ConfigSource::User => "user",
            ConfigSource::AutoDetected => "autodetected",
            ConfigSource::Default => "default",
            ConfigSource::None => "none",
        };
        Self {
            language: lang.as_str().to_string(),
            source: source.to_string(),
        }
    }
}

/// Force re-detection for a language, returning the newly detected config.
pub async fn impl_lsp_redetect(
    state: &AppState,
    language: String,
) -> Result<Option<LspServerConfigDto>, IpcError> {
    let lang = LspLanguageId::new(language);
    Ok(state.lsp_manager.redetect(&lang).await.map(Into::into))
}

/// Get the config source for a language (user / autodetected / default / none).
pub async fn impl_lsp_config_source(
    state: &AppState,
    language: String,
) -> Result<ConfigSourceDto, IpcError> {
    let lang = LspLanguageId::new(language);
    Ok((lang.clone(), state.lsp_manager.config_source(&lang).await).into())
}

// ---------- lifecycle commands ----------

pub async fn impl_lsp_start(
    state: &AppState,
    language: String,
    root_uri: String,
) -> Result<(), IpcError> {
    let lang = LspLanguageId::new(language);
    state
        .lsp_manager
        .ensure_started(&lang, &root_uri)
        .await
        .map_err(IpcError::from)?;
    Ok(())
}

pub async fn impl_lsp_stop(state: &AppState, language: String) -> Result<(), IpcError> {
    let lang = LspLanguageId::new(language);
    state
        .lsp_manager
        .stop(&lang)
        .await
        .map_err(IpcError::from)?;
    Ok(())
}

/// Restart a language server: graceful stop, then lazy start + initialize
/// (with DocStore replay for still-open documents).
pub async fn impl_lsp_restart(
    state: &AppState,
    language: String,
    root_uri: String,
) -> Result<(), IpcError> {
    let lang = LspLanguageId::new(language);
    state
        .lsp_manager
        .restart(&lang, &root_uri)
        .await
        .map_err(IpcError::from)
}

/// Tail of the LSP log ring buffer (stderr lines, oldest last).
pub async fn impl_lsp_log_tail(state: &AppState, n: usize) -> Result<Vec<String>, IpcError> {
    Ok(state.lsp_manager.log_tail(n).await)
}

// ---------- cancellation ----------

/// Cancel an in-flight request by its frontend-issued id.
pub async fn impl_lsp_cancel(state: &AppState, id: u64) -> Result<(), IpcError> {
    state.lsp_manager.cancel_request(id).await;
    Ok(())
}

// ---------- request-response commands (forward to LS) ----------

async fn get_client(
    state: &AppState,
    language: &str,
    root_uri: &str,
) -> Result<Arc<LspClient>, IpcError> {
    let lang = LspLanguageId::new(language);
    state
        .lsp_manager
        .ensure_started(&lang, root_uri)
        .await
        .map_err(IpcError::from)
}

/// Shared query path: wait for the frontend's document sync to be applied,
/// then run the request under the cancellation token registered for `id`.
/// Cancelling the token aborts the task; the server-side computation is
/// abandoned (its late response is dropped by the client reader).
async fn run_cancellable<F, T>(
    state: &AppState,
    id: u64,
    uri: &str,
    seq: u64,
    make_fut: impl FnOnce(String) -> F,
) -> Result<T, IpcError>
where
    F: Future<Output = Result<T, LspError>>,
{
    let normalized = LspManager::normalize_doc_uri(uri)?;
    state
        .lsp_manager
        .wait_doc_applied(&normalized, seq)
        .await
        .map_err(IpcError::from)?;
    let token = state.lsp_manager.register_cancel(id).await;
    let result = tokio::select! {
        biased;
        _ = token.cancelled() => Err(LspError::Cancelled),
        r = make_fut(normalized.clone()) => r,
    };
    state.lsp_manager.unregister_cancel(id).await;
    result.map_err(IpcError::from)
}

pub async fn impl_lsp_completion(
    state: &AppState,
    language: String,
    root_uri: String,
    uri: String,
    line: u32,
    character: u32,
    id: u64,
    seq: u64,
) -> Result<serde_json::Value, IpcError> {
    let client = get_client(state, &language, &root_uri).await?;
    run_cancellable(state, id, &uri, seq, |uri| async move {
        client.completion(&uri, line, character).await
    })
    .await
}

pub async fn impl_lsp_hover(
    state: &AppState,
    language: String,
    root_uri: String,
    uri: String,
    line: u32,
    character: u32,
    id: u64,
    seq: u64,
) -> Result<serde_json::Value, IpcError> {
    let client = get_client(state, &language, &root_uri).await?;
    run_cancellable(state, id, &uri, seq, |uri| async move {
        client.hover(&uri, line, character).await
    })
    .await
}

pub async fn impl_lsp_definition(
    state: &AppState,
    language: String,
    root_uri: String,
    uri: String,
    line: u32,
    character: u32,
    id: u64,
    seq: u64,
) -> Result<serde_json::Value, IpcError> {
    let client = get_client(state, &language, &root_uri).await?;
    run_cancellable(state, id, &uri, seq, |uri| async move {
        client.definition(&uri, line, character).await
    })
    .await
}

pub async fn impl_lsp_references(
    state: &AppState,
    language: String,
    root_uri: String,
    uri: String,
    line: u32,
    character: u32,
    id: u64,
    seq: u64,
) -> Result<serde_json::Value, IpcError> {
    let client = get_client(state, &language, &root_uri).await?;
    run_cancellable(state, id, &uri, seq, |uri| async move {
        client.references(&uri, line, character).await
    })
    .await
}

pub async fn impl_lsp_signature_help(
    state: &AppState,
    language: String,
    root_uri: String,
    uri: String,
    line: u32,
    character: u32,
    id: u64,
    seq: u64,
) -> Result<serde_json::Value, IpcError> {
    let client = get_client(state, &language, &root_uri).await?;
    run_cancellable(state, id, &uri, seq, |uri| async move {
        client.signature_help(&uri, line, character).await
    })
    .await
}

pub async fn impl_lsp_formatting(
    state: &AppState,
    language: String,
    root_uri: String,
    uri: String,
    id: u64,
    seq: u64,
) -> Result<serde_json::Value, IpcError> {
    let client = get_client(state, &language, &root_uri).await?;
    run_cancellable(state, id, &uri, seq, |uri| async move {
        client.formatting(&uri).await
    })
    .await
}

pub async fn impl_lsp_document_symbols(
    state: &AppState,
    language: String,
    root_uri: String,
    uri: String,
    id: u64,
    seq: u64,
) -> Result<serde_json::Value, IpcError> {
    let client = get_client(state, &language, &root_uri).await?;
    run_cancellable(state, id, &uri, seq, |uri| async move {
        client.document_symbols(&uri).await
    })
    .await
}

pub async fn impl_lsp_prepare_rename(
    state: &AppState,
    language: String,
    root_uri: String,
    uri: String,
    line: u32,
    character: u32,
    id: u64,
    seq: u64,
) -> Result<serde_json::Value, IpcError> {
    let client = get_client(state, &language, &root_uri).await?;
    run_cancellable(state, id, &uri, seq, |uri| async move {
        client.prepare_rename(&uri, line, character).await
    })
    .await
}

pub async fn impl_lsp_rename(
    state: &AppState,
    language: String,
    root_uri: String,
    uri: String,
    line: u32,
    character: u32,
    new_name: String,
    id: u64,
    seq: u64,
) -> Result<serde_json::Value, IpcError> {
    let client = get_client(state, &language, &root_uri).await?;
    run_cancellable(state, id, &uri, seq, |uri| async move {
        client.rename(&uri, line, character, &new_name).await
    })
    .await
}

pub async fn impl_lsp_workspace_symbols(
    state: &AppState,
    language: String,
    root_uri: String,
    query: String,
    id: u64,
) -> Result<serde_json::Value, IpcError> {
    let client = get_client(state, &language, &root_uri).await?;
    // Workspace-level query: no document seq to wait for.
    state.lsp_manager.register_cancel(id).await;
    let result = client.workspace_symbol(&query).await;
    state.lsp_manager.unregister_cancel(id).await;
    result.map_err(IpcError::from)
}

pub async fn impl_lsp_type_definition(
    state: &AppState,
    language: String,
    root_uri: String,
    uri: String,
    line: u32,
    character: u32,
    id: u64,
    seq: u64,
) -> Result<serde_json::Value, IpcError> {
    let client = get_client(state, &language, &root_uri).await?;
    run_cancellable(state, id, &uri, seq, |uri| async move {
        client.type_definition(&uri, line, character).await
    })
    .await
}

pub async fn impl_lsp_implementation(
    state: &AppState,
    language: String,
    root_uri: String,
    uri: String,
    line: u32,
    character: u32,
    id: u64,
    seq: u64,
) -> Result<serde_json::Value, IpcError> {
    let client = get_client(state, &language, &root_uri).await?;
    run_cancellable(state, id, &uri, seq, |uri| async move {
        client.implementation(&uri, line, character).await
    })
    .await
}

pub async fn impl_lsp_code_action(
    state: &AppState,
    language: String,
    root_uri: String,
    uri: String,
    line: u32,
    character: u32,
    diagnostics: serde_json::Value,
    id: u64,
    seq: u64,
) -> Result<serde_json::Value, IpcError> {
    let client = get_client(state, &language, &root_uri).await?;
    run_cancellable(state, id, &uri, seq, |uri| async move {
        client.code_action(&uri, line, character, diagnostics).await
    })
    .await
}

// ---------- notification commands (fire-and-forget to LS) ----------

pub async fn impl_lsp_did_open(
    state: &AppState,
    language: String,
    root_uri: String,
    uri: String,
    language_id: String,
    seq: u64,
    text: String,
) -> Result<(), IpcError> {
    let lang = LspLanguageId::new(language);
    state
        .lsp_manager
        .doc_open(&lang, &root_uri, &uri, seq, &language_id, &text)
        .await
        .map_err(IpcError::from)
}

pub async fn impl_lsp_did_change(
    state: &AppState,
    language: String,
    root_uri: String,
    uri: String,
    seq: u64,
    changes: Vec<LspContentChangeDto>,
) -> Result<(), IpcError> {
    let lang = LspLanguageId::new(language);
    let content_changes: Vec<ContentChange> = changes.into_iter().map(Into::into).collect();
    state
        .lsp_manager
        .doc_change(&lang, &root_uri, &uri, seq, content_changes)
        .await
        .map_err(IpcError::from)
}

pub async fn impl_lsp_did_close(
    state: &AppState,
    language: String,
    root_uri: String,
    uri: String,
) -> Result<(), IpcError> {
    let lang = LspLanguageId::new(language);
    state
        .lsp_manager
        .doc_close(&lang, &root_uri, &uri)
        .await
        .map_err(IpcError::from)
}

pub async fn impl_lsp_did_save(
    state: &AppState,
    language: String,
    root_uri: String,
    uri: String,
    text: String,
) -> Result<(), IpcError> {
    let lang = LspLanguageId::new(language);
    state
        .lsp_manager
        .doc_save(&lang, &root_uri, &uri, &text)
        .await
        .map_err(IpcError::from)
}
