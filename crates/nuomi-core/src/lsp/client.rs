//! LspClient: JSON-RPC 2.0 over stdio client for Language Server communication.
//!
//! Manages a single LS process: spawns it, sends requests/notifications,
//! receives responses/notifications, and handles the LSP initialize handshake.
//!
//! Architecture (ADR-0032 R1):
//! - A background tokio task reads messages from stdout and dispatches them:
//!   - Responses (`id` without `method`) → matched to pending requests
//!   - Server→client requests (`id` + `method`) → handled inline and replied
//!     (workDoneProgress/create, registerCapability, workspace/configuration,
//!     applyEdit, showMessageRequest); unknown requests get MethodNotFound so
//!     servers never stall waiting for a reply
//!   - Notifications (no `id`) → forwarded to an mpsc channel for consumers
//! - Requests support cancellation via `CancellationToken`; cancelling sends
//!   `$/cancelRequest` to the server and abandons the pending entry
//! - stderr is pumped in the background (prevents pipe-buffer deadlock) and
//!   drained by the manager into the LSP log ring buffer
//! - The write half is an `Arc<Mutex<Box<dyn AsyncWrite>>>` shared with the
//!   reader task so server→client requests can be replied to; the IO types are
//!   abstracted so tests can drive a full scenario over an in-memory duplex.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::process::Child;
use tokio::sync::{oneshot, Mutex};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use super::transport;
use super::types::{LspLanguageId, LspServerConfig};
use super::LspError;

type PendingMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>>;
type SharedWriter = Arc<Mutex<Box<dyn AsyncWrite + Unpin + Send>>>;

/// A JSON-RPC 2.0 message received from the server that is a notification
/// (no `id` field). Consumers receive these via the notification channel.
#[derive(Debug, Clone)]
pub struct ServerNotification {
    pub method: String,
    pub params: Value,
}

/// A `client/registerCapability` registration reported by the server.
/// `didChangeWatchedFiles` glob patterns land here (consumed by the file
/// watcher in ADR-0032 R4).
#[derive(Debug, Clone)]
pub struct DynamicRegistration {
    pub id: String,
    pub method: String,
    pub register_options: Value,
}

/// Handle to a running Language Server process.
pub struct LspClient {
    language: LspLanguageId,
    writer: SharedWriter,
    child: Option<Mutex<Child>>,
    next_id: AtomicU64,
    pending: PendingMap,
    notifications_rx: Mutex<tokio::sync::mpsc::UnboundedReceiver<ServerNotification>>,
    stderr_rx: Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<String>>>,
    registrations: Arc<Mutex<Vec<DynamicRegistration>>>,
    initialized: AtomicBool,
    config: LspServerConfig,
}

impl std::fmt::Debug for LspClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LspClient")
            .field("language", &self.language)
            .field("initialized", &self.initialized.load(Ordering::Relaxed))
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl LspClient {
    /// Spawn a Language Server process and start the background reader task.
    pub async fn spawn(config: LspServerConfig) -> Result<Self, LspError> {
        let language = config.language.clone();

        let mut last_err: Option<std::io::Error> = None;
        let mut child: Option<Child> = None;
        for candidate in spawn_candidates(&config.command) {
            let mut cmd = tokio::process::Command::new(&candidate);
            cmd.args(&config.args)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());

            if let Some(ref dir) = config.working_dir {
                cmd.current_dir(dir);
            }

            for (key, val) in &config.env {
                cmd.env(key, val);
            }

            apply_platform_spawn_tweaks(&mut cmd, &config.env);
            match cmd.spawn() {
                Ok(c) => {
                    child = Some(c);
                    break;
                }
                // On Windows, a bare command name may resolve to an extensionless
                // npm shell shim that CreateProcess cannot execute; retry the
                // `.cmd` / `.exe` variants before giving up.
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidData
                    ) =>
                {
                    tracing::debug!("LSP spawn candidate failed ({candidate}): {e}");
                    last_err = Some(e);
                }
                Err(e) => {
                    last_err = Some(e);
                    break;
                }
            }
        }

        let mut child = child.ok_or_else(|| {
            LspError::ProcessSpawn(format!(
                "{}: {}",
                config.command,
                last_err
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "no candidate spawned".into())
            ))
        })?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| LspError::ProcessSpawn("no stdin on child process".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| LspError::ProcessSpawn("no stdout on child process".into()))?;
        let stderr = child.stderr.take().map(|s| Box::new(s) as ChildStderrLike);

        Ok(Self::from_parts(
            language,
            config,
            Some(child),
            Box::new(stdin),
            Box::new(stdout),
            stderr,
        ))
    }

    /// Assemble a client from explicit IO halves. `child` is `None` in the
    /// in-memory (duplex) test mode. `stderr` is pumped into a channel that
    /// the manager drains into the log ring buffer.
    fn from_parts(
        language: LspLanguageId,
        config: LspServerConfig,
        child: Option<Child>,
        writer: Box<dyn AsyncWrite + Unpin + Send>,
        reader: Box<dyn AsyncRead + Unpin + Send>,
        stderr: Option<ChildStderrLike>,
    ) -> Self {
        let writer: SharedWriter = Arc::new(Mutex::new(writer));

        let (notifications_tx, notifications_rx) =
            tokio::sync::mpsc::unbounded_channel::<ServerNotification>();
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let registrations = Arc::new(Mutex::new(Vec::new()));

        {
            let pending_clone = Arc::clone(&pending);
            let writer_clone = Arc::clone(&writer);
            let registrations_clone = Arc::clone(&registrations);
            tokio::spawn(async move {
                read_loop(
                    BufReader::new(reader),
                    pending_clone,
                    notifications_tx,
                    writer_clone,
                    registrations_clone,
                )
                .await;
            });
        }

        let (stderr_tx, mut stderr_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        if let Some(stderr) = stderr {
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr);
                let mut line = String::new();
                loop {
                    line.clear();
                    match tokio::io::AsyncBufReadExt::read_line(&mut lines, &mut line).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            let trimmed = line.trim_end_matches(['\r', '\n']);
                            tracing::warn!(target: "nuomi::lsp::stderr", "{trimmed}");
                            if stderr_tx.send(trimmed.to_string()).is_err() {
                                break;
                            }
                        }
                    }
                }
            });
        } else {
            stderr_rx.close();
        }

        Self {
            language,
            writer,
            child: child.map(Mutex::new),
            next_id: AtomicU64::new(1),
            pending,
            notifications_rx: Mutex::new(notifications_rx),
            stderr_rx: Mutex::new(Some(stderr_rx)),
            registrations,
            initialized: AtomicBool::new(false),
            config,
        }
    }

    /// Send a JSON-RPC request and wait for the response.
    pub async fn request(&self, method: &str, params: Value) -> Result<Value, LspError> {
        let token = CancellationToken::new();
        self.request_cancellable(method, params, &token).await
    }

    /// Send a JSON-RPC request that can be cancelled while in flight.
    ///
    /// On cancellation the `$/cancelRequest` notification is sent to the
    /// server with the JSON-RPC id this request used, and the pending entry
    /// is abandoned (late responses are dropped by the reader).
    pub async fn request_cancellable(
        &self,
        method: &str,
        params: Value,
        token: &CancellationToken,
    ) -> Result<Value, LspError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });

        let (tx, rx) = oneshot::channel::<Value>();
        {
            let mut pending = self.pending.lock().await;
            pending.insert(id, tx);
        }

        let json_str = serde_json::to_string(&msg)
            .map_err(|e| LspError::Protocol(format!("serialize request: {e}")))?;

        {
            let mut writer = self.writer.lock().await;
            if let Err(e) = transport::write_message(&mut *writer, &json_str).await {
                let mut pending = self.pending.lock().await;
                pending.remove(&id);
                return Err(e);
            }
        }

        let deadline = Duration::from_secs(self.config.init_timeout_secs);
        tokio::select! {
            biased;
            _ = token.cancelled() => {
                {
                    let mut pending = self.pending.lock().await;
                    pending.remove(&id);
                }
                let _ = self
                    .notify("$/cancelRequest", json!({ "id": id }))
                    .await;
                Err(LspError::Cancelled)
            }
            reply = timeout(deadline, rx) => {
                match reply {
                    Ok(Ok(value)) => {
                        if let Some(error) = value.get("error") {
                            let code = error.get("code").and_then(|c| c.as_i64()).unwrap_or(-1) as i32;
                            let message = error
                                .get("message")
                                .and_then(|m| m.as_str())
                                .unwrap_or("unknown error")
                                .to_string();
                            Err(LspError::ServerError { code, message })
                        } else {
                            Ok(value.get("result").cloned().unwrap_or(Value::Null))
                        }
                    }
                    Ok(Err(_)) => Err(LspError::Protocol(format!(
                        "request {method} (id={id}): sender dropped"
                    ))),
                    Err(_) => {
                        let mut pending = self.pending.lock().await;
                        pending.remove(&id);
                        Err(LspError::Timeout(deadline))
                    }
                }
            }
        }
    }

    /// Send a JSON-RPC notification (no response expected).
    pub async fn notify(&self, method: &str, params: Value) -> Result<(), LspError> {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });

        let json_str = serde_json::to_string(&msg)
            .map_err(|e| LspError::Protocol(format!("serialize notification: {e}")))?;

        let mut writer = self.writer.lock().await;
        transport::write_message(&mut *writer, &json_str).await
    }

    /// Perform the LSP initialize handshake. `initialization_options` is
    /// injected verbatim as `initializationOptions` (empty object = none).
    pub async fn initialize(
        &self,
        root_uri: &str,
        initialization_options: &Value,
        workspace_folders: &[(String, String)],
    ) -> Result<Value, LspError> {
        // Single-root callers pass an empty list: keep the pre-ADR-0033
        // behaviour by declaring the root itself, so servers never see an
        // empty workspaceFolders array.
        let folders_json: Vec<Value> = if workspace_folders.is_empty() {
            vec![json!({ "uri": root_uri, "name": "workspace" })]
        } else {
            workspace_folders
                .iter()
                .map(|(uri, name)| json!({ "uri": uri, "name": name }))
                .collect()
        };
        let params = json!({
            "processId": std::process::id(),
            "rootUri": root_uri,
            "initializationOptions": initialization_options,
            "workspaceFolders": folders_json,
            "capabilities": {
                "textDocument": {
                    "completion": { "completionItem": { "snippetSupport": true } },
                    "hover": { "contentFormat": ["markdown", "plaintext"] },
                    "signatureHelp": { "signatureInformation": { "parameterInformation": { "labelOffsetSupport": true } } },
                    "synchronization": { "didSave": true, "willSave": false, "willSaveWaitUntil": false },
                    "definition": { "linkSupport": true },
                    "declaration": { "linkSupport": true },
                    "references": {},
                    "documentSymbol": { "hierarchicalDocumentSymbolSupport": true },
                    "formatting": {},
                    "diagnostics": {},
                },
                "workspace": {
                    "workspaceFolders": true,
                    "configuration": true,
                },
                "window": {
                    "workDoneProgress": true,
                },
            },
        });

        let result = self.request("initialize", params).await?;

        self.notify("initialized", json!({})).await?;
        self.initialized.store(true, Ordering::Relaxed);

        Ok(result)
    }

    /// Send `workspace/didChangeWorkspaceFolders` (ADR-0033 A3-2): focus
    /// switches add/remove folders dynamically on a live server.
    pub async fn notify_did_change_workspace_folders(
        &self,
        added: &[(String, String)],
        removed: &[String],
    ) -> Result<(), LspError> {
        let added_json: Vec<Value> = added
            .iter()
            .map(|(uri, name)| json!({ "uri": uri, "name": name }))
            .collect();
        let removed_json: Vec<Value> = removed.iter().map(|uri| json!({ "uri": uri })).collect();
        self.notify(
            "workspace/didChangeWorkspaceFolders",
            json!({ "event": { "added": added_json, "removed": removed_json } }),
        )
        .await
    }

    /// Send `textDocument/didOpen` notification.
    pub async fn did_open(
        &self,
        uri: &str,
        language_id: &str,
        version: i64,
        text: &str,
    ) -> Result<(), LspError> {
        self.notify(
            "textDocument/didOpen",
            json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": language_id,
                    "version": version,
                    "text": text,
                }
            }),
        )
        .await
    }

    /// Send `textDocument/didChange` notification (full content sync; the
    /// incremental shape arrives together with the DocStore, ADR-0032 R1).
    pub async fn did_change(&self, uri: &str, version: i64, text: &str) -> Result<(), LspError> {
        self.notify(
            "textDocument/didChange",
            json!({
                "textDocument": { "uri": uri, "version": version },
                "contentChanges": [{ "text": text }],
            }),
        )
        .await
    }

    /// Send `textDocument/didChange` with incremental content changes
    /// (DocStore-applied batches, forwarded in seq order).
    pub async fn did_change_incremental(
        &self,
        uri: &str,
        version: i64,
        changes: &[super::docstore::ContentChange],
    ) -> Result<(), LspError> {
        let content_changes: Vec<Value> = changes.iter().map(|c| c.to_lsp_json()).collect();
        self.notify(
            "textDocument/didChange",
            json!({
                "textDocument": { "uri": uri, "version": version },
                "contentChanges": content_changes,
            }),
        )
        .await
    }

    /// Send `textDocument/didClose` notification.
    pub async fn did_close(&self, uri: &str) -> Result<(), LspError> {
        self.notify(
            "textDocument/didClose",
            json!({
                "textDocument": { "uri": uri }
            }),
        )
        .await
    }

    /// Send `textDocument/didSave` notification.
    pub async fn did_save(&self, uri: &str, text: &str) -> Result<(), LspError> {
        self.notify(
            "textDocument/didSave",
            json!({
                "textDocument": { "uri": uri },
                "text": text,
            }),
        )
        .await
    }

    /// Request `textDocument/completion`.
    pub async fn completion(
        &self,
        uri: &str,
        line: u32,
        character: u32,
        token: &CancellationToken,
    ) -> Result<Value, LspError> {
        self.request_cancellable(
            "textDocument/completion",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line, "character": character },
            }),
            token,
        )
        .await
    }

    /// Request `textDocument/hover`.
    pub async fn hover(
        &self,
        uri: &str,
        line: u32,
        character: u32,
        token: &CancellationToken,
    ) -> Result<Value, LspError> {
        self.request_cancellable(
            "textDocument/hover",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line, "character": character },
            }),
            token,
        )
        .await
    }

    /// Request `textDocument/definition`.
    pub async fn definition(
        &self,
        uri: &str,
        line: u32,
        character: u32,
        token: &CancellationToken,
    ) -> Result<Value, LspError> {
        self.request_cancellable(
            "textDocument/definition",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line, "character": character },
            }),
            token,
        )
        .await
    }

    /// Request `textDocument/declaration`.
    pub async fn declaration(
        &self,
        uri: &str,
        line: u32,
        character: u32,
        token: &CancellationToken,
    ) -> Result<Value, LspError> {
        self.request_cancellable(
            "textDocument/declaration",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line, "character": character },
            }),
            token,
        )
        .await
    }

    /// Request `textDocument/references`.
    pub async fn references(
        &self,
        uri: &str,
        line: u32,
        character: u32,
        token: &CancellationToken,
    ) -> Result<Value, LspError> {
        self.request_cancellable(
            "textDocument/references",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line, "character": character },
                "context": { "includeDeclaration": true },
            }),
            token,
        )
        .await
    }

    /// Request `textDocument/signatureHelp`.
    pub async fn signature_help(
        &self,
        uri: &str,
        line: u32,
        character: u32,
        token: &CancellationToken,
    ) -> Result<Value, LspError> {
        self.request_cancellable(
            "textDocument/signatureHelp",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line, "character": character },
            }),
            token,
        )
        .await
    }

    /// Request `textDocument/formatting`.
    pub async fn formatting(
        &self,
        uri: &str,
        token: &CancellationToken,
    ) -> Result<Value, LspError> {
        self.request_cancellable(
            "textDocument/formatting",
            json!({
                "textDocument": { "uri": uri },
                "options": { "tabSize": 4, "insertSpaces": true },
            }),
            token,
        )
        .await
    }

    /// Request `textDocument/documentSymbol`.
    pub async fn document_symbols(
        &self,
        uri: &str,
        token: &CancellationToken,
    ) -> Result<Value, LspError> {
        self.request_cancellable(
            "textDocument/documentSymbol",
            json!({
                "textDocument": { "uri": uri },
            }),
            token,
        )
        .await
    }

    /// Request `textDocument/prepareCallHierarchy` (ADR-0032 R4-10): the
    /// callable item(s) at the cursor (methods/functions), the seeds for the
    /// incoming/outgoing hierarchy queries.
    pub async fn prepare_call_hierarchy(
        &self,
        uri: &str,
        line: u32,
        character: u32,
        token: &CancellationToken,
    ) -> Result<Value, LspError> {
        self.request_cancellable(
            "textDocument/prepareCallHierarchy",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line, "character": character },
            }),
            token,
        )
        .await
    }

    /// Request `callHierarchy/incomingCalls`: callers of the prepared item.
    pub async fn incoming_calls(
        &self,
        item: &Value,
        token: &CancellationToken,
    ) -> Result<Value, LspError> {
        self.request_cancellable(
            "callHierarchy/incomingCalls",
            json!({ "item": item }),
            token,
        )
        .await
    }

    /// Request `callHierarchy/outgoingCalls`: callees of the prepared item.
    pub async fn outgoing_calls(
        &self,
        item: &Value,
        token: &CancellationToken,
    ) -> Result<Value, LspError> {
        self.request_cancellable(
            "callHierarchy/outgoingCalls",
            json!({ "item": item }),
            token,
        )
        .await
    }

    /// Request `textDocument/prepareTypeHierarchy` (ADR-0032 R4-12): the
    /// type item(s) at the cursor — seeds for supertypes/subtypes queries.
    pub async fn prepare_type_hierarchy(
        &self,
        uri: &str,
        line: u32,
        character: u32,
        token: &CancellationToken,
    ) -> Result<Value, LspError> {
        self.request_cancellable(
            "textDocument/prepareTypeHierarchy",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line, "character": character },
            }),
            token,
        )
        .await
    }

    /// Request `typeHierarchy/supertypes`: parents of the prepared type item.
    pub async fn supertypes(
        &self,
        item: &Value,
        token: &CancellationToken,
    ) -> Result<Value, LspError> {
        self.request_cancellable("typeHierarchy/supertypes", json!({ "item": item }), token)
            .await
    }

    /// Request `typeHierarchy/subtypes`: children of the prepared type item.
    pub async fn subtypes(
        &self,
        item: &Value,
        token: &CancellationToken,
    ) -> Result<Value, LspError> {
        self.request_cancellable("typeHierarchy/subtypes", json!({ "item": item }), token)
            .await
    }

    /// Request `textDocument/prepareRename` (ADR-0031 M2).
    pub async fn prepare_rename(
        &self,
        uri: &str,
        line: u32,
        character: u32,
        token: &CancellationToken,
    ) -> Result<Value, LspError> {
        self.request_cancellable(
            "textDocument/prepareRename",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line, "character": character },
            }),
            token,
        )
        .await
    }

    /// Request `textDocument/rename` (ADR-0031 M2).
    pub async fn rename(
        &self,
        uri: &str,
        line: u32,
        character: u32,
        new_name: &str,
        token: &CancellationToken,
    ) -> Result<Value, LspError> {
        self.request_cancellable(
            "textDocument/rename",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line, "character": character },
                "newName": new_name,
            }),
            token,
        )
        .await
    }

    /// Request `workspace/symbol` (ADR-0031 M2).
    pub async fn workspace_symbol(
        &self,
        query: &str,
        token: &CancellationToken,
    ) -> Result<Value, LspError> {
        self.request_cancellable(
            "workspace/symbol",
            json!({
                "query": query,
            }),
            token,
        )
        .await
    }

    /// Request `textDocument/typeDefinition` (ADR-0031 M3).
    pub async fn type_definition(
        &self,
        uri: &str,
        line: u32,
        character: u32,
        token: &CancellationToken,
    ) -> Result<Value, LspError> {
        self.request_cancellable(
            "textDocument/typeDefinition",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line, "character": character },
            }),
            token,
        )
        .await
    }

    /// Request `textDocument/implementation` (ADR-0031 M3).
    pub async fn implementation(
        &self,
        uri: &str,
        line: u32,
        character: u32,
        token: &CancellationToken,
    ) -> Result<Value, LspError> {
        self.request_cancellable(
            "textDocument/implementation",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line, "character": character },
            }),
            token,
        )
        .await
    }

    /// Request `textDocument/codeAction` (ADR-0031 M3). `diagnostics` is the
    /// client-side diagnostic list (Monaco markers mapped back to LSP shape)
    /// that some servers require before offering quick fixes.
    pub async fn code_action(
        &self,
        uri: &str,
        line: u32,
        character: u32,
        diagnostics: Value,
        token: &CancellationToken,
    ) -> Result<Value, LspError> {
        self.request_cancellable(
            "textDocument/codeAction",
            json!({
                "textDocument": { "uri": uri },
                "range": { "start": { "line": line, "character": character }, "end": { "line": line, "character": character } },
                "context": { "diagnostics": diagnostics },
            }),
            token,
        )
        .await
    }

    /// Try to receive the next server notification (non-blocking).
    pub async fn try_recv_notification(&self) -> Option<ServerNotification> {
        let mut rx = self.notifications_rx.lock().await;
        rx.try_recv().ok()
    }

    /// Receive the next server notification (blocking, with timeout).
    pub async fn recv_notification(&self, dur: Duration) -> Option<ServerNotification> {
        let mut rx = self.notifications_rx.lock().await;
        timeout(dur, rx.recv()).await.ok().flatten()
    }

    /// Try to receive the next stderr line (non-blocking). The manager drains
    /// this into the LSP log ring buffer.
    pub async fn try_recv_stderr(&self) -> Option<String> {
        let mut rx = self.stderr_rx.lock().await;
        rx.as_mut().and_then(|rx| rx.try_recv().ok())
    }

    /// Snapshot of dynamic registrations reported via `client/registerCapability`.
    pub async fn dynamic_registrations(&self) -> Vec<DynamicRegistration> {
        self.registrations.lock().await.clone()
    }

    /// Whether the initialize handshake has completed.
    pub fn is_initialized(&self) -> bool {
        self.initialized.load(Ordering::Relaxed)
    }

    /// Language this client serves.
    pub fn language(&self) -> &LspLanguageId {
        &self.language
    }

    /// Shut down the Language Server gracefully.
    pub async fn shutdown(&self) -> Result<(), LspError> {
        if self.is_initialized() {
            let _ = self.request("shutdown", json!({})).await;
            self.notify("exit", json!({})).await.ok();
        }
        if let Some(ref child) = self.child {
            let mut child = child.lock().await;
            let _ = child.kill().await;
        }
        Ok(())
    }

    /// Check if the child process is still running (always true in duplex mode).
    pub async fn is_alive(&self) -> bool {
        match &self.child {
            None => true,
            Some(child) => matches!(child.lock().await.try_wait(), Ok(None)),
        }
    }
}

impl Drop for LspClient {
    fn drop(&mut self) {
        // Best-effort kill; async shutdown should have been called already.
        if let Some(child) = &self.child {
            if let Ok(mut child) = child.try_lock() {
                let _ = child.start_kill();
            }
        }
    }
}

/// stderr half: a real child pipe in process mode, `None` in duplex mode.
type ChildStderrLike = Box<dyn tokio::io::AsyncRead + Unpin + Send>;

/// Spawn command candidates: on Windows a bare command name may resolve to an
/// extensionless npm shim, so retry the `.cmd` and `.exe` variants.
fn spawn_candidates(command: &str) -> Vec<String> {
    let has_ext = std::path::Path::new(command)
        .extension()
        .is_some_and(|e| !e.is_empty());
    if has_ext {
        return vec![command.to_string()];
    }
    #[cfg(windows)]
    {
        // Prefer real executables and cmd shims over the extensionless
        // Unix-shell copies shipped alongside them (npm ships both). A bare
        // name can be a POSIX script that CreateProcess rejects with
        // ERROR_BAD_EXE_FORMAT (os error 193).
        vec![
            format!("{command}.exe"),
            format!("{command}.cmd"),
            format!("{command}.bat"),
            format!("{command}.com"),
            command.to_string(),
        ]
    }
    #[cfg(not(windows))]
    {
        vec![command.to_string()]
    }
}

/// PATH used for command probes: GUI-launched macOS apps need the same
/// /etc/paths augmentation the spawn path applies.
fn effective_path() -> Option<std::ffi::OsString> {
    #[cfg(target_os = "macos")]
    {
        augment_macos_path(std::env::var_os("PATH"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        std::env::var_os("PATH")
    }
}

/// True when `command` resolves to an existing file. Absolute / relative paths
/// are checked directly; bare names scan PATH with the same Windows extension
/// variants the spawn path tries. No process is started — this is the cheap
/// "is the server installed?" probe behind the settings panel.
pub(crate) fn command_available(command: &str) -> bool {
    let command = command.trim().trim_matches('"');
    if command.is_empty() {
        return false;
    }
    let path = std::path::Path::new(command);
    if path.is_absolute() || command.contains('/') || command.contains('\\') {
        return path.is_file();
    }
    let Some(paths) = effective_path() else {
        return false;
    };
    std::env::split_paths(&paths).any(|dir| {
        spawn_candidates(command)
            .iter()
            .any(|candidate| dir.join(candidate).is_file())
    })
}

/// Platform-specific spawn adjustments:
/// - Windows: `CREATE_NO_WINDOW` so console servers don't flash a terminal.
/// - macOS: GUI apps launched from Finder/Dock lack the login-shell PATH;
///   augment from `/etc/paths` + `/etc/paths.d/*` unless the caller set PATH.
#[cfg(target_os = "macos")]
fn apply_platform_spawn_tweaks(cmd: &mut tokio::process::Command, env: &[(String, String)]) {
    let caller_set_path = env.iter().any(|(k, _)| k == "PATH");
    if !caller_set_path {
        if let Some(augmented) = augment_macos_path(std::env::var_os("PATH")) {
            cmd.env("PATH", augmented);
        }
    }
}

#[cfg(windows)]
fn apply_platform_spawn_tweaks(cmd: &mut tokio::process::Command, _env: &[(String, String)]) {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(any(target_os = "macos", windows)))]
fn apply_platform_spawn_tweaks(_cmd: &mut tokio::process::Command, _env: &[(String, String)]) {}

/// Read `/etc/paths` and `/etc/paths.d/*`, returning the existing PATH with
/// missing entries prepended (extra-first, matching login-shell precedence).
#[cfg(target_os = "macos")]
fn augment_macos_path(existing: Option<std::ffi::OsString>) -> Option<std::ffi::OsString> {
    fn read_lines(path: &std::path::Path) -> Vec<String> {
        match std::fs::read_to_string(path) {
            Ok(content) => content
                .lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    let mut extras: Vec<String> = read_lines(std::path::Path::new("/etc/paths"));
    if let Ok(entries) = std::fs::read_dir("/etc/paths.d") {
        let mut files: Vec<_> = entries.flatten().map(|e| e.path()).collect();
        files.sort();
        for file in files {
            extras.extend(read_lines(&file));
        }
    }
    if extras.is_empty() {
        return None;
    }

    let current: Vec<String> = existing
        .as_ref()
        .map(|p| {
            p.to_string_lossy()
                .split(':')
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .collect()
        })
        .unwrap_or_default();

    let mut parts: Vec<String> = Vec::new();
    for entry in extras.into_iter().chain(current) {
        if !parts.contains(&entry) {
            parts.push(entry);
        }
    }
    Some(std::ffi::OsString::from(parts.join(":")))
}

/// Reply to a server→client request with a result.
async fn reply_result(writer: &SharedWriter, id: &Value, result: Value) {
    let msg = json!({ "jsonrpc": "2.0", "id": id, "result": result });
    send_raw(writer, &msg).await;
}

/// Reply to a server→client request with a JSON-RPC error.
async fn reply_error(writer: &SharedWriter, id: &Value, code: i64, message: &str) {
    let msg = json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message },
    });
    send_raw(writer, &msg).await;
}

async fn send_raw(writer: &SharedWriter, msg: &Value) {
    let Ok(json_str) = serde_json::to_string(msg) else {
        return;
    };
    let mut writer = writer.lock().await;
    if let Err(e) = transport::write_message(&mut *writer, &json_str).await {
        tracing::warn!("LSP: failed to send message to server: {e}");
    }
}

/// The LSP "method not found" error code.
const METHOD_NOT_FOUND: i64 = -32601;

/// Handle a server→client request. Each handler replies inline; unknown
/// methods get `MethodNotFound` so servers that expect an answer never stall.
async fn handle_server_request(
    method: &str,
    params: &Value,
    id: &Value,
    writer: &SharedWriter,
    registrations: &Arc<Mutex<Vec<DynamicRegistration>>>,
) {
    match method {
        "window/workDoneProgress/create" => {
            reply_result(writer, id, Value::Null).await;
        }
        "client/registerCapability" => {
            if let Some(list) = params.get("registrations").and_then(|r| r.as_array()) {
                let mut regs = registrations.lock().await;
                for reg in list {
                    let entry = DynamicRegistration {
                        id: reg
                            .get("id")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        method: reg
                            .get("method")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        register_options: reg
                            .get("registerOptions")
                            .cloned()
                            .unwrap_or(Value::Null),
                    };
                    tracing::debug!(target: "nuomi::lsp", "dynamic registration: {}", entry.method);
                    regs.push(entry);
                }
            }
            reply_result(writer, id, Value::Null).await;
        }
        "workspace/configuration" => {
            // v1: no user-facing LSP settings yet — answer `null` per item
            // (the VS Code convention for "section not configured").
            let count = params
                .get("items")
                .and_then(|i| i.as_array())
                .map(|a| a.len())
                .unwrap_or(0);
            reply_result(writer, id, json!(vec![Value::Null; count])).await;
        }
        "workspace/applyEdit" => {
            reply_result(writer, id, json!({ "applied": false })).await;
        }
        "window/showMessageRequest" => {
            // Pick no action.
            reply_result(writer, id, Value::Null).await;
        }
        _ => {
            reply_error(
                writer,
                id,
                METHOD_NOT_FOUND,
                &format!("method not supported: {method}"),
            )
            .await;
        }
    }
}

/// Background reader loop: reads messages from stdout and dispatches them.
async fn read_loop(
    mut reader: BufReader<Box<dyn AsyncRead + Unpin + Send>>,
    pending: PendingMap,
    notifications_tx: tokio::sync::mpsc::UnboundedSender<ServerNotification>,
    writer: SharedWriter,
    registrations: Arc<Mutex<Vec<DynamicRegistration>>>,
) {
    loop {
        match transport::read_message(&mut reader).await {
            Ok(json_str) => {
                let value: Value = match serde_json::from_str(&json_str) {
                    Ok(v) => v,
                    Err(e) => {
                        tracing::warn!("LSP: invalid JSON from server: {e}");
                        continue;
                    }
                };

                let has_id = value.get("id").is_some_and(|i| !i.is_null());
                let method = value.get("method").and_then(|m| m.as_str());

                match (has_id, method) {
                    // Response to one of our requests.
                    (true, None) => {
                        if let Some(id) = value.get("id").and_then(|i| i.as_u64()) {
                            let mut map = pending.lock().await;
                            if let Some(sender) = map.remove(&id) {
                                let _ = sender.send(value);
                            }
                        }
                    }
                    // Server→client request: must be answered.
                    (true, Some(method)) => {
                        let id = value.get("id").cloned().unwrap_or(Value::Null);
                        let params = value.get("params").cloned().unwrap_or(Value::Null);
                        handle_server_request(method, &params, &id, &writer, &registrations).await;
                    }
                    // Notification.
                    (false, Some(method)) => {
                        let params = value.get("params").cloned().unwrap_or(Value::Null);
                        let _ = notifications_tx.send(ServerNotification {
                            method: method.to_string(),
                            params,
                        });
                    }
                    (false, None) => {
                        tracing::warn!("LSP: message without id and method from server");
                    }
                }
            }
            Err(e) => {
                tracing::info!("LSP reader loop exiting: {e}");
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lsp::transport::encode_frame;
    use crate::lsp::types::LspServerStatus;
    use tokio::io::DuplexStream;

    // ---------- unit fixtures ----------

    #[test]
    fn lsp_language_id_display() {
        let id = LspLanguageId::new("python");
        assert_eq!(id.to_string(), "python");
        assert_eq!(id.as_str(), "python");
    }

    #[test]
    fn lsp_server_config_builder() {
        let cfg = LspServerConfig::new("go", "gopls")
            .with_args(vec!["serve".into()])
            .with_enabled(false);

        assert_eq!(cfg.language.as_str(), "go");
        assert_eq!(cfg.command, "gopls");
        assert_eq!(cfg.args, vec!["serve"]);
        assert!(!cfg.enabled);
    }

    #[test]
    fn lsp_server_status_is_ready() {
        assert!(LspServerStatus::Ready.is_ready());
        assert!(!LspServerStatus::NotStarted.is_ready());
        assert!(LspServerStatus::Failed("oops".into()).is_failed());
    }

    #[test]
    fn server_notification_struct() {
        let n = ServerNotification {
            method: "textDocument/publishDiagnostics".into(),
            params: json!({"uri": "file:///test.py"}),
        };
        assert_eq!(n.method, "textDocument/publishDiagnostics");
    }

    #[test]
    fn command_available_probes_paths_without_spawning() {
        let exe = std::env::current_exe().expect("current test executable");
        assert!(command_available(&exe.to_string_lossy()));
        assert!(!command_available("/definitely/not/here/nuomi-missing-ls"));
        assert!(!command_available("nuomi-definitely-missing-ls"));
        assert!(!command_available(""));
        assert!(!command_available("   "));
    }

    #[test]
    fn spawn_candidates_variants() {
        #[cfg(windows)]
        assert_eq!(
            spawn_candidates("rust-analyzer"),
            vec![
                "rust-analyzer.exe".to_string(),
                "rust-analyzer.cmd".to_string(),
                "rust-analyzer.bat".to_string(),
                "rust-analyzer.com".to_string(),
                "rust-analyzer".to_string(),
            ]
        );
        #[cfg(not(windows))]
        assert_eq!(
            spawn_candidates("rust-analyzer"),
            vec!["rust-analyzer".to_string()]
        );
        assert_eq!(
            spawn_candidates("python.exe"),
            vec!["python.exe".to_string()]
        );
    }

    // ---------- duplex scenario helpers ----------

    /// A fake language server speaking LSP over the other end of a duplex.
    /// Each scenario drives frames manually for full control over ordering.
    struct MockServer {
        stream: DuplexStream,
    }

    impl MockServer {
        fn new(duplex: DuplexStream) -> Self {
            Self { stream: duplex }
        }

        async fn send(&mut self, json: &str) {
            use tokio::io::AsyncWriteExt;
            let frame = encode_frame(json);
            self.stream.write_all(frame.as_bytes()).await.unwrap();
            self.stream.flush().await.unwrap();
        }

        /// Read the next frame sent by the client, returning the parsed JSON.
        async fn recv(&mut self) -> Value {
            use tokio::io::AsyncReadExt;
            let mut header = Vec::new();
            // Read until \r\n\r\n
            let mut byte = [0u8; 1];
            loop {
                let n = self.stream.read(&mut byte).await.unwrap();
                assert!(n > 0, "mock server hit EOF while reading header");
                header.push(byte[0]);
                if header.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            let header_str = String::from_utf8(header).unwrap();
            let len: usize = header_str
                .strip_prefix("Content-Length: ")
                .expect("frame header")
                .trim()
                .parse()
                .expect("content length");
            let mut body = vec![0u8; len];
            self.stream.read_exact(&mut body).await.unwrap();
            serde_json::from_slice(&body).unwrap()
        }

        /// Read the next client→server *response/request* frame, skipping
        /// notifications (e.g. the trailing `initialized` handshake frame).
        async fn recv_request(&mut self) -> Value {
            loop {
                let msg = self.recv().await;
                if !msg["id"].is_null() {
                    return msg;
                }
            }
        }
    }

    /// Build a client/server pair connected over an in-memory duplex.
    async fn make_pair(buffer: usize) -> (LspClient, MockServer) {
        let (client_side, server_side) = tokio::io::duplex(buffer);
        let (client_reader, client_writer) = tokio::io::split(client_side);
        let config = LspServerConfig::new("python", "mock-ls");
        let client = LspClient::from_parts(
            LspLanguageId::new("python"),
            config,
            None,
            Box::new(client_writer),
            Box::new(client_reader),
            None,
        );
        (client, MockServer::new(server_side))
    }

    // ---------- duplex scenarios ----------

    #[tokio::test]
    async fn duplex_initialize_roundtrip() {
        let (client, mut server) = make_pair(4096).await;
        let client = Arc::new(client);

        // Drive the client in the background: a plain future would never be
        // polled while `server.recv()` occupies the single-threaded executor.
        let c2 = Arc::clone(&client);
        let init_fut = tokio::spawn(async move {
            c2.initialize("file:///proj", &serde_json::json!({}), &[])
                .await
        });

        // Client sends initialize request.
        let req = server.recv().await;
        assert_eq!(req["method"], "initialize");
        assert_eq!(
            req["params"]["capabilities"]["window"]["workDoneProgress"],
            true
        );
        assert_eq!(
            req["params"]["capabilities"]["workspace"]["configuration"],
            true
        );
        let req_id = req["id"].as_u64().unwrap();

        // Server answers, then client sends `initialized` notification.
        server
            .send(
                &json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": { "capabilities": {} }
                })
                .to_string(),
            )
            .await;

        let result = init_fut.await.unwrap().unwrap();
        assert_eq!(result["capabilities"], json!({}));

        let notif = server.recv().await;
        assert_eq!(notif["method"], "initialized");
        assert!(client.is_initialized());
    }

    #[tokio::test]
    async fn duplex_initialize_keeps_multi_root_workspace_folders() {
        let (client, mut server) = make_pair(4096).await;
        let client = Arc::new(client);
        let c2 = Arc::clone(&client);
        let folders = vec![
            ("file:///proj/a".to_string(), "a".to_string()),
            ("file:///proj/b".to_string(), "b".to_string()),
        ];
        let init_fut = tokio::spawn(async move {
            c2.initialize("file:///proj/a", &serde_json::json!({}), &folders)
                .await
        });

        let req = server.recv().await;
        assert_eq!(req["method"], "initialize");
        // Regression: a second hardcoded `workspaceFolders` key used to
        // overwrite the multi-root list with a single root.
        let wf = req["params"]["workspaceFolders"].as_array().unwrap();
        assert_eq!(wf.len(), 2);
        assert_eq!(wf[0]["uri"], "file:///proj/a");
        assert_eq!(wf[1]["name"], "b");

        let req_id = req["id"].as_u64().unwrap();
        server
            .send(
                &json!({"jsonrpc": "2.0", "id": req_id, "result": {"capabilities": {}}})
                    .to_string(),
            )
            .await;
        init_fut.await.unwrap().unwrap();
        let notif = server.recv().await;
        assert_eq!(notif["method"], "initialized");
    }

    #[tokio::test]
    async fn duplex_server_request_gets_replied() {
        let (client, mut server) = make_pair(4096).await;
        let client = Arc::new(client);
        let c2 = Arc::clone(&client);
        let init_fut = tokio::spawn(async move {
            c2.initialize("file:///proj", &serde_json::json!({}), &[])
                .await
        });

        let req = server.recv().await;
        let req_id = req["id"].as_u64().unwrap();
        server
            .send(&json!({"jsonrpc": "2.0", "id": req_id, "result": {}}).to_string())
            .await;
        init_fut.await.unwrap().unwrap();

        // Server pushes a server→client request; client must answer, otherwise
        // many servers stall (ADR-0032 R1 反向请求处理).
        server
            .send(
                &json!({
                    "jsonrpc": "2.0",
                    "id": "srv-1",
                    "method": "client/registerCapability",
                    "params": { "registrations": [{ "id": "r1", "method": "workspace/didChangeWatchedFiles", "registerOptions": { "watchers": [{ "globPattern": "**/*.py" }] } }] }
                })
                .to_string(),
            )
            .await;

        let reply = server.recv_request().await;
        assert_eq!(reply["id"], "srv-1");
        assert!(reply["result"].is_null());
        assert!(!reply.as_object().unwrap().contains_key("error"));

        // Registration was recorded for the watcher (R4).
        let regs = client.dynamic_registrations().await;
        assert_eq!(regs.len(), 1);
        assert_eq!(regs[0].method, "workspace/didChangeWatchedFiles");

        // Unknown method → MethodNotFound so the server never stalls.
        server
            .send(
                &json!({"jsonrpc": "2.0", "id": 42, "method": "some/futureMethod", "params": {}})
                    .to_string(),
            )
            .await;
        let reply = server.recv_request().await;
        assert_eq!(reply["id"], 42);
        assert_eq!(reply["error"]["code"], -32601);
    }

    #[tokio::test]
    async fn duplex_configuration_reply_per_item() {
        let (client, mut server) = make_pair(4096).await;
        let client = Arc::new(client);
        let c2 = Arc::clone(&client);
        let init_fut = tokio::spawn(async move {
            c2.initialize("file:///proj", &serde_json::json!({}), &[])
                .await
        });

        let req = server.recv().await;
        let req_id = req["id"].as_u64().unwrap();
        server
            .send(&json!({"jsonrpc": "2.0", "id": req_id, "result": {}}).to_string())
            .await;
        init_fut.await.unwrap().unwrap();

        server
            .send(
                &json!({
                    "jsonrpc": "2.0",
                    "id": 7,
                    "method": "workspace/configuration",
                    "params": { "items": [{ "section": "python" }, { "section": "editor" }] }
                })
                .to_string(),
            )
            .await;

        let reply = server.recv_request().await;
        let items = reply["result"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert!(items.iter().all(|v| v.is_null()));
    }

    #[tokio::test]
    async fn duplex_cancel_sends_cancel_request() {
        let (client, mut server) = make_pair(4096).await;

        let token = CancellationToken::new();
        let request_token = token.clone();
        let req_fut = tokio::spawn(async move {
            client
                .request_cancellable("workspace/symbol", json!({"query": "x"}), &request_token)
                .await
        });

        // Read the outgoing request so the server has "seen" it.
        let req = server.recv().await;
        let req_id = req["id"].as_u64().unwrap();

        // Cancel while in flight.
        token.cancel();
        let err = req_fut.await.unwrap().unwrap_err();
        assert!(matches!(err, LspError::Cancelled));

        // The server receives $/cancelRequest for that id.
        let cancel = server.recv().await;
        assert_eq!(cancel["method"], "$/cancelRequest");
        assert_eq!(cancel["params"]["id"], req_id);

        // A late response for the abandoned id is dropped silently.
        server
            .send(&json!({"jsonrpc": "2.0", "id": req_id, "result": []}).to_string())
            .await;
        // Give the reader a beat; no pending entry remains.
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    #[tokio::test]
    async fn duplex_notifications_forwarded() {
        let (client, mut server) = make_pair(4096).await;

        server
            .send(
                &json!({
                    "jsonrpc": "2.0",
                    "method": "textDocument/publishDiagnostics",
                    "params": { "uri": "file:///a.py", "diagnostics": [] }
                })
                .to_string(),
            )
            .await;

        let notif = client.recv_notification(Duration::from_secs(2)).await;
        let notif = notif.expect("notification forwarded");
        assert_eq!(notif.method, "textDocument/publishDiagnostics");
        assert_eq!(notif.params["uri"], "file:///a.py");
    }
}
