//! Config bridge: runtime RPC channel from the Tauri shell to side-loaded
//! plugins that declare a `[config]` section (ADR 0036).
//!
//! The registry is a Context-owned service (qualifier `config_bridge`). When
//! the manifest declares `[config]`, `SideloadedPlugin::init` registers its
//! NPP connection here; the shell's `plugin_config_call` IPC resolves the
//! service and forwards the call.
//!
//! Security boundary: only `config/schema`, `config/get`, `config/set` are
//! forwarded. The host never calls config methods on a plugin whose manifest
//! does not declare `[config]`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncWrite};
use tokio::sync::RwLock;

use super::sideload::protocol::NppConnection;
use super::HarnessError;

/// Transport-agnostic NPP request surface (same pattern as EditorRpc).
#[async_trait]
pub trait ConfigRpc: Send + Sync {
    async fn rpc_request(&self, method: &str, params: Value) -> Result<Value, HarnessError>;
}

#[async_trait]
impl<R, W> ConfigRpc for NppConnection<R, W>
where
    R: AsyncBufRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    async fn rpc_request(&self, method: &str, params: Value) -> Result<Value, HarnessError> {
        self.request(method, params).await
    }
}

/// Budget for one config RPC round-trip. Mirrors the editor/hook budget.
pub const CONFIG_RPC_TIMEOUT: Duration = Duration::from_secs(5);

/// Accepted config methods (the manifest `[config]` section is the permission
/// boundary — only these three are forwarded).
const ALLOWED_METHODS: &[&str] = &["config/schema", "config/get", "config/set"];

/// Maps plugin ids to their live NPP connection.
#[derive(Default)]
pub struct ConfigBridgeRegistry {
    inner: RwLock<HashMap<String, Arc<dyn ConfigRpc>>>,
}

impl ConfigBridgeRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn register(&self, plugin_id: String, conn: Arc<dyn ConfigRpc>) {
        self.inner.write().await.insert(plugin_id, conn);
    }

    pub async fn remove(&self, plugin_id: &str) {
        self.inner.write().await.remove(plugin_id);
    }

    pub async fn is_registered(&self, plugin_id: &str) -> bool {
        self.inner.read().await.contains_key(plugin_id)
    }

    pub async fn call(
        &self,
        plugin_id: &str,
        method: &str,
        params: Value,
    ) -> Result<Value, HarnessError> {
        if !ALLOWED_METHODS.contains(&method) {
            return Err(HarnessError::PluginFailed {
                plugin: plugin_id.to_string(),
                phase: "config",
                message: format!("method '{method}' is not a valid config method"),
            });
        }
        let conn = {
            let map = self.inner.read().await;
            Arc::clone(
                map.get(plugin_id)
                    .ok_or_else(|| HarnessError::PluginNotFound(plugin_id.to_string()))?,
            )
        };
        let err = |message: String| HarnessError::PluginFailed {
            plugin: plugin_id.to_string(),
            phase: "config",
            message,
        };
        tokio::time::timeout(CONFIG_RPC_TIMEOUT, conn.rpc_request(method, params))
            .await
            .map_err(|_| {
                err(format!(
                    "{method} timed out after {}ms",
                    CONFIG_RPC_TIMEOUT.as_millis()
                ))
            })?
            .map_err(|e| err(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::{duplex, BufReader, DuplexStream};

    type TestConn =
        crate::harness::sideload::protocol::NppConnection<BufReader<DuplexStream>, DuplexStream>;

    async fn scripted_plugin(
        mut plugin_read: DuplexStream,
        mut plugin_write: DuplexStream,
        reply: Value,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut buf = vec![0u8; 8192];
        let n = plugin_read.read(&mut buf).await.unwrap();
        let req: Value = serde_json::from_slice(&buf[..n]).unwrap();
        let res = json!({"jsonrpc":"2.0","id":req["id"],"result":reply});
        plugin_write
            .write_all(format!("{res}\n").as_bytes())
            .await
            .unwrap();
    }

    fn conn_pair() -> (Arc<TestConn>, DuplexStream, DuplexStream) {
        let (host_read, plugin_write) = duplex(4096);
        let (plugin_read, host_write) = duplex(4096);
        (
            Arc::new(TestConn::new(BufReader::new(host_read), host_write)),
            plugin_read,
            plugin_write,
        )
    }

    #[tokio::test]
    async fn config_schema_call_forwards_to_plugin() {
        let registry = ConfigBridgeRegistry::new();
        let (conn, plugin_read, plugin_write) = conn_pair();
        registry.register("my-plugin".into(), conn).await;
        assert!(registry.is_registered("my-plugin").await);
        let driver = tokio::spawn(scripted_plugin(
            plugin_read,
            plugin_write,
            json!({"schema": {"type": "object", "properties": {"api_key": {"type": "string"}}}}),
        ));
        let result = registry
            .call("my-plugin", "config/schema", json!({}))
            .await
            .unwrap();
        driver.await.unwrap();
        assert_eq!(result["schema"]["type"], "object");
    }

    #[tokio::test]
    async fn config_get_call_forwards_to_plugin() {
        let registry = ConfigBridgeRegistry::new();
        let (conn, plugin_read, plugin_write) = conn_pair();
        registry.register("my-plugin".into(), conn).await;
        let driver = tokio::spawn(scripted_plugin(
            plugin_read,
            plugin_write,
            json!({"config": {"api_key": "secret"}}),
        ));
        let result = registry
            .call("my-plugin", "config/get", json!({}))
            .await
            .unwrap();
        driver.await.unwrap();
        assert_eq!(result["config"]["api_key"], "secret");
    }

    #[tokio::test]
    async fn config_set_call_forwards_to_plugin() {
        let registry = ConfigBridgeRegistry::new();
        let (conn, plugin_read, plugin_write) = conn_pair();
        registry.register("my-plugin".into(), conn).await;
        let driver = tokio::spawn(scripted_plugin(
            plugin_read,
            plugin_write,
            json!({"ok": true}),
        ));
        let result = registry
            .call(
                "my-plugin",
                "config/set",
                json!({"config": {"api_key": "new-secret"}}),
            )
            .await
            .unwrap();
        driver.await.unwrap();
        assert_eq!(result["ok"], true);
    }

    #[tokio::test]
    async fn disallowed_method_is_rejected() {
        let registry = ConfigBridgeRegistry::new();
        let (conn, _plugin_read, _plugin_write) = conn_pair();
        registry.register("my-plugin".into(), conn).await;
        let err = registry
            .call("my-plugin", "tools/call", json!({}))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("not a valid config method"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn unknown_plugin_is_not_found() {
        let registry = ConfigBridgeRegistry::new();
        let err = registry
            .call("ghost", "config/schema", json!({}))
            .await
            .unwrap_err();
        assert!(matches!(err, HarnessError::PluginNotFound(_)), "{err}");
    }

    #[tokio::test]
    async fn remove_drops_the_entry() {
        let registry = ConfigBridgeRegistry::new();
        let (conn, _plugin_read, _plugin_write) = conn_pair();
        registry.register("my-plugin".into(), conn).await;
        registry.remove("my-plugin").await;
        assert!(!registry.is_registered("my-plugin").await);
        assert!(registry
            .call("my-plugin", "config/schema", json!({}))
            .await
            .is_err());
    }
}
