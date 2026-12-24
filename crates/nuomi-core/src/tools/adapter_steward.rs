//! Steward ↔ unified contract adapter (ADR-0045 T0.4).
//!
//! The nine steward tools keep their own trait and execution semantics; this
//! adapter gives them the unified `Tool` surface (descriptor + context +
//! structured result) so policy/budget/events apply uniformly. Annotation
//! values come from the T0.3 table and must stay in sync with it.

use std::sync::Arc;

use async_trait::async_trait;

use crate::steward::tools::{StewardTool, StewardToolContext, ToolOutcome};
use crate::steward::StewardError;
use crate::tools::{
    AnnotationSource, SuspendRequest, Tool, ToolAnnotations, ToolContext, ToolError, ToolErrorCode,
    ToolResult,
};

/// The nine built-in steward tools wrapped for the unified registry.
/// Both the steward loop and any kernel path that needs steward capabilities
/// see the exact same instances (ADR-0045 T0.5).
pub fn adapted_builtins() -> Vec<Arc<dyn Tool>> {
    crate::steward::tools::StewardToolRegistry::builtin_tools()
        .into_iter()
        .map(|inner| Arc::new(StewardToolAdapter::new(inner)) as Arc<dyn Tool>)
        .collect()
}

/// Registers the adapted builtins into a registry (per-role forks reuse it).
pub async fn register_builtins(
    registry: &crate::plugins::tools::ToolRegistry,
) -> Result<(), crate::harness::HarnessError> {
    for tool in adapted_builtins() {
        registry.register(tool).await?;
    }
    Ok(())
}

/// T0.3 annotation table for the built-in steward tools.
pub fn steward_annotations(name: &str) -> ToolAnnotations {
    let (read_only, destructive, idempotent, timeout_ms) = match name {
        "read_app_state" | "list_schedules" | "list_tasks" | "list_conversations"
        | "read_artifact" | "memory_recall" => (true, false, true, 5_000),
        "open_conversation" | "close_conversation" => (false, false, true, 5_000),
        "propose_config_change" | "propose_team_dispatch" | "memory_dispatch" => {
            (false, false, false, 10_000)
        }
        // Approving a global-memory request changes app-wide truth: fail closed.
        "memory_grant_decide" => (false, true, false, 10_000),
        "send_conversation_message" => (false, true, false, 10_000),
        "trigger_evolution" => (false, true, false, 15_000),
        "create_background_task" => (false, true, false, 10_000),
        "dispatch_task_now" => (false, true, false, 20_000),
        // Unknown/new steward tools fail closed: destructive, serial, approved.
        _ => (false, true, false, 10_000),
    };
    let mut annotations = ToolAnnotations::declared(read_only, destructive, idempotent, false)
        .with_timeout(timeout_ms);
    annotations.source = AnnotationSource::Declared;
    annotations
}

/// Wraps a `StewardTool` as a unified `Tool`.
pub struct StewardToolAdapter {
    inner: Arc<dyn StewardTool>,
}

impl StewardToolAdapter {
    pub fn new(inner: Arc<dyn StewardTool>) -> Self {
        Self { inner }
    }

    pub fn inner(&self) -> &Arc<dyn StewardTool> {
        &self.inner
    }
}

impl std::fmt::Debug for StewardToolAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StewardToolAdapter")
            .field("name", &self.inner.name())
            .finish()
    }
}

#[async_trait]
impl Tool for StewardToolAdapter {
    fn def(&self) -> crate::providers::ToolDef {
        crate::providers::ToolDef {
            name: self.inner.name().to_string(),
            description: self.inner.description().to_string(),
            parameters: self.inner.parameters_schema(),
            reproducible: crate::steward::tools::is_reproducible(self.inner.name()),
        }
    }

    fn annotations(&self) -> Option<ToolAnnotations> {
        Some(steward_annotations(self.inner.name()))
    }

    fn suspend_on_call(&self) -> bool {
        self.inner.suspend_on_call()
    }

    async fn call(&self, ctx: &ToolContext, arguments: &serde_json::Value) -> ToolResult {
        let steward_ctx = StewardToolContext {
            db_path: ctx.db_path.clone(),
            secrets: ctx.secrets.clone(),
            session_id: ctx.session_id.clone().unwrap_or_default(),
            workspace_id: ctx.workspace_id.clone().unwrap_or_default(),
            bus: ctx.bus.clone(),
            task_budget: ctx.budget.clone(),
        };
        match self.inner.execute(&steward_ctx, arguments).await {
            Ok(ToolOutcome::Result(value)) => ToolResult::Ok {
                content: value.to_string(),
                structured: Some(value),
                artifacts: Vec::new(),
            },
            Ok(ToolOutcome::Suspend(reply)) => {
                ToolResult::Suspend(suspend_request_from_reply(&reply))
            }
            Err(error) => ToolResult::Err(steward_error_to_tool_error(&error)),
        }
    }
}

/// Maps a steward suspend reply onto the loop's confirmation request.
pub fn suspend_request_from_reply(reply: &crate::steward::kernel::StewardReply) -> SuspendRequest {
    use crate::steward::kernel::StewardReply;
    let mut request = match reply {
        StewardReply::ConfigProposal {
            proposal_id,
            confirm_handle,
            ..
        } => SuspendRequest {
            confirm_handle: confirm_handle.clone(),
            summary: format!("configuration change proposal {proposal_id} is pending confirmation"),
            entity_id: Some(proposal_id.clone()),
            payload: None,
        },
        StewardReply::TaskDispatchPending {
            task_id,
            team_id,
            confirm_handle,
        } => SuspendRequest {
            confirm_handle: confirm_handle.clone(),
            summary: format!("task {task_id} for team {team_id} is pending confirmation"),
            entity_id: Some(task_id.clone()),
            payload: None,
        },
        StewardReply::TeamProposalPending {
            proposal_id,
            confirm_handle,
        } => SuspendRequest {
            confirm_handle: confirm_handle.clone(),
            summary: format!("team proposal {proposal_id} is pending confirmation"),
            entity_id: Some(proposal_id.clone()),
            payload: None,
        },
        StewardReply::ConversationMessagePending(payload) => SuspendRequest {
            confirm_handle: payload.confirm_handle.clone(),
            summary: format!(
                "sending a message to conversation «{}» is pending confirmation",
                payload.target_title
            ),
            entity_id: Some(payload.pending_id.clone()),
            payload: None,
        },
        StewardReply::EvolutionAccepted { cycle_id, .. } => SuspendRequest {
            confirm_handle: "evolution_started".to_string(),
            summary: format!("evolution cycle {cycle_id} was accepted"),
            entity_id: Some(cycle_id.clone()),
            payload: None,
        },
        StewardReply::Text { content } => SuspendRequest {
            confirm_handle: "steward_text".to_string(),
            summary: content.clone(),
            entity_id: None,
            payload: None,
        },
        StewardReply::Clarify { .. } => SuspendRequest {
            confirm_handle: "steward_clarify".to_string(),
            summary: "the steward needs clarification".to_string(),
            entity_id: None,
            payload: None,
        },
        StewardReply::Refused { reason } => SuspendRequest {
            confirm_handle: "steward_refused".to_string(),
            summary: reason.clone(),
            entity_id: None,
            payload: None,
        },
    };
    request.payload = serde_json::to_value(reply).ok();
    request
}

/// Maps steward errors onto the six tool error classes.
pub fn steward_error_to_tool_error(error: &StewardError) -> ToolError {
    match error {
        StewardError::NotFound { .. } => ToolError::new(ToolErrorCode::NotFound, error.to_string()),
        StewardError::NotAuthorized(_) => ToolError::permission_denied(error.to_string()),
        StewardError::AttachmentInvalid { .. }
        | StewardError::Conflict { .. }
        | StewardError::DevTeamNotReady(_) => ToolError::invalid_arguments(error.to_string()),
        StewardError::Provider(_)
        | StewardError::Store(_)
        | StewardError::Binding(_)
        | StewardError::UiUnavailable(_) => {
            ToolError::new(ToolErrorCode::Unavailable, error.to_string())
        }
        StewardError::Intent(_) => ToolError::internal(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::ToolDef;
    use crate::steward::kernel::StewardReply;

    struct StubStewardTool;

    #[async_trait]
    impl StewardTool for StubStewardTool {
        fn name(&self) -> &'static str {
            "read_app_state"
        }
        fn description(&self) -> &'static str {
            "stub"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}})
        }
        async fn execute(
            &self,
            _ctx: &StewardToolContext,
            arguments: &serde_json::Value,
        ) -> Result<ToolOutcome, StewardError> {
            if arguments.get("suspend").is_some() {
                return Ok(ToolOutcome::Suspend(StewardReply::ConfigProposal {
                    proposal_id: "p1".into(),
                    diff: "d".into(),
                    confirm_handle: "resolve_proposal".into(),
                }));
            }
            Ok(ToolOutcome::Result(serde_json::json!({"ok": true})))
        }
    }

    fn ctx() -> ToolContext {
        ToolContext::minimal("/tmp/steward-adapter.db")
    }

    #[test]
    fn adapter_exposes_declared_annotations() {
        let tool = StewardToolAdapter::new(Arc::new(StubStewardTool));
        let annotations = tool.annotations().unwrap();
        assert_eq!(annotations.source, AnnotationSource::Declared);
        assert!(annotations.read_only);
        assert!(!annotations.destructive);
        assert_eq!(annotations.timeout_ms, Some(5_000));
        assert_eq!(tool.def().name, "read_app_state");
        assert!(!ToolDef::new("x", "y", serde_json::json!({})).reproducible);
    }

    #[tokio::test]
    async fn normal_result_is_structured() {
        let tool = StewardToolAdapter::new(Arc::new(StubStewardTool));
        match tool.call(&ctx(), &serde_json::json!({})).await {
            ToolResult::Ok { structured, .. } => {
                assert_eq!(structured.unwrap()["ok"], true);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[tokio::test]
    async fn suspend_reply_becomes_suspend_request() {
        let tool = StewardToolAdapter::new(Arc::new(StubStewardTool));
        match tool
            .call(&ctx(), &serde_json::json!({"suspend": true}))
            .await
        {
            ToolResult::Suspend(request) => {
                assert_eq!(request.confirm_handle, "resolve_proposal");
                assert_eq!(request.entity_id.as_deref(), Some("p1"));
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[tokio::test]
    async fn adapted_builtins_match_the_steward_registry() {
        let adapted = adapted_builtins();
        assert_eq!(adapted.len(), 16);
        let steward = crate::steward::tools::StewardToolRegistry::with_builtin_tools();
        assert_eq!(adapted.len(), steward.names().len());

        let registry = crate::plugins::tools::ToolRegistry::new();
        register_builtins(&registry).await.unwrap();
        assert_eq!(registry.defs_for(&[]).await.len(), 16);

        for tool in &adapted {
            let descriptor = tool.descriptor();
            assert_eq!(
                descriptor.annotations.source,
                AnnotationSource::Declared,
                "{} must declare annotations",
                descriptor.name
            );
            assert!(steward.names().contains(&descriptor.name.as_str()));
        }
    }

    #[test]
    fn destructive_tool_needs_approval() {
        for name in [
            "trigger_evolution",
            "create_background_task",
            "dispatch_task_now",
            "send_conversation_message",
        ] {
            assert!(steward_annotations(name).needs_approval());
            assert!(!steward_annotations(name).parallelizable());
        }
        for name in [
            "read_app_state",
            "list_schedules",
            "list_tasks",
            "list_conversations",
            "read_artifact",
        ] {
            assert!(!steward_annotations(name).needs_approval());
            assert!(steward_annotations(name).parallelizable());
        }
        for name in ["open_conversation", "close_conversation"] {
            assert!(!steward_annotations(name).needs_approval());
            assert!(!steward_annotations(name).read_only);
        }
    }

    #[test]
    fn error_mapping_keeps_permission_denials_distinct() {
        let denied = steward_error_to_tool_error(&StewardError::NotAuthorized("nope".into()));
        assert_eq!(denied.code, ToolErrorCode::PermissionDenied);
        assert!(!denied.retryable);
        let missing = steward_error_to_tool_error(&StewardError::NotFound {
            entity: "task",
            id: "t1".into(),
        });
        assert_eq!(missing.code, ToolErrorCode::NotFound);
    }
}
