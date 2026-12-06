//! Tool executor (ADR-0045 T0.6): grouping, concurrency, timeouts, retry,
//! cancellation and result budgeting for one assistant turn.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::plugins::hooks::{HookDecision, HookPoint, HookRegistry};
use crate::plugins::tools::ToolRegistry;
use crate::providers::ToolCall;
use crate::tools::budget::ResultBudget;
use crate::tools::events::{DenySource, ToolEventSink};
use crate::tools::policy::{PolicyDecision, PolicyEngine};
use crate::tools::{ToolAnnotations, ToolContext, ToolError, ToolErrorCode, ToolResult};
use futures::future::join_all;
use serde_json::json;

/// Text fed to the PostToolCall hook and to the model for one result.
fn result_text(result: &ToolResult) -> String {
    match result {
        ToolResult::Ok { content, .. } => content.clone(),
        ToolResult::Err(error) => error.to_json().to_string(),
        ToolResult::Suspend(request) => request.summary.clone(),
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ExecutorConfig {
    /// Concurrent calls inside one parallel group.
    pub max_parallel: usize,
    /// Hard cap on calls accepted in one assistant turn.
    pub max_per_turn: u32,
    pub default_timeout_ms: u64,
    /// Retry a retryable failure once, for idempotent tools only.
    pub retry_idempotent_once: bool,
}

impl Default for ExecutorConfig {
    fn default() -> Self {
        Self {
            max_parallel: 4,
            max_per_turn: 32,
            default_timeout_ms: 60_000,
            retry_idempotent_once: true,
        }
    }
}

/// Ready-to-run grouping of one turn's calls.
pub struct ExecutionPlan {
    /// Groups run in order; calls inside a group run concurrently.
    pub groups: Vec<Vec<ToolCall>>,
    /// Calls beyond `max_per_turn`, answered with a structured error.
    pub rejected: Vec<(String, ToolError)>,
    /// Per-call annotations resolved at planning time.
    pub annotations: HashMap<String, ToolAnnotations>,
}

impl ExecutionPlan {
    pub fn call_count(&self) -> usize {
        self.groups.iter().map(Vec::len).sum()
    }
}

pub struct Executor {
    config: ExecutorConfig,
}

impl Default for Executor {
    fn default() -> Self {
        Self::new(ExecutorConfig::default())
    }
}

impl Executor {
    pub fn new(config: ExecutorConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> ExecutorConfig {
        self.config
    }

    /// Builds the execution plan: read-only tools share a group (bounded by
    /// `max_parallel`), everything else runs alone, in request order.
    pub async fn plan(&self, calls: Vec<ToolCall>, registry: &ToolRegistry) -> ExecutionPlan {
        let mut groups: Vec<Vec<ToolCall>> = Vec::new();
        let mut rejected = Vec::new();
        let mut annotations = HashMap::new();
        let mut accepted = 0u32;

        for call in calls {
            let ann = registry
                .annotations_for(&call.name)
                .await
                .unwrap_or_else(ToolAnnotations::undeclared);
            annotations.insert(call.id.clone(), ann.clone());
            if accepted >= self.config.max_per_turn {
                rejected.push((
                    call.id,
                    ToolError::new(
                        ToolErrorCode::Unavailable,
                        format!(
                            "more than {} tool calls in one turn",
                            self.config.max_per_turn
                        ),
                    )
                    .with_hint("split the work across turns"),
                ));
                continue;
            }
            accepted += 1;
            if !ann.parallelizable() {
                groups.push(vec![call]);
                continue;
            }
            let fits = groups.last().is_some_and(|group| {
                group.iter().all(|c| {
                    annotations
                        .get(&c.id)
                        .is_some_and(|ann| ann.parallelizable())
                }) && group.len() < self.config.max_parallel
            });
            if fits {
                groups.last_mut().expect("checked").push(call);
            } else {
                groups.push(vec![call]);
            }
        }
        ExecutionPlan {
            groups,
            rejected,
            annotations,
        }
    }

    /// Runs the plan in order (groups sequential, calls inside concurrent)
    /// and returns results in request order, keyed by tool_call_id.
    #[allow(clippy::too_many_arguments)]
    pub async fn run(
        &self,
        plan: ExecutionPlan,
        registry: &ToolRegistry,
        ctx: &ToolContext,
        policy: &PolicyEngine,
        budget: &ResultBudget,
        sink: &ToolEventSink,
        hooks: Option<&HookRegistry>,
    ) -> Vec<(String, ToolResult)> {
        let mut results: Vec<(String, ToolResult)> = Vec::new();
        for (call_id, error) in &plan.rejected {
            sink.result("", call_id, false, Some(error.code), 0, 0, false, &[]);
            results.push((call_id.clone(), ToolResult::Err(error.clone())));
        }
        for group in plan.groups {
            let outcomes = if group.len() == 1 {
                vec![
                    self.run_one(
                        group.into_iter().next().expect("single"),
                        &plan.annotations,
                        registry,
                        ctx,
                        policy,
                        budget,
                        sink,
                        hooks,
                    )
                    .await,
                ]
            } else {
                join_all(group.into_iter().map(|call| {
                    self.run_one(
                        call,
                        &plan.annotations,
                        registry,
                        ctx,
                        policy,
                        budget,
                        sink,
                        hooks,
                    )
                }))
                .await
            };
            results.extend(outcomes);
        }
        results
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_one(
        &self,
        call: ToolCall,
        annotations: &HashMap<String, ToolAnnotations>,
        registry: &ToolRegistry,
        ctx: &ToolContext,
        policy: &PolicyEngine,
        budget: &ResultBudget,
        sink: &ToolEventSink,
        hooks: Option<&HookRegistry>,
    ) -> (String, ToolResult) {
        let ann = annotations
            .get(&call.id)
            .cloned()
            .unwrap_or_else(ToolAnnotations::undeclared);
        sink.call(&call.name, &call.arguments, &ann, false);

        if let Some(hook_reg) = hooks {
            let payload = json!({ "tool": call.name, "arguments": call.arguments });
            let decision = hook_reg.run(HookPoint::PreToolCall, &payload).await;
            sink.publish(HookRegistry::audit_event(
                HookPoint::PreToolCall,
                &payload,
                &decision,
            ));
            if let HookDecision::Deny(reason) = decision {
                sink.denied(&call.name, &call.id, &reason, DenySource::Hook);
                let error = ToolError::permission_denied(reason)
                    .with_hint("the PreToolCall hook blocked this call");
                sink.result(
                    &call.name,
                    &call.id,
                    false,
                    Some(error.code),
                    0,
                    0,
                    false,
                    &[],
                );
                return (call.id, ToolResult::Err(error));
            }
        }

        match policy.decide(&call.name, &call.arguments, &ann).await {
            PolicyDecision::Allow => {}
            PolicyDecision::Transform { args, note } => {
                sink.call(&call.name, &args, &ann, false);
                let _ = note;
                return self
                    .execute_with_retry(
                        ToolCall {
                            id: call.id,
                            name: call.name,
                            arguments: args,
                        },
                        ann,
                        registry,
                        ctx,
                        budget,
                        sink,
                    )
                    .await;
            }
            PolicyDecision::Deny { reason, source } => {
                sink.denied(&call.name, &call.id, &reason, source);
                let error = ToolError::permission_denied(reason.clone()).with_hint(match source {
                    DenySource::Hook => "the hook policy blocked this call",
                    DenySource::Authorization => "ask the user for access to this path first",
                    DenySource::User => "the user declined this action",
                    DenySource::Policy => "the policy engine refused the call",
                });
                sink.result(
                    &call.name,
                    &call.id,
                    false,
                    Some(error.code),
                    0,
                    0,
                    false,
                    &[],
                );
                return (call.id, ToolResult::Err(error));
            }
        }
        let call_name = call.name.clone();
        let (id, result) = self
            .execute_with_retry(call, ann, registry, ctx, budget, sink)
            .await;
        if let Some(hook_reg) = hooks {
            let payload = json!({ "tool": call_name, "result": result_text(&result) });
            let decision = hook_reg.run(HookPoint::PostToolCall, &payload).await;
            sink.publish(HookRegistry::audit_event(
                HookPoint::PostToolCall,
                &payload,
                &decision,
            ));
        }
        (id, result)
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_with_retry(
        &self,
        call: ToolCall,
        ann: ToolAnnotations,
        registry: &ToolRegistry,
        ctx: &ToolContext,
        budget: &ResultBudget,
        sink: &ToolEventSink,
    ) -> (String, ToolResult) {
        let timeout_ms = ann.timeout_ms.unwrap_or(self.config.default_timeout_ms);
        let mut attempt = 0u32;
        loop {
            let started = Instant::now();
            let outcome = self.attempt(&call, timeout_ms, registry, ctx).await;
            let latency_ms = started.elapsed().as_millis() as u64;

            match outcome {
                Ok(ToolResult::Ok {
                    content,
                    structured,
                    artifacts,
                }) => {
                    let admitted = budget.admit(&call.name, &ann, content);
                    sink.result(
                        &call.name,
                        &call.id,
                        true,
                        None,
                        latency_ms,
                        admitted.text.chars().count(),
                        admitted.truncated,
                        &artifacts,
                    );
                    let mut final_artifacts = artifacts;
                    if let Some(artifact) = &admitted.artifact {
                        final_artifacts.push(artifact.clone());
                    }
                    return (
                        call.id,
                        ToolResult::Ok {
                            content: admitted.text,
                            structured,
                            artifacts: final_artifacts,
                        },
                    );
                }
                Ok(ToolResult::Suspend(request)) => {
                    sink.result(&call.name, &call.id, true, None, latency_ms, 0, false, &[]);
                    return (call.id, ToolResult::Suspend(request));
                }
                Ok(ToolResult::Err(error)) => {
                    if self.should_retry(attempt, &ann, &error) {
                        attempt += 1;
                        continue;
                    }
                    if error.code == ToolErrorCode::Timeout {
                        sink.timeout(&call.name, &call.id, timeout_ms);
                    } else {
                        sink.error(&call.name, &call.id, &error);
                    }
                    sink.result(
                        &call.name,
                        &call.id,
                        false,
                        Some(error.code),
                        latency_ms,
                        0,
                        false,
                        &[],
                    );
                    return (call.id, ToolResult::Err(error));
                }
                Err(error) => {
                    if self.should_retry(attempt, &ann, &error) {
                        attempt += 1;
                        continue;
                    }
                    if error.code == ToolErrorCode::Timeout {
                        sink.timeout(&call.name, &call.id, timeout_ms);
                    } else {
                        sink.error(&call.name, &call.id, &error);
                    }
                    sink.result(
                        &call.name,
                        &call.id,
                        false,
                        Some(error.code),
                        latency_ms,
                        0,
                        false,
                        &[],
                    );
                    return (call.id, ToolResult::Err(error));
                }
            }
        }
    }

    fn should_retry(&self, attempt: u32, ann: &ToolAnnotations, error: &ToolError) -> bool {
        self.config.retry_idempotent_once && attempt == 0 && ann.idempotent && error.retryable
    }

    async fn attempt(
        &self,
        call: &ToolCall,
        timeout_ms: u64,
        registry: &ToolRegistry,
        ctx: &ToolContext,
    ) -> Result<ToolResult, ToolError> {
        let budget = Duration::from_millis(timeout_ms);
        tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => Err(ToolError {
                code: ToolErrorCode::Unavailable,
                message: "cancelled".to_string(),
                retryable: false,
                hint: Some("the turn was cancelled".to_string()),
            }),
            outcome = tokio::time::timeout(budget, registry.call(&call.name, ctx, &call.arguments)) => {
                match outcome {
                    Ok(result) => Ok(result),
                    Err(_) => Err(ToolError::timeout(timeout_ms)),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use serde_json::json;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;

    use crate::providers::ToolDef;
    use crate::tools::{Tool, ToolContext};

    struct FakeTool {
        name: &'static str,
        ann: ToolAnnotations,
        delay_ms: u64,
        fail_next: AtomicU32,
        calls: AtomicU32,
    }

    impl FakeTool {
        fn new(name: &'static str, ann: ToolAnnotations) -> Arc<Self> {
            Arc::new(Self {
                name,
                ann,
                delay_ms: 0,
                fail_next: AtomicU32::new(0),
                calls: AtomicU32::new(0),
            })
        }
    }

    #[async_trait]
    impl Tool for FakeTool {
        fn def(&self) -> ToolDef {
            ToolDef::new(self.name, "fake", json!({"type": "object"}))
        }
        fn annotations(&self) -> Option<ToolAnnotations> {
            Some(self.ann.clone())
        }
        async fn call(&self, _ctx: &ToolContext, _args: &serde_json::Value) -> ToolResult {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(self.delay_ms)).await;
            }
            if self.fail_next.swap(0, Ordering::SeqCst) == 1 {
                return ToolResult::Err(ToolError {
                    code: ToolErrorCode::Unavailable,
                    message: "flaky".into(),
                    retryable: true,
                    hint: None,
                });
            }
            ToolResult::ok(format!("{} ok", self.name))
        }
    }

    fn call(id: &str, name: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: json!({}),
        }
    }

    async fn registry_of(tools: Vec<Arc<FakeTool>>) -> ToolRegistry {
        let registry = ToolRegistry::new();
        for tool in tools {
            registry.register(tool).await.unwrap();
        }
        registry
    }

    fn ctx() -> ToolContext {
        ToolContext::minimal("/tmp/executor.db")
    }

    #[tokio::test]
    async fn plan_groups_reads_and_serializes_writes() {
        let read = ToolAnnotations::declared(true, false, true, false);
        let write = ToolAnnotations::declared(false, true, false, false);
        let registry = registry_of(vec![
            FakeTool::new("read_a", read.clone()),
            FakeTool::new("read_b", read.clone()),
            FakeTool::new("write_a", write.clone()),
            FakeTool::new("read_c", read),
        ])
        .await;
        let planner = Executor::default();
        let plan = planner
            .plan(
                vec![
                    call("1", "read_a"),
                    call("2", "read_b"),
                    call("3", "write_a"),
                    call("4", "read_c"),
                ],
                &registry,
            )
            .await;
        let shape: Vec<Vec<String>> = plan
            .groups
            .iter()
            .map(|g| g.iter().map(|c| c.name.clone()).collect())
            .collect();
        assert_eq!(
            shape,
            vec![
                vec!["read_a".to_string(), "read_b".to_string()],
                vec!["write_a".to_string()],
                vec!["read_c".to_string()],
            ]
        );
    }

    #[tokio::test]
    async fn plan_rejects_calls_over_the_turn_cap() {
        let registry = ToolRegistry::new();
        let planner = Executor::new(ExecutorConfig {
            max_per_turn: 1,
            ..ExecutorConfig::default()
        });
        let plan = planner
            .plan(vec![call("1", "a"), call("2", "b")], &registry)
            .await;
        assert_eq!(plan.call_count(), 1);
        assert_eq!(plan.rejected.len(), 1);
        assert_eq!(plan.rejected[0].0, "2");
    }

    #[tokio::test]
    async fn run_returns_ok_and_budgeted_text() {
        let registry = registry_of(vec![FakeTool::new(
            "read_a",
            ToolAnnotations::declared(true, false, true, false),
        )])
        .await;
        let plan = Executor::default()
            .plan(vec![call("1", "read_a")], &registry)
            .await;
        let results = Executor::default()
            .run(
                plan,
                &registry,
                &ctx(),
                &PolicyEngine::new(),
                &ResultBudget::passthrough(),
                &ToolEventSink::without_bus(),
                None,
            )
            .await;
        match &results[0].1 {
            ToolResult::Ok { content, .. } => assert!(content.contains("read_a ok")),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[tokio::test]
    async fn timeout_becomes_a_structured_error() {
        let mut tool = FakeTool::new(
            "slow",
            ToolAnnotations::declared(true, false, true, false).with_timeout(5),
        );
        Arc::get_mut(&mut tool).unwrap().delay_ms = 80;
        let registry = registry_of(vec![tool]).await;
        let plan = Executor::default()
            .plan(vec![call("1", "slow")], &registry)
            .await;
        let results = Executor::default()
            .run(
                plan,
                &registry,
                &ctx(),
                &PolicyEngine::new(),
                &ResultBudget::passthrough(),
                &ToolEventSink::without_bus(),
                None,
            )
            .await;
        match &results[0].1 {
            ToolResult::Err(error) => assert_eq!(error.code, ToolErrorCode::Timeout),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[tokio::test]
    async fn idempotent_tools_retry_once() {
        let mut tool = FakeTool::new("flaky", ToolAnnotations::declared(true, false, true, false));
        Arc::get_mut(&mut tool)
            .unwrap()
            .fail_next
            .store(1, Ordering::SeqCst);
        let registry = registry_of(vec![tool]).await;
        let plan = Executor::default()
            .plan(vec![call("1", "flaky")], &registry)
            .await;
        let results = Executor::default()
            .run(
                plan,
                &registry,
                &ctx(),
                &PolicyEngine::new(),
                &ResultBudget::passthrough(),
                &ToolEventSink::without_bus(),
                None,
            )
            .await;
        assert!(matches!(results[0].1, ToolResult::Ok { .. }));
    }
}
