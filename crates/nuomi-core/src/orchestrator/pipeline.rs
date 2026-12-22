//! Serial pipeline executor: roles run in team order, each consuming the
//! previous role's output (SPEC AC7).

use crate::providers::{ChatMessage, ChatRequest};

use super::input::{recorded_cli_handle, ProviderResolver, RecordedCliHandle, TeamRunInput};
use super::whiteboard::{record_turn, WhiteBoardService};
use super::OrchestratorError;

/// One completed pipeline stage.
#[derive(Debug, Clone)]
pub struct PipelineStep {
    pub role_id: String,
    pub role_name: String,
    pub output: String,
}

/// End-to-end outcome of a pipeline run.
#[derive(Debug, Clone)]
pub struct PipelineOutcome {
    pub steps: Vec<PipelineStep>,
    /// Output of the last member (the pipeline's final answer).
    pub final_output: String,
    /// CLI Agent session handles observed during the run (ADR 0012 D8) —
    /// team_runner upserts them into `session_cli_handles` at settlement.
    pub cli_handles: Vec<RecordedCliHandle>,
}

/// Drives [`crate::domain::TeamTopology::Pipeline`] teams.
pub struct PipelineExecutor;

impl PipelineExecutor {
    pub async fn run(
        input: &TeamRunInput,
        providers: &ProviderResolver,
        wb: &WhiteBoardService,
    ) -> Result<PipelineOutcome, OrchestratorError> {
        let mut current = input.task.clone();
        let mut steps = Vec::new();
        let mut cli_handles = Vec::new();

        for role_id in &input.team.member_role_ids {
            let role = input.require_role(role_id)?;
            let provider = providers.resolve(role);

            let system = role
                .system_prompt_override
                .clone()
                .unwrap_or_else(|| format!("You are {}.", role.name));
            let request = ChatRequest {
                model: input.model_for(role),
                system_prompt: Some(system),
                messages: vec![ChatMessage::user(current.clone())],
                tools: Vec::new(),
                temperature: role.temperature,
                top_p: None,
                max_tokens: role.max_tokens,
                reasoning_effort: None,
                skip_model_defaults: false,
                cache_retention: Default::default(),
                cache_scope: None,
                // Resume the member's own CLI session when it ran before
                // (ADR 0012 D8); non-CLI providers ignore the field.
                external_session_id: input.cli_handles.get(&role.id).cloned(),
            };

            let response = provider
                .complete(&request)
                .await
                .map_err(|e| OrchestratorError::Provider(e.to_string()))?;

            // Durable side effects after the model answer: whiteboard note +
            // append-only event (persist-before-anything-else discipline).
            record_turn(
                wb,
                &input.session_id,
                role,
                "finding",
                &response.content,
                None,
                None,
            )
            .await?;

            current = response.content.clone();
            if let Some(handle) = recorded_cli_handle(role, &response) {
                cli_handles.push(handle);
            }
            steps.push(PipelineStep {
                role_id: role.id.clone(),
                role_name: role.name.clone(),
                output: response.content,
            });
        }

        Ok(PipelineOutcome {
            final_output: current,
            steps,
            cli_handles,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{new_id, Role, Team, TeamTopology};
    use std::sync::Arc;

    fn role(name: &str) -> Role {
        Role {
            id: new_id(),
            name: name.into(),
            provider_id: None,
            provider_ids: vec![],
            system_prompt_override: Some(format!("{name} prompt")),
            tool_allowlist: vec![],
            required_capabilities: vec![],
            temperature: None,
            max_tokens: None,
            params: serde_json::json!({}),
            builtin: false,
            generated: false,
            ephemeral: false,
            source: None,
            created_at: 0,
            updated_at: 0,
        }
    }

    #[tokio::test]
    async fn missing_member_role_is_a_clear_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db").to_string_lossy().to_string();
        let wb = WhiteBoardService::new(path);

        let team = Team {
            id: new_id(),
            name: "broken".into(),
            topology: TeamTopology::Pipeline,
            member_role_ids: vec!["ghost".into()],
            config: serde_json::json!({}),
            created_at: 0,
            updated_at: 0,
        };
        let input = TeamRunInput {
            session_id: new_id(),
            task: "task".into(),
            roles: vec![role("a")],
            team,
            model: "m".into(),
            models: std::collections::HashMap::new(),
            workspace_id: None,
            cli_handles: std::collections::HashMap::new(),
        };
        let providers =
            ProviderResolver::new(Arc::new(crate::providers::FakeLlm::new("d", vec![])));

        let err = PipelineExecutor::run(&input, &providers, &wb)
            .await
            .expect_err("must fail");
        assert!(matches!(err, OrchestratorError::MemberNotFound { .. }));
    }
}
