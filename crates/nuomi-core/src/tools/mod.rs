//! Unified tool contract (ADR-0045 P0).
//!
//! One trait, one descriptor, one context, one result shape for every tool
//! family (builtin, host FS, MCP, NPP, steward adapter). The registry still
//! lives in `plugins::tools` during the migration; this module owns the
//! contract it stores.

pub mod adapter_steward;
pub mod annotations;
pub mod bench;
pub mod budget;
pub mod catalog;
pub mod code_mode;
pub mod codegen;
pub mod events;
pub mod executor;
pub mod host_fs;
pub mod memory;
pub mod outbound;
pub mod policy;
pub mod safety;
pub mod skills;

use std::sync::atomic::AtomicU32;
use std::sync::Arc;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use crate::harness::{EventBus, HarnessError};
use crate::providers::{SecretStore, ToolDef};

pub use annotations::{AnnotationSource, ToolAnnotations};

/// Reference to an artifact the tool produced (result budget offload).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactRef {
    pub id: String,
    pub total_chars: usize,
}

/// Execution context handed to every tool call. Replaces the old pattern of
/// capturing kernel state in tool constructors (ADR-0045 K1).
#[derive(Clone)]
pub struct ToolContext {
    pub db_path: Arc<str>,
    pub secrets: Arc<dyn SecretStore>,
    pub session_id: Option<String>,
    pub workspace_id: Option<String>,
    pub role_id: Option<String>,
    pub bus: Option<EventBus>,
    /// Per-run budget shared by every tool of the turn (ADR-0029).
    pub budget: Arc<AtomicU32>,
    /// Cooperative cancellation; tools that spawn work must honour it.
    pub cancel: CancellationToken,
    /// True when an interactive authorization gate already examined this
    /// call (Role turns). Host tools then trust the gate instead of
    /// enforcing the work-directory boundary themselves; headless turns have
    /// no gate and keep the boundary as a hard limit.
    pub authorization_handled: bool,
}

impl ToolContext {
    /// Minimal context for tests and legacy call sites that have no kernel
    /// state to offer. Never use it for tools that need persistence.
    pub fn minimal(db_path: impl Into<Arc<str>>) -> Self {
        Self {
            db_path: db_path.into(),
            secrets: Arc::new(crate::providers::MemorySecretStore::default()),
            session_id: None,
            workspace_id: None,
            role_id: None,
            bus: None,
            budget: Arc::new(AtomicU32::new(0)),
            cancel: CancellationToken::new(),
            authorization_handled: false,
        }
    }
}

/// Stable identifier for failure classes, so the model can tell "retry"
/// apart from "fix the arguments" apart from "you may not do this".
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolErrorCode {
    InvalidArguments,
    NotFound,
    PermissionDenied,
    Timeout,
    Unavailable,
    Internal,
}

impl ToolErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidArguments => "invalid_arguments",
            Self::NotFound => "not_found",
            Self::PermissionDenied => "permission_denied",
            Self::Timeout => "timeout",
            Self::Unavailable => "unavailable",
            Self::Internal => "internal",
        }
    }

    /// Only infrastructure-ish failures are worth retrying, and only for
    /// idempotent tools.
    pub fn default_retryable(self) -> bool {
        matches!(self, Self::Timeout | Self::Unavailable)
    }
}

#[derive(Debug, Clone)]
pub struct ToolError {
    pub code: ToolErrorCode,
    pub message: String,
    pub retryable: bool,
    pub hint: Option<String>,
}

impl ToolError {
    pub fn new(code: ToolErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            retryable: code.default_retryable(),
            hint: None,
        }
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ToolErrorCode::Internal, message)
    }

    pub fn invalid_arguments(message: impl Into<String>) -> Self {
        Self::new(ToolErrorCode::InvalidArguments, message)
    }

    pub fn permission_denied(message: impl Into<String>) -> Self {
        Self::new(ToolErrorCode::PermissionDenied, message)
    }

    pub fn timeout(ms: u64) -> Self {
        Self {
            code: ToolErrorCode::Timeout,
            message: format!("tool timed out after {ms} ms"),
            retryable: true,
            hint: Some("retry, or narrow the request (filters / smaller pages)".to_string()),
        }
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    /// Wire shape for the model: code + message + actionable hint.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "error": {
                "code": self.code.as_str(),
                "message": self.message,
                "retryable": self.retryable,
                "hint": self.hint,
            }
        })
    }
}

/// One call's outcome. `Suspend` keeps the ADR-0030 confirmation flow.
#[derive(Debug)]
pub enum ToolResult {
    Ok {
        content: String,
        structured: Option<serde_json::Value>,
        artifacts: Vec<ArtifactRef>,
    },
    Err(ToolError),
    Suspend(SuspendRequest),
}

impl ToolResult {
    pub fn ok(content: impl Into<String>) -> Self {
        Self::Ok {
            content: content.into(),
            structured: None,
            artifacts: Vec::new(),
        }
    }

    pub fn structured(content: impl Into<String>, value: serde_json::Value) -> Self {
        Self::Ok {
            content: content.into(),
            structured: Some(value),
            artifacts: Vec::new(),
        }
    }

    pub fn is_error(&self) -> bool {
        matches!(self, Self::Err(_))
    }
}

/// Metadata the loop/frontend needs when a suspend-type tool pauses the turn
/// (ADR-0030). Moved here from `plugins::tools` and re-exported there.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SuspendRequest {
    pub confirm_handle: String,
    pub summary: String,
    pub entity_id: Option<String>,
    /// Raw domain reply (e.g. the steward's `StewardReply`), so a caller that
    /// owns the domain type can resume with full fidelity (ADR-0045 T0.5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<serde_json::Value>,
}

impl SuspendRequest {
    pub fn new(
        confirm_handle: impl Into<String>,
        summary: impl Into<String>,
        entity_id: Option<String>,
    ) -> Self {
        Self {
            confirm_handle: confirm_handle.into(),
            summary: summary.into(),
            entity_id,
            payload: None,
        }
    }
}

/// A tool's full declaration: wire fields plus scheduling/policy metadata.
#[derive(Debug, Clone)]
pub struct ToolDescriptor {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
    /// Human hint about the output shape (kept off the provider wire).
    pub output_hint: Option<String>,
    /// Example argument objects (kept off the provider wire for now).
    pub examples: Vec<serde_json::Value>,
    pub annotations: ToolAnnotations,
    pub reproducible: bool,
}

impl ToolDescriptor {
    /// Builds a descriptor from a legacy `ToolDef`; missing annotations become
    /// `Undeclared` so strict mode can reject the tool.
    pub fn from_def(def: ToolDef, annotations: Option<ToolAnnotations>) -> Self {
        Self {
            name: def.name,
            description: def.description,
            parameters: def.parameters,
            output_hint: None,
            examples: Vec::new(),
            annotations: annotations.unwrap_or_else(ToolAnnotations::undeclared),
            reproducible: def.reproducible,
        }
    }

    /// The provider-facing definition (unchanged wire shape).
    pub fn to_def(&self) -> ToolDef {
        ToolDef {
            name: self.name.clone(),
            description: self.description.clone(),
            parameters: self.parameters.clone(),
            reproducible: self.reproducible,
        }
    }
}

/// A callable tool.
#[async_trait]
pub trait Tool: Send + Sync {
    /// Provider-facing definition (legacy surface, kept stable).
    fn def(&self) -> ToolDef;

    /// Explicit annotations; `None` means "not declared yet" (migration).
    fn annotations(&self) -> Option<ToolAnnotations> {
        None
    }

    /// Full declaration combining def + annotations.
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor::from_def(self.def(), self.annotations())
    }

    /// Context-aware entry point. Default delegates to the legacy path so
    /// unmigrated tools keep working during P0.
    async fn call(&self, _ctx: &ToolContext, arguments: &serde_json::Value) -> ToolResult {
        match self.execute(arguments).await {
            Ok(content) => ToolResult::ok(content),
            Err(error) => ToolResult::Err(ToolError::internal(error.to_string())),
        }
    }

    /// Legacy entry point. Tools that need context must override `call`.
    async fn execute(&self, _arguments: &serde_json::Value) -> Result<String, HarnessError> {
        Err(HarnessError::PluginFailed {
            plugin: "tool".to_string(),
            phase: "call",
            message: "tool requires a ToolContext; implement call()".to_string(),
        })
    }

    /// Legacy suspend flag; `ToolResult::Suspend` is the new signal.
    fn suspend_on_call(&self) -> bool {
        false
    }
}

/// Model-facing text for a failed call. Both the legacy loop and the
/// unified executor use this so a double-run diff is byte-identical.
pub fn error_text(error: &ToolError) -> String {
    format!("[tool error] {}", error.to_json())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptor_from_def_marks_undeclared_annotations() {
        let def = ToolDef::new("t", "d", serde_json::json!({"type": "object"}));
        let descriptor = ToolDescriptor::from_def(def, None);
        assert_eq!(descriptor.annotations.source, AnnotationSource::Undeclared);
        assert!(!descriptor.annotations.read_only);
        assert!(!descriptor.reproducible);
    }

    #[test]
    fn descriptor_roundtrips_to_wire_def() {
        let def = ToolDef::new("t", "d", serde_json::json!({"type": "object"}));
        let descriptor = ToolDescriptor::from_def(
            def.clone(),
            Some(ToolAnnotations::declared(true, false, true, false)),
        );
        let wire = descriptor.to_def();
        assert_eq!(wire.name, def.name);
        assert_eq!(wire.description, def.description);
        assert_eq!(wire.parameters, def.parameters);
    }

    #[test]
    fn error_codes_carry_retry_policy() {
        assert!(ToolErrorCode::Timeout.default_retryable());
        assert!(ToolErrorCode::Unavailable.default_retryable());
        assert!(!ToolErrorCode::InvalidArguments.default_retryable());
        assert!(!ToolErrorCode::PermissionDenied.default_retryable());
    }

    #[test]
    fn error_json_is_actionable() {
        let error = ToolError::invalid_arguments("missing 'path'").with_hint("pass path=/abs/file");
        let json = error.to_json();
        assert_eq!(json["error"]["code"], "invalid_arguments");
        assert_eq!(json["error"]["retryable"], false);
        assert!(json["error"]["hint"].as_str().unwrap().contains("path="));
    }

    #[test]
    fn minimal_context_has_no_session() {
        let ctx = ToolContext::minimal("/tmp/x.db");
        assert!(ctx.session_id.is_none());
        assert!(ctx.bus.is_none());
        assert!(!ctx.cancel.is_cancelled());
    }
}
