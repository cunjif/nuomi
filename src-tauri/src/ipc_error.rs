//! Structured IPC error: stable `code` strings the frontend maps to i18n.

use serde::Serialize;

use nuomi_core::{providers::ProviderError, store::StoreError, CoreError};

/// Outward-facing error for every command.
#[derive(Debug, Serialize, specta::Type, thiserror::Error)]
#[serde(rename_all = "camelCase")]
pub enum IpcError {
    #[error("{message}")]
    Generic {
        code: &'static str,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        details: Option<serde_json::Value>,
    },
}

impl IpcError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self::Generic {
            code,
            message: message.into(),
            details: None,
        }
    }

    pub fn with_details(
        code: &'static str,
        message: impl Into<String>,
        details: serde_json::Value,
    ) -> Self {
        Self::Generic {
            code,
            message: message.into(),
            details: Some(details),
        }
    }
}

impl From<CoreError> for IpcError {
    fn from(e: CoreError) -> Self {
        match e {
            CoreError::Store(StoreError::NotFound { entity, id }) => {
                Self::new("store.not_found", format!("{entity}#{id} not found"))
            }
            CoreError::Store(StoreError::Conflict { .. }) => {
                Self::new("store.conflict", "stale state, retry")
            }
            CoreError::Store(other) => Self::new("store.failed", other.to_string()),
            CoreError::Domain(err) => Self::new("domain.invalid", err.to_string()),
            CoreError::Harness(err) => Self::new("harness.failed", err.to_string()),
            CoreError::Provider(err) => Self::new("provider.failed", err.to_string()),
            CoreError::Orchestrator(err) => match err {
                nuomi_core::orchestrator::OrchestratorError::Binding(err) => {
                    Self::with_details(err.code(), err.to_string(), err.details())
                }
                other => Self::new("orchestrator.failed", other.to_string()),
            },
            CoreError::Evolution(err) => Self::new("evolution.failed", err.to_string()),
            CoreError::Workspace(err) => map_workspace(&err),
            CoreError::WorkspaceRegistry(err) => map_registry_error(&err),
            CoreError::WorkspaceMigration(err) => map_migration_error(&err),
            CoreError::Git(err) => map_git(&err),
            CoreError::Scheduler(err) => Self::new("scheduler.failed", err.to_string()),
            CoreError::Lsp(err) => Self::new("lsp.failed", err.to_string()),
            CoreError::Binding(err) => {
                Self::with_details(err.code(), err.to_string(), err.details())
            }
        }
    }
}

fn map_workspace(err: &nuomi_core::services::workspace::WorkspaceError) -> IpcError {
    use nuomi_core::services::workspace::WorkspaceError as E;
    match err {
        E::Escape { .. } => IpcError::new("workspace.escape_denied", err.to_string()),
        E::InvalidPath(_) | E::NotADirectory(_) => {
            IpcError::new("workspace.invalid_path", err.to_string())
        }
        E::Io(_) => IpcError::new("workspace.io", err.to_string()),
    }
}

fn map_registry_error(err: &nuomi_core::services::RegistryError) -> IpcError {
    use nuomi_core::services::RegistryError as E;
    match err {
        E::InvalidPath(_) => IpcError::new("workspace.invalid_path", err.to_string()),
        E::Blacklisted(_) => IpcError::new("workspace.escape_denied", err.to_string()),
        E::AlreadyExists(_) => IpcError::new("workspace.already_exists", err.to_string()),
        E::NotFound(_) => IpcError::new("workspace.not_found", err.to_string()),
        E::DirectoryMissing(_) => IpcError::new("workspace.directory_missing", err.to_string()),
        E::Io(_) => IpcError::new("workspace.io", err.to_string()),
        E::Store(_) => IpcError::new("store.failed", err.to_string()),
    }
}

fn map_registry_v2_error(err: &nuomi_core::services::RegistryV2Error) -> IpcError {
    use nuomi_core::services::RegistryV2Error as E;
    match err {
        E::InvalidPath(_) => IpcError::new("workspace.path_invalid", err.to_string()),
        E::Blacklisted(_) => IpcError::new("workspace.escape_denied", err.to_string()),
        E::DirectoryMissing(_) => IpcError::new("workspace.directory_missing", err.to_string()),
        E::NotFound(_) => IpcError::new("workspace.not_found", err.to_string()),
        E::DirectoryNotFound(_) => IpcError::new("workspace.directory_not_found", err.to_string()),
        E::InvalidOrder => IpcError::new("workspace.invalid_order", err.to_string()),
        E::AlreadyOpen(_) => IpcError::new("workspace.already_open", err.to_string()),
        E::NoDirectories(_) => IpcError::new("workspace.no_directories", err.to_string()),
        E::NoOpenWorkspace(_) => IpcError::new("workspace.no_open_workspace", err.to_string()),
        E::InvalidName => IpcError::new("workspace.invalid_name", err.to_string()),
        E::NeedConfirm { .. } => IpcError::new("workspace.close_needs_confirm", err.to_string()),
        E::Store(_) => IpcError::new("store.failed", err.to_string()),
        E::Io(_) => IpcError::new("workspace.io", err.to_string()),
    }
}

fn map_migration_error(err: &nuomi_core::services::MigrationOrchestrationError) -> IpcError {
    use nuomi_core::services::MigrationOrchestrationError as E;
    match err {
        E::Store(_) => IpcError::new("store.failed", err.to_string()),
        E::Io(_) => IpcError::new("workspace.io", err.to_string()),
    }
}

fn map_git(err: &nuomi_core::services::git_service::GitError) -> IpcError {
    use nuomi_core::services::git_service::GitError as E;
    match err {
        E::NotARepository(path) => IpcError::new(
            "git.not_a_repository",
            format!("not a git repository: {path}"),
        ),
        E::SubcommandNotAllowed(cmd) => IpcError::new(
            "git.command_not_allowed",
            format!("git {cmd} is not allowed"),
        ),
        E::CommandFailed { cmd, stderr } => IpcError::with_details(
            "git.command_failed",
            format!("git {cmd} failed"),
            serde_json::json!({ "command": cmd, "stderr": stderr }),
        ),
        E::Io(e) => IpcError::new("git.failed", e.to_string()),
    }
}

impl From<ProviderError> for IpcError {
    fn from(e: ProviderError) -> Self {
        CoreError::from(e).into()
    }
}

impl From<StoreError> for IpcError {
    fn from(e: StoreError) -> Self {
        CoreError::from(e).into()
    }
}

impl From<rusqlite::Error> for IpcError {
    fn from(e: rusqlite::Error) -> Self {
        StoreError::Sqlite(e).into()
    }
}

impl From<nuomi_core::services::WorkspaceError> for IpcError {
    fn from(e: nuomi_core::services::WorkspaceError) -> Self {
        CoreError::from(e).into()
    }
}

impl From<nuomi_core::services::RegistryError> for IpcError {
    fn from(e: nuomi_core::services::RegistryError) -> Self {
        CoreError::from(e).into()
    }
}

impl From<nuomi_core::services::RegistryV2Error> for IpcError {
    fn from(e: nuomi_core::services::RegistryV2Error) -> Self {
        map_registry_v2_error(&e)
    }
}

impl From<nuomi_core::services::MigrationOrchestrationError> for IpcError {
    fn from(e: nuomi_core::services::MigrationOrchestrationError) -> Self {
        CoreError::from(e).into()
    }
}

impl From<nuomi_core::services::GitError> for IpcError {
    fn from(e: nuomi_core::services::GitError) -> Self {
        CoreError::from(e).into()
    }
}

impl From<tokio::task::JoinError> for IpcError {
    fn from(e: tokio::task::JoinError) -> Self {
        Self::new("core.join_failed", e.to_string())
    }
}

impl From<nuomi_core::steward::gate::GateError> for IpcError {
    fn from(e: nuomi_core::steward::gate::GateError) -> Self {
        use nuomi_core::steward::gate::GateError as E;
        match e {
            E::NotFound(id) => Self::new("steward.not_found", format!("artifact {id} not found")),
            E::AlreadyResolved(id) => Self::new(
                "steward.already_resolved",
                format!("artifact {id} already resolved"),
            ),
            E::Conflict(detail) => Self::new("steward.conflict", detail),
            E::Merge(msg) => Self::new("steward.merge_failed", msg),
            E::Store(msg) => Self::new("steward.store_failed", msg),
        }
    }
}

impl From<nuomi_core::steward::StewardError> for IpcError {
    fn from(e: nuomi_core::steward::StewardError) -> Self {
        use nuomi_core::steward::StewardError as E;
        match e {
            E::NotFound { entity, id } => {
                Self::new("steward.not_found", format!("{entity}#{id} not found"))
            }
            E::Conflict { entity, id, reason } => Self::with_details(
                "steward.conflict",
                format!("conflict on {entity}#{id}"),
                serde_json::json!({ "entity": entity, "id": id, "reason": reason }),
            ),
            E::NotAuthorized(msg) => Self::new("steward.forbidden", msg),
            E::DevTeamNotReady(msg) => Self::new("steward.precondition_failed", msg),
            E::Store(msg) => Self::new("steward.store_failed", msg),
            E::Provider(msg) => Self::new("steward.provider_failed", msg),
            E::Intent(msg) => Self::new("steward.intent_failed", msg),
            E::UiUnavailable(msg) => Self::new("steward.ui_unavailable", msg),
            E::AttachmentInvalid { name, reason } => Self::new(
                "steward.attachment_invalid",
                format!("附件 {name}不可用：{reason}，请移除后重试"),
            ),
            E::Binding(err) => Self::with_details(err.code(), err.to_string(), err.details()),
        }
    }
}

impl From<nuomi_core::sandbox::types::SandboxError> for IpcError {
    fn from(e: nuomi_core::sandbox::types::SandboxError) -> Self {
        Self::new(e.code(), e.message().to_string())
    }
}

impl From<nuomi_core::services::terminal_manager::TerminalError> for IpcError {
    fn from(e: nuomi_core::services::terminal_manager::TerminalError) -> Self {
        use nuomi_core::services::terminal_manager::TerminalError as E;
        let code = match &e {
            E::NotFound(_) => "terminal.not_found",
            E::Open(_) => "terminal.open_failed",
            E::Spawn(_) => "terminal.spawn_failed",
            E::Io(_) => "terminal.io",
            E::Resize(_) => "terminal.resize_failed",
        };
        Self::new(code, e.to_string())
    }
}

impl From<nuomi_core::lsp::LspError> for IpcError {
    fn from(e: nuomi_core::lsp::LspError) -> Self {
        use nuomi_core::lsp::LspError as E;
        let code = match &e {
            E::NotStarted(_) => "lsp.not_started",
            E::AlreadyStarted(_) => "lsp.already_started",
            E::ProcessSpawn(_) => "lsp.process_spawn",
            E::ProcessExited(_) => "lsp.process_exited",
            E::Transport(_) => "lsp.transport",
            E::Protocol(_) => "lsp.protocol",
            E::Timeout(_) => "lsp.timeout",
            E::Cancelled => "lsp.cancelled",
            E::ContentModified(_) => "lsp.content_modified",
            E::ServerError { .. } => "lsp.server_error",
            E::NotAvailable(_) => "lsp.not_available",
            E::InitializeFailed(_) => "lsp.initialize_failed",
            E::InstallInProgress(_) => "lsp.install_in_progress",
        };
        Self::new(code, e.to_string())
    }
}

/// Stable code constants (frontend i18n keys reference these).
pub mod codes {
    pub const STORE_NOT_FOUND: &str = "store.not_found";
    pub const STORE_CONFLICT: &str = "store.conflict";
    pub const DOMAIN_INVALID: &str = "domain.invalid";
    pub const HARNESS_FAILED: &str = "harness.failed";
    pub const PROVIDER_NO_MATCH: &str = "provider.no_match";
    pub const PROVIDER_ALL_FAILED: &str = "provider.all_failed";
    pub const PROVIDER_FAILED: &str = "provider.failed";
    pub const ORCHESTRATOR_FAILED: &str = "orchestrator.failed";
    pub const EVOLUTION_FAILED: &str = "evolution.failed";
    pub const WORKSPACE_ESCAPE_DENIED: &str = "workspace.escape_denied";
    pub const WORKSPACE_ALREADY_EXISTS: &str = "workspace.already_exists";
    pub const WORKSPACE_NOT_FOUND: &str = "workspace.not_found";
    pub const WORKSPACE_DIRECTORY_MISSING: &str = "workspace.directory_missing";
    pub const WORKSPACE_PATH_INVALID: &str = "workspace.path_invalid";
    pub const WORKSPACE_DIRECTORY_NOT_FOUND: &str = "workspace.directory_not_found";
    pub const WORKSPACE_ALREADY_OPEN: &str = "workspace.already_open";
    pub const WORKSPACE_NO_DIRECTORIES: &str = "workspace.no_directories";
    pub const WORKSPACE_IO: &str = "workspace.io";
    pub const GIT_COMMAND_NOT_ALLOWED: &str = "git.command_not_allowed";
    pub const GIT_NOT_A_REPOSITORY: &str = "git.not_a_repository";
    pub const SCHEDULER_FAILED: &str = "scheduler.failed";
    pub const LSP_FAILED: &str = "lsp.failed";
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_core_errors_to_stable_codes() {
        let cases: Vec<(CoreError, &'static str)> = vec![
            (
                CoreError::Store(StoreError::NotFound {
                    entity: "run",
                    id: "r1".into(),
                }),
                codes::STORE_NOT_FOUND,
            ),
            (
                CoreError::Store(StoreError::Conflict {
                    entity: "run",
                    id: "r1".into(),
                    expected: "queued".to_string(),
                }),
                codes::STORE_CONFLICT,
            ),
        ];
        for (err, expected) in cases {
            let ipc: IpcError = err.into();
            let code = match &ipc {
                IpcError::Generic { code, .. } => *code,
            };
            assert_eq!(code, expected);
        }
    }
}
