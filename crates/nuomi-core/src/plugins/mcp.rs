//! MCP plugin: Model Context Protocol client over stdio and Streamable HTTP.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::harness::{Context, HarnessError, Plugin};
use crate::providers::ToolDef;
use crate::store::repos::mcp_servers;
use crate::store::Db;
use crate::tools::{AnnotationSource, ToolAnnotations};

use super::tools::{Tool, ToolRegistry};

/// Transport-agnostic JSON-RPC 2.0 channel.
#[async_trait]
pub trait McpTransport: Send + Sync {
    /// Sends a request and waits for the matching response `result`/`error`.
    async fn request(&self, method: &str, params: Value) -> Result<Value, HarnessError>;
    async fn shutdown(&self);
}

fn rpc_error(method: &str, message: impl Into<String>) -> HarnessError {
    HarnessError::PluginFailed {
        plugin: format!("mcp:{method}"),
        phase: "rpc",
        message: message.into(),
    }
}

/// stdio transport: newline-delimited JSON-RPC over a child process.
/// Arguments are passed as an array (never a shell string).
///
/// This is a long-lived transport: one persistent child process with piped
/// stdin/stdout is reused for every request (no per-request spawn), so there
/// is no connection pool to warm — the "connection" is the process itself.
pub struct StdioTransport {
    child: tokio::sync::Mutex<tokio::process::Child>,
    stdin: tokio::sync::Mutex<tokio::process::ChildStdin>,
    stdout: tokio::sync::Mutex<tokio::io::BufReader<tokio::process::ChildStdout>>,
    next_id: AtomicU64,
}

impl StdioTransport {
    pub fn spawn(
        program: &str,
        args: &[String],
        envs: &[(&str, &str)],
    ) -> Result<Self, HarnessError> {
        use std::process::Stdio;
        let mut cmd = tokio::process::Command::new(program);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().map_err(|e| rpc_error("stdio", e.to_string()))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| rpc_error("stdio", "no stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| rpc_error("stdio", "no stdout"))?;
        Ok(Self {
            child: tokio::sync::Mutex::new(child),
            stdin: tokio::sync::Mutex::new(stdin),
            stdout: tokio::sync::Mutex::new(tokio::io::BufReader::new(stdout)),
            next_id: AtomicU64::new(1),
        })
    }
}

#[async_trait]
impl McpTransport for StdioTransport {
    async fn request(&self, method: &str, params: Value) -> Result<Value, HarnessError> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let line = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        {
            let mut stdin = self.stdin.lock().await;
            stdin
                .write_all(format!("{line}\n").as_bytes())
                .await
                .map_err(|e| rpc_error(method, e.to_string()))?;
            stdin
                .flush()
                .await
                .map_err(|e| rpc_error(method, e.to_string()))?;
        }
        loop {
            let mut out_line = String::new();
            let n = {
                let mut stdout = self.stdout.lock().await;
                stdout
                    .read_line(&mut out_line)
                    .await
                    .map_err(|e| rpc_error(method, e.to_string()))?
            };
            if n == 0 {
                return Err(rpc_error(method, "server closed stdout"));
            }
            let Ok(msg) = serde_json::from_str::<Value>(out_line.trim()) else {
                continue;
            };
            if msg.get("id").and_then(Value::as_u64) != Some(id) {
                continue; // notification or stale response
            }
            if let Some(err) = msg.get("error") {
                return Err(rpc_error(method, err.to_string()));
            }
            return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    async fn shutdown(&self) {
        if let Ok(mut child) = self.child.try_lock() {
            let _ = child.kill().await;
        }
    }
}

/// Streamable HTTP transport: JSON-RPC over HTTP POST.
///
/// Requests go through the process-wide shared connection pool
/// (`providers::pool::shared_client`), so DNS/TLS/connections are reused
/// with all other HTTP outlets. The previous client-level 60s timeout is
/// preserved as a per-request timeout.
pub struct HttpTransport {
    http: reqwest::Client,
    url: String,
    headers: Vec<(String, String)>,
    next_id: AtomicU64,
}

/// Per-request budget (previously the client-level timeout).
const HTTP_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

impl HttpTransport {
    pub fn new(url: impl Into<String>, headers: Vec<(String, String)>) -> Self {
        Self {
            http: crate::providers::pool::shared_client(),
            url: url.into(),
            headers,
            next_id: AtomicU64::new(1),
        }
    }
}

#[async_trait]
impl McpTransport for HttpTransport {
    async fn request(&self, method: &str, params: Value) -> Result<Value, HarnessError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let body = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        let mut req = self
            .http
            .post(&self.url)
            .json(&body)
            .timeout(HTTP_REQUEST_TIMEOUT);
        for (k, v) in &self.headers {
            req = req.header(k.as_str(), v.as_str());
        }
        let resp = req
            .send()
            .await
            .map_err(|e| rpc_error(method, e.to_string()))?;
        let resp = resp
            .error_for_status()
            .map_err(|e| rpc_error(method, e.to_string()))?;
        let msg: Value = resp
            .json()
            .await
            .map_err(|e| rpc_error(method, e.to_string()))?;
        if let Some(err) = msg.get("error") {
            return Err(rpc_error(method, err.to_string()));
        }
        Ok(msg.get("result").cloned().unwrap_or(Value::Null))
    }

    async fn shutdown(&self) {}
}

/// Protocol version used when a server does not negotiate one.
const FALLBACK_PROTOCOL: &str = "2024-11-05";

/// Maps MCP tool hints to unified annotations (Q8): a hint set is trusted
/// only when it declares readOnlyHint; otherwise the visible conservative
/// default applies.
pub fn annotations_from_tool(tool: &Value) -> ToolAnnotations {
    let hints = tool.get("annotations").unwrap_or(tool);
    let hint = |key: &str| hints.get(key).and_then(Value::as_bool);
    let Some(read_only) = hint("readOnlyHint") else {
        return ToolAnnotations::mcp_default();
    };
    ToolAnnotations {
        read_only,
        destructive: hint("destructiveHint").unwrap_or(!read_only),
        idempotent: hint("idempotentHint").unwrap_or(read_only),
        open_world: hint("openWorldHint").unwrap_or(false),
        requires_approval: None,
        timeout_ms: None,
        max_output_chars: None,
        source: AnnotationSource::McpHints,
    }
}

/// One tool discovered on an MCP server, with its mapped annotations.
#[derive(Debug, Clone)]
pub struct DiscoveredTool {
    pub def: ToolDef,
    pub annotations: ToolAnnotations,
}

/// One connected MCP server exposing tools into the kernel registry.
pub struct McpClient {
    pub name: String,
    transport: Arc<dyn McpTransport>,
    /// True after server/discover succeeded: every request then carries
    /// _meta (protocol version + client info) instead of a session init.
    stateless: std::sync::atomic::AtomicBool,
    protocol_version: std::sync::Mutex<String>,
}

impl McpClient {
    pub fn new(name: impl Into<String>, transport: Arc<dyn McpTransport>) -> Self {
        Self {
            name: name.into(),
            transport,
            stateless: std::sync::atomic::AtomicBool::new(false),
            protocol_version: std::sync::Mutex::new(FALLBACK_PROTOCOL.to_string()),
        }
    }

    /// Negotiates the transport mode (ADR-0045 T1.3): prefer the stateless
    /// server/discover capability, fall back to the legacy initialize
    /// handshake.
    pub async fn negotiate(&self) -> Result<(), HarnessError> {
        match self.transport.request("server/discover", json!({})).await {
            Ok(result) => {
                if let Some(version) = result.get("protocolVersion").and_then(Value::as_str) {
                    if let Ok(mut slot) = self.protocol_version.lock() {
                        *slot = version.to_string();
                    }
                }
                self.stateless
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }
            Err(_) => self.initialize().await,
        }
    }

    /// Legacy session handshake (used when server/discover is unsupported).
    pub async fn initialize(&self) -> Result<(), HarnessError> {
        self.transport
            .request(
                "initialize",
                json!({
                    "protocolVersion": FALLBACK_PROTOCOL,
                    "capabilities": {},
                    "clientInfo": { "name": "nuomi", "version": env!("CARGO_PKG_VERSION") }
                }),
            )
            .await
            .map(|_| ())
    }

    /// Adds the stateless _meta block when the server negotiated the new
    /// protocol; legacy servers keep plain params.
    fn params(&self, params: Value) -> Value {
        if !self.stateless.load(std::sync::atomic::Ordering::SeqCst) {
            return params;
        }
        let version = self
            .protocol_version
            .lock()
            .map(|slot| slot.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().clone());
        match params {
            Value::Object(mut map) => {
                map.insert(
                    "_meta".into(),
                    json!({
                        "protocolVersion": version,
                        "clientInfo": { "name": "nuomi", "version": env!("CARGO_PKG_VERSION") }
                    }),
                );
                Value::Object(map)
            }
            other => other,
        }
    }

    /// Discovers remote tools with their annotations.
    pub async fn list_tools(&self) -> Result<Vec<DiscoveredTool>, HarnessError> {
        let result = self
            .transport
            .request("tools/list", self.params(json!({})))
            .await?;
        let tools = result
            .get("tools")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(tools
            .iter()
            .map(|t| DiscoveredTool {
                def: ToolDef {
                    name: t
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    description: t
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    parameters: t
                        .get("inputSchema")
                        .cloned()
                        .unwrap_or(json!({ "type": "object" })),
                    reproducible: false,
                },
                annotations: annotations_from_tool(t),
            })
            .collect())
    }

    pub async fn call_tool(&self, name: &str, arguments: &Value) -> Result<String, HarnessError> {
        let result = self
            .transport
            .request(
                "tools/call",
                self.params(json!({ "name": name, "arguments": arguments })),
            )
            .await?;
        let content = result
            .get("content")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(content
            .iter()
            .filter_map(|c| c.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"))
    }
}

/// A registry tool backed by a remote MCP server.
struct McpTool {
    def: ToolDef,
    annotations: ToolAnnotations,
    client: Arc<McpClient>,
}

#[async_trait]
impl Tool for McpTool {
    fn def(&self) -> ToolDef {
        self.def.clone()
    }

    fn annotations(&self) -> Option<ToolAnnotations> {
        Some(self.annotations.clone())
    }

    async fn execute(&self, arguments: &Value) -> Result<String, HarnessError> {
        self.client.call_tool(&self.def.name, arguments).await
    }
}

/// Server spec consumed by McpPlugin.
pub enum McpServerSpec {
    Stdio {
        name: String,
        program: String,
        args: Vec<String>,
        envs: Vec<(String, String)>,
    },
    Http {
        name: String,
        url: String,
        headers: Vec<(String, String)>,
    },
}

impl McpServerSpec {
    pub fn name(&self) -> &str {
        match self {
            Self::Stdio { name, .. } | Self::Http { name, .. } => name,
        }
    }
}

/// One configured server with its durable identity and approval state.
pub struct McpServerConfig {
    pub id: String,
    pub approved: bool,
    pub spec: McpServerSpec,
}

/// Connects configured servers at boot and merges their tools into the
/// shared ToolRegistry. When a database path is present the plugin also
/// maintains the discovery cache and the pending-approval gate (T1.2).
pub struct McpPlugin {
    db_path: Option<Arc<str>>,
    configs: Vec<McpServerConfig>,
    clients: tokio::sync::Mutex<Vec<Arc<McpClient>>>,
}

impl McpPlugin {
    /// Test/embedded constructor: no persistence, everything is approved.
    pub fn new(specs: Vec<McpServerSpec>) -> Self {
        let configs = specs
            .into_iter()
            .map(|spec| McpServerConfig {
                id: spec.name().to_string(),
                approved: true,
                spec,
            })
            .collect();
        Self {
            db_path: None,
            configs,
            clients: tokio::sync::Mutex::new(Vec::new()),
        }
    }

    /// Boot constructor backed by the mcp_servers table.
    pub fn with_configs(db_path: Arc<str>, configs: Vec<McpServerConfig>) -> Self {
        Self {
            db_path: Some(db_path),
            configs,
            clients: tokio::sync::Mutex::new(Vec::new()),
        }
    }

    /// Persists the discovery cache, flips the server to pending when the
    /// tool hash changed, and returns whether the tools may be registered.
    fn admit_tools(&self, config: &McpServerConfig, tools: &[DiscoveredTool]) -> bool {
        let Some(db_path) = &self.db_path else {
            return true;
        };
        let hash = tools_hash(tools);
        let Ok(db) = Db::open(db_path) else {
            return false;
        };
        let stored = mcp_servers::find(&db.0, &config.id).ok().flatten();
        let previous_hash = stored.as_ref().and_then(|row| row.tools_hash.clone());
        let changed = previous_hash.as_deref().is_some_and(|old| old != hash);
        let admitted = config.approved && !changed;
        let records: Vec<mcp_servers::McpToolEntry> = tools
            .iter()
            .map(|tool| mcp_servers::McpToolEntry {
                server_id: config.id.clone(),
                name: tool.def.name.clone(),
                description: tool.def.description.clone(),
                input_schema: tool.def.parameters.to_string(),
                annotations: serde_json::to_string(&tool.annotations).ok(),
                approved: admitted,
            })
            .collect();
        let _ = mcp_servers::replace_tools(&db.0, &config.id, &records);
        let state = if admitted {
            mcp_servers::APPROVED
        } else {
            mcp_servers::PENDING
        };
        let _ = mcp_servers::set_approval(&db.0, &config.id, state, Some(&hash));
        admitted
    }
}

/// Stable content hash of a discovered tool set (name + description +
/// schema). A change flips the server back to pending approval.
pub fn tools_hash(tools: &[DiscoveredTool]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    for tool in tools {
        hasher.update(tool.def.name.as_bytes());
        hasher.update(b"\n");
        hasher.update(tool.def.description.as_bytes());
        hasher.update(b"\n");
        hasher.update(tool.def.parameters.to_string().as_bytes());
        hasher.update(b"\n--\n");
    }
    format!("{:x}", hasher.finalize())
}

#[async_trait]
impl Plugin for McpPlugin {
    fn id(&self) -> &str {
        "mcp"
    }

    async fn init(&self, ctx: &Context) -> Result<(), HarnessError> {
        let Some(registry) = ctx.service::<ToolRegistry>("tools").await else {
            return Err(HarnessError::PluginNotFound("tool registry".into()));
        };
        let mut clients = self.clients.lock().await;
        for config in &self.configs {
            let client = match &config.spec {
                McpServerSpec::Stdio {
                    name,
                    program,
                    args,
                    envs,
                } => {
                    let env_refs: Vec<(&str, &str)> =
                        envs.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
                    match StdioTransport::spawn(program, args, &env_refs) {
                        Ok(transport) => {
                            Arc::new(McpClient::new(name.clone(), Arc::new(transport)))
                        }
                        Err(error) => {
                            tracing::warn!(server = %name, %error, "MCP stdio server failed to start");
                            continue;
                        }
                    }
                }
                McpServerSpec::Http { name, url, headers } => Arc::new(McpClient::new(
                    name.clone(),
                    Arc::new(HttpTransport::new(url.clone(), headers.clone())),
                )),
            };
            if let Err(error) = client.negotiate().await {
                tracing::warn!(server = %client.name, %error, "MCP handshake failed");
                continue;
            }
            let tools = match client.list_tools().await {
                Ok(tools) => tools,
                Err(error) => {
                    tracing::warn!(server = %client.name, %error, "MCP tools/list failed");
                    continue;
                }
            };
            if self.admit_tools(config, &tools) {
                for tool in tools {
                    if let Err(error) = registry
                        .register(Arc::new(McpTool {
                            def: tool.def,
                            annotations: tool.annotations,
                            client: client.clone(),
                        }))
                        .await
                    {
                        tracing::warn!(server = %client.name, %error, "MCP tool registration failed");
                    }
                }
            } else {
                tracing::info!(
                    server = %client.name,
                    "MCP tools awaiting approval (new or changed tool set)"
                );
            }
            clients.push(client);
        }
        Ok(())
    }

    async fn dispose(&self) -> Result<(), HarnessError> {
        for c in self.clients.lock().await.iter() {
            c.transport.shutdown().await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str, schema: Value) -> Value {
        json!({
            "name": name,
            "description": "d",
            "inputSchema": schema,
            "annotations": { "readOnlyHint": true }
        })
    }

    #[test]
    fn annotations_use_hints_when_read_only_is_declared() {
        let ann = annotations_from_tool(&tool("t", json!({"type":"object"})));
        assert_eq!(ann.source, AnnotationSource::McpHints);
        assert!(ann.read_only);
        assert!(!ann.destructive);
        assert!(!ann.needs_approval());
    }

    #[test]
    fn annotations_fall_back_to_conservative_defaults() {
        let ann = annotations_from_tool(&json!({ "name": "t" }));
        assert_eq!(ann.source, AnnotationSource::McpDefault);
        assert!(ann.destructive);
        assert!(ann.needs_approval());
    }

    #[test]
    fn tool_hash_changes_with_schema_and_order_is_stable() {
        let one = DiscoveredTool {
            def: ToolDef::new("a", "d", json!({"type":"object"})),
            annotations: ToolAnnotations::mcp_default(),
        };
        let two = DiscoveredTool {
            def: ToolDef::new("a", "d", json!({"type":"object","required":["x"]})),
            annotations: ToolAnnotations::mcp_default(),
        };
        assert_eq!(
            tools_hash(std::slice::from_ref(&one)),
            tools_hash(std::slice::from_ref(&one))
        );
        assert_ne!(tools_hash(&[one]), tools_hash(&[two]));
    }

    struct MockTransport {
        discover: bool,
        methods: std::sync::Mutex<Vec<String>>,
        params: std::sync::Mutex<Vec<Value>>,
    }

    impl MockTransport {
        fn new(discover: bool) -> Self {
            Self {
                discover,
                methods: std::sync::Mutex::new(Vec::new()),
                params: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl McpTransport for MockTransport {
        async fn request(&self, method: &str, params: Value) -> Result<Value, HarnessError> {
            self.methods.lock().unwrap().push(method.to_string());
            self.params.lock().unwrap().push(params);
            match method {
                "server/discover" if self.discover => {
                    Ok(json!({ "protocolVersion": "2025-06-18" }))
                }
                "initialize" => Ok(json!({})),
                "tools/list" => Ok(json!({ "tools": [] })),
                _ => Err(HarnessError::PluginFailed {
                    plugin: "mcp:test".into(),
                    phase: "rpc",
                    message: format!("unsupported {method}"),
                }),
            }
        }
        async fn shutdown(&self) {}
    }

    #[tokio::test]
    async fn negotiate_prefers_discover_and_adds_meta() {
        let transport = Arc::new(MockTransport::new(true));
        let client = McpClient::new("srv", transport.clone());
        client.negotiate().await.unwrap();
        client.list_tools().await.unwrap();
        let methods = transport.methods.lock().unwrap().clone();
        assert_eq!(methods.first().map(String::as_str), Some("server/discover"));
        assert!(!methods.iter().any(|method| method == "initialize"));
        let params = transport.params.lock().unwrap().last().cloned().unwrap();
        assert_eq!(params["_meta"]["protocolVersion"], "2025-06-18");
    }

    #[tokio::test]
    async fn negotiate_falls_back_to_initialize() {
        let transport = Arc::new(MockTransport::new(false));
        let client = McpClient::new("srv", transport.clone());
        client.negotiate().await.unwrap();
        client.list_tools().await.unwrap();
        let methods = transport.methods.lock().unwrap().clone();
        assert!(methods.iter().any(|method| method == "initialize"));
        let params = transport.params.lock().unwrap().last().cloned().unwrap();
        assert!(params.get("_meta").is_none());
    }
}
