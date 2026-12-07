//! Harness components implemented as plugins (SPEC D9):
//! Loop Engine (ReAct), SystemPrompt, Memory, Hook, MCP, Approval Gate,
//! Sandbox (ADR-0022).

pub mod agent_task_tools;
pub mod approval_gate;
pub mod hooks;
pub mod loop_engine;
pub mod mcp;
pub mod memory;
pub mod memory_decide;
pub mod sandbox;
pub mod sdk_builtin;
pub mod system_prompt;
pub mod tools;

pub use approval_gate::{
    execute_with_gate, read_sensitive_tools, resolve_approval, set_sensitive_tools, ApprovalGate,
    GateDecision, SensitiveToolPolicy, SENSITIVE_TOOLS_MARKER,
};
pub use hooks::{HookDecision, HookPoint, HookRegistry, HooksPlugin};
pub use loop_engine::{
    DeltaCallback, LoopConfig, LoopEngine, LoopRunResult, TurnHook, TurnOverride,
};
pub use memory::{MemoryPlugin, MemoryService};
pub mod code_mode_runner;
pub use sandbox::{SandboxPlugin, SandboxService, DEFAULT_POLL_INTERVAL};
pub use sdk_builtin::BuiltinLanguagePlugin;
pub use system_prompt::{SystemPromptPlugin, SystemPromptService};
pub use tools::{Tool, ToolRegistry, ToolsPlugin};
