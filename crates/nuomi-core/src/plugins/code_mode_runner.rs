//! Sandbox adapter for code mode (ADR-0046).
//!
//! Submits the generated source as a \u0060run_code\u0060 task, polls until terminal,
//! and returns stdout/stderr. The bridge URL/token are embedded in the source
//! by \u0060tools::codegen\u0060, so the sandbox needs loopback reachability to the
//! kernel — ADR-0046 prerequisite 2. Until the executor can express
//! "loopback only", enabling this adapter is an explicit opt-in
//! (\u0060tools.codegen_enabled\u0060) and the task declares full network access.

use std::time::{Duration, Instant};

use async_trait::async_trait;

use crate::plugins::sandbox::SandboxService;
use crate::sandbox::types::{
    SandboxLimits, SandboxProfile, SandboxTaskSpec, SandboxTaskStatus, SandboxTaskType,
};
use crate::tools::code_mode::{CodeModeRequest, CodeRunOutput, CodeRunner};
use crate::tools::{ToolError, ToolErrorCode};

const POLL_INTERVAL: Duration = Duration::from_millis(50);

pub struct SandboxCodeRunner {
    service: SandboxService,
    runtime: String,
}

impl SandboxCodeRunner {
    pub fn new(service: SandboxService, runtime: impl Into<String>) -> Self {
        Self {
            service,
            runtime: runtime.into(),
        }
    }
}

#[async_trait]
impl CodeRunner for SandboxCodeRunner {
    async fn run(&self, request: CodeModeRequest) -> Result<CodeRunOutput, ToolError> {
        let runtimes = self.service.runtimes();
        if !runtimes.iter().any(|runtime| runtime.id == self.runtime) {
            return Err(ToolError::new(
                ToolErrorCode::Unavailable,
                format!("sandbox runtime '{}' is not available", self.runtime),
            )
            .with_hint("install the Python runtime in the sandbox"));
        }
        let timeout_secs = (request.timeout_ms / 1_000).max(1);
        let spec = SandboxTaskSpec {
            task_type: SandboxTaskType::RunCode,
            submitter: "code_mode".to_string(),
            runtime: self.runtime.clone(),
            source: request.source,
            authorized_dirs: Vec::new(),
            app_temp_dirs: Vec::new(),
            profile: SandboxProfile::Light,
            limits: SandboxLimits {
                timeout_secs,
                cpu_percent: None,
                memory_mb: Some(512),
                // ADR-0046: the sandbox must reach the kernel's loopback
                // bridge. Executors that cannot scope this to loopback must
                // stay disabled (see module docs).
                network_enabled: true,
            },
        };
        let task = self
            .service
            .submit(spec)
            .await
            .map_err(|error| sandbox_error("submit", error))?;
        let deadline = Instant::now() + Duration::from_millis(request.timeout_ms);
        loop {
            let record = self
                .service
                .step_task(&task.id)
                .await
                .map_err(|error| sandbox_error("poll", error))?;
            if record.status.is_terminal() {
                let exit_ok = record.status == SandboxTaskStatus::Succeeded;
                return Ok(CodeRunOutput {
                    stdout: record.stdout,
                    stderr: record.stderr,
                    exit_ok,
                });
            }
            if Instant::now() >= deadline {
                let _ = self.service.cancel_task(&task.id).await;
                return Err(ToolError::timeout(request.timeout_ms));
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }
}

fn sandbox_error(phase: &str, error: crate::sandbox::types::SandboxError) -> ToolError {
    ToolError::new(
        ToolErrorCode::Unavailable,
        format!("sandbox {phase} failed: {error}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::fake::FakeSandboxExecutor;
    use crate::sandbox::task_manager::SandboxTaskManager;
    use std::sync::Arc;

    fn service(db_path: &str) -> SandboxService {
        let db = crate::store::Db::open(db_path).unwrap();
        crate::store::migrations::run(&db.0).unwrap();
        crate::store::repos::workspaces::insert(
            &db.0,
            &crate::store::repos::workspaces::WorkspaceEntry {
                id: "w1".into(),
                root_path: "/tmp".into(),
                color_tag: "paper-yellow".into(),
                created_at: 1,
                is_active: true,
                is_pinned: false,
                name: None,
            },
        )
        .unwrap();
        let manager = Arc::new(SandboxTaskManager::new(
            Arc::new(FakeSandboxExecutor::new()),
        ));
        SandboxService::new(db_path, manager)
    }

    #[tokio::test]
    async fn submits_polls_and_returns_sandbox_output() {
        let tmp = tempfile::tempdir().unwrap();
        let runner = SandboxCodeRunner::new(
            service(&tmp.path().join("s.db").to_string_lossy()),
            "python",
        );
        let request = CodeModeRequest {
            source: "print('hello')".into(),
            bridge: crate::tools::code_mode::BridgeInfo {
                url: "http://127.0.0.1:1/tool".into(),
                token: "t".into(),
            },
            timeout_ms: 5_000,
        };
        let output = runner.run(request).await.unwrap();
        assert_eq!(output.stdout, "hello\n");
        assert!(output.exit_ok);
    }

    #[tokio::test]
    async fn unknown_runtime_fails_closed() {
        let tmp = tempfile::tempdir().unwrap();
        let runner =
            SandboxCodeRunner::new(service(&tmp.path().join("s.db").to_string_lossy()), "ruby");
        let request = CodeModeRequest {
            source: "x".into(),
            bridge: crate::tools::code_mode::BridgeInfo {
                url: "http://127.0.0.1:1/tool".into(),
                token: "t".into(),
            },
            timeout_ms: 1_000,
        };
        let error = runner.run(request).await.unwrap_err();
        assert_eq!(error.code, ToolErrorCode::Unavailable);
    }
}
