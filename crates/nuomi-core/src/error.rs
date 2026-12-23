//! Top-level error type for nuomi-core.

use thiserror::Error;

/// Unified library error. Module-specific errors convert via `From`.
#[derive(Debug, Error)]
pub enum CoreError {
    #[error("store error: {0}")]
    Store(#[from] crate::store::StoreError),

    #[error("domain error: {0}")]
    Domain(#[from] crate::domain::DomainError),

    #[error("harness error: {0}")]
    Harness(#[from] crate::harness::HarnessError),

    #[error("provider error: {0}")]
    Provider(#[from] crate::providers::ProviderError),

    #[error("orchestrator error: {0}")]
    Orchestrator(#[from] crate::orchestrator::OrchestratorError),

    #[error("evolution error: {0}")]
    Evolution(#[from] crate::evolution::EvolutionError),

    #[error("workspace error: {0}")]
    Workspace(#[from] crate::services::WorkspaceError),

    #[error("workspace registry error: {0}")]
    WorkspaceRegistry(#[from] crate::services::RegistryError),

    #[error("workspace migration error: {0}")]
    WorkspaceMigration(#[from] crate::services::MigrationOrchestrationError),

    #[error("git error: {0}")]
    Git(#[from] crate::services::GitError),

    #[error("scheduler error: {0}")]
    Scheduler(#[from] crate::services::SchedulerError),

    #[error("lsp error: {0}")]
    Lsp(#[from] crate::lsp::LspError),

    #[error("role binding error: {0}")]
    Binding(#[from] crate::services::role_binding::BindingError),
}

/// Convenience result alias used across the crate.
pub type CoreResult<T> = Result<T, CoreError>;
