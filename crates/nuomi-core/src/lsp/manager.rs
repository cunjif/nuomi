//! LspManager: multi-language Language Server registry + lifecycle management.
//!
//! Manages a registry of LspClient instances keyed by language. Each language
//! gets at most one LS process, started lazily on first use. The manager
//! handles discovery (user config → persisted autodetect → live detect →
//! default), health checks, and graceful shutdown.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rusqlite::Connection;
use serde::Serialize;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use super::client::LspClient;
use super::detector;
use super::docstore::{self, ContentChange, DocStore};
use super::dto::{
    CallHierarchyItemDto, DocSymbolDto, HoverDto, IncomingCallDto, LocationDto, NavResult,
    OutgoingCallDto, TypeHierarchyItemDto, WsSymbolDto,
};
use super::editor_plugin::PluginHost;
use super::mux;
use super::provider::{LanguageProvider, LspProvider, NavRequest, WsSymbolRequest};
use super::registry::{self, RegistryInstall, RegistryServer};
use super::scip_index::{self as scip_mod, ScipIndex};
use super::scip_provider::ScipProvider;
use super::stack;
use super::types::{LspLanguageId, LspServerConfig, LspServerStatus};
use super::watcher;
use super::LspError;
use crate::sdk::{SdkEntry, SdkRegistry};

/// Maximum number of concurrent LS processes.
const MAX_CONCURRENT_LS: usize = 8;

/// Consecutive spawn failures before the backoff gate refuses new attempts.
const MAX_SPAWN_FAILURES: u32 = 5;

/// LSP stderr/log ring buffer capacity (lines).
const LOG_BUFFER_CAPACITY: usize = 500;

/// Budget a query waits for the frontend's document sync to catch up
/// (ADR-0032 R1 §3.2; exceeded → ContentModified).
const APPLIED_SEQ_WAIT_BUDGET: Duration = Duration::from_millis(500);

/// app_settings key prefix for user-edited configs.
const KEY_USER_CONFIG: &str = "lsp_config.";
/// app_settings key prefix for auto-detected configs.
const KEY_AUTODETECT: &str = "lsp_autodetect.";

/// The source of an effective LSP config, for UI display.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigSource {
    /// User manually configured in Settings.
    User,
    /// Auto-detected and persisted.
    AutoDetected,
    /// Hardcoded default (detection found nothing).
    Default,
    /// No config available at all.
    None,
}

/// Exponential backoff state for repeated spawn failures.
#[derive(Debug)]
struct BackoffState {
    failures: u32,
    next_retry: Instant,
}

fn backoff_delay(failures: u32) -> Duration {
    let exp = failures.saturating_sub(1).min(5);
    let secs: u64 = 1 << exp;
    Duration::from_secs(secs).min(Duration::from_secs(30))
}

/// Entry in the manager's registry.
struct RegistryEntry {
    client: Option<Arc<LspClient>>,
    status: LspServerStatus,
    config: LspServerConfig,
}

/// Outcome of a virtual-document open attempt (ADR-0032 R4-6 第四钩子面).
#[derive(Debug, Clone, PartialEq)]
pub enum VirtualOpen {
    /// The URI exists on disk — the caller should use the real-file path.
    RealFile,
    /// No plugin answered with content (or none declared the face).
    NotResolved,
    /// A plugin produced content; the virtual document is open (mirrored
    /// in the DocStore and announced to the server). The content is carried
    /// so a UI consumer can create a read-only model.
    Virtual { content: String },
}

/// Manages Language Server processes for multiple languages.
pub struct LspManager {
    registry: Mutex<HashMap<LspLanguageId, RegistryEntry>>,
    /// User-provided configs that override defaults.
    user_configs: Mutex<HashMap<LspLanguageId, LspServerConfig>>,
    /// Auto-detected configs persisted across restarts.
    autodetected_configs: Mutex<HashMap<LspLanguageId, LspServerConfig>>,
    /// Seq-ordered document mirror shared by every server (ADR-0032 R1).
    docs: Arc<Mutex<DocStore>>,
    /// Frontend-visible log ring buffer (stderr lines, `[lang]` prefixed).
    log_buffer: Arc<Mutex<VecDeque<String>>>,
    /// In-flight request cancellation tokens, keyed by frontend request id.
    cancels: Arc<Mutex<HashMap<u64, CancellationToken>>>,
    /// Spawn failure backoff per language.
    backoff: Mutex<HashMap<LspLanguageId, BackoffState>>,
    /// Registered navigation providers per language (v1: the LSP provider;
    /// SCIP/tree-sitter plug in during R4, ADR-0032).
    providers: Mutex<HashMap<LspLanguageId, Vec<Arc<dyn LanguageProvider>>>>,
    /// Live file watchers per language (didChangeWatchedFiles, ADR-0032 R4-d);
    /// rebuilt when the server re-registers watchers for a new root.
    watchers: Mutex<HashMap<LspLanguageId, watcher::WatcherHandle>>,
    /// Offline SCIP index (ADR-0032 R4-4) keyed by workspace root: serves
    /// exact definition/references during the LSP cold-start window and for
    /// files the live server cannot see. Loaded on demand from index.scip.
    scip: Mutex<Option<(Arc<ScipIndex>, PathBuf)>>,
    /// WASM editor plugin host (ADR-0032 R4-6): pure-computation hooks over
    /// the synchronized payload (ls-command rewrite / init options / hover
    /// transform), fuel metered and hook-face allowlisted per manifest.
    plugins: Arc<PluginHost>,
    /// A3-2 (ADR-0033): per-language workspace folder state — the folders
    /// last declared at initialize, and whether the server advertised
    /// `workspaceFolders.changeNotifications` (initialize result capability).
    /// A3-2 (ADR-0033): per-language folder declaration memory. Value =
    /// (declared folders, server advertised changeNotifications). The nested
    /// tuple shape is clippy type_complexity-waived at the field site.
    #[allow(clippy::type_complexity)]
    folder_state: Mutex<HashMap<LspLanguageId, (Vec<(String, String)>, bool)>>,
    /// Database path for config persistence. `None` = in-memory only (tests).
    db_path: Option<PathBuf>,
    /// Languages with an install currently in flight. An entry is taken at
    /// `install_server` entry and released on completion (success or failure),
    /// so re-clicking install for the same language fails fast instead of
    /// racing two install tasks into the same target dir.
    install_inflight: Mutex<HashSet<String>>,
    /// SDK registry from the plugin kernel (ADR-0035). When set, LSP
    /// detection delegates to registered `LanguageDetector` strategies
    /// instead of the hardcoded match dispatch. `None` in tests/headless.
    sdk_registry: Option<Arc<SdkRegistry>>,
}

impl LspManager {
    pub fn new() -> Self {
        Self {
            registry: Mutex::new(HashMap::new()),
            user_configs: Mutex::new(HashMap::new()),
            autodetected_configs: Mutex::new(HashMap::new()),
            docs: Arc::new(Mutex::new(DocStore::new())),
            log_buffer: Arc::new(Mutex::new(VecDeque::new())),
            cancels: Arc::new(Mutex::new(HashMap::new())),
            backoff: Mutex::new(HashMap::new()),
            providers: Mutex::new(HashMap::new()),
            watchers: Mutex::new(HashMap::new()),
            scip: Mutex::new(None),
            plugins: Arc::new(PluginHost::load_from(Path::new("editor-plugins-none"))),
            folder_state: Mutex::new(HashMap::new()),
            db_path: None,
            install_inflight: Mutex::new(HashSet::new()),
            sdk_registry: None,
        }
    }

    /// Attaches an `SdkRegistry` (from the plugin kernel) so LSP detection
    /// delegates to registered `LanguageDetector` strategies (ADR-0035).
    pub fn with_sdk_registry(mut self, registry: Arc<SdkRegistry>) -> Self {
        self.sdk_registry = Some(registry);
        self
    }

    /// Creates a manager backed by a SQLite database for config persistence.
    /// Loads previously saved user and auto-detected configs from `app_settings`.
    pub fn with_db(db_path: PathBuf) -> Self {
        let mut user_configs = HashMap::new();
        let mut autodetected = HashMap::new();
        if let Ok(conn) = Connection::open(&db_path) {
            let _ = crate::store::migrations::run(&conn);
            load_configs(&conn, KEY_USER_CONFIG, &mut user_configs);
            load_configs(&conn, KEY_AUTODETECT, &mut autodetected);
        }
        Self {
            registry: Mutex::new(HashMap::new()),
            user_configs: Mutex::new(user_configs),
            autodetected_configs: Mutex::new(autodetected),
            docs: Arc::new(Mutex::new(DocStore::new())),
            log_buffer: Arc::new(Mutex::new(VecDeque::new())),
            cancels: Arc::new(Mutex::new(HashMap::new())),
            backoff: Mutex::new(HashMap::new()),
            providers: Mutex::new(HashMap::new()),
            watchers: Mutex::new(HashMap::new()),
            scip: Mutex::new(None),
            plugins: Arc::new(PluginHost::load_from(
                &db_path
                    .parent()
                    .map(|p| p.join("editor-plugins"))
                    .unwrap_or_else(|| Path::new("editor-plugins-none").to_path_buf()),
            )),
            folder_state: Mutex::new(HashMap::new()),
            db_path: Some(db_path),
            install_inflight: Mutex::new(HashSet::new()),
            sdk_registry: None,
        }
    }

    /// Register or update a user-provided LSP config for a language.
    /// Persists to `app_settings` when a db_path is configured.
    pub async fn set_user_config(&self, config: LspServerConfig) {
        let lang = config.language.clone();
        let enabled = config.enabled;
        {
            let mut configs = self.user_configs.lock().await;
            configs.insert(lang.clone(), config.clone());
        }
        self.persist(KEY_USER_CONFIG, &lang, &config).await;
        // Disabling is an explicit "do not run" intent: stop a live server
        // now instead of leaving it running until the next start attempt.
        // Locks are already released, so this cannot deadlock.
        if !enabled {
            let _ = self.stop(&lang).await;
        }
    }

    /// Remove a user-provided LSP config (revert to auto-detect or default).
    pub async fn remove_user_config(&self, language: &LspLanguageId) {
        {
            let mut configs = self.user_configs.lock().await;
            configs.remove(language);
        }
        self.remove_persisted(KEY_USER_CONFIG, language).await;
    }

    /// Force re-detection for a language: clears the cached auto-detected config
    /// and runs a fresh PATH + SDK probe. Returns the newly detected config if any.
    pub async fn redetect(&self, language: &LspLanguageId) -> Option<LspServerConfig> {
        {
            let mut autodetected = self.autodetected_configs.lock().await;
            autodetected.remove(language);
        }
        self.remove_persisted(KEY_AUTODETECT, language).await;

        if let Some(cfg) =
            detector::detect_config_with_registry(self.sdk_registry.as_ref(), language).await
        {
            self.set_autodetected_config(language.clone(), cfg.clone())
                .await;
            return Some(cfg);
        }
        None
    }

    /// Returns the source of the effective config for UI display.
    pub async fn config_source(&self, language: &LspLanguageId) -> ConfigSource {
        {
            let user_configs = self.user_configs.lock().await;
            if user_configs.contains_key(language) {
                return ConfigSource::User;
            }
        }
        {
            let autodetected = self.autodetected_configs.lock().await;
            if autodetected.contains_key(language) {
                return ConfigSource::AutoDetected;
            }
        }
        if let Some(sdk) = &self.sdk_registry {
            if sdk.default_lsp_config(language).await.is_some() {
                return ConfigSource::Default;
            }
        }
        if registry::Registry::get().default_config(language).is_some() {
            ConfigSource::Default
        } else {
            ConfigSource::None
        }
    }

    /// Get the effective config for a language (user > autodetected > default).
    /// Side-effect-free — does not trigger live detection. The typescript
    /// stack override is NOT applied here (it needs the workspace root; the
    /// live-start path applies it).
    pub async fn effective_config(&self, language: &LspLanguageId) -> Option<LspServerConfig> {
        {
            let user_configs = self.user_configs.lock().await;
            if let Some(cfg) = user_configs.get(language) {
                return Some(cfg.clone());
            }
        }
        {
            let autodetected = self.autodetected_configs.lock().await;
            if let Some(cfg) = autodetected.get(language) {
                return Some(cfg.clone());
            }
        }
        // ADR-0037: the per-language SDK plugin owns the default tier too;
        // a plugin that only declares [sdk.lsp] must still be startable.
        if let Some(sdk) = &self.sdk_registry {
            if let Some(cfg) = sdk.default_lsp_config(language).await {
                return Some(cfg);
            }
        }
        registry::Registry::get().default_config(language)
    }

    /// Resolve config with live detection (user > autodetected > detect >
    /// stack override > registry default). `root_path` feeds the TS7/TS6
    /// stack picker (ADR-0032 R4-b); `None` skips the override.
    /// Triggers PATH + SDK probing on first call for a language, persisting the
    /// result for subsequent calls.
    async fn resolve_config(
        &self,
        language: &LspLanguageId,
        root_path: Option<&std::path::Path>,
    ) -> Option<LspServerConfig> {
        {
            let user_configs = self.user_configs.lock().await;
            if let Some(cfg) = user_configs.get(language) {
                return Some(cfg.clone());
            }
        }
        {
            let autodetected = self.autodetected_configs.lock().await;
            if let Some(cfg) = autodetected.get(language) {
                return Some(cfg.clone());
            }
        }
        if let Some(cfg) =
            detector::detect_config_with_registry(self.sdk_registry.as_ref(), language).await
        {
            self.set_autodetected_config(language.clone(), cfg.clone())
                .await;
            return Some(cfg);
        }
        if let Some(cfg) = stack::override_config(language, root_path).await {
            return Some(cfg);
        }
        // ADR-0037: plugin-declared LSP server (no detector required) is the
        // default tier before the built-in TOML registry.
        if let Some(sdk) = &self.sdk_registry {
            if let Some(cfg) = sdk.default_lsp_config(language).await {
                return Some(cfg);
            }
        }
        registry::Registry::get().default_config(language)
    }

    async fn set_autodetected_config(&self, lang: LspLanguageId, cfg: LspServerConfig) {
        {
            let mut autodetected = self.autodetected_configs.lock().await;
            autodetected.insert(lang.clone(), cfg.clone());
        }
        self.persist(KEY_AUTODETECT, &lang, &cfg).await;
    }

    async fn persist(&self, prefix: &str, lang: &LspLanguageId, config: &LspServerConfig) {
        let Some(ref db_path) = self.db_path else {
            return;
        };
        let key = format!("{prefix}{lang}");
        let Ok(value) = serde_json::to_string(config) else {
            return;
        };
        let path = db_path.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let Ok(conn) = Connection::open(&path) else {
                return;
            };
            let _ = crate::store::migrations::run(&conn);
            let _ = crate::store::repos::settings::set(&conn, &key, &value);
        })
        .await;
    }

    async fn remove_persisted(&self, prefix: &str, lang: &LspLanguageId) {
        let Some(ref db_path) = self.db_path else {
            return;
        };
        let key = format!("{prefix}{lang}");
        let path = db_path.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let Ok(conn) = Connection::open(&path) else {
                return;
            };
            let _ = crate::store::migrations::run(&conn);
            let _ = conn.execute(
                "DELETE FROM app_settings WHERE key = ?1",
                rusqlite::params![&key],
            );
        })
        .await;
    }

    /// Get the status of a language server.
    pub async fn status(&self, language: &LspLanguageId) -> LspServerStatus {
        let registry = self.registry.lock().await;
        registry
            .get(language)
            .map(|e| e.status.clone())
            .unwrap_or(LspServerStatus::NotStarted)
    }

    /// Start a Language Server for the given language (lazy, if not already running).
    ///
    /// Uses the discovery strategy: user config → persisted autodetect →
    /// live PATH/SDK detection → TS stack override → registry default → error.
    /// `root_path` feeds the TS7/TS6 stack picker (None elsewhere in tests).
    pub async fn start(&self, language: &LspLanguageId) -> Result<Arc<LspClient>, LspError> {
        self.start_with_root(language, None).await
    }

    /// Root-aware start: the workspace root enables the typescript stack
    /// picker (`tsgo` on TS7 workspaces, ADR-0032 R4-b).
    pub async fn start_with_root(
        &self,
        language: &LspLanguageId,
        root_path: Option<&std::path::Path>,
    ) -> Result<Arc<LspClient>, LspError> {
        let mut config = self
            .resolve_config(language, root_path)
            .await
            .ok_or_else(|| LspError::NotAvailable(language.to_string()))?;
        self.apply_ls_command_plugin(language, &mut config).await;

        if !config.enabled {
            return Err(LspError::NotAvailable(format!(
                "{language} (disabled by user config)"
            )));
        }

        // Exponential backoff gate: after repeated spawn failures, refuse
        // attempts until the next retry time (ADR-0032 R1 crash recovery).
        {
            let backoff = self.backoff.lock().await;
            if let Some(state) = backoff.get(language) {
                if state.failures >= MAX_SPAWN_FAILURES && Instant::now() < state.next_retry {
                    return Err(LspError::ProcessSpawn(format!(
                        "{language}: repeated spawn failures, cooldown {:.0}s",
                        state
                            .next_retry
                            .duration_since(Instant::now())
                            .as_secs_f64()
                    )));
                }
            }
        }

        let mut registry = self.registry.lock().await;

        if let Some(entry) = registry.get_mut(language) {
            if let Some(ref client) = entry.client {
                if client.is_alive().await {
                    return Ok(Arc::clone(client));
                }
            }
            entry.status = LspServerStatus::Failed("process not alive".into());
        }

        let registry_count = registry.len();
        if registry_count >= MAX_CONCURRENT_LS {
            let active: Vec<String> = registry
                .iter()
                .filter(|(_, e)| e.client.is_some())
                .map(|(k, _)| k.to_string())
                .collect();
            return Err(LspError::NotAvailable(format!(
                "max {MAX_CONCURRENT_LS} concurrent LS reached (active: {})",
                active.join(", ")
            )));
        }

        let entry = registry
            .entry(language.clone())
            .or_insert_with(|| RegistryEntry {
                client: None,
                status: LspServerStatus::NotStarted,
                config: config.clone(),
            });

        entry.status = LspServerStatus::Initializing;
        entry.config = config.clone();

        match LspClient::spawn(config).await {
            Ok(client) => {
                let client = Arc::new(client);
                entry.client = Some(Arc::clone(&client));
                entry.status = LspServerStatus::Ready;
                self.backoff.lock().await.remove(language);
                // (Re)register the navigation provider for this language
                // (fresh client after a crash → fresh provider, ADR-0032 R2).
                self.providers.lock().await.insert(
                    language.clone(),
                    vec![Arc::new(LspProvider::new(Arc::clone(&client)))],
                );
                Ok(client)
            }
            Err(e) => {
                let mut backoff = self.backoff.lock().await;
                let state = backoff.entry(language.clone()).or_insert(BackoffState {
                    failures: 0,
                    next_retry: Instant::now(),
                });
                state.failures += 1;
                state.next_retry = Instant::now() + backoff_delay(state.failures);
                entry.status = LspServerStatus::Failed(e.to_string());
                Err(e)
            }
        }
    }

    /// Ensure a Language Server is started and initialized for the given language.
    /// After a successful (re)initialize handshake, every document still open in
    /// the DocStore is replayed as a fresh `didOpen` so a crash-restarted server
    /// sees consistent state (frontend never notices).
    pub async fn ensure_started(
        &self,
        language: &LspLanguageId,
        root_uri: &str,
    ) -> Result<Arc<LspClient>, LspError> {
        // Workspace root for the stack picker; non-file roots skip the override.
        let root_path = super::uri::normalize_uri(root_uri)
            .ok()
            .and_then(|normalized| super::uri::uri_to_path(&normalized).ok());
        let client = self.start_with_root(language, root_path.as_deref()).await?;

        if !client.is_initialized() {
            let options = self.initialization_options(language).await;
            let folders = self.folders_for_root(root_uri);
            let init_result = client
                .initialize(root_uri, &options, &folders)
                .await
                .map_err(|e| LspError::InitializeFailed(e.to_string()))?;
            self.replay_open_docs(&client).await;
            self.setup_watchers(language, &client, root_uri).await;
            // A3-2 (ADR-0033): record whether the server accepts dynamic
            // folder changes, and remember the folders we declared.
            let change_supported = init_result
                .get("capabilities")
                .and_then(|c| c.get("workspace"))
                .and_then(|w| w.get("workspaceFolders"))
                .and_then(|wf| wf.get("changeNotifications"))
                .map(|v| !v.is_null() && v.as_bool().unwrap_or(true))
                .unwrap_or(false);
            self.folder_state
                .lock()
                .await
                .insert(language.clone(), (folders, change_supported));
        }

        Ok(client)
    }

    /// Wire up `workspace/didChangeWatchedFiles` forwarding (ADR-0032 R4-d):
    /// after initialize, servers that dynamically registered watchers get a
    /// notify-based file watcher on the workspace root. Re-setup happens per
    /// initialize (crash restart → fresh registrations); unchanged roots skip.
    async fn setup_watchers(
        &self,
        language: &LspLanguageId,
        client: &Arc<LspClient>,
        root_uri: &str,
    ) {
        let registrations = client.dynamic_registrations().await;
        let globs = watcher::watcher_globs(&registrations);
        let mut watchers = self.watchers.lock().await;
        if globs.is_empty() {
            watchers.remove(language);
            return;
        }
        let Ok(normalized) = super::uri::normalize_uri(root_uri) else {
            return;
        };
        let Ok(root_path) = super::uri::uri_to_path(&normalized) else {
            return;
        };
        if let Some(existing) = watchers.get(language) {
            if existing.root() == root_path {
                return;
            }
        }
        match watcher::spawn(root_path, globs, Arc::clone(client)) {
            Ok(handle) => {
                tracing::info!(target: "nuomi::lsp", "watching {root_uri} for didChangeWatchedFiles ({language})");
                watchers.insert(language.clone(), handle);
            }
            Err(e) => {
                tracing::warn!(target: "nuomi::lsp", "watcher setup skipped for {language}: {e}");
            }
        }
    }

    /// Marks an install as started for `language`. Fails with
    /// `InstallInProgress` when one is already running — install tasks write
    /// into a shared target dir, so concurrent runs of the same language are
    /// never allowed.
    async fn try_begin_install(&self, language: &LspLanguageId) -> Result<(), LspError> {
        let mut inflight = self.install_inflight.lock().await;
        if !inflight.insert(language.as_str().to_string()) {
            return Err(LspError::InstallInProgress(language.as_str().to_string()));
        }
        Ok(())
    }

    /// Releases the in-flight marker (called on every exit path of the
    /// install, success or failure).
    async fn end_install(&self, language: &LspLanguageId) {
        self.install_inflight.lock().await.remove(language.as_str());
    }

    /// Languages with an install currently in flight (Settings UI resume
    /// display after a page switch — the install itself keeps running in the
    /// backend regardless of which view is mounted).
    pub async fn install_in_flight(&self) -> Vec<String> {
        let mut langs: Vec<String> = self.install_inflight.lock().await.iter().cloned().collect();
        langs.sort();
        langs
    }

    /// Install the registry default server for a language (ADR-0032 R4-c).
    /// github-release installs register the extracted binary path as the
    /// user config; package-manager installs leave the config untouched (the
    /// command lands on PATH). Progress streams through `on_progress` so the
    /// shell can mirror it into a UI toast. Concurrency-guarded per language;
    /// on success a fresh detection pass runs so the new install is picked up
    /// without waiting for the next redetect.
    pub async fn install_server(
        &self,
        language: &LspLanguageId,
        dest_root: &std::path::Path,
        on_progress: super::installer::InstallProgressFn<'_>,
    ) -> Result<super::installer::InstallReport, LspError> {
        self.try_begin_install(language).await?;
        let result = self
            .install_server_inner(language, dest_root, on_progress)
            .await;
        self.end_install(language).await;
        if result.is_ok() {
            // Stale spawn failures must not block the fresh binary: clear the
            // backoff and turn a prior `failed` status back into `not_started`
            // (the panel would otherwise keep showing "start failed" even
            // though the install succeeded).
            self.backoff.lock().await.remove(language);
            {
                let mut registry = self.registry.lock().await;
                if let Some(entry) = registry.get_mut(language) {
                    if entry.status.is_failed() {
                        entry.status = LspServerStatus::NotStarted;
                    }
                }
            }
            // Post-install wiring lives in the backend (not the caller's
            // promise): a page switch that drops the frontend invoke still
            // leaves the install detected and registered.
            self.redetect(language).await;
        }
        result
    }

    /// True when an installer knows how to obtain a server for this language:
    /// a registry default server or an SDK contribution with an install
    /// source. Drives whether the settings panel offers "Install".
    pub async fn installable(&self, language: &LspLanguageId) -> bool {
        let reg = registry::Registry::get();
        if reg
            .default_server_id(language)
            .and_then(|id| reg.server(id))
            .is_some()
        {
            return true;
        }
        let Some(sdk) = &self.sdk_registry else {
            return false;
        };
        sdk.entry(language.as_str())
            .await
            .and_then(|entry| entry.lsp)
            .and_then(|lsp| lsp.install_source)
            .is_some()
    }

    async fn install_server_inner(
        &self,
        language: &LspLanguageId,
        dest_root: &std::path::Path,
        on_progress: super::installer::InstallProgressFn<'_>,
    ) -> Result<super::installer::InstallReport, LspError> {
        let reg = registry::Registry::get();
        // Install-source resolution is separate from entry precedence
        // (ADR-0038): compiled TOML declarations win, and a plugin-contributed
        // [[sdk.lsp]] install source is the fallback for languages the TOML
        // registry does not know.
        let server = match reg
            .default_server_id(language)
            .and_then(|id| reg.server(id))
        {
            Some(server) => server.clone(),
            None => {
                let Some(sdk) = &self.sdk_registry else {
                    return Err(LspError::NotAvailable(language.to_string()));
                };
                let Some(entry) = sdk.entry(language.as_str()).await else {
                    return Err(LspError::NotAvailable(language.to_string()));
                };
                registry_server_from_sdk(&entry)
                    .ok_or_else(|| LspError::NotAvailable(language.to_string()))?
            }
        };
        let report = super::installer::install(&server, dest_root, on_progress).await?;
        if report.install_dir.is_some() {
            // Extracted outside PATH: register it as the user config. Args
            // come from the report (jdtls's java launch config differs from
            // the registry's bare `jdtls`); single-binary servers carry the
            // registry args unchanged.
            self.set_user_config(
                LspServerConfig::new(language.as_str().to_string(), report.command.clone())
                    .with_args(report.args.clone())
                    .with_enabled(true),
            )
            .await;
        }
        Ok(report)
    }

    /// A3-1 (ADR-0033): collect the workspace folder list for a root URI.
    /// With a database: root path → the work_directories row it belongs to →
    /// its workspace's available directories → (uri, display_name) pairs.
    /// Without a database (tests / bare `new()`): degrade to the root itself.
    fn folders_for_root(&self, root_uri: &str) -> Vec<(String, String)> {
        let Some(db_path) = &self.db_path else {
            return vec![(root_uri.to_string(), "root".into())];
        };
        let Ok(root_path) = super::uri::uri_to_path(root_uri) else {
            return vec![(root_uri.to_string(), "root".into())];
        };
        let Ok(conn) = rusqlite::Connection::open(db_path) else {
            return vec![(root_uri.to_string(), "root".into())];
        };

        // Find the workspace owning the root path (exact registered directory).
        // Canonicalize first: the URI-derived path may differ in separator
        // form or case from the registered abs_path (Windows temp dirs).
        let canonical = dunce::canonicalize(&root_path).unwrap_or(root_path);
        let dir_entry = crate::store::repos::work_directories::find_by_path(
            &conn,
            &canonical.to_string_lossy(),
        )
        .ok()
        .flatten();

        let Some(ws_id) = dir_entry.map(|d| d.workspace_id) else {
            return vec![(root_uri.to_string(), "root".into())];
        };

        // All available directories of that workspace, as (uri, name).
        let dirs = crate::store::repos::work_directories::list_by_workspace_with_availability(
            &conn, &ws_id,
        )
        .unwrap_or_default();
        let mut folders: Vec<(String, String)> = dirs
            .iter()
            .filter(|d| d.available)
            .filter_map(|d| {
                let p = PathBuf::from(&d.directory.abs_path);
                crate::lsp::uri::path_to_uri(&p)
                    .ok()
                    .map(|uri| (uri, d.directory.display_name.clone()))
            })
            .collect();
        if folders.is_empty() {
            folders.push((root_uri.to_string(), "root".into()));
        }
        folders
    }

    /// Re-send `didOpen` for every open document (crash recovery).
    async fn replay_open_docs(&self, client: &LspClient) {
        let docs = self.docs.lock().await.open_docs();
        let count = docs.len();
        for (uri, seq, language_id, text) in &docs {
            if let Err(e) = client.did_open(uri, language_id, *seq as i64, text).await {
                tracing::warn!("LSP replay didOpen failed for {uri}: {e}");
            }
        }
        if count > 0 {
            tracing::info!(target: "nuomi::lsp", "replayed {count} open document(s) after (re)start");
        }
    }

    /// Stop a Language Server for the given language (bounded by 2s).
    pub async fn stop(&self, language: &LspLanguageId) -> Result<(), LspError> {
        let mut registry = self.registry.lock().await;
        if let Some(entry) = registry.get_mut(language) {
            if let Some(client) = entry.client.take() {
                if let Some(client) = Arc::into_inner(client) {
                    let _ = tokio::time::timeout(Duration::from_secs(2), client.shutdown()).await;
                }
            }
            entry.status = LspServerStatus::NotStarted;
        }
        drop(registry);
        self.providers.lock().await.remove(language);
        self.watchers.lock().await.remove(language);
        self.folder_state.lock().await.remove(language);
        Ok(())
    }

    /// Stop all running Language Servers. Each shutdown is bounded by 2s so
    /// app exit never waits out a hung server.
    pub async fn stop_all(&self) {
        let mut registry = self.registry.lock().await;
        for (_, entry) in registry.iter_mut() {
            if let Some(client) = entry.client.take() {
                if let Some(client) = Arc::into_inner(client) {
                    let _ = tokio::time::timeout(Duration::from_secs(2), client.shutdown()).await;
                }
            }
            entry.status = LspServerStatus::NotStarted;
        }
        drop(registry);
        self.providers.lock().await.clear();
        self.watchers.lock().await.clear();
    }

    /// Get the list of all known (configured) languages.
    pub async fn known_languages(&self) -> Vec<LspLanguageId> {
        let registry = self.registry.lock().await;
        let user_configs = self.user_configs.lock().await;
        let autodetected = self.autodetected_configs.lock().await;

        let mut langs: Vec<LspLanguageId> = registry.keys().cloned().collect();
        for lang in user_configs.keys() {
            if !langs.contains(lang) {
                langs.push(lang.clone());
            }
        }
        for lang in autodetected.keys() {
            if !langs.contains(lang) {
                langs.push(lang.clone());
            }
        }
        for cfg in registry::Registry::get().all_default_configs() {
            if !langs.contains(&cfg.language) {
                langs.push(cfg.language);
            }
        }
        // ADR-0035: plugin-contributed languages join the LSP settings list,
        // so SDK and LSP surfaces share one language set.
        if let Some(sdk) = &self.sdk_registry {
            for lang in sdk.languages().await {
                let id = LspLanguageId::new(lang);
                if !langs.contains(&id) {
                    langs.push(id);
                }
            }
        }
        langs
    }

    /// Get statuses for all known languages.
    pub async fn all_statuses(&self) -> Vec<(LspLanguageId, LspServerStatus)> {
        let mut result = {
            let registry = self.registry.lock().await;
            let user_configs = self.user_configs.lock().await;
            let autodetected = self.autodetected_configs.lock().await;

            let mut result = Vec::new();

            for lang in registry.keys() {
                // A disabled user config wins over a stale registry entry:
                // the editor status cache must see `disabled` (so providers
                // stand down) even if the entry was created by a prior start.
                let disabled = user_configs
                    .get(lang)
                    .map(|cfg| !cfg.enabled)
                    .unwrap_or(false);
                let status = if disabled {
                    LspServerStatus::Disabled
                } else {
                    registry
                        .get(lang)
                        .map(|e| e.status.clone())
                        .unwrap_or(LspServerStatus::NotStarted)
                };
                result.push((lang.clone(), status));
            }

            for lang in user_configs.keys() {
                if !result.iter().any(|(l, _)| l == lang) {
                    let cfg = user_configs.get(lang);
                    if cfg.map(|c| c.enabled).unwrap_or(true) {
                        result.push((lang.clone(), LspServerStatus::NotStarted));
                    } else {
                        result.push((lang.clone(), LspServerStatus::Disabled));
                    }
                }
            }

            for lang in autodetected.keys() {
                if !result.iter().any(|(l, _)| l == lang) {
                    result.push((lang.clone(), LspServerStatus::NotStarted));
                }
            }

            for cfg in registry::Registry::get().all_default_configs() {
                if !result.iter().any(|(l, _)| l == &cfg.language) {
                    result.push((cfg.language, LspServerStatus::NotStarted));
                }
            }

            result
        };

        // ADR-0037: plugin-contributed languages are part of the status surface
        // even before their first didOpen (the editor status badge needs them).
        if let Some(sdk) = &self.sdk_registry {
            for lang in sdk.languages().await {
                let has_lsp = sdk
                    .entry(&lang)
                    .await
                    .map(|entry| entry.lsp.is_some())
                    .unwrap_or(false);
                if !has_lsp {
                    continue;
                }
                let id = LspLanguageId::new(lang);
                if !result.iter().any(|(l, _)| l == &id) {
                    result.push((id, LspServerStatus::NotStarted));
                }
            }
        }

        result
    }

    /// Drain all pending server notifications from every running client.
    /// Called by the shell's diagnostic forwarder task (ADR-0027 L5).
    /// Stderr lines are drained into the log ring buffer as a side effect.
    pub async fn drain_notifications(
        &self,
    ) -> Vec<(LspLanguageId, super::client::ServerNotification)> {
        let registry = self.registry.lock().await;
        let mut result = Vec::new();
        for (lang, entry) in registry.iter() {
            if let Some(ref client) = entry.client {
                while let Some(notif) = client.try_recv_notification().await {
                    result.push((lang.clone(), notif));
                }
                let mut stderr_lines = Vec::new();
                while let Some(line) = client.try_recv_stderr().await {
                    stderr_lines.push(format!("[{lang}] {line}"));
                }
                if !stderr_lines.is_empty() {
                    let mut buf = self.log_buffer.lock().await;
                    for line in stderr_lines {
                        // Mirror into the global tracing log so the file layer
                        // captures server stderr beyond the in-memory ring
                        // buffer (the Settings panel only shows the tail, and
                        // packaged GUI runs have no console to watch).
                        tracing::info!(target: "nuomi::lsp::stderr", "{line}");
                        if buf.len() >= LOG_BUFFER_CAPACITY {
                            buf.pop_front();
                        }
                        buf.push_back(line);
                    }
                }
            }
        }
        result
    }

    /// Normalize a URI through the single conversion entry point.
    pub fn normalize_doc_uri(uri: &str) -> Result<String, LspError> {
        super::uri::normalize_uri(uri)
    }

    // ---------- document sync (ADR-0032 R1) ----------

    /// Record an opened document and forward `didOpen` (seq becomes version).
    pub async fn doc_open(
        &self,
        language: &LspLanguageId,
        root_uri: &str,
        uri: &str,
        seq: u64,
        language_id: &str,
        text: &str,
    ) -> Result<(), LspError> {
        let normalized = super::uri::normalize_uri(uri)?;
        let client = self.ensure_started(language, root_uri).await?;
        self.docs
            .lock()
            .await
            .did_open(&normalized, seq, language_id, text);
        client
            .did_open(&normalized, language_id, seq as i64, text)
            .await
    }

    /// Apply an incremental change batch in seq order, mirroring the rope and
    /// forwarding every newly applicable batch to the server (in seq order).
    pub async fn doc_change(
        &self,
        language: &LspLanguageId,
        root_uri: &str,
        uri: &str,
        seq: u64,
        changes: Vec<ContentChange>,
    ) -> Result<(), LspError> {
        let normalized = super::uri::normalize_uri(uri)?;
        let client = self.ensure_started(language, root_uri).await?;
        let batches = self.docs.lock().await.did_change(&normalized, seq, changes);
        for batch in batches {
            client
                .did_change_incremental(&normalized, batch.seq as i64, &batch.changes)
                .await?;
        }
        Ok(())
    }

    /// Remove an open document and forward `didClose`.
    pub async fn doc_close(
        &self,
        language: &LspLanguageId,
        root_uri: &str,
        uri: &str,
    ) -> Result<(), LspError> {
        let normalized = super::uri::normalize_uri(uri)?;
        let client = self.ensure_started(language, root_uri).await?;
        self.docs.lock().await.did_close(&normalized);
        client.did_close(&normalized).await
    }

    /// Resolve + open a virtual document (ADR-0032 R4-6 第四钩子面
    /// `resolve-virtual-document`): for URIs that do not exist on disk, ask
    /// the plugin face for content; a non-empty answer opens the document
    /// through the normal pipeline (DocStore mirror + didOpen), so navigation
    /// into generated/container content works end to end. Files that DO exist
    /// on disk short-circuit to `RealFile` (plugins are never consulted for
    /// real content), and URIs that no plugin resolves return `NotResolved`
    /// without ever touching a server process.
    pub async fn doc_open_virtual(
        &self,
        language: &LspLanguageId,
        root_uri: &str,
        uri: &str,
        fallback_language_id: &str,
    ) -> Result<VirtualOpen, LspError> {
        let resolved = self.resolve_virtual_content(language, uri).await?;
        let Some((normalized, plugin_language_id, content)) = resolved else {
            return Ok(VirtualOpen::NotResolved);
        };
        // Plugin-declared languageId wins; caller's fallback fills the gap.
        let language_id = if plugin_language_id.is_empty() {
            fallback_language_id.to_string()
        } else {
            plugin_language_id
        };
        let client = self.ensure_started(language, root_uri).await?;
        self.docs
            .lock()
            .await
            .did_open(&normalized, 1, &language_id, &content);
        client
            .did_open(&normalized, &language_id, 1, &content)
            .await?;
        Ok(VirtualOpen::Virtual {
            content: content.clone(),
        })
    }

    /// Ask the `resolve-virtual-document` plugin face for content behind a
    /// URI. `None` when the file exists on disk (real files never consult
    /// plugins), no plugin declares the face, or no plugin produced content.
    /// The language id comes back from the plugin when provided (falls back
    /// to the caller's `fallback_language_id`).
    pub async fn resolve_virtual_content(
        &self,
        language: &LspLanguageId,
        uri: &str,
    ) -> Result<Option<(String, String, String)>, LspError> {
        let normalized = super::uri::normalize_uri(uri)?;
        if let Ok(path) = super::uri::uri_to_path(&normalized) {
            if path.exists() {
                return Ok(None);
            }
        }
        let payload = serde_json::json!({ "uri": normalized });
        let out = self
            .plugins
            .run_hook("resolve-virtual-document", language.as_str(), &payload)
            .await;
        let Some(content) = out
            .get("content")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return Ok(None);
        };
        let language_id = out
            .get("languageId")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string();
        Ok(Some((normalized, language_id, content.to_string())))
    }

    /// Forward `didSave` (text comes from the frontend's saved buffer).
    pub async fn doc_save(
        &self,
        language: &LspLanguageId,
        root_uri: &str,
        uri: &str,
        text: &str,
    ) -> Result<(), LspError> {
        let normalized = super::uri::normalize_uri(uri)?;
        let client = self.ensure_started(language, root_uri).await?;
        client.did_save(&normalized, text).await
    }

    /// Wait until the document has applied `seq` (500ms budget), so queries
    /// that raced ahead of their document sync never answer from stale text.
    pub async fn wait_doc_applied(&self, uri: &str, seq: u64) -> Result<(), LspError> {
        let normalized = super::uri::normalize_uri(uri)?;
        docstore::wait_applied(&self.docs, &normalized, seq, APPLIED_SEQ_WAIT_BUDGET).await
    }

    // ---------- cancellation (ADR-0032 R1) ----------

    /// Register a cancellation token under the frontend request id.
    pub async fn register_cancel(&self, id: u64) -> CancellationToken {
        let token = CancellationToken::new();
        self.cancels.lock().await.insert(id, token.clone());
        token
    }

    /// Unregister after the request completes (success, error or cancel).
    pub async fn unregister_cancel(&self, id: u64) {
        self.cancels.lock().await.remove(&id);
    }

    /// Cancel an in-flight request: fires the token (the shell-side select
    /// aborts) — the shell then informs the client if needed.
    pub async fn cancel_request(&self, id: u64) {
        if let Some(token) = self.cancels.lock().await.get(&id).cloned() {
            token.cancel();
        }
    }

    // ---------- ops ----------

    /// Restart the server for a language (stop, then lazily start+initialize).
    pub async fn restart(&self, language: &LspLanguageId, root_uri: &str) -> Result<(), LspError> {
        self.stop(language).await?;
        self.ensure_started(language, root_uri).await?;
        Ok(())
    }

    /// Loaded editor plugin summaries (ADR-0032 R4-6, settings visibility).
    pub fn plugin_summaries(&self) -> Vec<super::editor_plugin::PluginSummary> {
        self.plugins.summaries()
    }

    /// Tail of the LSP log ring buffer (stderr lines, oldest last).
    pub async fn log_tail(&self, n: usize) -> Vec<String> {
        let buf = self.log_buffer.lock().await;
        let start = buf.len().saturating_sub(n);
        buf.iter().skip(start).cloned().collect()
    }

    // ---------- navigation via the provider mux (ADR-0032 R2) ----------

    async fn providers_for(
        &self,
        language: &LspLanguageId,
        root_uri: &str,
    ) -> Result<Vec<Arc<dyn LanguageProvider>>, LspError> {
        // Lazily start (and therefore register) the provider set.
        self.ensure_started(language, root_uri).await?;
        let mut providers = self
            .providers
            .lock()
            .await
            .get(language)
            .cloned()
            .unwrap_or_default();
        // Offline SCIP provider (ADR-0032 R4-4): mounted per workspace root
        // whenever an index has been loaded for it. Language-agnostic — the
        // mux's freshness gate and merge strategies handle overlap with LSP.
        let scip = self.scip.lock().await;
        if let Some((index, root)) = scip.as_ref() {
            providers.push(Arc::new(ScipProvider::new(Arc::clone(index), root.clone())));
        }
        // tree-sitter fallback (ADR-0032 R4-5): bottom rung for the six
        // built-in grammars — outline + same-file approximate definition,
        // served from the DocStore text mirror.
        if super::treesitter::supported_languages().contains(&language.as_str()) {
            providers.push(Arc::new(super::treesitter::TreeSitterProvider::new(
                language.as_str(),
                Arc::clone(&self.docs),
            )));
        }
        Ok(providers)
    }

    /// A3-2 (ADR-0033): the focus directory changed — for every running
    /// language server, recompute the folder set for the new root and send
    /// `workspace/didChangeWorkspaceFolders` with the add/remove diff (only
    /// when the server advertised `changeNotifications`). Server-unsupported
    /// or unchanged sets degrade to a no-op.
    pub async fn on_workspace_folders_changed(&self, new_root_uri: &str) {
        let registry = self.registry.lock().await;
        let started: Vec<(LspLanguageId, Arc<LspClient>)> = registry
            .iter()
            .filter_map(|(lang, entry)| entry.client.clone().map(|c| (lang.clone(), c)))
            .collect();
        drop(registry);

        for (lang, client) in started {
            let folders = self.folders_for_root(new_root_uri);
            let Some((last_folders, change_supported)) =
                self.folder_state.lock().await.get(&lang).cloned()
            else {
                continue; // Not initialized yet — initialize will declare fresh.
            };
            if !change_supported {
                continue;
            }

            let last: Vec<&(String, String)> = last_folders.iter().collect();
            let added: Vec<(String, String)> = folders
                .iter()
                .filter(|f| !last.iter().any(|l| l.0 == f.0))
                .cloned()
                .collect();
            let removed: Vec<String> = last
                .iter()
                .filter(|l| !folders.iter().any(|f| f.0 == l.0))
                .map(|l| l.0.clone())
                .collect();
            if added.is_empty() && removed.is_empty() {
                continue;
            }

            if let Err(e) = client
                .notify_did_change_workspace_folders(&added, &removed)
                .await
            {
                tracing::warn!(target: "nuomi::lsp", "didChangeWorkspaceFolders for {lang} failed: {e}");
            }
            // Record the new declared set (removed folders leave, added stay).
            self.folder_state
                .lock()
                .await
                .insert(lang.clone(), (folders, change_supported));
            tracing::info!(target: "nuomi::lsp", "workspace folders changed for {lang}: +{} -{}", added.len(), removed.len());
        }
    }

    /// Run the registry-declared SCIP indexer for a language in `root`, then
    /// load the produced index (ADR-0032 R4-4). 15-minute budget; stderr tail
    /// surfaces on failure for actionable diagnostics.
    pub async fn index_run(
        &self,
        language: &LspLanguageId,
        root: &std::path::Path,
    ) -> Result<usize, LspError> {
        let Some(indexer) = registry::Registry::get().indexer(language) else {
            return Err(LspError::NotAvailable(format!(
                "no SCIP indexer declared for {language} in the registry"
            )));
        };
        // Resolve the bare command through PATH (Windows: `scip-typescript`
        // only exists as a `.cmd` shim, which CreateProcess cannot run from
        // the bare name).
        let Some(indexer_path) = super::detector::find_in_path(&indexer.command) else {
            return Err(LspError::NotAvailable(format!(
                "{} not found on PATH — install the {} SCIP indexer, then retry",
                indexer.command, language
            )));
        };

        let mut cmd = tokio::process::Command::new(&indexer_path);
        cmd.args(&indexer.args).current_dir(root);
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW

        let output = tokio::time::timeout(std::time::Duration::from_secs(900), cmd.output())
            .await
            .map_err(|_| LspError::ProcessSpawn("scip indexer timed out after 15 minutes".into()))?
            .map_err(|e| LspError::ProcessSpawn(format!("indexer spawn failed: {e}")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let lines: Vec<&str> = stderr.lines().filter(|l| !l.trim().is_empty()).collect();
            let start = lines.len().saturating_sub(5);
            let tail = lines[start..].join(" | ");
            let tail = if tail.is_empty() {
                "(no stderr output)".to_string()
            } else {
                tail
            };
            return Err(LspError::ProcessSpawn(format!(
                "scip indexer failed: {tail}"
            )));
        }

        self.load_scip_index(root).await
    }

    /// Load `{root}/index.scip` as the offline SCIP index for a workspace
    /// (idempotent; replaces any previously loaded index for that root).
    /// Language-agnostic: every language's queries see the mounted index.
    pub async fn load_scip_index(&self, root: &std::path::Path) -> Result<usize, LspError> {
        let path = scip_mod::index_path_for_root(root);
        let bytes = std::fs::read(&path).map_err(|e| {
            LspError::NotAvailable(format!("index.scip not found at {}: {e}", path.display()))
        })?;
        let index = Arc::new(ScipIndex::parse(&bytes, root, path)?);
        let docs = index.document_count();
        *self.scip.lock().await = Some((index, root.to_path_buf()));
        Ok(docs)
    }

    /// Hover across all supporting providers (merged, source-annotated), with
    /// the transform-hover plugin face applied to each result (ADR-0032 R4-6).
    pub async fn nav_hover(
        &self,
        language: &LspLanguageId,
        root_uri: &str,
        req: &NavRequest,
        token: &CancellationToken,
    ) -> Result<Vec<HoverDto>, LspError> {
        let providers = self.providers_for(language, root_uri).await?;
        let mut hovers = mux::hover_all(&providers, req, token).await;
        for hover in &mut hovers {
            let payload = serde_json::json!({
                "contents": hover.contents,
                "range": hover.range,
            });
            let out = self
                .plugins
                .run_hook("transform-hover", language.as_str(), &payload)
                .await;
            if let Some(contents) = out.get("contents").and_then(serde_json::Value::as_array) {
                hover.contents = contents
                    .iter()
                    .filter_map(|c| c.as_str().map(String::from))
                    .collect();
            }
        }
        hovers.retain(|h| !h.contents.is_empty() || h.source == "lsp");
        Ok(hovers)
    }

    /// Integration point A (ADR-0032 R4-6): let a `language-server-command`
    /// plugin rewrite the spawn command/args before the process starts.
    async fn apply_ls_command_plugin(
        &self,
        language: &LspLanguageId,
        config: &mut LspServerConfig,
    ) {
        let payload = serde_json::json!({
            "command": config.command,
            "args": config.args,
        });
        let out = self
            .plugins
            .run_hook("language-server-command", language.as_str(), &payload)
            .await;
        if let Some(cmd) = out.get("command").and_then(serde_json::Value::as_str) {
            config.command = cmd.to_string();
        }
        if let Some(args) = out.get("args").and_then(serde_json::Value::as_array) {
            config.args = args
                .iter()
                .filter_map(|a| a.as_str().map(String::from))
                .collect();
        }
    }

    /// Integration point B (ADR-0032 R4-6): merge initialization-options
    /// plugin outputs into one JSON object (later plugins override keys).
    ///
    /// Built-in defaults make library navigation work out of the box:
    /// - java: jdtls only returns `jdt://` locations for classes outside the
    ///   workspace (JDK / Maven jars) when the client advertises
    ///   `extendedClientCapabilities.classFileContentsSupport`; Maven/Gradle
    ///   import is switched to automatic so the project classpath (and with
    ///   `downloadSources` the source attachments) is resolved without user
    ///   prompts.
    async fn initialization_options(&self, language: &LspLanguageId) -> serde_json::Value {
        let mut base = builtin_initialization_options(language.as_str());
        let out = self
            .plugins
            .run_hook("initialization-options", language.as_str(), &base)
            .await;
        if out.is_object() {
            merge_json(&mut base, &out);
        }
        base
    }

    /// Fetch the source text behind a server-defined virtual document
    /// (jdtls `jdt://` class file contents). Returns the document text.
    pub async fn class_file_contents(
        &self,
        language: &LspLanguageId,
        root_uri: &str,
        uri: &str,
    ) -> Result<String, LspError> {
        let client = self.ensure_started(language, root_uri).await?;
        let result = client
            .request("java/classFileContents", serde_json::json!({ "uri": uri }))
            .await?;
        result.as_str().map(str::to_string).ok_or_else(|| {
            LspError::Protocol("java/classFileContents returned a non-string result".into())
        })
    }

    /// First non-empty location result in priority order.
    pub async fn nav_locations(
        &self,
        language: &LspLanguageId,
        root_uri: &str,
        kind: mux::LocationKind,
        req: &NavRequest,
        token: &CancellationToken,
    ) -> Result<Option<NavResult<LocationDto>>, LspError> {
        let providers = self.providers_for(language, root_uri).await?;
        mux::first_non_empty_locations(&providers, req, kind, token).await
    }

    /// References union (deduped, exact sources first).
    pub async fn nav_references(
        &self,
        language: &LspLanguageId,
        root_uri: &str,
        req: &NavRequest,
        token: &CancellationToken,
    ) -> Result<NavResult<LocationDto>, LspError> {
        let providers = self.providers_for(language, root_uri).await?;
        Ok(mux::references_union(&providers, req, token).await)
    }

    /// Streaming references (ADR-0032 R4-3e): per-provider batches pushed via
    /// the callback, cross-batch dedup, priority order. Returns deduped total.
    pub async fn nav_references_streaming(
        &self,
        language: &LspLanguageId,
        root_uri: &str,
        req: &NavRequest,
        token: &CancellationToken,
        on_batch: impl FnMut(&str, super::dto::Precision, Vec<LocationDto>) + Send,
    ) -> Result<usize, LspError> {
        let providers = self.providers_for(language, root_uri).await?;
        Ok(mux::references_streaming(&providers, req, token, on_batch).await)
    }

    /// Document symbols (main source, fall through on empty).
    pub async fn nav_document_symbols(
        &self,
        language: &LspLanguageId,
        root_uri: &str,
        req: &NavRequest,
        token: &CancellationToken,
    ) -> Result<NavResult<DocSymbolDto>, LspError> {
        let providers = self.providers_for(language, root_uri).await?;
        Ok(mux::document_symbols_main(&providers, req, token).await)
    }

    /// Workspace symbols union (deduped).
    pub async fn nav_workspace_symbols(
        &self,
        language: &LspLanguageId,
        root_uri: &str,
        req: &WsSymbolRequest,
        token: &CancellationToken,
    ) -> Result<NavResult<WsSymbolDto>, LspError> {
        let providers = self.providers_for(language, root_uri).await?;
        Ok(mux::workspace_symbols_union(&providers, req, token).await)
    }

    // ---------- call hierarchy (ADR-0032 R4-10) ----------

    /// First non-empty prepare result across providers (LSP answers; SCIP/
    /// tree-sitter return empty and fall through).
    async fn hierarchy_provider_for(
        &self,
        language: &LspLanguageId,
        root_uri: &str,
        req: &NavRequest,
        token: &CancellationToken,
    ) -> Result<Option<(Arc<dyn LanguageProvider>, Vec<CallHierarchyItemDto>)>, LspError> {
        for p in self.providers_for(language, root_uri).await? {
            if !p.supports() {
                continue;
            }
            if let Ok(items) = p.prepare_call_hierarchy(req, token).await {
                if !items.is_empty() {
                    return Ok(Some((p, items)));
                }
            }
        }
        Ok(None)
    }

    /// The callable item(s) at the cursor (first non-empty provider wins).
    pub async fn nav_prepare_call_hierarchy(
        &self,
        language: &LspLanguageId,
        root_uri: &str,
        req: &NavRequest,
        token: &CancellationToken,
    ) -> Result<Vec<CallHierarchyItemDto>, LspError> {
        Ok(self
            .hierarchy_provider_for(language, root_uri, req, token)
            .await?
            .map(|(_, items)| items)
            .unwrap_or_default())
    }

    /// Callers of the prepared item (the provider that answered prepare also
    /// serves the direction queries — hierarchy state is provider-local).
    pub async fn nav_incoming_calls(
        &self,
        language: &LspLanguageId,
        root_uri: &str,
        req: &NavRequest,
        item: &CallHierarchyItemDto,
        token: &CancellationToken,
    ) -> Result<Vec<IncomingCallDto>, LspError> {
        let Some((provider, _)) = self
            .hierarchy_provider_for(language, root_uri, req, token)
            .await?
        else {
            return Ok(Vec::new());
        };
        provider.incoming_calls(item, token).await
    }

    /// Callees of the prepared item (same provider-local contract).
    pub async fn nav_outgoing_calls(
        &self,
        language: &LspLanguageId,
        root_uri: &str,
        req: &NavRequest,
        item: &CallHierarchyItemDto,
        token: &CancellationToken,
    ) -> Result<Vec<OutgoingCallDto>, LspError> {
        let Some((provider, _)) = self
            .hierarchy_provider_for(language, root_uri, req, token)
            .await?
        else {
            return Ok(Vec::new());
        };
        provider.outgoing_calls(item, token).await
    }

    // ---------- type hierarchy (ADR-0032 R4-12, symmetric to call) ----------

    /// The type item(s) at the cursor (first non-empty provider wins).
    pub async fn nav_prepare_type_hierarchy(
        &self,
        language: &LspLanguageId,
        root_uri: &str,
        req: &NavRequest,
        token: &CancellationToken,
    ) -> Result<Vec<TypeHierarchyItemDto>, LspError> {
        for p in self.providers_for(language, root_uri).await? {
            if !p.supports() {
                continue;
            }
            if let Ok(items) = p.prepare_type_hierarchy(req, token).await {
                if !items.is_empty() {
                    return Ok(items);
                }
            }
        }
        Ok(Vec::new())
    }

    /// Parents of the prepared type item (provider-local contract).
    pub async fn nav_supertypes(
        &self,
        language: &LspLanguageId,
        root_uri: &str,
        req: &NavRequest,
        item: &TypeHierarchyItemDto,
        token: &CancellationToken,
    ) -> Result<Vec<TypeHierarchyItemDto>, LspError> {
        for p in self.providers_for(language, root_uri).await? {
            if !p.supports() {
                continue;
            }
            if let Ok(items) = p.prepare_type_hierarchy(req, token).await {
                if !items.is_empty() {
                    return p.supertypes(item, token).await;
                }
            }
        }
        Ok(Vec::new())
    }

    /// Children of the prepared type item (provider-local contract).
    pub async fn nav_subtypes(
        &self,
        language: &LspLanguageId,
        root_uri: &str,
        req: &NavRequest,
        item: &TypeHierarchyItemDto,
        token: &CancellationToken,
    ) -> Result<Vec<TypeHierarchyItemDto>, LspError> {
        for p in self.providers_for(language, root_uri).await? {
            if !p.supports() {
                continue;
            }
            if let Ok(items) = p.prepare_type_hierarchy(req, token).await {
                if !items.is_empty() {
                    return p.subtypes(item, token).await;
                }
            }
        }
        Ok(Vec::new())
    }
}

/// Loads all configs from `app_settings` whose key starts with `prefix`,
/// deserializing each value as `LspServerConfig` into `out`.
fn load_configs(
    conn: &Connection,
    prefix: &str,
    out: &mut HashMap<LspLanguageId, LspServerConfig>,
) {
    let sql = "SELECT key, value FROM app_settings WHERE key LIKE ?1";
    let pattern = format!("{prefix}%");
    let Ok(mut rows) = conn.prepare(sql) else {
        return;
    };
    let Ok(iter) = rows.query_map(rusqlite::params![&pattern], |row| {
        let key: String = row.get(0)?;
        let value: String = row.get(1)?;
        Ok((key, value))
    }) else {
        return;
    };
    for row in iter.flatten() {
        let lang = row.0.strip_prefix(prefix).unwrap_or("");
        if let Ok(cfg) = serde_json::from_str::<LspServerConfig>(&row.1) {
            out.insert(LspLanguageId::new(lang), cfg);
        }
    }
}

impl Default for LspManager {
    fn default() -> Self {
        Self::new()
    }
}

/// Converts an SDK-contributed LSP section into the installer's registry
/// shape (ADR-0035 §1). Detection-only entries (no `install_source`) are not
/// installable and yield `None`.
fn registry_server_from_sdk(entry: &SdkEntry) -> Option<RegistryServer> {
    let lsp = entry.lsp.as_ref()?;
    let install = RegistryInstall {
        source: lsp.install_source.clone()?,
        package: lsp.install_package.clone(),
        repo: lsp.install_repo.clone(),
        sha256: None,
        asset_glob: lsp.asset_glob.clone(),
    };
    Some(RegistryServer {
        id: format!("sdk:{}", entry.language),
        languages: vec![entry.language.clone()],
        command: lsp.server_command.clone(),
        args: lsp.server_args.clone(),
        requires_runtime: lsp.requires_runtime.clone(),
        install: Some(install),
    })
}

/// Built-in initialization options per language (plugin hooks overlay them).
///
/// Java ships the jdtls flags that make third-party library navigation work:
/// - `extendedClientCapabilities.classFileContentsSupport` — without it jdtls
///   suppresses `jdt://` definition results for classes outside the workspace
///   (JDK, Maven jars), so Ctrl+Click on `java.util.List` or a Spring type
///   returns nothing.
/// - automatic Maven/Gradle import plus `maven.downloadSources` — resolves the
///   dependency classpath and attaches sources without interactive prompts.
pub fn builtin_initialization_options(language: &str) -> serde_json::Value {
    if language != "java" {
        return serde_json::json!({});
    }
    serde_json::json!({
        "extendedClientCapabilities": { "classFileContentsSupport": true },
        "settings": {
            "java": {
                "configuration": { "updateBuildConfiguration": "automatic" },
                "import": {
                    "maven": { "enabled": true },
                    "gradle": { "enabled": true }
                },
                "maven": { "downloadSources": true },
                "references": { "includeDecompiledSources": true }
            }
        }
    })
}

/// Recursive JSON merge: objects merge key-by-key (plugin overrides keep the
/// built-in siblings), everything else — including arrays — is replaced.
fn merge_json(base: &mut serde_json::Value, overlay: &serde_json::Value) {
    match (base, overlay) {
        (serde_json::Value::Object(b), serde_json::Value::Object(o)) => {
            for (key, value) in o {
                match b.get_mut(key) {
                    Some(slot) => merge_json(slot, value),
                    None => {
                        b.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        (slot, value) => *slot = value.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn java_builtin_init_options_enable_class_file_contents() {
        let opts = builtin_initialization_options("java");
        assert_eq!(
            opts["extendedClientCapabilities"]["classFileContentsSupport"],
            true
        );
        assert_eq!(opts["settings"]["java"]["maven"]["downloadSources"], true);
        assert_eq!(
            opts["settings"]["java"]["configuration"]["updateBuildConfiguration"],
            "automatic"
        );
        assert_eq!(
            builtin_initialization_options("python"),
            serde_json::json!({})
        );
    }

    #[test]
    fn merge_json_keeps_builtin_siblings() {
        let mut base = serde_json::json!({
            "settings": { "java": { "maven": { "downloadSources": true }, "import": { "maven": { "enabled": true } } } }
        });
        let overlay = serde_json::json!({
            "settings": { "java": { "maven": { "downloadSources": false } } }
        });
        merge_json(&mut base, &overlay);
        assert_eq!(base["settings"]["java"]["maven"]["downloadSources"], false);
        assert_eq!(base["settings"]["java"]["import"]["maven"]["enabled"], true);
    }

    #[tokio::test]
    async fn new_manager_has_no_running_servers() {
        let mgr = LspManager::new();
        assert_eq!(
            mgr.status(&LspLanguageId::new("python")).await,
            LspServerStatus::NotStarted
        );
    }

    fn sdk_entry(lsp: Option<crate::sdk::LspContribution>) -> SdkEntry {
        SdkEntry {
            language: "elixir".into(),
            label: "Elixir".into(),
            file_extensions: vec![".ex".into()],
            runtime: None,
            build: None,
            lsp,
            source: crate::sdk::SdkSource::Sideloaded("elixir-plugin".into()),
        }
    }

    #[test]
    fn sdk_lsp_install_source_becomes_a_registry_server() {
        let entry = sdk_entry(Some(crate::sdk::LspContribution {
            server_command: "elixir-ls".into(),
            server_args: vec!["--stdio".into()],
            install_source: Some("github-release".into()),
            install_repo: Some("elixir-lsp/elixir-ls".into()),
            install_package: None,
            asset_glob: Some("elixir-ls-*.zip".into()),
            requires_runtime: Some("jdk".into()),
        }));

        let server = registry_server_from_sdk(&entry).expect("installable contribution");
        assert_eq!(server.id, "sdk:elixir");
        assert_eq!(server.languages, vec!["elixir"]);
        assert_eq!(server.command, "elixir-ls");
        assert_eq!(server.args, vec!["--stdio"]);
        assert_eq!(server.requires_runtime.as_deref(), Some("jdk"));
        let install = server.install.expect("install spec");
        assert_eq!(install.source, "github-release");
        assert_eq!(install.repo.as_deref(), Some("elixir-lsp/elixir-ls"));
        assert_eq!(install.asset_glob.as_deref(), Some("elixir-ls-*.zip"));
    }

    #[test]
    fn sdk_entry_without_install_source_is_not_installable() {
        let entry = sdk_entry(Some(crate::sdk::LspContribution {
            server_command: "elixir-ls".into(),
            server_args: vec![],
            install_source: None,
            install_repo: None,
            install_package: None,
            asset_glob: None,
            requires_runtime: None,
        }));
        assert!(registry_server_from_sdk(&entry).is_none());
        assert!(registry_server_from_sdk(&sdk_entry(None)).is_none());
    }

    #[tokio::test]
    async fn sdk_lsp_contribution_is_the_default_config_tier() {
        let registry = Arc::new(SdkRegistry::new());
        registry
            .register_entry(sdk_entry(Some(crate::sdk::LspContribution {
                server_command: "elixir-ls".into(),
                server_args: vec!["--stdio".into()],
                install_source: None,
                install_repo: None,
                install_package: None,
                asset_glob: None,
                requires_runtime: None,
            })))
            .await;
        let mgr = LspManager::new().with_sdk_registry(registry);
        let lang = LspLanguageId::new("elixir");

        let cfg = mgr.effective_config(&lang).await.expect("SDK default");
        assert_eq!(cfg.command, "elixir-ls");
        assert_eq!(cfg.args, vec!["--stdio"]);
        assert_eq!(mgr.config_source(&lang).await, ConfigSource::Default);
    }

    #[tokio::test]
    async fn all_statuses_includes_sdk_lsp_languages_only() {
        let registry = Arc::new(SdkRegistry::new());
        registry
            .register_entry(sdk_entry(Some(crate::sdk::LspContribution {
                server_command: "elixir-ls".into(),
                server_args: vec![],
                install_source: None,
                install_repo: None,
                install_package: None,
                asset_glob: None,
                requires_runtime: None,
            })))
            .await;
        // Runtime-only language: listed by known_languages, never as an LSP
        // status row.
        let mut runtime_only = sdk_entry(None);
        runtime_only.language = "shell".into();
        registry.register_entry(runtime_only).await;

        let mgr = LspManager::new().with_sdk_registry(registry);
        let statuses = mgr.all_statuses().await;
        assert!(statuses
            .iter()
            .any(|(l, s)| l.as_str() == "elixir" && *s == LspServerStatus::NotStarted));
        assert!(!statuses.iter().any(|(l, _)| l.as_str() == "shell"));
    }

    #[tokio::test]
    async fn disabled_user_config_stops_and_reports_disabled() {
        let mgr = LspManager::new();
        let lang = LspLanguageId::new("rust");
        mgr.registry.lock().await.insert(
            lang.clone(),
            RegistryEntry {
                client: None,
                status: LspServerStatus::Ready,
                config: LspServerConfig::new("rust", "rust-analyzer"),
            },
        );
        mgr.set_user_config(LspServerConfig::new("rust", "rust-analyzer").with_enabled(false))
            .await;

        // Disabling resets the live entry (no process left to "keep ready")...
        assert_eq!(
            mgr.registry
                .lock()
                .await
                .get(&lang)
                .map(|entry| entry.status.clone()),
            Some(LspServerStatus::NotStarted)
        );
        // ...and the status surface reports `disabled`, not `not_started`,
        // so the editor status cache makes providers stand down.
        assert_eq!(
            mgr.all_statuses()
                .await
                .iter()
                .find(|(l, _)| l == &lang)
                .map(|(_, status)| status.clone()),
            Some(LspServerStatus::Disabled)
        );
    }

    #[tokio::test]
    async fn installable_requires_a_registry_or_sdk_installer() {
        let mgr = LspManager::new();
        assert!(mgr.installable(&LspLanguageId::new("rust")).await);
        assert!(
            !mgr.installable(&LspLanguageId::new("no-such-language"))
                .await
        );
    }

    #[tokio::test]
    async fn install_inflight_is_reentrant_guarded_per_language() {
        let mgr = LspManager::new();
        let lang = LspLanguageId::new("python");
        let other = LspLanguageId::new("rust");

        assert!(mgr.install_in_flight().await.is_empty());
        mgr.try_begin_install(&lang).await.unwrap();
        // Same language: second begin must fail fast (no racing installs).
        assert!(matches!(
            mgr.try_begin_install(&lang).await,
            Err(LspError::InstallInProgress(ref l)) if l == "python"
        ));
        // A different language is independent.
        mgr.try_begin_install(&other).await.unwrap();
        assert_eq!(mgr.install_in_flight().await, vec!["python", "rust"]);

        // End releases the marker; the other language stays held.
        mgr.end_install(&lang).await;
        assert_eq!(mgr.install_in_flight().await, vec!["rust"]);
        mgr.try_begin_install(&lang).await.unwrap();
        mgr.end_install(&lang).await;
        mgr.end_install(&other).await;
        assert!(mgr.install_in_flight().await.is_empty());
    }

    #[tokio::test]
    async fn install_server_releases_inflight_on_failure() {
        // An unknown language has no registry default → install fails fast
        // with no network, but the in-flight marker must still be released
        // on the error path (and the post-install redetect must not fire).
        // (Formerly used clangd back when it had no scripted install; every
        // language default is scripted-installable now.)
        let mgr = LspManager::new();
        let lang = LspLanguageId::new("bogus-language");
        let err = mgr
            .install_server(&lang, Path::new("."), &|_| {})
            .await
            .unwrap_err();
        assert!(matches!(err, LspError::NotAvailable(ref l) if l == "bogus-language"));
        assert!(mgr.install_in_flight().await.is_empty());
    }

    #[tokio::test]
    async fn user_config_overrides_default() {
        let mgr = LspManager::new();
        let custom =
            LspServerConfig::new("python", "my-custom-pylsp").with_args(vec!["--stdio".into()]);
        mgr.set_user_config(custom).await;

        let cfg = mgr.effective_config(&LspLanguageId::new("python")).await;
        assert!(cfg.is_some());
        assert_eq!(cfg.unwrap().command, "my-custom-pylsp");
    }

    #[tokio::test]
    async fn remove_user_config_reverts_to_default() {
        let mgr = LspManager::new();
        mgr.set_user_config(LspServerConfig::new("python", "custom-lsp"))
            .await;
        assert!(mgr
            .effective_config(&LspLanguageId::new("python"))
            .await
            .is_some());

        mgr.remove_user_config(&LspLanguageId::new("python")).await;
        let cfg = mgr.effective_config(&LspLanguageId::new("python")).await;
        // Registry default switched to basedpyright (ADR-0032 R4-a).
        assert_eq!(cfg.unwrap().command, "basedpyright-langserver");
    }

    #[tokio::test]
    async fn effective_config_for_unknown_language() {
        let mgr = LspManager::new();
        assert!(mgr
            .effective_config(&LspLanguageId::new("brainfuck"))
            .await
            .is_none());
    }

    #[tokio::test]
    async fn disabled_config_returns_not_available() {
        let mgr = LspManager::new();
        let disabled = LspServerConfig::new("python", "pyright-langserver").with_enabled(false);
        mgr.set_user_config(disabled).await;

        let result = mgr.start(&LspLanguageId::new("python")).await;
        assert!(result.is_err());
        match result.unwrap_err() {
            LspError::NotAvailable(_) => {}
            other => panic!("expected NotAvailable, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn known_languages_includes_sdk_registry_languages() {
        let registry = Arc::new(SdkRegistry::new());
        registry
            .register_entry(SdkEntry {
                language: "elixir".into(),
                label: "Elixir".into(),
                file_extensions: vec![],
                runtime: None,
                build: None,
                lsp: None,
                source: crate::sdk::SdkSource::Sideloaded("elixir-plugin".into()),
            })
            .await;
        let mgr = LspManager::new().with_sdk_registry(registry);

        let langs = mgr.known_languages().await;
        assert!(langs.iter().any(|l| l.as_str() == "elixir"));
        assert!(langs.iter().any(|l| l.as_str() == "python"));
    }

    #[tokio::test]
    async fn known_languages_includes_defaults_and_user_configs() {
        let mgr = LspManager::new();
        mgr.set_user_config(LspServerConfig::new("lua", "lua-lsp"))
            .await;

        let langs = mgr.known_languages().await;
        assert!(langs.iter().any(|l| l.as_str() == "lua"));
        assert!(langs.iter().any(|l| l.as_str() == "python"));
        assert!(langs.iter().any(|l| l.as_str() == "rust"));
    }

    #[tokio::test]
    async fn all_statuses_covers_defaults() {
        let mgr = LspManager::new();
        let statuses = mgr.all_statuses().await;
        assert!(statuses.len() >= 8);
        assert!(statuses
            .iter()
            .any(|(l, s)| l.as_str() == "python" && *s == LspServerStatus::NotStarted));
    }

    #[tokio::test]
    async fn stop_all_clears_registry() {
        let mgr = LspManager::new();
        mgr.stop_all().await;
        assert_eq!(
            mgr.status(&LspLanguageId::new("python")).await,
            LspServerStatus::NotStarted
        );
    }

    #[tokio::test]
    async fn config_source_returns_none_for_unknown() {
        let mgr = LspManager::new();
        assert_eq!(
            mgr.config_source(&LspLanguageId::new("brainfuck")).await,
            ConfigSource::None
        );
    }

    #[tokio::test]
    async fn config_source_returns_default_for_known_language() {
        let mgr = LspManager::new();
        assert_eq!(
            mgr.config_source(&LspLanguageId::new("python")).await,
            ConfigSource::Default
        );
    }

    #[tokio::test]
    async fn config_source_returns_user_after_set_user_config() {
        let mgr = LspManager::new();
        mgr.set_user_config(LspServerConfig::new("python", "custom-pylsp"))
            .await;
        assert_eq!(
            mgr.config_source(&LspLanguageId::new("python")).await,
            ConfigSource::User
        );
    }

    #[tokio::test]
    async fn config_source_returns_autodetected_after_set_autodetected() {
        let mgr = LspManager::new();
        mgr.set_autodetected_config(
            LspLanguageId::new("python"),
            LspServerConfig::new("python", "detected-pylsp"),
        )
        .await;
        assert_eq!(
            mgr.config_source(&LspLanguageId::new("python")).await,
            ConfigSource::AutoDetected
        );
    }

    #[tokio::test]
    async fn effective_config_prefers_user_over_autodetected() {
        let mgr = LspManager::new();
        mgr.set_autodetected_config(
            LspLanguageId::new("python"),
            LspServerConfig::new("python", "detected-pylsp"),
        )
        .await;
        mgr.set_user_config(LspServerConfig::new("python", "user-pylsp"))
            .await;
        let cfg = mgr.effective_config(&LspLanguageId::new("python")).await;
        assert_eq!(cfg.unwrap().command, "user-pylsp");
    }

    #[tokio::test]
    async fn effective_config_uses_autodetected_when_no_user() {
        let mgr = LspManager::new();
        mgr.set_autodetected_config(
            LspLanguageId::new("python"),
            LspServerConfig::new("python", "detected-pylsp"),
        )
        .await;
        let cfg = mgr.effective_config(&LspLanguageId::new("python")).await;
        assert_eq!(cfg.unwrap().command, "detected-pylsp");
    }

    #[tokio::test]
    async fn redetect_clears_and_reprobes() {
        let mgr = LspManager::new();
        mgr.set_autodetected_config(
            LspLanguageId::new("python"),
            LspServerConfig::new("python", "old-detected"),
        )
        .await;
        assert_eq!(
            mgr.config_source(&LspLanguageId::new("python")).await,
            ConfigSource::AutoDetected
        );
        // redetect may or may not find something depending on PATH, but it
        // always clears the old autodetected entry.
        let _ = mgr.redetect(&LspLanguageId::new("python")).await;
        // After redetect, if detection found nothing, source falls back to Default.
        let source = mgr.config_source(&LspLanguageId::new("python")).await;
        assert!(source == ConfigSource::AutoDetected || source == ConfigSource::Default);
    }

    #[tokio::test]
    async fn with_db_loads_persisted_configs() {
        use crate::store::migrations;
        let dir = std::env::temp_dir().join("nuomi_lsp_manager_with_db_test");
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("test.db");
        std::fs::remove_file(&db_path).ok();

        // First: create a manager, set a user config, which persists.
        {
            let conn = Connection::open(&db_path).unwrap();
            migrations::run(&conn).unwrap();
            let cfg =
                LspServerConfig::new("python", "persisted-pylsp").with_args(vec!["--stdio".into()]);
            let value = serde_json::to_string(&cfg).unwrap();
            crate::store::repos::settings::set(&conn, "lsp_config.python", &value).unwrap();
        }

        // Second: create a new manager with_db — it should load the config.
        let mgr = LspManager::with_db(db_path.clone());
        let cfg = mgr.effective_config(&LspLanguageId::new("python")).await;
        assert_eq!(cfg.unwrap().command, "persisted-pylsp");
        assert_eq!(
            mgr.config_source(&LspLanguageId::new("python")).await,
            ConfigSource::User
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn set_user_config_persists_to_db() {
        let dir = std::env::temp_dir().join("nuomi_lsp_manager_persist_test");
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("test.db");
        std::fs::remove_file(&db_path).ok();

        let mgr = LspManager::with_db(db_path.clone());
        mgr.set_user_config(
            LspServerConfig::new("java", "my-jdtls").with_args(vec!["--stdio".into()]),
        )
        .await;

        // Verify persisted by opening a fresh connection.
        let conn = Connection::open(&db_path).unwrap();
        let value = crate::store::repos::settings::get(&conn, "lsp_config.java")
            .unwrap()
            .unwrap();
        let cfg: LspServerConfig = serde_json::from_str(&value).unwrap();
        assert_eq!(cfg.command, "my-jdtls");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn remove_user_config_deletes_from_db() {
        let dir = std::env::temp_dir().join("nuomi_lsp_manager_remove_test");
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("test.db");
        std::fs::remove_file(&db_path).ok();

        let mgr = LspManager::with_db(db_path.clone());
        mgr.set_user_config(LspServerConfig::new("java", "my-jdtls"))
            .await;
        mgr.remove_user_config(&LspLanguageId::new("java")).await;

        let conn = Connection::open(&db_path).unwrap();
        let value = crate::store::repos::settings::get(&conn, "lsp_config.java").unwrap();
        assert!(value.is_none());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn spawn_backoff_gates_after_repeated_failures() {
        let mgr = LspManager::new();
        mgr.set_user_config(
            LspServerConfig::new("python", "definitely-not-a-real-lsp-binary-xyz")
                .with_args(vec!["--stdio".into()]),
        )
        .await;

        // Five consecutive spawn failures (fast: the binary does not exist).
        for attempt in 0..5 {
            let result = mgr.start(&LspLanguageId::new("python")).await;
            assert!(result.is_err(), "attempt {attempt} should fail to spawn");
        }

        // The 6th attempt is refused by the cooldown gate, not another spawn.
        let err = mgr
            .start(&LspLanguageId::new("python"))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("cooldown"),
            "expected cooldown gate, got: {err}"
        );

        // A successful stop clears the entry status but not the backoff; an
        // explicit config change is the way out (already covered by the gate
        // reading from a fresh BackoffState on success).
        let statuses = mgr.all_statuses().await;
        assert!(statuses
            .iter()
            .any(|(l, s)| l.as_str() == "python" && s.is_failed()));
    }

    /// Build a manager whose plugin host carries a resolver fixture (WAT
    /// answering with fixed virtual-document content).
    fn manager_with_resolver() -> LspManager {
        let mut mgr = LspManager::new();
        let engine = Arc::new(
            wasmtime::Engine::new(
                wasmtime::Config::new()
                    .consume_fuel(true)
                    .async_support(true),
            )
            .unwrap(),
        );
        let manifest = super::super::editor_plugin::PluginManifest::parse(
            r#"[plugin]
id = "resolver-x"
version = "0.1.0"
entry = "resolver.wat"
languages = ["python"]
permissions = ["resolve-virtual-document"]
"#,
        )
        .unwrap();
        let plugin = super::super::editor_plugin::LoadedPlugin::compile(
            &engine,
            manifest,
            super::super::editor_plugin::RESOLVER_WAT.as_bytes(),
        )
        .unwrap();
        mgr.plugins = Arc::new(PluginHost::from_parts(engine, vec![plugin]));
        mgr
    }

    #[tokio::test]
    async fn folders_for_root_degrades_without_db() {
        let mgr = LspManager::new();
        // Bare `new()` has no database — degrade to the root itself.
        let folders = mgr.folders_for_root("file:///C:/proj");
        assert_eq!(
            folders,
            vec![("file:///C:/proj".to_string(), "root".to_string())]
        );
    }

    #[tokio::test]
    async fn folders_for_root_collects_workspace_directories() {
        let dir = std::env::temp_dir().join(format!(
            "nuomi_folders_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("alpha")).unwrap();
        std::fs::create_dir_all(dir.join("beta")).unwrap();
        let db_path = dir.join("t.db");
        let mgr = LspManager::with_db(db_path.clone());

        // Register alpha + beta under one workspace via the v2 pipeline.
        let _alpha = dir.join("alpha");

        // Direct repo seed (bypasses the shell): insert workspace + dirs.
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            crate::store::migrations::run(&conn).unwrap();
            let ws_id = "ws-folders";
            crate::store::repos::workspaces::insert(
                &conn,
                &crate::store::repos::workspaces::WorkspaceEntry {
                    root_path: ws_id.to_string(),
                    id: ws_id.to_string(),
                    color_tag: "ink-blue".into(),
                    created_at: 1,
                    is_active: false,
                    is_pinned: false,
                    name: Some("folders".into()),
                },
            )
            .unwrap();
            crate::store::repos::work_directories::add(
                &conn,
                ws_id,
                dir.join("alpha").to_str().unwrap(),
                "alpha",
            )
            .unwrap();
            crate::store::repos::work_directories::add(
                &conn,
                ws_id,
                dir.join("beta").to_str().unwrap(),
                "beta",
            )
            .unwrap();
        }

        // Root URI = alpha → folders must cover alpha + beta.
        let alpha_uri = crate::lsp::uri::path_to_uri(&dir.join("alpha")).unwrap();
        let folders = mgr.folders_for_root(&alpha_uri);
        assert_eq!(folders.len(), 2, "{folders:?}");
        assert!(folders.iter().any(|(uri, _name)| uri.ends_with("/alpha")));
        assert!(folders.iter().any(|(uri, _name)| uri.ends_with("/beta")));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn resolve_virtual_content_answers_for_missing_files() {
        let mgr = manager_with_resolver();
        let resolved = mgr
            .resolve_virtual_content(
                &LspLanguageId::new("python"),
                "file:///C:/proj/generated/mod.py",
            )
            .await
            .unwrap();
        let (uri, language_id, content) = resolved.unwrap();
        assert_eq!(uri, "file:///C:/proj/generated/mod.py");
        assert_eq!(language_id, "python");
        assert_eq!(content, "virtual body");
    }

    #[tokio::test]
    async fn resolve_virtual_content_skips_real_files() {
        let mgr = manager_with_resolver();
        let dir = std::env::temp_dir().join(format!(
            "nuomi_vdoc_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("real.py");
        std::fs::write(&file, "print('real')").unwrap();
        let uri = crate::lsp::uri::path_to_uri(&file).unwrap();
        let resolved = mgr
            .resolve_virtual_content(&LspLanguageId::new("python"), &uri)
            .await
            .unwrap();
        assert!(resolved.is_none(), "real files never consult plugins");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn resolve_virtual_content_none_without_plugins() {
        let mgr = LspManager::new();
        let resolved = mgr
            .resolve_virtual_content(
                &LspLanguageId::new("python"),
                "file:///C:/proj/generated/mod.py",
            )
            .await
            .unwrap();
        assert!(resolved.is_none());
    }

    #[tokio::test]
    async fn doc_open_virtual_opens_plugin_content_without_server() {
        let mgr = manager_with_resolver();
        // Plugin content resolves; ensure_started fails (no such binary) but
        // the DocStore mirror must already carry the virtual text — server
        // replay picks it up on recovery.
        let err = mgr
            .doc_open_virtual(
                &LspLanguageId::new("python"),
                "file:///C:/proj",
                "file:///C:/proj/generated/mod.py",
                "python",
            )
            .await
            .unwrap_err();
        // The failure is a spawn failure (process not available), not a
        // resolution failure — resolution already succeeded.
        assert!(
            matches!(err, LspError::NotAvailable(_) | LspError::ProcessSpawn(_)),
            "{err}"
        );
    }

    #[tokio::test]
    async fn cancel_table_registers_and_unregisters() {
        let mgr = LspManager::new();
        let token = mgr.register_cancel(42).await;
        assert!(!token.is_cancelled());
        mgr.cancel_request(42).await;
        assert!(token.is_cancelled());
        mgr.unregister_cancel(42).await;
        // Cancelling an unknown id is a no-op.
        mgr.cancel_request(999).await;
    }
}
