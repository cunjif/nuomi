//! LSP client kernel (ADR-0027): Language Server Protocol integration.
//!
//! Provides a lightweight LSP client that manages Language Server processes
//! per language, communicates over stdio using JSON-RPC 2.0, and exposes
//! a request/response + notification API for the IPC layer.
//!
//! Architecture:
//! - `transport`: stdio read/write + LSP message framing (Content-Length headers)
//! - `types`: configuration types (LspServerConfig, LspLanguageId)
//! - `client`: LspClient — JSON-RPC 2.0 over stdio, request/response/notification,
//!   server→client request handling and cancellation (ADR-0032 R1)
//! - `manager`: LspManager — multi-language LS registry + process lifecycle
//! - `docstore`: seq-ordered document mirror + reorder buffer (ADR-0032 R1)
//! - `uri`: the single URI <-> path conversion entry point (ADR-0032 R1)
//! - `defaults`: per-language default LS command mapping
//! - `detector`: PATH + SDK auto-detection (ADR-0028)

pub mod client;
pub mod detector;
pub mod docstore;
pub mod dto;
pub mod editor_plugin;
pub mod installer;
pub mod manager;
pub mod mux;
pub mod provider;
pub mod registry;
pub mod scip_index;
pub mod scip_provider;
pub mod stack;
pub mod transport;
pub mod treesitter;
pub mod types;
pub mod uri;
pub mod watcher;

pub use client::LspClient;

/// True when a language-server command resolves on disk / PATH. Cheap probe
/// (no process start) used by the settings panel to distinguish "installed
/// but not started" from "missing binary".
pub fn server_command_available(command: &str) -> bool {
    client::command_available(command)
}
pub use docstore::DocStore;
pub use dto::{DocSymbolDto, HoverDto, LocationDto, NavResult, Precision, WsSymbolDto};
pub use manager::{ConfigSource, LspManager};
pub use mux::LocationKind;
pub use provider::{LspProvider, NavRequest, WsSymbolRequest};
pub use types::{LspLanguageId, LspServerConfig, LspServerStatus};

use thiserror::Error;

/// Errors produced by the LSP client kernel.
#[derive(Debug, Error)]
pub enum LspError {
    #[error("language server for '{0}' not started")]
    NotStarted(String),

    #[error("language server for '{0}' already started")]
    AlreadyStarted(String),

    #[error("language server process failed to start: {0}")]
    ProcessSpawn(String),

    #[error("language server process exited unexpectedly (code={0:?})")]
    ProcessExited(Option<i32>),

    #[error("JSON-RPC transport error: {0}")]
    Transport(String),

    #[error("JSON-RPC protocol error: {0}")]
    Protocol(String),

    #[error("language server request timed out after {0:?}")]
    Timeout(std::time::Duration),

    #[error("request cancelled")]
    Cancelled,

    #[error("document modified while request was in flight (seq mismatch)")]
    ContentModified(String),

    #[error("language server returned error: code={code} message={message}")]
    ServerError { code: i32, message: String },

    #[error("language server for '{0}' is not available (not installed or misconfigured)")]
    NotAvailable(String),

    #[error("initialize handshake failed: {0}")]
    InitializeFailed(String),

    #[error("install for '{0}' already in progress")]
    InstallInProgress(String),
}
