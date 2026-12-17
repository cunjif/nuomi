//! Shared application state for command handlers.
//!
//! Commands stay thin: they validate arguments and call into nuomi-core
//! services/facade. This struct bundles what they need.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use nuomi_core::facade::{NuomiConfig, NuomiKernel, ProviderSource};
use nuomi_core::lsp::LspManager;
use nuomi_core::providers::{OsKeyring, SecretStore};
use nuomi_core::services::{
    workspace_layout::WorkspaceLayoutService, workspace_migration,
    workspace_registry::WorkspaceRegistry, GitService, WorkspaceService,
};
use nuomi_core::{CoreError, CoreResult};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

/// Tracks in-flight background team runs so a board transition to
/// `cancelled` can stop their executors. `run_id → (task_id, token)`.
#[derive(Clone, Default)]
pub struct RunCancelRegistry {
    entries: Arc<Mutex<HashMap<String, CancelEntry>>>,
}

type CancelEntry = (String, Arc<CancellationToken>);

impl RunCancelRegistry {
    pub(crate) fn register(&self, run_id: &str, task_id: &str, token: CancellationToken) {
        self.entries
            .lock()
            .expect("cancel registry poisoned")
            .insert(run_id.to_string(), (task_id.to_string(), Arc::new(token)));
    }

    pub(crate) fn remove(&self, run_id: &str) {
        self.entries
            .lock()
            .expect("cancel registry poisoned")
            .remove(run_id);
    }

    /// Cancels every active run of `task_id`; returns the affected run ids.
    pub(crate) fn cancel_by_task(&self, task_id: &str) -> Vec<String> {
        let mut map = self.entries.lock().expect("cancel registry poisoned");
        let hits: Vec<String> = map
            .iter()
            .filter(|(_, (tid, _))| tid == task_id)
            .map(|(rid, _)| rid.clone())
            .collect();
        for rid in &hits {
            if let Some((_, token)) = map.get(rid) {
                token.cancel();
            }
            map.remove(rid);
        }
        hits
    }

    /// Cancels the executor of a single run; returns whether a live token
    /// was found (false = the run was already settled or never supervised).
    pub(crate) fn cancel_by_run(&self, run_id: &str) -> bool {
        let mut map = self.entries.lock().expect("cancel registry poisoned");
        match map.remove(run_id) {
            Some((_, token)) => {
                token.cancel();
                true
            }
            None => false,
        }
    }
}

/// Tracks in-flight conversation runs (`session_id → token`) so `/stop`
/// and the tray can abort a chat run that has no `runs` row of its own.
#[derive(Clone, Default)]
pub struct SessionCancelRegistry {
    tokens: Arc<Mutex<HashMap<String, CancellationToken>>>,
}

impl SessionCancelRegistry {
    /// Starts a new supervised run for `session_id`, cancelling a previous
    /// one (only one live run per conversation is meaningful).
    pub(crate) fn begin(&self, session_id: &str) -> CancellationToken {
        let token = CancellationToken::new();
        let previous = self
            .tokens
            .lock()
            .expect("session cancel registry poisoned")
            .insert(session_id.to_string(), token.clone());
        if let Some(prev) = previous {
            prev.cancel();
        }
        token
    }

    /// Signals the running conversation loop to stop at its next step
    /// boundary; returns whether one was in flight.
    pub(crate) fn cancel(&self, session_id: &str) -> bool {
        match self
            .tokens
            .lock()
            .expect("session cancel registry poisoned")
            .remove(session_id)
        {
            Some(token) => {
                token.cancel();
                true
            }
            None => false,
        }
    }

    /// Deregisters a finished run. A no-op when the run was cancelled
    /// (the canceller already removed it).
    pub(crate) fn finish(&self, session_id: &str) {
        self.tokens
            .lock()
            .expect("session cancel registry poisoned")
            .remove(session_id);
    }
}

/// Tracks in-flight AI commit generations (`request_id → token`) so the
/// Git page can cancel a long CLI turn without waiting for the overall
/// timeout. The token is deregistered when the command settles.
#[derive(Clone, Default)]
pub struct AiCommitCancelRegistry {
    tokens: Arc<Mutex<HashMap<String, CancellationToken>>>,
}

impl AiCommitCancelRegistry {
    /// Starts a generation for `request_id`, replacing (and cancelling) a
    /// previous request with the same id.
    pub(crate) fn begin(&self, request_id: &str) -> CancellationToken {
        let token = CancellationToken::new();
        let previous = self
            .tokens
            .lock()
            .expect("ai commit cancel registry poisoned")
            .insert(request_id.to_string(), token.clone());
        if let Some(prev) = previous {
            prev.cancel();
        }
        token
    }

    /// Signals the generation to stop at its next stream boundary; returns
    /// whether a live token was found.
    pub(crate) fn cancel(&self, request_id: &str) -> bool {
        match self
            .tokens
            .lock()
            .expect("ai commit cancel registry poisoned")
            .remove(request_id)
        {
            Some(token) => {
                token.cancel();
                true
            }
            None => false,
        }
    }

    /// Deregisters a finished generation. A no-op when it was cancelled
    /// (the canceller already removed it).
    pub(crate) fn finish(&self, request_id: &str) {
        self.tokens
            .lock()
            .expect("ai commit cancel registry poisoned")
            .remove(request_id);
    }
}

/// Everything a command handler needs, testable without a Tauri runtime.
#[derive(Clone)]
pub struct AppState {
    /// Shared so background run dispatchers can outlive a command call.
    pub kernel: std::sync::Arc<NuomiKernel>,
    /// Database path (approval gate / task/run repos open short-lived
    /// connections via spawn_blocking).
    pub db_path: Arc<str>,
    /// Sandboxed filesystem root exposed to the UI. Swappable at runtime
    /// (worktree switch): services re-point without a kernel restart.
    pub workspace_root: std::sync::Arc<std::sync::RwLock<PathBuf>>,
    /// Whether the workspace root was pinned via `NUOMI_WORKSPACE_ROOT` at
    /// boot. When set, the UI treats the workspace as configured even if the
    /// persisted settings row is absent (the env always wins).
    pub workspace_env_configured: bool,
    /// Workspace registry service handle. Constructed from `db_path` at boot;
    /// each call opens a fresh connection (cheap to clone — just a PathBuf).
    pub workspace_registry: WorkspaceRegistry,
    /// In-memory active (focused) work directory of the open workspace:
    /// `(workspace_id, directory_id)`. Session state only — restart falls
    /// back to the first available directory (ADR-0021 interim single-root
    /// semantics). The id-mismatch guard gives free per-workspace memory:
    /// switching away and back keeps the slot intact until another workspace
    /// takes it.
    pub active_directory: Arc<std::sync::RwLock<Option<(String, String)>>>,
    /// Secret store backing provider keyring references. OS keyring in prod;
    /// tests/demo inject an in-memory store.
    pub secrets: Arc<dyn SecretStore>,
    /// Cancellation tokens for supervised background team runs.
    pub run_cancels: RunCancelRegistry,
    /// Cancellation tokens for conversation runs (chat has no `runs` row).
    pub session_cancels: SessionCancelRegistry,
    /// Generation counter bumped by every integration upsert/delete; the
    /// notifier dispatcher watches this to hot-reload its sinks without an
    /// app restart.
    pub integrations_reload_tx: watch::Sender<u64>,
    /// Receiver half of [`AppState::integrations_reload_tx`], cloned into
    /// the notifier loop at spawn time.
    pub integrations_reload: watch::Receiver<u64>,
    /// Terminal manager (ADR-0024 Part B). Constructed in `boot_and_wire`
    /// after the AppHandle is available (the emitter needs it to emit Tauri
    /// events). `None` until then; commands return `NotFound` if called early.
    pub terminal_manager:
        Arc<std::sync::RwLock<Option<nuomi_core::services::terminal_manager::TerminalManager>>>,
    /// LSP manager (ADR-0027). Manages Language Server processes per language.
    pub lsp_manager: Arc<LspManager>,
    /// In-flight AI commit generations, cancelable from the Git page.
    pub ai_commit_cancels: AiCommitCancelRegistry,
    /// In-flight editor Q&A requests (`request_id → token`), cancelable from
    /// the floating Q&A panel.
    pub editor_qa_cancels: AiCommitCancelRegistry,
}

impl AppState {
    /// Boots with the OS keyring as secret store (production default).
    pub async fn boot(
        db_path: PathBuf,
        provider: ProviderSource,
        default_workspace: PathBuf,
    ) -> CoreResult<Self> {
        Self::boot_with_secrets(db_path, provider, Arc::new(OsKeyring), default_workspace).await
    }

    /// Boots the kernel with an explicit provider source and secret store
    /// (tests/demo pass a [`nuomi_core::providers::MemorySecretStore`]) and
    /// resolves the workspace root from `NUOMI_WORKSPACE_ROOT` or falls back
    /// to `<default_workspace>`.
    ///
    /// The default workspace root MUST NOT be the process cwd: under
    /// `tauri dev` that is `src-tauri/`, so saving a watched source file from
    /// the built-in editor would make the dev watcher rebuild and kill the
    /// app ("flash quit"); in a packaged build the cwd is an arbitrary system
    /// directory. Callers pass the app's sandbox dir instead.
    pub async fn boot_with_secrets(
        db_path: PathBuf,
        provider: ProviderSource,
        secrets: Arc<dyn SecretStore>,
        default_workspace: PathBuf,
    ) -> CoreResult<Self> {
        let boot_started = std::time::Instant::now();
        // Phase 1: kernel boot (SQLite open + migrations + first session +
        // plugin registration). The only real IO on this path.
        let kernel = NuomiKernel::boot(NuomiConfig {
            db_path: db_path.clone(),
            provider,
            // Plugin side-load dirs default to env + user config (ADR 0009);
            // the desktop shell adds no extra paths of its own.
            plugin_paths: Vec::new(),
            // Safe Mode defaults to false in the desktop shell; the crash
            // watchdog (ADR-0025 §6.2) will force it via CLI flag when the
            // trampoline re-launches after detecting a crash loop.
            safe_mode: false,
        })
        .await?;
        // ADR-0030: inject the secret store so agent task dispatch tools
        // can materialize providers for team planning / shadow team runs.
        kernel.set_secrets(Arc::clone(&secrets)).await;
        let kernel_boot_ms = boot_started.elapsed().as_millis() as u64;
        let db_path: Arc<str> = Arc::from(db_path.to_string_lossy().to_string());
        // Phase 2: legacy single-workspace migration. Runs after kernel boot
        // (which applied migrations 0016/0017) and before workspace resolution.
        // Corrects the placeholder row from 0016 with a real uuid-v7 id,
        // reparents `__migrated__` sessions and migrates codebase-memory.
        let migration_started = std::time::Instant::now();
        {
            let path = db_path.clone();
            tokio::task::spawn_blocking(move || -> Result<(), CoreError> {
                let db = nuomi_core::store::Db::open(&path)?;
                nuomi_core::store::migrations::run(&db.0)?;
                let _ = workspace_migration::run_if_needed(&db.0)?;
                Ok(())
            })
            .await
            .map_err(join_err)??;
        }
        let migration_ms = migration_started.elapsed().as_millis() as u64;
        // Workspace priority: `NUOMI_WORKSPACE_ROOT` env > active registry row
        // > persisted setting (migration 0008 `app_settings`) > caller default.
        // The env flag marks the workspace as configured regardless of persistence.
        let env_root = std::env::var_os("NUOMI_WORKSPACE_ROOT").map(PathBuf::from);
        let workspace_env_configured = env_root.is_some();
        // Phase 3: resolve workspace root. Read the active registry row first;
        // fall back to env > persisted setting > caller default. Deliberately
        // after kernel boot + migration: the `workspaces` table only exists
        // once migrations 0016/0017 ran.
        let settings_started = std::time::Instant::now();
        let registry = WorkspaceRegistry::new(PathBuf::from(db_path.to_string()));
        let active_from_registry = {
            let reg = registry.clone();
            tokio::task::spawn_blocking(move || reg.current_active())
                .await
                .map_err(join_err)??
        };
        let persisted = {
            let path = db_path.clone();
            tokio::task::spawn_blocking(move || -> Result<Option<String>, CoreError> {
                let db = nuomi_core::store::Db::open(&path)?;
                Ok(nuomi_core::store::repos::settings::get(
                    &db.0,
                    nuomi_core::store::repos::settings::WORKSPACE_ROOT,
                )?)
            })
            .await
            .map_err(join_err)??
        };
        let workspace_resolve_ms = settings_started.elapsed().as_millis() as u64;
        // ADR-0021: the active registry row may be a v2 workspace whose
        // root_path column is a placeholder uuid — prefer the workspace's
        // first available work directory (added_at order); it matches what
        // `workspace_for` resolves at runtime.
        let active_directory_root = {
            let path = db_path.clone();
            let ws_id = active_from_registry.as_ref().map(|e| e.id.clone());
            tokio::task::spawn_blocking(move || -> Option<PathBuf> {
                let ws_id = ws_id?;
                let db = nuomi_core::store::Db::open(&path).ok()?;
                let dirs =
                    nuomi_core::store::repos::work_directories::list_by_workspace_with_availability(
                        &db.0,
                        &ws_id,
                    )
                    .ok()?;
                dirs.iter()
                    .find(|d| d.available)
                    .map(|d| PathBuf::from(&d.directory.abs_path))
            })
            .await
            .ok()
            .flatten()
        };
        let workspace_root = env_root
            .or(active_directory_root)
            .or_else(|| active_from_registry.map(|e| PathBuf::from(e.root_path)))
            .or_else(|| persisted.map(PathBuf::from))
            .unwrap_or(default_workspace);
        // The resolved root must exist: team-run CLI members spawn with it as
        // their cwd, and a missing dir fails the spawn (os error 267).
        std::fs::create_dir_all(&workspace_root)
            .map_err(|e| CoreError::Store(nuomi_core::store::StoreError::Io(e)))?;
        // Phase 4: restore multi-workspace layout snapshot (open set + focus +
        // split). Pinned workspaces are always restored; non-pinned are restored
        // per app_settings (default true). Directory-missing workspaces are
        // silently skipped — restore never blocks startup.
        {
            let path = db_path.clone();
            let _ = tokio::task::spawn_blocking(move || -> Result<(), CoreError> {
                let db = nuomi_core::store::Db::open(&path)?;
                nuomi_core::store::migrations::run(&db.0)?;
                let restore_non_pinned = nuomi_core::store::repos::settings::get(
                    &db.0,
                    nuomi_core::store::repos::settings::RESTORE_NON_PINNED_ON_STARTUP,
                )?
                .map(|v| v != "false")
                .unwrap_or(true);
                let svc = WorkspaceLayoutService::new(PathBuf::from(path.to_string()));
                let _ = svc.restore_snapshot(restore_non_pinned);
                Ok(())
            })
            .await;
        }
        let (integrations_reload_tx, integrations_reload) = watch::channel(0u64);
        tracing::info!(
            kernel_boot_ms,
            migration_ms,
            workspace_resolve_ms,
            total_ms = boot_started.elapsed().as_millis() as u64,
            "AppState boot complete"
        );
        // ADR-0035: hand the SDK registry to the LSP manager so detection
        // delegates to registered LanguageDetector strategies instead of the
        // legacy hardcoded match dispatch.
        let sdk_registry = kernel.sdk_registry();
        Ok(Self {
            kernel: Arc::new(kernel),
            lsp_manager: Arc::new(
                LspManager::with_db(PathBuf::from(db_path.to_string()))
                    .with_sdk_registry(sdk_registry),
            ),
            db_path,
            workspace_root: std::sync::Arc::new(std::sync::RwLock::new(workspace_root)),
            workspace_env_configured,
            workspace_registry: registry,
            active_directory: Arc::new(std::sync::RwLock::new(None)),
            secrets,
            run_cancels: RunCancelRegistry::default(),
            session_cancels: SessionCancelRegistry::default(),
            ai_commit_cancels: AiCommitCancelRegistry::default(),
            editor_qa_cancels: AiCommitCancelRegistry::default(),
            integrations_reload_tx,
            integrations_reload,
            terminal_manager: Arc::new(std::sync::RwLock::new(None)),
        })
    }

    /// Current sandbox root (cloned to avoid holding the lock).
    pub fn current_workspace(&self) -> PathBuf {
        self.workspace_root
            .read()
            .expect("workspace lock poisoned")
            .clone()
    }

    /// Validates and switches the sandbox root (must be an existing dir).
    /// Best-effort syncs the registry active state: if the path matches a
    /// registered workspace, its `is_active` flag is transferred. Unregistered
    /// paths (legacy / env override) skip the registry update.
    pub fn switch_workspace(&self, path: PathBuf) -> CoreResult<PathBuf> {
        if !path.is_dir() {
            return Err(CoreError::Workspace(
                nuomi_core::services::WorkspaceError::InvalidPath(
                    path.to_string_lossy().to_string(),
                ),
            ));
        }
        // Best-effort: activate the matching registry row. Failures (path not
        // registered, db locked) are logged but do not block the switch — the
        // in-memory root is the source of truth for the running process.
        if let Ok(Some(entry)) = self.workspace_registry.find_by_path(&path) {
            if let Err(e) = self.workspace_registry.activate(&entry.id) {
                tracing::warn!(error = %e, "registry activate on switch failed");
            }
        }
        let mut root = self
            .workspace_root
            .write()
            .expect("workspace lock poisoned");
        let previous = std::mem::replace(&mut *root, path);
        Ok(previous)
    }

    pub fn workspace(&self) -> CoreResult<WorkspaceService> {
        Ok(WorkspaceService::new(self.current_workspace())?)
    }

    pub fn git(&self) -> GitService {
        GitService::new(self.current_workspace())
    }

    /// The in-memory active (focused) work directory of the open workspace.
    pub fn active_directory(&self) -> Option<(String, String)> {
        self.active_directory
            .read()
            .expect("active directory lock poisoned")
            .clone()
    }

    /// Sets the active (focused) work directory of the open workspace and
    /// swaps the in-memory sandbox root to it. Availability was validated by
    /// the caller; the registry `is_active` flag is owned by the v2 service
    /// (`focus_and_sync`), so this deliberately skips the legacy best-effort
    /// activate in [`AppState::switch_workspace`].
    pub fn set_active_directory(&self, workspace_id: &str, directory_id: &str, abs_path: &str) {
        *self
            .active_directory
            .write()
            .expect("active directory lock poisoned") =
            Some((workspace_id.to_string(), directory_id.to_string()));
        self.set_workspace_root(PathBuf::from(abs_path));
    }

    /// Clears the active-directory slot when it references `workspace_id`
    /// (optionally only when it is exactly `directory_id`); silent no-op
    /// otherwise. The resolver's fallback chain picks the first available
    /// directory on the next access.
    pub fn clear_active_directory(&self, workspace_id: &str, directory_id: Option<&str>) {
        let mut slot = self
            .active_directory
            .write()
            .expect("active directory lock poisoned");
        if let Some((ws, dir)) = slot.as_ref() {
            let dir_matches = match directory_id {
                Some(d) => d == dir.as_str(),
                None => true,
            };
            if ws == workspace_id && dir_matches {
                *slot = None;
            }
        }
    }

    /// Swaps the in-memory sandbox root without registry side effects.
    pub fn set_workspace_root(&self, path: PathBuf) {
        let mut root = self
            .workspace_root
            .write()
            .expect("workspace lock poisoned");
        *root = path;
    }

    /// Resolves the effective sandbox root for `workspace_id` (ADR-0021):
    /// the active work directory first, then the first mounted+available
    /// directory (added_at order), then the legacy `root_path` column (v1
    /// rows). Active directories must be mounted — unmounted ones are not
    /// part of the visible set.
    fn resolve_workspace_root(&self, workspace_id: &str, legacy_root: &str) -> CoreResult<PathBuf> {
        let active = self.active_directory();
        let db = nuomi_core::store::Db::open(self.db_path.as_ref())?;
        let dirs = nuomi_core::store::repos::work_directories::list_by_workspace_with_availability(
            &db.0,
            workspace_id,
        )?;
        if let Some((ws, dir_id)) = active {
            if ws == workspace_id {
                if let Some(d) = dirs
                    .iter()
                    .find(|d| d.directory.id == dir_id && d.available && d.directory.mounted)
                {
                    return Ok(PathBuf::from(&d.directory.abs_path));
                }
            }
        }
        if let Some(d) = dirs.iter().find(|d| d.available && d.directory.mounted) {
            return Ok(PathBuf::from(&d.directory.abs_path));
        }
        Ok(PathBuf::from(legacy_root))
    }

    /// Resolves a `WorkspaceService` for an explicit workspace id (ADR 0017).
    /// Returns the active workspace service when `workspace_id` is `None`
    /// (backward-compatible with pre-ADR-0017 callers). Returns
    /// `WorkspaceError::InvalidPath` when the id is unknown or its root
    /// directory is missing.
    pub fn workspace_for(&self, workspace_id: Option<&str>) -> CoreResult<WorkspaceService> {
        match workspace_id {
            Some(id) => {
                let entry = self
                    .workspace_registry
                    .find_by_id(id)
                    .map_err(|e| {
                        CoreError::Workspace(nuomi_core::services::WorkspaceError::InvalidPath(
                            e.to_string(),
                        ))
                    })?
                    .ok_or_else(|| {
                        CoreError::Workspace(nuomi_core::services::WorkspaceError::InvalidPath(
                            id.to_string(),
                        ))
                    })?;
                let root = self.resolve_workspace_root(id, &entry.root_path)?;
                Ok(WorkspaceService::new(root)?)
            }
            None => self.workspace(),
        }
    }

    /// Returns all candidate sandbox roots for `workspace_id` (ADR-0021):
    /// the active work directory first, then every other mounted+available
    /// work directory, then the legacy `root_path` column as a fallback.
    /// File read/write operations iterate these roots so that an already-open
    /// tab stays accessible after the active directory changes (e.g. when a
    /// new work directory is added and auto-focused).
    pub fn workspace_all_roots(&self, workspace_id: Option<&str>) -> CoreResult<Vec<PathBuf>> {
        match workspace_id {
            Some(id) => {
                let entry = self
                    .workspace_registry
                    .find_by_id(id)
                    .map_err(|e| {
                        CoreError::Workspace(nuomi_core::services::WorkspaceError::InvalidPath(
                            e.to_string(),
                        ))
                    })?
                    .ok_or_else(|| {
                        CoreError::Workspace(nuomi_core::services::WorkspaceError::InvalidPath(
                            id.to_string(),
                        ))
                    })?;
                let active = self.active_directory();
                let db = nuomi_core::store::Db::open(self.db_path.as_ref())?;
                let dirs = nuomi_core::store::repos::work_directories::list_by_workspace_with_availability(
                    &db.0,
                    id,
                )?;
                let mut roots: Vec<PathBuf> = Vec::new();
                if let Some((ws, dir_id)) = active {
                    if ws == id {
                        if let Some(d) = dirs.iter().find(|d| {
                            d.directory.id == dir_id && d.available && d.directory.mounted
                        }) {
                            roots.push(PathBuf::from(&d.directory.abs_path));
                        }
                    }
                }
                for d in dirs.iter().filter(|d| d.available && d.directory.mounted) {
                    let p = PathBuf::from(&d.directory.abs_path);
                    if !roots.iter().any(|r| r == &p) {
                        roots.push(p);
                    }
                }
                if roots.is_empty() {
                    roots.push(PathBuf::from(&entry.root_path));
                }
                Ok(roots)
            }
            None => Ok(vec![self.current_workspace()]),
        }
    }

    /// Resolves a `GitService` for an explicit workspace id (ADR 0017).
    pub fn git_for(&self, workspace_id: Option<&str>) -> CoreResult<GitService> {
        match workspace_id {
            Some(id) => {
                let entry = self
                    .workspace_registry
                    .find_by_id(id)
                    .map_err(|e| {
                        CoreError::Workspace(nuomi_core::services::WorkspaceError::InvalidPath(
                            e.to_string(),
                        ))
                    })?
                    .ok_or_else(|| {
                        CoreError::Workspace(nuomi_core::services::WorkspaceError::InvalidPath(
                            id.to_string(),
                        ))
                    })?;
                let root = self.resolve_workspace_root(id, &entry.root_path)?;
                Ok(GitService::new(root))
            }
            None => Ok(self.git()),
        }
    }
}

/// Maps a cancelled/panicked `spawn_blocking` task into a store-backed
/// `CoreError` (same shape as `facade::join_err`, kept local on purpose).
pub(crate) fn join_err(e: tokio::task::JoinError) -> CoreError {
    CoreError::Store(nuomi_core::store::StoreError::Sqlite(
        rusqlite::Error::ToSqlConversionFailure(Box::new(e)),
    ))
}
