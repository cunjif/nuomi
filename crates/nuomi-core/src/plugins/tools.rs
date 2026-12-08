//! Tool registry: the set of tools an agent may call.

use async_trait::async_trait;
use std::collections::BTreeMap;
use std::sync::Arc;

use crate::providers::ToolDef;

use super::super::harness::HarnessError;

/// The unified tool contract lives in `crate::tools` (ADR-0045); this
/// re-export keeps every existing `use crate::plugins::tools::Tool` working
/// during the migration.
pub use crate::tools::{
    ArtifactRef, SuspendRequest, Tool, ToolAnnotations, ToolContext, ToolDescriptor, ToolError,
    ToolErrorCode, ToolResult,
};

/// Outcome of a tool execution in the loop engine — either a plain
/// result string (fed back to the model) or a suspend request that
/// pauses the loop pending async confirmation.
#[derive(Debug)]
pub enum ToolOutcome {
    /// Normal result — fed back to the model, loop continues.
    Result(String),
    /// Suspend — publish event, pause loop, wait for async confirmation.
    Suspend(SuspendRequest),
}

/// Registry shared via the plugin Context.
#[derive(Default)]
pub struct ToolRegistry {
    tools: tokio::sync::RwLock<BTreeMap<String, Arc<dyn Tool>>>,
    /// ADR-0045 Q8: reject first-party tools that do not declare annotations.
    /// Off during the migration, flipped on once every builtin is annotated.
    annotations_strict: std::sync::atomic::AtomicBool,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Enables/disables the annotation requirement (ADR-0045 Q8).
    pub fn set_annotations_strict(&self, strict: bool) {
        self.annotations_strict
            .store(strict, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn annotations_strict(&self) -> bool {
        self.annotations_strict
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub async fn register(&self, tool: Arc<dyn Tool>) -> Result<(), HarnessError> {
        let name = tool.def().name.clone();
        if self.annotations_strict() && tool.annotations().is_none() {
            return Err(HarnessError::PluginFailed {
                plugin: format!("tool#{name}"),
                phase: "annotations",
                message: "tool must declare ToolAnnotations (ADR-0045 Q8)".to_string(),
            });
        }
        let mut tools = self.tools.write().await;
        if tools.contains_key(&name) {
            return Err(HarnessError::DuplicateService {
                name: format!("tool#{name}"),
                owner: "registry".into(),
            });
        }
        tools.insert(name, tool);
        Ok(())
    }

    pub async fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.read().await.get(name).cloned()
    }

    /// Returns true if the named tool declares `suspend_on_call`.
    pub async fn is_suspend_tool(&self, name: &str) -> bool {
        self.tools
            .read()
            .await
            .get(name)
            .map(|t| t.suspend_on_call())
            .unwrap_or(false)
    }

    /// Full descriptor (annotations included) for one tool.
    pub async fn descriptor(&self, name: &str) -> Option<ToolDescriptor> {
        self.tools
            .read()
            .await
            .get(name)
            .map(|tool| tool.descriptor())
    }

    /// Annotations for one tool; undeclared tools get `None`.
    pub async fn annotations_for(&self, name: &str) -> Option<ToolAnnotations> {
        self.tools
            .read()
            .await
            .get(name)
            .and_then(|t| t.annotations())
    }

    /// Context-aware execution (ADR-0045 P0). Unlike the legacy
    /// `execute_in_run`, this path never routes through the exchange journal;
    /// the caller is responsible for policy and budgeting.
    pub async fn call(
        &self,
        name: &str,
        ctx: &ToolContext,
        arguments: &serde_json::Value,
    ) -> ToolResult {
        match self.get(name).await {
            Some(tool) => tool.call(ctx, arguments).await,
            None => ToolResult::Err(ToolError::new(
                ToolErrorCode::NotFound,
                format!("tool '{name}' is not registered"),
            )),
        }
    }

    /// Full descriptors (annotations included), filtered by allowlist.
    pub async fn descriptors_for(&self, allowlist: &[String]) -> Vec<ToolDescriptor> {
        let tools = self.tools.read().await;
        tools
            .values()
            .filter(|t| allowlist.is_empty() || allowlist.iter().any(|a| *a == t.def().name))
            .map(|t| t.descriptor())
            .collect()
    }

    /// Tool definitions, optionally filtered by a role allowlist
    /// (empty allowlist = unrestricted).
    pub async fn defs_for(&self, allowlist: &[String]) -> Vec<ToolDef> {
        let tools = self.tools.read().await;
        tools
            .values()
            .filter(|t| allowlist.is_empty() || allowlist.iter().any(|a| *a == t.def().name))
            .map(|t| t.def())
            .collect()
    }

    /// Executes a tool by name with JSON arguments (legacy path).
    pub async fn execute(
        &self,
        name: &str,
        arguments: &serde_json::Value,
    ) -> Result<String, HarnessError> {
        let tool = self
            .get(name)
            .await
            .ok_or_else(|| HarnessError::PluginNotFound(format!("tool#{name}")))?;
        tool.execute(arguments).await
    }

    /// Returns all registered tool handles, in registration order. Used by
    /// the kernel to fork a per-session registry that adds session-scoped
    /// tools (ADR-0030 agent task dispatch) on top of the shared set.
    pub async fn snapshot_tools(&self) -> Vec<Arc<dyn Tool>> {
        self.tools.read().await.values().cloned().collect()
    }
}

/// The plugin wrapper registering the shared registry into the Context
/// (mirrors `HooksPlugin`), so a real `Kernel` boot can produce the tool
/// service instead of the facade hand-wiring it.
pub struct ToolsPlugin {
    registry: Arc<ToolRegistry>,
}

impl ToolsPlugin {
    pub fn new(registry: Arc<ToolRegistry>) -> Self {
        Self { registry }
    }
}

impl Default for ToolsPlugin {
    fn default() -> Self {
        Self::new(Arc::new(ToolRegistry::new()))
    }
}

#[async_trait]
impl crate::harness::Plugin for ToolsPlugin {
    fn id(&self) -> &str {
        "tools"
    }

    async fn init(&self, ctx: &crate::harness::Context) -> Result<(), HarnessError> {
        ctx.register_service("tools", "tools", self.registry.clone())
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Echo;

    #[async_trait]
    impl Tool for Echo {
        fn def(&self) -> ToolDef {
            ToolDef {
                name: "echo".into(),
                description: "echoes".into(),
                parameters: json!({}),
                reproducible: false,
            }
        }
        async fn execute(&self, args: &serde_json::Value) -> Result<String, HarnessError> {
            Ok(args.to_string())
        }
    }

    #[tokio::test]
    async fn register_execute_and_allowlist() {
        let reg = ToolRegistry::new();
        reg.register(Arc::new(Echo)).await.unwrap();
        assert!(reg.register(Arc::new(Echo)).await.is_err());
        assert_eq!(
            reg.execute("echo", &json!({ "x": 1 })).await.unwrap(),
            r#"{"x":1}"#
        );
        assert!(reg.execute("missing", &json!({})).await.is_err());
        assert_eq!(reg.defs_for(&[]).await.len(), 1);
        assert_eq!(reg.defs_for(&["other".to_string()]).await.len(), 0);
        assert_eq!(reg.defs_for(&["echo".to_string()]).await.len(), 1);
    }

    struct Bare;

    #[async_trait]
    impl Tool for Bare {
        fn def(&self) -> ToolDef {
            ToolDef {
                name: "bare".into(),
                description: "no annotations".into(),
                parameters: json!({}),
                reproducible: false,
            }
        }
        async fn execute(&self, _args: &serde_json::Value) -> Result<String, HarnessError> {
            Ok(String::new())
        }
    }

    struct Conservative;

    #[async_trait]
    impl Tool for Conservative {
        fn def(&self) -> ToolDef {
            ToolDef {
                name: "conservative".into(),
                description: "visible default".into(),
                parameters: json!({}),
                reproducible: false,
            }
        }
        fn annotations(&self) -> Option<ToolAnnotations> {
            Some(ToolAnnotations::undeclared())
        }
        async fn execute(&self, _args: &serde_json::Value) -> Result<String, HarnessError> {
            Ok(String::new())
        }
    }

    #[tokio::test]
    async fn strict_annotations_reject_undeclared_and_accept_the_visible_default() {
        let reg = ToolRegistry::new();
        reg.set_annotations_strict(true);
        assert!(reg.register(Arc::new(Bare)).await.is_err());
        assert!(reg.register(Arc::new(Conservative)).await.is_ok());
    }
}
