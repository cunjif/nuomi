//! LSP IPC commands (ADR-0027 L2 / ADR-0032 R1+R2): thin validation +
//! forwarding to LspManager.
//!
//! ADR-0032 R2 contract:
//! - Query parameters collapse into request structs (`LspPosReq` & co), so
//!   the flat-parameter era (and its `too_many_arguments` waivers) is over.
//! - The seven hover/navigation commands return semantic DTOs normalized in
//!   core (`HoverDto` Markdown blocks, `LocationDto`, `DocSymbolDto`,
//!   `WsSymbolDto`) wrapped in `NavResult` (`source` + `precision`) — IPC
//!   consumers never see LSP union shapes.
//! - Every query carries `id` (drives `lsp_cancel`) and `seq` (the document
//!   sync the frontend last sent; 500ms wait → ContentModified on timeout).
//! - completion/signatureHelp/formatting/codeAction/rename/prepareRename
//!   still return the raw LSP JSON value (DTO-ification deferred).

use serde::{Deserialize, Serialize};
use std::future::Future;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

use nuomi_core::lsp::{
    docstore::ContentChange,
    mux::LocationKind,
    provider::{NavRequest, WsSymbolRequest},
    types::{LspLanguageId, LspServerConfig, LspServerStatus},
    ConfigSource, DocSymbolDto, HoverDto, LocationDto, LspClient, LspError, LspManager, NavResult,
    Precision, WsSymbolDto,
};

use crate::ipc_error::IpcError;
use crate::state::AppState;

// ---------- request DTOs ----------

/// Position query: `hover` / `definition` / `references` / `signatureHelp` /
/// `prepareRename` / `typeDefinition` / `implementation` / `completion`.
#[derive(Debug, Clone, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct LspPosReq {
    pub id: u64,
    pub seq: u64,
    pub line: u32,
    pub character: u32,
}

/// Whole-document query: `formatting` / `documentSymbols` (the latter is a
/// navigation command and goes through the mux).
#[derive(Debug, Clone, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct LspDocReq {
    pub id: u64,
    pub seq: u64,
}

#[derive(Debug, Clone, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct LspRenameReq {
    pub id: u64,
    pub seq: u64,
    pub line: u32,
    pub character: u32,
    pub new_name: String,
}

#[derive(Debug, Clone, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct LspCodeActionReq {
    pub id: u64,
    pub seq: u64,
    pub line: u32,
    pub character: u32,
    pub diagnostics: serde_json::Value,
}

#[derive(Debug, Clone, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct LspWsSymbolReq {
    pub id: u64,
    pub query: String,
}

// ---------- result DTOs (specta mirrors of core lsp/dto.rs) ----------

#[derive(Debug, Clone, Copy, Serialize, Deserialize, specta::Type, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum LspPrecisionDto {
    Precise,
    SearchBased,
}

impl From<Precision> for LspPrecisionDto {
    fn from(p: Precision) -> Self {
        match p {
            Precision::Precise => Self::Precise,
            Precision::SearchBased => Self::SearchBased,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct LspPositionDto {
    pub line: u32,
    pub character: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct LspRangeDto {
    pub start: LspPositionDto,
    pub end: LspPositionDto,
}

impl From<nuomi_core::lsp::dto::RangeDto> for LspRangeDto {
    fn from(r: nuomi_core::lsp::dto::RangeDto) -> Self {
        Self {
            start: LspPositionDto {
                line: r.start.line,
                character: r.start.character,
            },
            end: LspPositionDto {
                line: r.end.line,
                character: r.end.character,
            },
        }
    }
}

/// Hover normalized to Markdown blocks (design §7.4): the frontend renders
/// `contents` as-is — no LSP union shapes ever cross the IPC boundary.
#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct LspHoverDto {
    pub source: String,
    pub precision: LspPrecisionDto,
    pub contents: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<LspRangeDto>,
}

impl From<HoverDto> for LspHoverDto {
    fn from(h: HoverDto) -> Self {
        Self {
            source: h.source,
            precision: h.precision.into(),
            contents: h.contents,
            range: h.range.map(Into::into),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct LspLocationDto {
    pub uri: String,
    pub range: LspRangeDto,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_selection_range: Option<LspRangeDto>,
}

impl From<LocationDto> for LspLocationDto {
    fn from(l: LocationDto) -> Self {
        Self {
            uri: l.uri,
            range: l.range.into(),
            origin_selection_range: l.origin_selection_range.map(Into::into),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct LspDocSymbolDto {
    pub name: String,
    pub kind: i64,
    pub range: LspRangeDto,
    pub selection_range: LspRangeDto,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub children: Vec<LspDocSymbolDto>,
}

impl From<DocSymbolDto> for LspDocSymbolDto {
    fn from(s: DocSymbolDto) -> Self {
        Self {
            name: s.name,
            kind: s.kind,
            range: s.range.into(),
            selection_range: s.selection_range.into(),
            detail: s.detail,
            children: s.children.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct LspWsSymbolDto {
    pub name: String,
    pub kind: i64,
    pub location: LspLocationDto,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container_name: Option<String>,
}

impl From<WsSymbolDto> for LspWsSymbolDto {
    fn from(s: WsSymbolDto) -> Self {
        Self {
            name: s.name,
            kind: s.kind,
            location: s.location.into(),
            container_name: s.container_name,
        }
    }
}

/// Navigation wrapper: who produced it (`source`) and how exact it is
/// (`precision`) — the UI renders an "approximate result" badge for
/// searchBased sources.
#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct LspNavLocationsDto {
    pub source: String,
    pub precision: LspPrecisionDto,
    pub items: Vec<LspLocationDto>,
}

fn nav_locations(r: NavResult<LocationDto>) -> LspNavLocationsDto {
    LspNavLocationsDto {
        source: r.source,
        precision: r.precision.into(),
        items: r.items.into_iter().map(Into::into).collect(),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct LspNavDocSymbolsDto {
    pub source: String,
    pub precision: LspPrecisionDto,
    pub items: Vec<LspDocSymbolDto>,
}

fn nav_doc_symbols(r: NavResult<DocSymbolDto>) -> LspNavDocSymbolsDto {
    LspNavDocSymbolsDto {
        source: r.source,
        precision: r.precision.into(),
        items: r.items.into_iter().map(Into::into).collect(),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct LspNavWsSymbolsDto {
    pub source: String,
    pub precision: LspPrecisionDto,
    pub items: Vec<LspWsSymbolDto>,
}

fn nav_ws_symbols(r: NavResult<WsSymbolDto>) -> LspNavWsSymbolsDto {
    LspNavWsSymbolsDto {
        source: r.source,
        precision: r.precision.into(),
        items: r.items.into_iter().map(Into::into).collect(),
    }
}

// ---------- config DTOs (unchanged since ADR-0027) ----------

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
    /// Derived, not persisted: the configured command resolves on disk/PATH.
    #[serde(default)]
    pub server_available: bool,
    /// Derived, not persisted: an installer exists for this language.
    #[serde(default)]
    pub server_installable: bool,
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
            server_available: false,
            server_installable: false,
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
            // Derived flags: the settings panel must not equate "a config
            // exists" with "the binary is installed" (a user config can point
            // at a missing command — the exact state that shows as failed).
            let server_available = nuomi_core::lsp::server_command_available(&cfg.command);
            let server_installable = manager.installable(&lang).await;
            let mut dto: LspServerConfigDto = cfg.into();
            dto.server_available = server_available;
            dto.server_installable = server_installable;
            configs.push(dto);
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

/// Force re-detection for a language, returning the newly detected config.
pub async fn impl_lsp_redetect(
    state: &AppState,
    language: String,
) -> Result<Option<LspServerConfigDto>, IpcError> {
    let lang = LspLanguageId::new(language);
    let Some(cfg) = state.lsp_manager.redetect(&lang).await else {
        return Ok(None);
    };
    let server_available = nuomi_core::lsp::server_command_available(&cfg.command);
    let server_installable = state.lsp_manager.installable(&lang).await;
    let mut dto: LspServerConfigDto = cfg.into();
    dto.server_available = server_available;
    dto.server_installable = server_installable;
    Ok(Some(dto))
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

/// Install report (ADR-0032 R4-c): what got installed and how to start it.
#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct LspInstallReportDto {
    pub server_id: String,
    pub version: String,
    pub command: String,
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_dir: Option<String>,
}

impl From<nuomi_core::lsp::installer::InstallReport> for LspInstallReportDto {
    fn from(r: nuomi_core::lsp::installer::InstallReport) -> Self {
        Self {
            server_id: r.server_id,
            version: r.version,
            command: r.command,
            args: r.args,
            install_dir: r.install_dir.map(|p| p.to_string_lossy().into_owned()),
        }
    }
}

/// Install lifecycle event broadcast on the global `lsp://install` channel
/// (progress stages, throttled download bytes, and the final outcome). The
/// frontend listens app-wide, so installs stay visible across tab/page
/// switches and WebView reloads — unlike the one-shot invoke promise this
/// event channel survives both.
#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum LspInstallEventDto {
    #[serde(rename_all = "camelCase")]
    Stage {
        language: String,
        stage: String,
        detail: String,
    },
    #[serde(rename_all = "camelCase")]
    Download {
        language: String,
        bytes_done: i64,
        bytes_total: Option<i64>,
    },
    #[serde(rename_all = "camelCase")]
    Done {
        language: String,
        success: bool,
        server_id: Option<String>,
        version: Option<String>,
        message: Option<String>,
    },
}

impl LspInstallEventDto {
    fn stage(language: &str, p: &nuomi_core::lsp::installer::InstallProgress) -> Self {
        if let nuomi_core::lsp::installer::InstallProgress::Stage { stage, detail } = p {
            return Self::Stage {
                language: language.to_string(),
                stage: stage.clone(),
                detail: detail.clone(),
            };
        }
        unreachable!("stage() called with a download progress value")
    }

    fn download(language: &str, p: &nuomi_core::lsp::installer::InstallProgress) -> Self {
        if let nuomi_core::lsp::installer::InstallProgress::Download {
            bytes_done,
            bytes_total,
        } = p
        {
            return Self::Download {
                language: language.to_string(),
                bytes_done: *bytes_done as i64,
                bytes_total: bytes_total.map(|t| t as i64),
            };
        }
        unreachable!("download() called with a stage progress value")
    }
}

/// Install the registry default server for a language. `dest_root` is the
/// app-data `lsp/` directory (computed by the shell). github-release installs
/// register the extracted binary as the user config, and the backend runs a
/// fresh detection pass afterwards. Progress and outcome stream as global
/// `lsp://install` events; the invoke result stays the final report.
pub async fn impl_lsp_install(
    state: &AppState,
    app: &tauri::AppHandle,
    language: String,
    dest_root: String,
) -> Result<LspInstallReportDto, IpcError> {
    use tauri::Emitter;
    let lang = LspLanguageId::new(language.clone());
    tracing::info!(language = %language, "lsp install requested");
    let emit_progress = |p: &nuomi_core::lsp::installer::InstallProgress| {
        let event = match p {
            nuomi_core::lsp::installer::InstallProgress::Stage { .. } => {
                LspInstallEventDto::stage(&language, p)
            }
            nuomi_core::lsp::installer::InstallProgress::Download { .. } => {
                LspInstallEventDto::download(&language, p)
            }
        };
        if let Err(e) = app.emit("lsp://install", &event) {
            tracing::warn!(error = %e, "lsp install progress emit failed");
        }
    };
    let result = state
        .lsp_manager
        .install_server(&lang, std::path::Path::new(&dest_root), &emit_progress)
        .await;
    match &result {
        Ok(report) => {
            tracing::info!(
                language = %language,
                server = %report.server_id,
                version = %report.version,
                command = %report.command,
                "lsp install finished"
            );
            let _ = app.emit(
                "lsp://install",
                &LspInstallEventDto::Done {
                    language: language.clone(),
                    success: true,
                    server_id: Some(report.server_id.clone()),
                    version: Some(report.version.clone()),
                    message: None,
                },
            );
        }
        Err(e) => {
            tracing::warn!(language = %language, error = %e, "lsp install failed");
            let _ = app.emit(
                "lsp://install",
                &LspInstallEventDto::Done {
                    language: language.clone(),
                    success: false,
                    server_id: None,
                    version: None,
                    message: Some(e.to_string()),
                },
            );
        }
    }
    let report = result.map_err(IpcError::from)?;
    Ok(report.into())
}

/// Languages with an install currently in flight (Settings page resume
/// display — installs run backend-side and outlive any mounted view).
pub async fn impl_lsp_install_status(state: &AppState) -> Vec<String> {
    state.lsp_manager.install_in_flight().await
}

/// SCIP index report (ADR-0032 R4-4).
#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct LspIndexReportDto {
    pub language: String,
    pub documents: usize,
}

/// Run the registry-declared SCIP indexer for a language and load the
/// produced index offline-precise provider (ADR-0032 R4-4). `root` is the
/// workspace path (computed by the shell).
pub async fn impl_lsp_index(
    state: &AppState,
    language: String,
    root: String,
) -> Result<LspIndexReportDto, IpcError> {
    let lang = LspLanguageId::new(language.clone());
    let documents = state
        .lsp_manager
        .index_run(&lang, std::path::Path::new(&root))
        .await
        .map_err(IpcError::from)?;
    Ok(LspIndexReportDto {
        language,
        documents,
    })
}

/// Loaded editor plugin summary (ADR-0032 R4-6): read-only visibility for
/// the settings UI — hook faces and language scope are the permission model.
#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct LspPluginSummaryDto {
    pub id: String,
    pub version: String,
    pub permissions: Vec<String>,
    pub languages: Vec<String>,
}

impl From<nuomi_core::lsp::editor_plugin::PluginSummary> for LspPluginSummaryDto {
    fn from(s: nuomi_core::lsp::editor_plugin::PluginSummary) -> Self {
        Self {
            id: s.id,
            version: s.version,
            permissions: s.permissions,
            languages: s.languages,
        }
    }
}

/// List loaded editor plugins (read-only enumeration).
pub async fn impl_lsp_plugins_list(state: &AppState) -> Result<Vec<LspPluginSummaryDto>, IpcError> {
    Ok(state
        .lsp_manager
        .plugin_summaries()
        .into_iter()
        .map(Into::into)
        .collect())
}

// ---------- call hierarchy (ADR-0032 R4-10) ----------

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct LspCallHierarchyItemDto {
    pub name: String,
    pub kind: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub uri: String,
    pub range: LspRangeDto,
    pub selection_range: LspRangeDto,
}

impl From<nuomi_core::lsp::dto::CallHierarchyItemDto> for LspCallHierarchyItemDto {
    fn from(i: nuomi_core::lsp::dto::CallHierarchyItemDto) -> Self {
        Self {
            name: i.name,
            kind: i.kind,
            detail: i.detail,
            uri: i.uri,
            range: i.range.into(),
            selection_range: i.selection_range.into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct LspIncomingCallDto {
    pub item: LspCallHierarchyItemDto,
    pub from_ranges: Vec<LspRangeDto>,
}

impl From<nuomi_core::lsp::dto::IncomingCallDto> for LspIncomingCallDto {
    fn from(c: nuomi_core::lsp::dto::IncomingCallDto) -> Self {
        Self {
            item: c.item.into(),
            from_ranges: c.from_ranges.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct LspOutgoingCallDto {
    pub item: LspCallHierarchyItemDto,
    pub from_ranges: Vec<LspRangeDto>,
}

impl From<nuomi_core::lsp::dto::OutgoingCallDto> for LspOutgoingCallDto {
    fn from(c: nuomi_core::lsp::dto::OutgoingCallDto) -> Self {
        Self {
            item: c.item.into(),
            from_ranges: c.from_ranges.into_iter().map(Into::into).collect(),
        }
    }
}

fn hierarchy_item_to_core(
    dto: LspCallHierarchyItemDto,
) -> nuomi_core::lsp::dto::CallHierarchyItemDto {
    nuomi_core::lsp::dto::CallHierarchyItemDto {
        name: dto.name,
        kind: dto.kind,
        detail: dto.detail,
        uri: dto.uri,
        range: dto.range.into(),
        selection_range: dto.selection_range.into(),
    }
}

impl From<LspRangeDto> for nuomi_core::lsp::dto::RangeDto {
    fn from(r: LspRangeDto) -> Self {
        Self {
            start: r.start.into(),
            end: r.end.into(),
        }
    }
}

impl From<LspPositionDto> for nuomi_core::lsp::dto::PositionDto {
    fn from(p: LspPositionDto) -> Self {
        Self {
            line: p.line,
            character: p.character,
        }
    }
}

pub async fn impl_lsp_prepare_call_hierarchy(
    state: &AppState,
    language: String,
    root_uri: String,
    uri: String,
    req: LspPosReq,
) -> Result<Vec<LspCallHierarchyItemDto>, IpcError> {
    let lang = LspLanguageId::new(&language);
    let items = run_cancellable(state, req.id, &uri, req.seq, |uri, token| {
        let lang = lang.clone();
        let root = root_uri.clone();
        async move {
            state
                .lsp_manager
                .nav_prepare_call_hierarchy(&lang, &root, &nav_request(uri, &req), &token)
                .await
        }
    })
    .await?;
    Ok(items.into_iter().map(Into::into).collect())
}

pub async fn impl_lsp_incoming_calls(
    state: &AppState,
    language: String,
    root_uri: String,
    uri: String,
    req: LspPosReq,
    item: LspCallHierarchyItemDto,
) -> Result<Vec<LspIncomingCallDto>, IpcError> {
    let lang = LspLanguageId::new(&language);
    let core_item = hierarchy_item_to_core(item);
    let calls = run_cancellable(state, req.id, &uri, req.seq, |uri, token| {
        let lang = lang.clone();
        let root = root_uri.clone();
        async move {
            state
                .lsp_manager
                .nav_incoming_calls(&lang, &root, &nav_request(uri, &req), &core_item, &token)
                .await
        }
    })
    .await?;
    Ok(calls.into_iter().map(Into::into).collect())
}

pub async fn impl_lsp_outgoing_calls(
    state: &AppState,
    language: String,
    root_uri: String,
    uri: String,
    req: LspPosReq,
    item: LspCallHierarchyItemDto,
) -> Result<Vec<LspOutgoingCallDto>, IpcError> {
    let lang = LspLanguageId::new(&language);
    let core_item = hierarchy_item_to_core(item);
    let calls = run_cancellable(state, req.id, &uri, req.seq, |uri, token| {
        let lang = lang.clone();
        let root = root_uri.clone();
        async move {
            state
                .lsp_manager
                .nav_outgoing_calls(&lang, &root, &nav_request(uri, &req), &core_item, &token)
                .await
        }
    })
    .await?;
    Ok(calls.into_iter().map(Into::into).collect())
}

// ---------- virtual documents (ADR-0032 R4-6 第四钩子面) ----------

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase", tag = "outcome")]
pub enum LspVirtualOpenDto {
    /// The URI exists on disk — caller opens it as a real file.
    RealFile,
    /// No plugin answered with content.
    NotResolved,
    /// A plugin produced content (mirrored in the DocStore + didOpen'd);
    /// the caller creates a read-only model from `content`.
    Virtual { content: String },
}

/// Attempt a virtual-document open (ADR-0032 R4-6): the plugin face answers
/// only for URIs missing on disk; real files short-circuit to `realFile`.
pub async fn impl_lsp_open_virtual(
    state: &AppState,
    language: String,
    root_uri: String,
    uri: String,
) -> Result<LspVirtualOpenDto, IpcError> {
    let lang = LspLanguageId::new(language);
    match state
        .lsp_manager
        .doc_open_virtual(&lang, &root_uri, &uri, &lang.to_string())
        .await?
    {
        nuomi_core::lsp::manager::VirtualOpen::RealFile => Ok(LspVirtualOpenDto::RealFile),
        nuomi_core::lsp::manager::VirtualOpen::NotResolved => Ok(LspVirtualOpenDto::NotResolved),
        nuomi_core::lsp::manager::VirtualOpen::Virtual { content } => {
            Ok(LspVirtualOpenDto::Virtual { content })
        }
    }
}

// ---------- type hierarchy (ADR-0032 R4-12, symmetric to call) ----------

pub async fn impl_lsp_prepare_type_hierarchy(
    state: &AppState,
    language: String,
    root_uri: String,
    uri: String,
    req: LspPosReq,
) -> Result<Vec<LspCallHierarchyItemDto>, IpcError> {
    let lang = LspLanguageId::new(&language);
    let items = run_cancellable(state, req.id, &uri, req.seq, |uri, token| {
        let lang = lang.clone();
        let root = root_uri.clone();
        async move {
            state
                .lsp_manager
                .nav_prepare_type_hierarchy(&lang, &root, &nav_request(uri, &req), &token)
                .await
        }
    })
    .await?;
    Ok(items.into_iter().map(Into::into).collect())
}

pub async fn impl_lsp_supertypes(
    state: &AppState,
    language: String,
    root_uri: String,
    uri: String,
    req: LspPosReq,
    item: LspCallHierarchyItemDto,
) -> Result<Vec<LspCallHierarchyItemDto>, IpcError> {
    let lang = LspLanguageId::new(&language);
    let core_item = hierarchy_item_to_core(item);
    let items = run_cancellable(state, req.id, &uri, req.seq, |uri, token| {
        let lang = lang.clone();
        let root = root_uri.clone();
        async move {
            state
                .lsp_manager
                .nav_supertypes(&lang, &root, &nav_request(uri, &req), &core_item, &token)
                .await
        }
    })
    .await?;
    Ok(items.into_iter().map(Into::into).collect())
}

pub async fn impl_lsp_subtypes(
    state: &AppState,
    language: String,
    root_uri: String,
    uri: String,
    req: LspPosReq,
    item: LspCallHierarchyItemDto,
) -> Result<Vec<LspCallHierarchyItemDto>, IpcError> {
    let lang = LspLanguageId::new(&language);
    let core_item = hierarchy_item_to_core(item);
    let items = run_cancellable(state, req.id, &uri, req.seq, |uri, token| {
        let lang = lang.clone();
        let root = root_uri.clone();
        async move {
            state
                .lsp_manager
                .nav_subtypes(&lang, &root, &nav_request(uri, &req), &core_item, &token)
                .await
        }
    })
    .await?;
    Ok(items.into_iter().map(Into::into).collect())
}

/// Cancel an in-flight request by its frontend-issued id.
pub async fn impl_lsp_cancel(state: &AppState, id: u64) -> Result<(), IpcError> {
    state.lsp_manager.cancel_request(id).await;
    Ok(())
}

// ---------- shared query plumbing ----------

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
/// then run the request under the cancellation token registered for the
/// request id. Full-chain cancellation (ADR-0032 R4-3d): the token flows into
/// the client layer, so a cancel aborts the JSON-RPC call **and** sends
/// `$/cancelRequest` to the server. The outer select is a defensive fallback
/// for mux paths that outlive a single client request.
async fn run_cancellable<F, T>(
    state: &AppState,
    id: u64,
    uri: &str,
    seq: u64,
    make_fut: impl FnOnce(String, CancellationToken) -> F,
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
        r = make_fut(normalized.clone(), token.clone()) => r,
    };
    state.lsp_manager.unregister_cancel(id).await;
    result.map_err(IpcError::from)
}

fn nav_request(uri: String, req: &LspPosReq) -> NavRequest {
    NavRequest {
        uri,
        line: req.line,
        character: req.character,
    }
}

// ---------- hover / navigation commands (DTO, through the mux) ----------

pub async fn impl_lsp_hover(
    state: &AppState,
    language: String,
    root_uri: String,
    uri: String,
    req: LspPosReq,
) -> Result<Vec<LspHoverDto>, IpcError> {
    let lang = LspLanguageId::new(&language);
    let root = root_uri.clone();
    let hovers = run_cancellable(state, req.id, &uri, req.seq, |uri, token| {
        let lang = lang.clone();
        let root = root.clone();
        async move {
            state
                .lsp_manager
                .nav_hover(&lang, &root, &nav_request(uri, &req), &token)
                .await
        }
    })
    .await?;
    Ok(hovers.into_iter().map(Into::into).collect())
}

pub async fn impl_lsp_definition(
    state: &AppState,
    language: String,
    root_uri: String,
    uri: String,
    req: LspPosReq,
) -> Result<Option<LspNavLocationsDto>, IpcError> {
    nav_locations_command(
        state,
        language,
        root_uri,
        uri,
        req,
        LocationKind::Definition,
    )
    .await
}

/// Source text behind a server-defined virtual document (jdtls `jdt://`).
/// Java definitions into JDK/Maven classes resolve to `jdt://` URIs; this is
/// the read side the editor uses to open them like a normal source file.
pub async fn impl_lsp_class_file_contents(
    state: &AppState,
    language: String,
    root_uri: String,
    uri: String,
) -> Result<String, IpcError> {
    let lang = LspLanguageId::new(&language);
    state
        .lsp_manager
        .class_file_contents(&lang, &root_uri, &uri)
        .await
        .map_err(IpcError::from)
}

pub async fn impl_lsp_declaration(
    state: &AppState,
    language: String,
    root_uri: String,
    uri: String,
    req: LspPosReq,
) -> Result<Option<LspNavLocationsDto>, IpcError> {
    nav_locations_command(
        state,
        language,
        root_uri,
        uri,
        req,
        LocationKind::Declaration,
    )
    .await
}

pub async fn impl_lsp_type_definition(
    state: &AppState,
    language: String,
    root_uri: String,
    uri: String,
    req: LspPosReq,
) -> Result<Option<LspNavLocationsDto>, IpcError> {
    nav_locations_command(
        state,
        language,
        root_uri,
        uri,
        req,
        LocationKind::TypeDefinition,
    )
    .await
}

pub async fn impl_lsp_implementation(
    state: &AppState,
    language: String,
    root_uri: String,
    uri: String,
    req: LspPosReq,
) -> Result<Option<LspNavLocationsDto>, IpcError> {
    nav_locations_command(
        state,
        language,
        root_uri,
        uri,
        req,
        LocationKind::Implementation,
    )
    .await
}

async fn nav_locations_command(
    state: &AppState,
    language: String,
    root_uri: String,
    uri: String,
    req: LspPosReq,
    kind: LocationKind,
) -> Result<Option<LspNavLocationsDto>, IpcError> {
    let lang = LspLanguageId::new(&language);
    let root = root_uri.clone();
    let result = run_cancellable(state, req.id, &uri, req.seq, |uri, token| {
        let lang = lang.clone();
        let root = root.clone();
        async move {
            state
                .lsp_manager
                .nav_locations(&lang, &root, kind, &nav_request(uri, &req), &token)
                .await
        }
    })
    .await?;
    Ok(result.map(nav_locations))
}

pub async fn impl_lsp_references(
    state: &AppState,
    language: String,
    root_uri: String,
    uri: String,
    req: LspPosReq,
) -> Result<LspNavLocationsDto, IpcError> {
    let lang = LspLanguageId::new(&language);
    let root = root_uri.clone();
    let result = run_cancellable(state, req.id, &uri, req.seq, |uri, token| {
        let lang = lang.clone();
        let root = root.clone();
        async move {
            state
                .lsp_manager
                .nav_references(&lang, &root, &nav_request(uri, &req), &token)
                .await
        }
    })
    .await?;
    Ok(nav_locations(result))
}

/// Streaming references channel message (ADR-0032 R4-3f): batches land
/// incrementally, an explicit `done` closes the stream (never inferred from
/// the command's return — the command returns unit on completion).
#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum LspRefStreamMessageDto {
    Batch {
        source: String,
        precision: LspPrecisionDto,
        items: Vec<LspLocationDto>,
    },
    Done {
        total: i64,
    },
}

/// Streaming references (ADR-0032 R4-3f): each provider's result is pushed as
/// its own batch through the Tauri channel — a slow provider never delays an
/// earlier one's results. Cancel behaves exactly like the one-shot command
/// (full-chain token). The stream ends with a single `done` message carrying
/// the deduped total.
pub async fn impl_lsp_references_stream(
    state: &AppState,
    language: String,
    root_uri: String,
    uri: String,
    req: LspPosReq,
    on_message: tauri::ipc::Channel<LspRefStreamMessageDto>,
) -> Result<(), IpcError> {
    let lang = LspLanguageId::new(&language);
    let root = root_uri.clone();
    let normalized = LspManager::normalize_doc_uri(&uri)?;
    state
        .lsp_manager
        .wait_doc_applied(&normalized, req.seq)
        .await
        .map_err(IpcError::from)?;
    let token = state.lsp_manager.register_cancel(req.id).await;
    let manager = &state.lsp_manager;
    let nav_req = nav_request(normalized.clone(), &req);
    let send_result = tokio::select! {
        biased;
        _ = token.cancelled() => Err(LspError::Cancelled),
        r = manager
            .nav_references_streaming(&lang, &root, &nav_req, &token, |source, precision, items| {
                let _ = on_message.send(LspRefStreamMessageDto::Batch {
                    source: source.to_string(),
                    precision: precision.into(),
                    items: items.into_iter().map(Into::into).collect(),
                });
            }) => r,
    };
    state.lsp_manager.unregister_cancel(req.id).await;
    match send_result {
        Ok(total) => {
            let _ = on_message.send(LspRefStreamMessageDto::Done {
                total: total as i64,
            });
            Ok(())
        }
        Err(LspError::Cancelled) => Err(IpcError::from(LspError::Cancelled)),
        Err(e) => {
            let _ = on_message.send(LspRefStreamMessageDto::Done { total: 0 });
            Err(IpcError::from(e))
        }
    }
}

pub async fn impl_lsp_document_symbols(
    state: &AppState,
    language: String,
    root_uri: String,
    uri: String,
    req: LspDocReq,
) -> Result<LspNavDocSymbolsDto, IpcError> {
    let lang = LspLanguageId::new(&language);
    let root = root_uri.clone();
    let result = run_cancellable(state, req.id, &uri, req.seq, |uri, token| {
        let lang = lang.clone();
        let root = root.clone();
        async move {
            state
                .lsp_manager
                .nav_document_symbols(
                    &lang,
                    &root,
                    &NavRequest {
                        uri,
                        line: 0,
                        character: 0,
                    },
                    &token,
                )
                .await
        }
    })
    .await?;
    Ok(nav_doc_symbols(result))
}

pub async fn impl_lsp_workspace_symbols(
    state: &AppState,
    language: String,
    root_uri: String,
    req: LspWsSymbolReq,
) -> Result<LspNavWsSymbolsDto, IpcError> {
    let lang = LspLanguageId::new(&language);
    let ws_req = WsSymbolRequest {
        query: req.query.clone(),
    };
    let token = state.lsp_manager.register_cancel(req.id).await;
    let result = tokio::select! {
        biased;
        _ = token.cancelled() => Err(LspError::Cancelled),
        r = state.lsp_manager.nav_workspace_symbols(&lang, &root_uri, &ws_req, &token) => r,
    };
    state.lsp_manager.unregister_cancel(req.id).await;
    result.map(nav_ws_symbols).map_err(IpcError::from)
}

// ---------- raw-JSON commands (DTO-ification deferred) ----------

pub async fn impl_lsp_completion(
    state: &AppState,
    language: String,
    root_uri: String,
    uri: String,
    req: LspPosReq,
) -> Result<serde_json::Value, IpcError> {
    let client = get_client(state, &language, &root_uri).await?;
    run_cancellable(state, req.id, &uri, req.seq, |uri, token| async move {
        client
            .completion(&uri, req.line, req.character, &token)
            .await
    })
    .await
}

pub async fn impl_lsp_signature_help(
    state: &AppState,
    language: String,
    root_uri: String,
    uri: String,
    req: LspPosReq,
) -> Result<serde_json::Value, IpcError> {
    let client = get_client(state, &language, &root_uri).await?;
    run_cancellable(state, req.id, &uri, req.seq, |uri, token| async move {
        client
            .signature_help(&uri, req.line, req.character, &token)
            .await
    })
    .await
}

pub async fn impl_lsp_formatting(
    state: &AppState,
    language: String,
    root_uri: String,
    uri: String,
    req: LspDocReq,
) -> Result<serde_json::Value, IpcError> {
    let client = get_client(state, &language, &root_uri).await?;
    run_cancellable(state, req.id, &uri, req.seq, |uri, token| async move {
        client.formatting(&uri, &token).await
    })
    .await
}

pub async fn impl_lsp_prepare_rename(
    state: &AppState,
    language: String,
    root_uri: String,
    uri: String,
    req: LspPosReq,
) -> Result<serde_json::Value, IpcError> {
    let client = get_client(state, &language, &root_uri).await?;
    run_cancellable(state, req.id, &uri, req.seq, |uri, token| async move {
        client
            .prepare_rename(&uri, req.line, req.character, &token)
            .await
    })
    .await
}

pub async fn impl_lsp_rename(
    state: &AppState,
    language: String,
    root_uri: String,
    uri: String,
    req: LspRenameReq,
) -> Result<serde_json::Value, IpcError> {
    let client = get_client(state, &language, &root_uri).await?;
    run_cancellable(state, req.id, &uri, req.seq, |uri, token| async move {
        client
            .rename(&uri, req.line, req.character, &req.new_name, &token)
            .await
    })
    .await
}

pub async fn impl_lsp_code_action(
    state: &AppState,
    language: String,
    root_uri: String,
    uri: String,
    req: LspCodeActionReq,
) -> Result<serde_json::Value, IpcError> {
    let client = get_client(state, &language, &root_uri).await?;
    run_cancellable(state, req.id, &uri, req.seq, |uri, token| async move {
        client
            .code_action(&uri, req.line, req.character, req.diagnostics, &token)
            .await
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
    // Visibility for the editor status badge: the exact root + document URI
    // the server receives, and why a didOpen failed (not_started diagnosis).
    tracing::info!(
        target: "nuomi::lsp",
        "didOpen language={} root={} uri={}",
        language,
        root_uri,
        uri
    );
    let lang = LspLanguageId::new(language.clone());
    let result = state
        .lsp_manager
        .doc_open(&lang, &root_uri, &uri, seq, &language_id, &text)
        .await;
    if let Err(error) = &result {
        tracing::warn!(
            target: "nuomi::lsp",
            "didOpen failed language={} root={} uri={} error={}",
            language,
            root_uri,
            uri,
            error
        );
    }
    result.map_err(IpcError::from)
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

// ---------- SDK commands (ADR-0035) ----------

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub enum SdkSourceDto {
    Builtin,
    Sideloaded(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeConfigDto {
    pub command: String,
    pub args: String,
    pub enabled: bool,
    pub pre_run_command: Option<String>,
    pub working_dir: Option<String>,
    pub env_vars: Vec<(String, String)>,
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct BuildConfigDto {
    pub command: String,
    pub args: String,
    pub pre_run_command: Option<String>,
    pub working_dir: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct LspContributionDto {
    pub server_command: String,
    pub server_args: Vec<String>,
    pub install_source: Option<String>,
    pub install_repo: Option<String>,
    pub install_package: Option<String>,
    pub asset_glob: Option<String>,
    pub requires_runtime: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct SdkEntryDto {
    pub language: String,
    pub label: String,
    pub file_extensions: Vec<String>,
    pub runtime: Option<RuntimeConfigDto>,
    pub build: Option<BuildConfigDto>,
    pub lsp: Option<LspContributionDto>,
    pub source: SdkSourceDto,
}

pub async fn impl_sdk_list_configs(state: &AppState) -> Result<Vec<SdkEntryDto>, IpcError> {
    let registry = state.kernel.sdk_registry();
    let entries = registry.all_entries().await;
    Ok(entries.into_iter().map(Into::into).collect())
}

impl From<nuomi_core::sdk::SdkEntry> for SdkEntryDto {
    fn from(entry: nuomi_core::sdk::SdkEntry) -> Self {
        Self {
            language: entry.language,
            label: entry.label,
            file_extensions: entry.file_extensions,
            runtime: entry.runtime.map(Into::into),
            build: entry.build.map(Into::into),
            lsp: entry.lsp.map(Into::into),
            source: entry.source.into(),
        }
    }
}

impl From<nuomi_core::sdk::RuntimeConfig> for RuntimeConfigDto {
    fn from(r: nuomi_core::sdk::RuntimeConfig) -> Self {
        Self {
            command: r.command,
            args: r.args,
            enabled: r.enabled,
            pre_run_command: r.pre_run_command,
            working_dir: r.working_dir,
            env_vars: r.env_vars,
        }
    }
}

impl From<nuomi_core::sdk::BuildConfig> for BuildConfigDto {
    fn from(b: nuomi_core::sdk::BuildConfig) -> Self {
        Self {
            command: b.command,
            args: b.args,
            pre_run_command: b.pre_run_command,
            working_dir: b.working_dir,
        }
    }
}

impl From<nuomi_core::sdk::LspContribution> for LspContributionDto {
    fn from(l: nuomi_core::sdk::LspContribution) -> Self {
        Self {
            server_command: l.server_command,
            server_args: l.server_args,
            install_source: l.install_source,
            install_repo: l.install_repo,
            install_package: l.install_package,
            asset_glob: l.asset_glob,
            requires_runtime: l.requires_runtime,
        }
    }
}

impl From<nuomi_core::sdk::SdkSource> for SdkSourceDto {
    fn from(s: nuomi_core::sdk::SdkSource) -> Self {
        match s {
            nuomi_core::sdk::SdkSource::Builtin => Self::Builtin,
            nuomi_core::sdk::SdkSource::Sideloaded(id) => Self::Sideloaded(id),
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct SdkBuildTypeDto {
    pub id: String,
    pub label: String,
    pub manifest_file: String,
    pub command: String,
    pub enabled: bool,
    pub output_dir: Option<String>,
    pub source: SdkSourceDto,
}

pub async fn impl_sdk_list_builds(state: &AppState) -> Result<Vec<SdkBuildTypeDto>, IpcError> {
    let registry = state.kernel.sdk_registry();
    Ok(registry
        .all_builds()
        .await
        .into_iter()
        .map(Into::into)
        .collect())
}

impl From<nuomi_core::sdk::BuildType> for SdkBuildTypeDto {
    fn from(b: nuomi_core::sdk::BuildType) -> Self {
        Self {
            id: b.id,
            label: b.label,
            manifest_file: b.manifest_file,
            command: b.command,
            enabled: b.enabled,
            output_dir: b.output_dir,
            source: b.source.into(),
        }
    }
}
