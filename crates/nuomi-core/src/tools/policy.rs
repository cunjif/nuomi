//! Policy engine (ADR-0045 T0.7): annotations → execution plan inputs.
//!
//! This module decides *whether* a call may run and *how* it is treated; the
//! executor enforces ordering/timeouts, the authorization gate enforces file
//! boundaries. Exchange's old gate tri-state (reject / intercept / patch) is
//! folded in here as Deny / Deny / Transform.

use std::sync::Arc;

use crate::services::authorization::{AuthorizationGate, GateOutcome};
use crate::tools::{ToolAnnotations, ToolError};

/// Why a call was refused (single definition shared with the event sink).
pub use crate::tools::events::DenySource;

/// Shared denial → error mapping (hints are part of the contract).
pub fn denial_error(reason: &str, source: DenySource) -> ToolError {
    ToolError::permission_denied(reason.to_string()).with_hint(match source {
        DenySource::Hook => "the PreToolCall hook blocked this call",
        DenySource::Authorization => "ask the user for access to this path first",
        DenySource::User => "the user declined this action",
        DenySource::Policy => "the policy engine refused the call",
    })
}

/// What the executor should do with one call.
#[derive(Debug, Clone, PartialEq)]
pub enum PolicyDecision {
    Allow,
    /// Rewritten arguments (former `GateOutcome::Fixed{patch}`); P0 has no
    /// whitelist transforms yet, the variant exists for P1 host tools.
    Transform {
        args: serde_json::Value,
        note: String,
    },
    Deny {
        reason: String,
        source: DenySource,
    },
}

/// Annotation-driven policy plus the file authorization gate.
#[derive(Clone, Default)]
pub struct PolicyEngine {
    authorization: Option<Arc<AuthorizationGate>>,
    /// Persisted `approval_sensitive_tools` names, demoted to an override
    /// that can escalate read-only tools.
    sensitive_override: Vec<String>,
}

impl PolicyEngine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_authorization(mut self, gate: Arc<AuthorizationGate>) -> Self {
        self.authorization = Some(gate);
        self
    }

    pub fn with_sensitive_override(mut self, names: Vec<String>) -> Self {
        self.sensitive_override = names;
        self
    }

    pub fn authorization(&self) -> Option<&Arc<AuthorizationGate>> {
        self.authorization.as_ref()
    }

    /// True when the call must pause for a user decision before executing.
    pub fn requires_approval(&self, tool: &str, ann: &ToolAnnotations) -> bool {
        ann.needs_approval() || self.sensitive_override.iter().any(|name| name == tool)
    }

    /// Full decision. Authorization failure denies (fail-closed), matching
    /// the existing loop-engine contract.
    pub async fn decide(
        &self,
        tool: &str,
        args: &serde_json::Value,
        ann: &ToolAnnotations,
    ) -> PolicyDecision {
        let _ = ann; // annotations already shaped requires_approval above
        let Some(gate) = &self.authorization else {
            return PolicyDecision::Allow;
        };
        match gate.authorize(tool, args).await {
            Ok(GateOutcome::Allow) | Ok(GateOutcome::Grant) => PolicyDecision::Allow,
            Ok(GateOutcome::Deny { reason }) => PolicyDecision::Deny {
                reason,
                source: DenySource::Authorization,
            },
            Err(error) => PolicyDecision::Deny {
                reason: format!("authorization unavailable: {error}"),
                source: DenySource::Policy,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::ToolAnnotations;

    #[test]
    fn destructive_and_open_world_require_approval() {
        let policy = PolicyEngine::new();
        assert!(policy.requires_approval(
            "write_file",
            &ToolAnnotations::declared(false, true, false, false)
        ));
        assert!(policy.requires_approval(
            "fetch_url",
            &ToolAnnotations::declared(true, false, true, true)
        ));
        assert!(!policy.requires_approval(
            "read_file",
            &ToolAnnotations::declared(true, false, true, false)
        ));
    }

    #[test]
    fn sensitive_override_can_escalate_a_read_only_tool() {
        let policy = PolicyEngine::new().with_sensitive_override(vec!["read_file".into()]);
        assert!(policy.requires_approval(
            "read_file",
            &ToolAnnotations::declared(true, false, true, false)
        ));
    }

    #[tokio::test]
    async fn no_gate_means_allow() {
        let policy = PolicyEngine::new();
        let decision = policy
            .decide(
                "t",
                &serde_json::json!({}),
                &ToolAnnotations::declared(false, true, false, false),
            )
            .await;
        assert_eq!(decision, PolicyDecision::Allow);
    }

    #[test]
    fn deny_sources_render_stably() {
        assert_eq!(DenySource::Hook.as_str(), "hook");
        assert_eq!(DenySource::Policy.as_str(), "policy");
        assert_eq!(DenySource::Authorization.as_str(), "authorization");
        assert_eq!(DenySource::User.as_str(), "user");
    }
}
