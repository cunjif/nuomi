//! Third-party plugin side-loading (ADR 0009).
//!
//! A side-loaded plugin is an external process speaking NPP (JSON-RPC 2.0 /
//! ndjson over stdio) declared by a `plugin.toml` manifest. It is wrapped in
//! [`SideloadedPlugin`], which implements the in-process [`Plugin`] trait so
//! built-in and third-party plugins share one lifecycle on the [`Kernel`].
//!
//! Hard rule: side-load failures are never fatal ([`Tolerant`] + `BootReport`).

pub mod install;
pub mod loader;
pub mod manifest;
pub mod process;
pub mod protocol;
pub mod report;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::io::BufReader;
use tokio::process::{ChildStdin, ChildStdout};
use tokio::sync::Mutex;

use super::config_bridge::{ConfigBridgeRegistry, ConfigRpc};
use super::editor_bridge::{EditorBridgeRegistry, EditorRpc};
use super::{Context, HarnessError, Plugin};
use crate::lsp::types::LspServerConfig;
use crate::plugins::hooks::{HookDecision, HookRegistry};
use crate::plugins::tools::{Tool, ToolRegistry};
use crate::providers::ToolDef;
use crate::sdk::{
    BuildConfig, LanguageDetector, LspContribution, RuntimeConfig, SdkEntry, SdkRegistry, SdkSource,
};

pub use install::{install_into, uninstall_from, user_plugins_dir, InstallError};
pub use loader::{apply_to_report, scan, LoadOutcome, SourceKind};
pub use manifest::{Permissions, PluginManifest};
pub use process::StderrTail;
pub use protocol::NPP_API_VERSION;
pub use report::BootReport;

use manifest::HookPointSpec;
use process::PluginProcess;
use protocol::NppConnection;

/// Concrete connection over a plugin child process's piped stdio.
type ChildNpp = NppConnection<BufReader<ChildStdout>, ChildStdin>;

/// Handshake/init budget: a plugin that does not answer within this window
/// lands in the boot report as failed and boot continues.
const INIT_TIMEOUT: Duration = Duration::from_secs(5);
/// Hook verdict budget; timeout ⇒ allow (hooks must not block the run).
const HOOK_TIMEOUT: Duration = Duration::from_secs(5);
/// Grace for the `shutdown` handshake before the process is killed.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
/// ADR-0039: idle scan cadence for lazily-activated plugins.
const IDLE_TICK: Duration = Duration::from_secs(60);
/// ADR-0039: unload a lazy plugin's process after this much inactivity.
const IDLE_TIMEOUT_MS: i64 = 300_000;

fn plugin_err(plugin: &str, phase: &'static str, message: impl Into<String>) -> HarnessError {
    HarnessError::PluginFailed {
        plugin: plugin.to_string(),
        phase,
        message: message.into(),
    }
}

/// Restartable NPP connection holder (ADR-0039).
///
/// Eager plugins start it once at init and keep the process resident. Lazy
/// plugins start it on first use (`conn`/`request`) and are unloaded by the
/// idle supervisor; the next request respawns. The spawn/teardown is
/// serialized by the state mutex, so concurrent first-triggers spawn exactly
/// one process.
pub struct PluginHandle {
    plugin_id: String,
    argv: Vec<PathBuf>,
    dir: PathBuf,
    state: Mutex<Option<Running>>,
    /// `now_ms()` of the last request round-trip (0 = never used).
    last_activity_ms: AtomicI64,
    closed: AtomicBool,
}

struct Running {
    process: PluginProcess,
    conn: Arc<ChildNpp>,
}

impl PluginHandle {
    fn new(manifest: &PluginManifest, dir: &Path) -> Self {
        Self {
            plugin_id: manifest.id.clone(),
            argv: manifest.resolved_entry(dir),
            dir: dir.to_path_buf(),
            state: Mutex::new(None),
            last_activity_ms: AtomicI64::new(0),
            closed: AtomicBool::new(false),
        }
    }

    pub fn plugin_id(&self) -> &str {
        &self.plugin_id
    }

    fn touch(&self) {
        self.last_activity_ms
            .store(crate::domain::now_ms(), Ordering::Relaxed);
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    pub async fn is_running(&self) -> bool {
        self.state.lock().await.is_some()
    }

    /// Returns a live connection, spawning + handshaking the process when
    /// dormant. The state lock is held across the spawn so concurrent
    /// first-triggers wait instead of double-spawning.
    async fn conn(&self) -> Result<Arc<ChildNpp>, HarnessError> {
        let mut state = self.state.lock().await;
        if let Some(running) = state.as_ref() {
            self.touch();
            return Ok(Arc::clone(&running.conn));
        }
        let (process, stdio) = PluginProcess::spawn(&self.argv, &self.dir)?;
        let conn = Arc::new(ChildNpp::new(BufReader::new(stdio.stdout), stdio.stdin));
        let host_version = env!("CARGO_PKG_VERSION");
        match tokio::time::timeout(INIT_TIMEOUT, conn.initialize(host_version)).await {
            Err(_) => {
                let detail = format_stderr_tail(&process);
                process.kill().await;
                return Err(plugin_err(
                    &self.plugin_id,
                    "initialize",
                    format!("timed out during init{detail}"),
                ));
            }
            Ok(Err(e)) => {
                let detail = format_stderr_tail(&process);
                process.kill().await;
                return Err(plugin_err(
                    &self.plugin_id,
                    "initialize",
                    format!("{e}{detail}"),
                ));
            }
            Ok(Ok(_)) => {}
        }
        // Protocol: notify after a successful handshake. Sent here (not in
        // Plugin::start) so respawned lazy plugins get it too (ADR-0039).
        conn.notify("initialized", json!({}))
            .await
            .map_err(|e| plugin_err(&self.plugin_id, "initialized", e.to_string()))?;
        *state = Some(Running {
            process,
            conn: Arc::clone(&conn),
        });
        self.touch();
        tracing::info!(plugin = %self.plugin_id, "plugin process started");
        Ok(conn)
    }

    /// One NPP round-trip through the handle (spawns on demand).
    pub async fn request(&self, method: &str, params: Value) -> Result<Value, HarnessError> {
        let conn = self.conn().await?;
        let result = conn.request(method, params).await;
        self.touch();
        result
    }

    /// Shuts the child process down but keeps the handle usable — the next
    /// request respawns it (lazy idle unload).
    async fn unload_process(&self) {
        let running = self.state.lock().await.take();
        if let Some(Running { process, conn }) = running {
            let _ = tokio::time::timeout(SHUTDOWN_GRACE, conn.request("shutdown", json!({}))).await;
            process.kill().await;
        }
    }

    /// Unloads the process when it has been idle past the threshold.
    /// Returns true when an unload happened.
    async fn unload_if_idle(&self) -> bool {
        let mut state = self.state.lock().await;
        if state.is_none() {
            return false;
        }
        let idle_ms =
            crate::domain::now_ms().saturating_sub(self.last_activity_ms.load(Ordering::Relaxed));
        if idle_ms < IDLE_TIMEOUT_MS {
            return false;
        }
        let running = state.take();
        if let Some(Running { process, conn }) = running {
            let _ = tokio::time::timeout(SHUTDOWN_GRACE, conn.request("shutdown", json!({}))).await;
            process.kill().await;
        }
        true
    }

    /// Final teardown: unload the process and stop the idle supervisor.
    pub async fn close(&self) {
        self.closed.store(true, Ordering::Relaxed);
        self.unload_process().await;
    }
}

/// ADR-0039: one self-supervising idle scan per lazy plugin (60 s cadence).
fn spawn_idle_supervisor(handle: Arc<PluginHandle>) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(IDLE_TICK);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            if handle.is_closed() {
                return;
            }
            if handle.unload_if_idle().await {
                tracing::info!(
                    plugin = %handle.plugin_id(),
                    "lazy plugin unloaded after idle timeout; contributions kept",
                );
            }
        }
    });
}

#[async_trait]
impl ConfigRpc for PluginHandle {
    async fn rpc_request(&self, method: &str, params: Value) -> Result<Value, HarnessError> {
        self.request(method, params).await
    }
}

#[async_trait]
impl EditorRpc for PluginHandle {
    async fn rpc_request(&self, method: &str, params: Value) -> Result<Value, HarnessError> {
        self.request(method, params).await
    }
}

/// Matches an `[[events]].topic` pattern against a bus topic. Accepts `*`,
/// exact, dot-prefix (`session`) and the documented `session.*` spelling.
fn topic_matches(pattern: &str, topic: &str) -> bool {
    let pattern = pattern.trim();
    if pattern.is_empty() || pattern == "*" {
        return true;
    }
    let prefix = pattern.strip_suffix(".*").unwrap_or(pattern);
    if prefix.is_empty() {
        return true;
    }
    topic == prefix
        || topic
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('.'))
}

/// A tool contributed by a side-loaded plugin: forwards `tools/call` over NPP.
struct NppTool {
    /// Fully-qualified registry name: `<plugin_id>.<tool_name>`.
    qualified_name: String,
    /// Bare name the plugin knows.
    bare_name: String,
    description: String,
    parameters: Value,
    /// Restartable handle: a lazy plugin respawns on the first tool call
    /// (ADR-0039); eager plugins' handles stay running.
    conn: Arc<PluginHandle>,
    timeout: Duration,
    /// ADR-0045: manifest-declared annotations; `None` = undeclared.
    annotations: Option<crate::tools::ToolAnnotations>,
}

#[async_trait]
impl Tool for NppTool {
    fn annotations(&self) -> Option<crate::tools::ToolAnnotations> {
        // ADR-0045 Q8: third-party tools without manifest annotations get the
        // visible conservative default instead of being rejected by strict
        // mode. `Undeclared` keeps the omission observable.
        Some(
            self.annotations
                .clone()
                .unwrap_or_else(crate::tools::ToolAnnotations::undeclared),
        )
    }

    fn def(&self) -> ToolDef {
        ToolDef {
            name: self.qualified_name.clone(),
            description: self.description.clone(),
            parameters: self.parameters.clone(),
            reproducible: false,
        }
    }

    async fn execute(&self, arguments: &Value) -> Result<String, HarnessError> {
        let params = json!({ "name": self.bare_name, "arguments": arguments });
        let result = tokio::time::timeout(self.timeout, self.conn.request("tools/call", params))
            .await
            .map_err(|_| HarnessError::PluginFailed {
                plugin: self.qualified_name.clone(),
                phase: "tools/call",
                message: format!("timed out after {}ms", self.timeout.as_millis()),
            })??;
        extract_text(&result).ok_or_else(|| HarnessError::PluginFailed {
            plugin: self.qualified_name.clone(),
            phase: "tools/call",
            message: "malformed result: expected content[].text".into(),
        })
    }
}

/// NPP tools/call results are MCP-shaped: `content: [{type:"text", text}]`.
fn extract_text(result: &Value) -> Option<String> {
    let content = result.get("content")?.as_array()?;
    let mut text = String::new();
    for item in content {
        if item.get("type").and_then(Value::as_str) == Some("text") {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(item.get("text")?.as_str()?);
        }
    }
    Some(text)
}

/// Formats the captured stderr of a plugin process for error/report context.
fn format_stderr_tail(process: &PluginProcess) -> String {
    let tail = process.stderr_tail();
    let tail = tail
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if tail.is_empty() {
        return String::new();
    }
    format!(
        " [stderr: {}]",
        tail.iter().cloned().collect::<Vec<_>>().join(" | ")
    )
}

/// Transport-agnostic surface for the `sdk/detect` RPC (ADR-0035). Kept
/// separate from `LanguageDetector` because the RPC is async while the
/// detector trait is sync; `NppLanguageDetector` bridges the two.
#[async_trait]
trait SdkDetectRpc: Send + Sync {
    async fn detect_request(&self, language: &str) -> Result<Value, HarnessError>;
}

#[async_trait]
impl<R, W> SdkDetectRpc for NppConnection<R, W>
where
    R: tokio::io::AsyncBufRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    async fn detect_request(&self, language: &str) -> Result<Value, HarnessError> {
        self.request("sdk/detect", json!({ "language": language }))
            .await
    }
}

/// Lazy detection: the first sdk/detect call respawns the plugin (ADR-0039).
#[async_trait]
impl SdkDetectRpc for PluginHandle {
    async fn detect_request(&self, language: &str) -> Result<Value, HarnessError> {
        self.request("sdk/detect", json!({ "language": language }))
            .await
    }
}

/// NPP-backed `LanguageDetector`: asks a side-loaded plugin to probe for an
/// available LSP server via the `sdk/detect` RPC method (ADR-0035).
struct NppLanguageDetector {
    language: String,
    conn: Arc<dyn SdkDetectRpc>,
    plugin_id: String,
}

impl LanguageDetector for NppLanguageDetector {
    fn language(&self) -> &str {
        &self.language
    }

    fn detect(&self) -> Option<LspServerConfig> {
        // Synchronous trait; block on the NPP request via a runtime handle.
        // The detector is called from `detect_config_with_registry` which is
        // already async, but the trait itself is sync (matching the built-in
        // detectors). We use `tokio::task::block_in_place` to avoid reentrant
        // runtime panics when called from within a tokio context.
        let conn = Arc::clone(&self.conn);
        let language = self.language.clone();
        let plugin_id = self.plugin_id.clone();
        let result = tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async move {
                match tokio::time::timeout(HOOK_TIMEOUT, conn.detect_request(&language)).await {
                    Err(_) => {
                        tracing::warn!(plugin = %plugin_id, "sdk/detect timed out");
                        None
                    }
                    Ok(Err(e)) => {
                        tracing::warn!(plugin = %plugin_id, "sdk/detect failed: {e}");
                        None
                    }
                    Ok(Ok(result)) => {
                        let command = result.get("command").and_then(Value::as_str)?;
                        let args: Vec<String> = result
                            .get("args")
                            .and_then(Value::as_array)
                            .map(|a| {
                                a.iter()
                                    .filter_map(|v| v.as_str().map(String::from))
                                    .collect()
                            })
                            .unwrap_or_default();
                        Some(
                            LspServerConfig::new(
                                crate::lsp::types::LspLanguageId::new(&self.language),
                                command,
                            )
                            .with_args(args),
                        )
                    }
                }
            })
        });
        result
    }
}

/// One side-loaded plugin: manifest + restartable process handle (ADR-0039).
pub struct SideloadedPlugin {
    manifest: PluginManifest,
    dir: PathBuf,
    /// The restartable NPP handle. Eager plugins start it in `init`; lazy
    /// plugins start it on first use and unload it after the idle timeout.
    handle: Mutex<Option<Arc<PluginHandle>>>,
    /// Editor bridge handle captured at init (when the manifest declares an
    /// `[editor]` section); used by `dispose` to drop the bridge entry.
    editor_bridge: Mutex<Option<Arc<EditorBridgeRegistry>>>,
    /// Config bridge handle captured at init (when the manifest declares a
    /// `[config]` section); used by `dispose` to drop the bridge entry.
    config_bridge: Mutex<Option<Arc<ConfigBridgeRegistry>>>,
}

impl SideloadedPlugin {
    /// Wraps a parsed manifest. Nothing is spawned until `init`.
    pub fn new(manifest: PluginManifest, dir: PathBuf) -> Self {
        Self {
            manifest,
            dir,
            handle: Mutex::new(None),
            editor_bridge: Mutex::new(None),
            config_bridge: Mutex::new(None),
        }
    }

    pub fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn err(&self, phase: &'static str, message: impl Into<String>) -> HarnessError {
        HarnessError::PluginFailed {
            plugin: self.manifest.id.clone(),
            phase,
            message: message.into(),
        }
    }

    /// Registers manifest-declared tools. Eager plugins (conn = Some) also
    /// enumerate over NPP (tools/list) and validate declarations against what
    /// the plugin actually offers; lazy plugins cannot enumerate without a
    /// process, so their manifest declarations are authoritative (ADR-0039).
    async fn register_tools(
        &self,
        ctx: &Context,
        conn: Option<&Arc<ChildNpp>>,
        handle: &Arc<PluginHandle>,
    ) -> Result<(), HarnessError> {
        if self.manifest.tools.is_empty() {
            return Ok(());
        }
        let offered: Vec<Value> = match conn {
            Some(conn) => {
                let listed =
                    tokio::time::timeout(INIT_TIMEOUT, conn.request("tools/list", json!({})))
                        .await
                        .map_err(|_| self.err("tools/list", "timed out during init"))??;
                listed
                    .get("tools")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default()
            }
            None => Vec::new(),
        };
        let registry = ctx
            .service::<ToolRegistry>("tools")
            .await
            .ok_or_else(|| self.err("tools/list", "tool registry service missing"))?;
        for contribution in &self.manifest.tools {
            // The manifest is the permission boundary: only declared tools
            // are registered, matched against what the plugin offered.
            let offered_tool = offered.iter().find(|t| {
                t.get("name").and_then(Value::as_str) == Some(contribution.name.as_str())
            });
            let Some(offered_tool) = offered_tool else {
                if conn.is_some() {
                    return Err(self.err(
                        "tools/list",
                        format!(
                            "declared tool '{}' not offered by the plugin",
                            contribution.name
                        ),
                    ));
                }
                // Lazy plugin: declarations are authoritative.
                let tool = NppTool {
                    qualified_name: format!("{}.{}", self.manifest.id, contribution.name),
                    bare_name: contribution.name.clone(),
                    description: contribution.description.clone(),
                    parameters: contribution.input.clone(),
                    conn: Arc::clone(handle),
                    timeout: Duration::from_millis(contribution.timeout_ms),
                    annotations: contribution.annotations.as_ref().map(|spec| {
                        let mut annotations = crate::tools::ToolAnnotations::declared(
                            spec.read_only,
                            spec.destructive,
                            spec.idempotent,
                            spec.open_world,
                        );
                        annotations.requires_approval = spec.requires_approval;
                        annotations.max_output_chars = spec.max_output_chars;
                        annotations
                    }),
                };
                registry.register(Arc::new(tool)).await?;
                continue;
            };
            let parameters = offered_tool
                .get("inputSchema")
                .cloned()
                .filter(|v| v.is_object())
                .unwrap_or_else(|| contribution.input.clone());
            let tool = NppTool {
                qualified_name: format!("{}.{}", self.manifest.id, contribution.name),
                bare_name: contribution.name.clone(),
                description: offered_tool
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or(&contribution.description)
                    .to_string(),
                parameters,
                conn: Arc::clone(handle),
                timeout: Duration::from_millis(contribution.timeout_ms),
                annotations: contribution.annotations.as_ref().map(|spec| {
                    let mut annotations = crate::tools::ToolAnnotations::declared(
                        spec.read_only,
                        spec.destructive,
                        spec.idempotent,
                        spec.open_world,
                    );
                    annotations.requires_approval = spec.requires_approval;
                    annotations.max_output_chars = spec.max_output_chars;
                    annotations
                }),
            };
            registry.register(Arc::new(tool)).await?;
        }
        Ok(())
    }

    async fn register_hooks(
        &self,
        ctx: &Context,
        conn: &Arc<ChildNpp>,
    ) -> Result<(), HarnessError> {
        if self.manifest.hooks.is_empty() {
            return Ok(());
        }
        let registry = ctx
            .service::<HookRegistry>("hooks")
            .await
            .ok_or_else(|| self.err("hooks", "hook registry service missing"))?;
        for contribution in &self.manifest.hooks {
            let Some(point) = HookPointSpec::parse(&contribution.point) else {
                // Validated at manifest load; defensive only.
                return Err(self.err("hooks", format!("unknown point '{}'", contribution.point)));
            };
            let plugin_id = self.manifest.id.clone();
            let hook_point = contribution.point.clone();
            let conn = Arc::clone(conn);
            registry
                .add(point.to_kernel(), contribution.order, move |payload: &Value| {
                    let conn = Arc::clone(&conn);
                    let hook_point = hook_point.clone();
                    let plugin_id = plugin_id.clone();
                    let payload = payload.clone();
                    Box::pin(async move {
                        let params = json!({ "point": hook_point, "payload": payload });
                        match tokio::time::timeout(HOOK_TIMEOUT, conn.request("hook/handle", params))
                            .await
                        {
                            Err(_) => {
                                tracing::warn!(plugin = %plugin_id, "hook/handle timed out; allowing");
                                HookDecision::Allow
                            }
                            Ok(Err(e)) => {
                                tracing::warn!(plugin = %plugin_id, "hook/handle failed: {e}; allowing");
                                HookDecision::Allow
                            }
                            Ok(Ok(result)) => {
                                match result.get("decision").and_then(Value::as_str) {
                                    Some("deny") => HookDecision::Deny(
                                        result
                                            .get("reason")
                                            .and_then(Value::as_str)
                                            .unwrap_or("denied by plugin")
                                            .to_string(),
                                    ),
                                    _ => HookDecision::Allow,
                                }
                            }
                        }
                    })
                })
                .await;
        }
        Ok(())
    }

    /// Registers the plugin on the editor bridge when its manifest declares
    /// an `[editor]` section. A missing bridge service is a warning, not an
    /// error: editor contributions are optional shell affordances.
    async fn register_editor_bridge(&self, ctx: &Context, conn: &Arc<dyn EditorRpc>) {
        let Some(section) = self.manifest.editor.clone() else {
            return;
        };
        if section.has_no_contributions() {
            return;
        }
        let Some(bridge) = ctx.service::<EditorBridgeRegistry>("editor_bridge").await else {
            tracing::warn!(
                plugin = %self.manifest.id,
                "manifest declares [editor] but the editor bridge service is missing; skipping"
            );
            return;
        };
        bridge
            .register(self.manifest.id.clone(), Arc::clone(conn), section)
            .await;
        *self.editor_bridge.lock().await = Some(bridge);
    }

    /// Registers the plugin on the config bridge when its manifest declares
    /// a `[config]` section (ADR 0036). A missing bridge service is a warning,
    /// not an error: config contributions are optional shell affordances.
    async fn register_config_bridge(&self, ctx: &Context, conn: &Arc<dyn ConfigRpc>) {
        if self.manifest.config.is_none() {
            return;
        }
        let Some(bridge) = ctx.service::<ConfigBridgeRegistry>("config_bridge").await else {
            tracing::warn!(
                plugin = %self.manifest.id,
                "manifest declares [config] but the config bridge service is missing; skipping"
            );
            return;
        };
        bridge
            .register(self.manifest.id.clone(), Arc::clone(conn))
            .await;
        *self.config_bridge.lock().await = Some(bridge);
    }

    /// Spawns forwarder tasks: bus topics matching the manifest patterns are
    /// pushed to the plugin as `event` notifications (fire-and-forget).
    async fn spawn_event_forwarders(&self, ctx: &Context, conn: &Arc<ChildNpp>) {
        if self.manifest.events.is_empty() {
            return;
        }
        let patterns: Vec<String> = self
            .manifest
            .events
            .iter()
            .map(|e| e.topic.clone())
            .collect();
        let plugin_id = self.manifest.id.clone();
        let conn = Arc::clone(conn);
        let mut rx = ctx.subscribe();
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(event) => {
                        if patterns.iter().any(|p| topic_matches(p, &event.topic)) {
                            let params = json!({ "topic": event.topic, "payload": event.payload });
                            if let Err(e) = conn.notify("event", params).await {
                                tracing::debug!(plugin = %plugin_id, "event forward ended: {e}");
                                return;
                            }
                        }
                    }
                    // Bus closed (shutdown) or lagged: end the forwarder.
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                }
            }
        });
    }

    /// Registers SDK & runtime environment contributions from the manifest's
    /// `[[sdk]]` section (ADR-0035). Each entry is converted to an `SdkEntry`
    /// and registered in the `SdkRegistry`. For entries with an LSP sub-section,
    /// an NPP-backed `LanguageDetector` is also registered so the plugin can
    /// dynamically probe for available LSP servers via `sdk/detect`.
    async fn register_sdk(&self, ctx: &Context, conn: &Arc<dyn SdkDetectRpc>) {
        if self.manifest.sdk.is_empty() {
            return;
        }
        // Qualifier must match BuiltinSdkPlugin::init's registration ("sdk").
        let Some(registry) = ctx.service::<SdkRegistry>("sdk").await else {
            tracing::warn!(
                plugin = %self.manifest.id,
                "manifest declares [[sdk]] but the SDK registry service is missing; skipping"
            );
            return;
        };
        let plugin_id = self.manifest.id.clone();
        for contribution in &self.manifest.sdk {
            let entry = SdkEntry {
                language: contribution.language.clone(),
                label: if contribution.label.is_empty() {
                    contribution.language.clone()
                } else {
                    contribution.label.clone()
                },
                file_extensions: contribution.file_extensions.clone(),
                runtime: contribution.runtime.as_ref().map(|r| RuntimeConfig {
                    command: r.command.clone(),
                    args: r.args.clone(),
                    enabled: r.enabled,
                    pre_run_command: r.pre_run_command.clone(),
                    working_dir: r.working_dir.clone(),
                    env_vars: r.env_vars.clone(),
                }),
                build: contribution.build.as_ref().map(|b| BuildConfig {
                    command: b.command.clone(),
                    args: b.args.clone(),
                    pre_run_command: b.pre_run_command.clone(),
                    working_dir: b.working_dir.clone(),
                }),
                lsp: contribution.lsp.as_ref().map(|l| LspContribution {
                    server_command: l.server_command.clone(),
                    server_args: l.server_args.clone(),
                    install_source: l.install_source.clone(),
                    install_repo: l.install_repo.clone(),
                    install_package: l.install_package.clone(),
                    asset_glob: l.asset_glob.clone(),
                    requires_runtime: l.requires_runtime.clone(),
                }),
                source: SdkSource::Sideloaded(plugin_id.clone()),
            };
            registry.register_entry(entry).await;

            if let Some(lsp) = &contribution.lsp {
                // A declared static strategy probes host-side (no process
                // round-trip); otherwise the plugin answers sdk/detect.
                let detector: Arc<dyn LanguageDetector> = match &lsp.detection {
                    Some(detection) => Arc::new(crate::sdk::CandidateDetector::new(
                        contribution.language.clone(),
                        detection.candidates.clone(),
                        detection.env_bin_dirs.clone(),
                        lsp.server_args.clone(),
                    )),
                    None => Arc::new(NppLanguageDetector {
                        language: contribution.language.clone(),
                        conn: Arc::clone(conn),
                        plugin_id: plugin_id.clone(),
                    }),
                };
                registry.register_detector(detector).await;
            }
        }
    }
}

impl SideloadedPlugin {
    /// Eager registration: everything that needs a live process (ADR-0039).
    async fn register_eager(
        &self,
        ctx: &Context,
        handle: &Arc<PluginHandle>,
        conn: &Arc<ChildNpp>,
    ) -> Result<(), HarnessError> {
        self.register_tools(ctx, Some(conn), handle).await?;
        self.register_hooks(ctx, conn).await?;
        self.spawn_event_forwarders(ctx, conn).await;
        let editor_rpc: Arc<dyn EditorRpc> = Arc::clone(handle) as Arc<dyn EditorRpc>;
        self.register_editor_bridge(ctx, &editor_rpc).await;
        let config_rpc: Arc<dyn ConfigRpc> = Arc::clone(handle) as Arc<dyn ConfigRpc>;
        self.register_config_bridge(ctx, &config_rpc).await;
        let detect_rpc: Arc<dyn SdkDetectRpc> = Arc::clone(handle) as Arc<dyn SdkDetectRpc>;
        self.register_sdk(ctx, &detect_rpc).await;
        Ok(())
    }
}

#[async_trait]
impl Plugin for SideloadedPlugin {
    fn id(&self) -> &str {
        &self.manifest.id
    }

    async fn init(&self, ctx: &Context) -> Result<(), HarnessError> {
        let handle = Arc::new(PluginHandle::new(&self.manifest, &self.dir));
        *self.handle.lock().await = Some(Arc::clone(&handle));

        // ADR-0039: lazy plugins register their static contributions without
        // starting a process; the first use spawns it, idle unload kills it.
        if self.manifest.is_lazy() {
            self.register_tools(ctx, None, &handle).await?;
            let editor_rpc: Arc<dyn EditorRpc> = Arc::clone(&handle) as Arc<dyn EditorRpc>;
            self.register_editor_bridge(ctx, &editor_rpc).await;
            let config_rpc: Arc<dyn ConfigRpc> = Arc::clone(&handle) as Arc<dyn ConfigRpc>;
            self.register_config_bridge(ctx, &config_rpc).await;
            let detect_rpc: Arc<dyn SdkDetectRpc> = Arc::clone(&handle) as Arc<dyn SdkDetectRpc>;
            self.register_sdk(ctx, &detect_rpc).await;
            spawn_idle_supervisor(Arc::clone(&handle));
            tracing::info!(
                plugin = %self.manifest.id,
                "lazy plugin registered (process starts on first use)"
            );
            return Ok(());
        }

        // Eager path: start the process now and register live contributions.
        let conn = handle.conn().await?;
        let result = self.register_eager(ctx, &handle, &conn).await;
        if let Err(e) = result {
            handle.close().await;
            return Err(e);
        }
        Ok(())
    }

    async fn start(&self) -> Result<(), HarnessError> {
        // The "initialized" notification is sent by PluginHandle on spawn, so
        // respawned lazy plugins get it too (ADR-0039); start is a no-op.
        Ok(())
    }

    async fn dispose(&self) -> Result<(), HarnessError> {
        let handle = self.handle.lock().await.take();
        if let Some(bridge) = self.editor_bridge.lock().await.take() {
            bridge.remove(&self.manifest.id).await;
        }
        if let Some(bridge) = self.config_bridge.lock().await.take() {
            bridge.remove(&self.manifest.id).await;
        }
        if let Some(handle) = handle {
            handle.close().await;
        }
        Ok(())
    }
}

/// Kernel adapter making one side-loaded plugin's failures non-fatal: errors
/// from `init`/`start` are recorded into the [`BootReport`] and swallowed so
/// the rest of the boot (built-ins first, other plugins next) proceeds.
pub struct Tolerant {
    inner: Arc<dyn Plugin>,
    /// Human-readable label for reports (the plugin directory).
    label: String,
    report: Arc<std::sync::Mutex<BootReport>>,
}

impl Tolerant {
    pub fn new(
        inner: Arc<dyn Plugin>,
        label: impl Into<String>,
        report: Arc<std::sync::Mutex<BootReport>>,
    ) -> Self {
        Self {
            inner,
            label: label.into(),
            report,
        }
    }
}

#[async_trait]
impl Plugin for Tolerant {
    fn id(&self) -> &str {
        self.inner.id()
    }

    async fn init(&self, ctx: &Context) -> Result<(), HarnessError> {
        match self.inner.init(ctx).await {
            Ok(()) => {
                self.report
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .record_loaded(self.inner.id());
                Ok(())
            }
            Err(e) => {
                self.report
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .record_failed(self.label.clone(), e.to_string());
                Ok(())
            }
        }
    }

    async fn start(&self) -> Result<(), HarnessError> {
        match self.inner.start().await {
            Ok(()) => Ok(()),
            Err(e) => {
                self.report
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .record_failed(self.label.clone(), e.to_string());
                Ok(())
            }
        }
    }

    async fn dispose(&self) -> Result<(), HarnessError> {
        self.inner.dispose().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn topic_patterns_match_bus_semantics() {
        assert!(topic_matches("*", "anything"));
        assert!(topic_matches("", "anything"));
        assert!(topic_matches("session.*", "session.message"));
        assert!(topic_matches("session.*", "session.delta.batch"));
        assert!(topic_matches("session", "session.message"));
        assert!(topic_matches("session.message", "session.message"));
        assert!(!topic_matches("session.*", "task.status_changed"));
        assert!(!topic_matches("session", "sessions.list"));
        assert!(!topic_matches("session.message", "session"));
    }

    #[test]
    fn extract_text_concatenates_text_content() {
        let result = json!({"content": [
            {"type": "text", "text": "a"},
            {"type": "image", "data": "…"},
            {"type": "text", "text": "b"},
        ]});
        assert_eq!(extract_text(&result).unwrap(), "a\nb");
        assert!(extract_text(&json!({})).is_none());
    }

    /// Builds a SideloadedPlugin from a TOML body in a temp dir.
    fn plugin_from_toml(body: &str) -> (SideloadedPlugin, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("plugin.toml"), body).unwrap();
        let manifest = PluginManifest::load(dir.path()).unwrap();
        let plugin = SideloadedPlugin::new(manifest, dir.path().to_path_buf());
        (plugin, dir)
    }

    /// Dead duplex-backed NPP connection — enough for registration paths that
    /// only store the handle and never round-trip.
    fn idle_conn() -> (Arc<dyn ConfigRpc>, Arc<dyn SdkDetectRpc>) {
        let (host_read, _plugin_write) = tokio::io::duplex(64);
        let (_plugin_read, host_write) = tokio::io::duplex(64);
        let config: Arc<dyn ConfigRpc> = Arc::new(NppConnection::new(
            tokio::io::BufReader::new(host_read),
            host_write,
        ));
        let (host_read, _plugin_write) = tokio::io::duplex(64);
        let (_plugin_read, host_write) = tokio::io::duplex(64);
        let detect: Arc<dyn SdkDetectRpc> = Arc::new(NppConnection::new(
            tokio::io::BufReader::new(host_read),
            host_write,
        ));
        (config, detect)
    }

    const SDK_PLUGIN_TOML: &str = r#"
id = "elixir-plugin"
name = "Elixir"
version = "0.1.0"
api_version = 1
entry = ["python", "plugin.py"]

[[sdk]]
language = "elixir"
label = "Elixir"
file_extensions = [".ex"]

[sdk.runtime]
command = "elixir"

[sdk.lsp]
server_command = "elixir-ls"
"#;

    #[tokio::test]
    async fn sdk_manifest_entries_reach_the_registry() {
        let (plugin, _dir) = plugin_from_toml(SDK_PLUGIN_TOML);
        let ctx = Context::default();
        let registry = Arc::new(SdkRegistry::new());
        // Same qualifier BuiltinSdkPlugin::init uses.
        ctx.register_service("sdk-builtin", "sdk", Arc::clone(&registry))
            .await
            .unwrap();

        let (_config_conn, detect_conn) = idle_conn();
        plugin.register_sdk(&ctx, &detect_conn).await;

        let entry = registry
            .entry("elixir")
            .await
            .expect("sideloaded [[sdk]] entry must land in the registry");
        assert_eq!(entry.label, "Elixir");
        assert_eq!(entry.source, SdkSource::Sideloaded("elixir-plugin".into()));
        assert!(entry.runtime.is_some());
        assert!(entry.lsp.is_some());
        assert_eq!(registry.detector_count().await, 1);
    }

    #[tokio::test]
    async fn sdk_manifest_overrides_builtin_entry() {
        // A user plugin tweaking an existing language (ADR-0038): only the
        // runtime command is provided, everything else stays builtin.
        let (plugin, _dir) = plugin_from_toml(
            r#"
id = "python-plus"
name = "Python Plus"
version = "0.1.0"
api_version = 1
entry = ["python", "plugin.py"]

[[sdk]]
language = "python"

[sdk.runtime]
command = "python-custom"
"#,
        );
        let ctx = Context::default();
        let registry = Arc::new(SdkRegistry::new());
        ctx.register_service("kernel", "sdk", Arc::clone(&registry))
            .await
            .unwrap();

        // Builtin language plugin contributes first (boot order)…
        let builtin = crate::plugins::sdk_builtin::builtin_entries()
            .into_iter()
            .find(|e| e.language == "python")
            .expect("builtin python entry exists");
        registry.register_entry(builtin).await;
        assert_eq!(
            registry
                .entry("python")
                .await
                .unwrap()
                .runtime
                .unwrap()
                .command,
            "python"
        );

        // …then the sideloaded plugin overrides the runtime.
        let (_config_conn, detect_conn) = idle_conn();
        plugin.register_sdk(&ctx, &detect_conn).await;

        let entry = registry.entry("python").await.unwrap();
        assert_eq!(entry.runtime.unwrap().command, "python-custom");
        assert_eq!(entry.source, SdkSource::Sideloaded("python-plus".into()));
        assert!(
            entry.lsp.is_some(),
            "an unprovided lsp subsection keeps the builtin one"
        );
    }

    #[tokio::test]
    async fn lazy_plugin_registers_contributions_without_spawning() {
        let (plugin, _dir) = plugin_from_toml(
            r#"
id = "lazy-tools"
name = "Lazy Tools"
version = "0.1.0"
api_version = 1
entry = ["python", "plugin.py"]

[activation]
lazy = true

[config]

[[tools]]
name = "echo"
description = "Echo"
"#,
        );
        let ctx = Context::default();
        let tools = Arc::new(crate::plugins::tools::ToolRegistry::new());
        ctx.register_service("tools", "tools", Arc::clone(&tools))
            .await
            .unwrap();
        let bridge = Arc::new(ConfigBridgeRegistry::new());
        ctx.register_service("kernel", "config_bridge", Arc::clone(&bridge))
            .await
            .unwrap();
        let registry = Arc::new(SdkRegistry::new());
        ctx.register_service("kernel", "sdk", Arc::clone(&registry))
            .await
            .unwrap();

        plugin.init(&ctx).await.unwrap();

        // No process yet, but every static contribution is registered.
        let handle = plugin.handle.lock().await.clone().expect("handle created");
        assert!(!handle.is_running().await, "lazy init must not spawn");
        assert!(
            tools.get("lazy-tools.echo").await.is_some(),
            "manifest-declared tool registered without a process"
        );
        assert!(bridge.is_registered("lazy-tools").await);
    }

    #[tokio::test]
    async fn config_manifest_registers_on_the_bridge() {
        let (plugin, _dir) = plugin_from_toml(
            r#"
id = "config-plugin"
name = "Configurable"
version = "0.1.0"
api_version = 1
entry = ["python", "plugin.py"]

[config]
"#,
        );
        let ctx = Context::default();
        let bridge = Arc::new(ConfigBridgeRegistry::new());
        ctx.register_service("kernel", "config_bridge", Arc::clone(&bridge))
            .await
            .unwrap();

        let (config_conn, _detect_conn) = idle_conn();
        plugin.register_config_bridge(&ctx, &config_conn).await;

        assert!(bridge.is_registered("config-plugin").await);
    }
}
