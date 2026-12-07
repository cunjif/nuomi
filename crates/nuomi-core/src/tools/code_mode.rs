//! Code mode (ADR-0045 T3.2 / ADR-0046 MVP).
//!
//! The model writes Python that calls generated tool stubs. The code runs in
//! a runner (sandbox adapter); every stub call comes back to the kernel over
//! a one-task loopback bridge, where the normal policy -> executor -> budget
//! -> safety chain applies. The bridge never exposes secrets or the DB.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::plugins::tools::ToolRegistry;
use crate::providers::ToolDef;
use crate::tools::budget::ResultBudget;
use crate::tools::codegen::python_module_with_bridge;
use crate::tools::events::ToolEventSink;
use crate::tools::policy::{denial_error, PolicyDecision, PolicyEngine};
use crate::tools::{Tool, ToolAnnotations, ToolContext, ToolError, ToolErrorCode, ToolResult};

/// Per-task call ceiling (ADR-0046 §4).
pub const MAX_BRIDGE_CALLS: u32 = 64;
/// Request body ceiling.
pub const MAX_BRIDGE_LINE: usize = 64 * 1024;
/// Default code-mode wall clock.
pub const DEFAULT_CODE_TIMEOUT_MS: u64 = 120_000;

/// Where the runner should send tool calls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeInfo {
    pub url: String,
    pub token: String,
}

/// One code-mode execution request handed to a sandbox adapter.
#[derive(Debug, Clone)]
pub struct CodeModeRequest {
    /// Generated stubs followed by the model's code.
    pub source: String,
    pub bridge: BridgeInfo,
    pub timeout_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeRunOutput {
    pub stdout: String,
    pub stderr: String,
    pub exit_ok: bool,
}

/// Sandbox adapter. Implementations MUST confine the process and allow only
/// loopback egress for the bridge (ADR-0046 §1); they must not expose keys.
#[async_trait]
pub trait CodeRunner: Send + Sync {
    async fn run(&self, request: CodeModeRequest) -> Result<CodeRunOutput, ToolError>;
}

/// Executes one bridge tool call.
#[async_trait]
pub trait ToolDispatcher: Send + Sync {
    async fn dispatch(&self, tool: &str, arguments: serde_json::Value)
        -> Result<String, ToolError>;
}

/// Registry-backed dispatcher with the per-task quota.
pub struct RegistryDispatcher {
    registry: Arc<ToolRegistry>,
    ctx: ToolContext,
    policy: PolicyEngine,
    budget: ResultBudget,
    sink: ToolEventSink,
    calls: AtomicU32,
}

impl RegistryDispatcher {
    pub fn new(
        registry: Arc<ToolRegistry>,
        ctx: ToolContext,
        policy: PolicyEngine,
        budget: ResultBudget,
        sink: ToolEventSink,
    ) -> Self {
        Self {
            registry,
            ctx,
            policy,
            budget,
            sink,
            calls: AtomicU32::new(0),
        }
    }

    pub fn reset(&self) {
        self.calls.store(0, Ordering::SeqCst);
    }
}

#[async_trait]
impl ToolDispatcher for RegistryDispatcher {
    async fn dispatch(
        &self,
        tool: &str,
        arguments: serde_json::Value,
    ) -> Result<String, ToolError> {
        let used = self.calls.fetch_add(1, Ordering::SeqCst);
        if used >= MAX_BRIDGE_CALLS {
            return Err(ToolError::new(
                ToolErrorCode::Unavailable,
                format!("code mode exceeds {MAX_BRIDGE_CALLS} tool calls"),
            ));
        }
        let Some(_) = self.registry.get(tool).await else {
            return Err(ToolError::new(
                ToolErrorCode::NotFound,
                format!("tool '{tool}' is not available in code mode"),
            ));
        };
        let annotations = self
            .registry
            .annotations_for(tool)
            .await
            .unwrap_or_else(ToolAnnotations::undeclared);
        match self.policy.decide(tool, &arguments, &annotations).await {
            PolicyDecision::Allow => {}
            PolicyDecision::Transform { args, note } => {
                let _ = note;
                return Err(ToolError::invalid_arguments(format!(
                    "code mode does not support argument rewriting ({args})"
                )));
            }
            PolicyDecision::Deny { reason, source } => {
                return Err(denial_error(&reason, source));
            }
        }
        self.sink.call(tool, &arguments, &annotations, false);
        let started = std::time::Instant::now();
        match self.registry.call(tool, &self.ctx, &arguments).await {
            ToolResult::Ok { content, .. } => {
                let admitted = self.budget.admit(tool, &annotations, content);
                let guarded =
                    crate::tools::safety::guard_result(tool, &annotations, &admitted.text);
                self.sink.result(
                    tool,
                    "bridge",
                    true,
                    None,
                    started.elapsed().as_millis() as u64,
                    guarded.chars().count(),
                    admitted.truncated,
                    &[],
                );
                Ok(guarded)
            }
            ToolResult::Err(error) => {
                self.sink.result(
                    tool,
                    "bridge",
                    false,
                    Some(error.code),
                    started.elapsed().as_millis() as u64,
                    0,
                    false,
                    &[],
                );
                Err(error)
            }
            ToolResult::Suspend(request) => Err(ToolError::permission_denied(request.summary)),
        }
    }
}

#[derive(Debug, Deserialize)]
struct BridgeRequest {
    token: String,
    id: String,
    tool: String,
    #[serde(default)]
    arguments: serde_json::Value,
}

#[derive(Debug, Serialize)]
struct BridgeResponse {
    id: String,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<serde_json::Value>,
}

/// Loopback JSON-lines bridge (ADR-0046). One task, one token, one port.
pub struct BridgeServer {
    info: BridgeInfo,
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl BridgeServer {
    pub async fn start(
        dispatcher: Arc<dyn ToolDispatcher>,
        token: String,
    ) -> Result<Self, ToolError> {
        let listener = TcpListener::bind("127.0.0.1:0").await.map_err(|error| {
            ToolError::new(
                ToolErrorCode::Unavailable,
                format!("bridge bind failed: {error}"),
            )
        })?;
        let addr = listener.local_addr().map_err(|error| {
            ToolError::new(
                ToolErrorCode::Unavailable,
                format!("bridge address failed: {error}"),
            )
        })?;
        let cancel = CancellationToken::new();
        let shutdown = cancel.clone();
        let expected = token.clone();
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { break };
                        let dispatcher = Arc::clone(&dispatcher);
                        let expected = expected.clone();
                        tokio::spawn(async move {
                            handle_connection(stream, dispatcher, expected).await;
                        });
                    }
                }
            }
        });
        Ok(Self {
            info: BridgeInfo {
                url: format!("http://{addr}/tool"),
                token,
            },
            cancel,
            task,
        })
    }

    pub fn info(&self) -> &BridgeInfo {
        &self.info
    }

    pub async fn shutdown(self) {
        self.cancel.cancel();
        let _ = self.task.await;
    }
}

async fn handle_connection(
    stream: tokio::net::TcpStream,
    dispatcher: Arc<dyn ToolDispatcher>,
    expected: String,
) {
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line).await {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => break,
        }
        if line.len() > MAX_BRIDGE_LINE {
            let _ = writer
                .write_all(
                    b"{\"id\":\"?\",\"ok\":false,\"error\":{\"code\":\"invalid_arguments\"}}\n",
                )
                .await;
            break;
        }
        let request: BridgeRequest = match serde_json::from_str(line.trim()) {
            Ok(request) => request,
            Err(error) => {
                let body = serde_json::json!({
                    "id": "?",
                    "ok": false,
                    "error": { "code": "invalid_arguments", "message": error.to_string() }
                });
                let _ = writer.write_all(format!("{body}\n").as_bytes()).await;
                continue;
            }
        };
        if request.token != expected {
            let body = serde_json::json!({
                "id": request.id,
                "ok": false,
                "error": { "code": "permission_denied", "message": "invalid bridge token" }
            });
            let _ = writer.write_all(format!("{body}\n").as_bytes()).await;
            continue;
        }
        let response = match dispatcher.dispatch(&request.tool, request.arguments).await {
            Ok(content) => BridgeResponse {
                id: request.id,
                ok: true,
                content: Some(content),
                error: None,
            },
            Err(error) => BridgeResponse {
                id: request.id,
                ok: false,
                content: None,
                error: Some(
                    error
                        .to_json()
                        .get("error")
                        .cloned()
                        .unwrap_or_else(|| error.to_json()),
                ),
            },
        };
        let body = serde_json::to_string(&response)
            .unwrap_or_else(|_| "{\"id\":\"?\",\"ok\":false}".to_string());
        let _ = writer.write_all(format!("{body}\n").as_bytes()).await;
    }
}

/// \u0060run_code\u0060 tool: starts the bridge, asks the runner to execute, tears down.
pub struct CodeModeTool {
    /// Weak to avoid a registry -> tool -> registry reference cycle.
    registry: std::sync::Weak<ToolRegistry>,
    runner: Arc<dyn CodeRunner>,
    allowlist: Vec<String>,
}

impl CodeModeTool {
    pub fn new(
        registry: &Arc<ToolRegistry>,
        runner: Arc<dyn CodeRunner>,
        allowlist: Vec<String>,
    ) -> Self {
        Self {
            registry: Arc::downgrade(registry),
            runner,
            allowlist,
        }
    }
}

#[async_trait]
impl Tool for CodeModeTool {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "run_code".to_string(),
            description: "Run Python that calls the tool stubs (fan-out/aggregate/retrieve). Tool calls are authorized and audited exactly like direct calls.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "code": { "type": "string", "description": "Python using the generated async tool functions." }
                },
                "required": ["code"]
            }),
            reproducible: false,
        }
    }

    fn annotations(&self) -> Option<ToolAnnotations> {
        Some(
            ToolAnnotations::declared(false, true, false, false)
                .with_timeout(DEFAULT_CODE_TIMEOUT_MS),
        )
    }

    async fn call(&self, ctx: &ToolContext, arguments: &serde_json::Value) -> ToolResult {
        let Some(code) = arguments.get("code").and_then(|value| value.as_str()) else {
            return ToolResult::Err(ToolError::invalid_arguments("missing 'code'"));
        };
        let Some(registry) = self.registry.upgrade() else {
            return ToolResult::Err(ToolError::new(
                ToolErrorCode::Unavailable,
                "tool registry is no longer available",
            ));
        };
        let defs = registry.defs_for(&self.allowlist).await;
        let dispatcher = Arc::new(RegistryDispatcher::new(
            Arc::clone(&registry),
            ctx.clone(),
            PolicyEngine::new(),
            ResultBudget::passthrough(),
            ToolEventSink::new(ctx.bus.clone()),
        ));
        let token = uuid::Uuid::now_v7().to_string();
        let bridge = match BridgeServer::start(dispatcher, token).await {
            Ok(bridge) => bridge,
            Err(error) => return ToolResult::Err(error),
        };
        let source = format!(
            "{}\n{}",
            python_module_with_bridge(&defs, Some((&bridge.info().url, &bridge.info().token))),
            code
        );
        let request = CodeModeRequest {
            source,
            bridge: bridge.info().clone(),
            timeout_ms: DEFAULT_CODE_TIMEOUT_MS,
        };
        let outcome = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => Err(ToolError::new(ToolErrorCode::Unavailable, "cancelled")),
            result = tokio::time::timeout(Duration::from_millis(DEFAULT_CODE_TIMEOUT_MS), self.runner.run(request)) => {
                match result {
                    Ok(result) => result,
                    Err(_) => Err(ToolError::timeout(DEFAULT_CODE_TIMEOUT_MS)),
                }
            }
        };
        bridge.shutdown().await;
        match outcome {
            Ok(output) => ToolResult::Ok {
                content: if output.stderr.is_empty() {
                    output.stdout
                } else {
                    format!("{}\n[stderr]\n{}", output.stdout, output.stderr)
                },
                structured: Some(serde_json::json!({ "exit_ok": output.exit_ok })),
                artifacts: Vec::new(),
            },
            Err(error) => ToolResult::Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FixedDispatcher;

    #[async_trait]
    impl ToolDispatcher for FixedDispatcher {
        async fn dispatch(
            &self,
            tool: &str,
            arguments: serde_json::Value,
        ) -> Result<String, ToolError> {
            Ok(format!("{tool}:{arguments}"))
        }
    }

    async fn send(url: &str, token: &str, id: &str) -> serde_json::Value {
        let addr = url
            .trim_start_matches("http://")
            .trim_end_matches("/tool")
            .to_string();
        let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (reader, mut writer) = stream.into_split();
        let body = serde_json::json!({
            "token": token,
            "id": id,
            "tool": "echo",
            "arguments": {"x": 1}
        });
        writer
            .write_all(format!("{body}\n").as_bytes())
            .await
            .unwrap();
        let mut reader = BufReader::new(reader);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        serde_json::from_str(line.trim()).unwrap()
    }

    #[tokio::test]
    async fn bridge_dispatches_and_rejects_bad_tokens() {
        let bridge = BridgeServer::start(Arc::new(FixedDispatcher), "tok".into())
            .await
            .unwrap();
        let url = bridge.info().url.clone();
        let ok = send(&url, "tok", "1").await;
        assert_eq!(ok["ok"], true);
        assert!(ok["content"].as_str().unwrap().starts_with("echo:"));
        let denied = send(&url, "wrong", "2").await;
        assert_eq!(denied["ok"], false);
        assert_eq!(denied["error"]["code"], "permission_denied");
        bridge.shutdown().await;
    }

    struct EchoRunner;

    #[async_trait]
    impl CodeRunner for EchoRunner {
        async fn run(&self, request: CodeModeRequest) -> Result<CodeRunOutput, ToolError> {
            assert!(request.source.contains("async def echo"));
            let response = send(&request.bridge.url, &request.bridge.token, "c1").await;
            Ok(CodeRunOutput {
                stdout: response["content"].as_str().unwrap_or_default().to_string(),
                stderr: String::new(),
                exit_ok: true,
            })
        }
    }

    struct EchoTool;

    #[async_trait]
    impl Tool for EchoTool {
        fn def(&self) -> ToolDef {
            ToolDef::new("echo", "echoes", serde_json::json!({"type": "object"}))
        }
        async fn execute(&self, args: &serde_json::Value) -> Result<String, HarnessLikeError> {
            Ok(args.to_string())
        }
    }

    type HarnessLikeError = crate::harness::HarnessError;

    #[tokio::test]
    async fn run_code_executes_through_the_bridge() {
        let registry = Arc::new(ToolRegistry::new());
        registry.register(Arc::new(EchoTool)).await.unwrap();
        let tool = CodeModeTool::new(&registry, Arc::new(EchoRunner), Vec::new());
        let result = tool
            .call(
                &ToolContext::minimal("/tmp/code-mode.db"),
                &serde_json::json!({ "code": "print('ok')" }),
            )
            .await;
        match result {
            ToolResult::Ok { content, .. } => assert_eq!(content, "{\"x\":1}"),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn annotations_require_approval() {
        let registry = Arc::new(ToolRegistry::new());
        let tool = CodeModeTool::new(&registry, Arc::new(EchoRunner), Vec::new());
        assert!(tool.annotations().unwrap().needs_approval());
    }
}
