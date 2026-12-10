//! Memory tools for RoleAgent turns (ADR-0048 P1).
//!
//! `memory_write` writes project- or session-scoped memory; global writes are
//! structurally impossible here — the only route to global is
//! `memory_publish_global`, which records a pending grant for a human or the
//! steward to confirm (D4). Both tools take their identity from
//! [`ToolContext`], so the model cannot choose a different workspace/session.

use std::sync::Arc;

use async_trait::async_trait;

use crate::domain::{MemoryReader, MemoryScope};
use crate::plugins::memory::MemoryService;
use crate::providers::ToolDef;

use super::{Tool, ToolAnnotations, ToolContext, ToolError, ToolErrorCode, ToolResult};

/// Builds the reader for this turn, or an error when the turn has no session
/// binding (headless runs without a conversation cannot scope memory).
fn reader_for(ctx: &ToolContext) -> Result<MemoryReader, ToolError> {
    let workspace_id = ctx.workspace_id.clone().ok_or_else(|| {
        ToolError::new(
            ToolErrorCode::PermissionDenied,
            "memory tools need a workspace-bound session",
        )
    })?;
    let session_id = ctx.session_id.clone().ok_or_else(|| {
        ToolError::new(
            ToolErrorCode::PermissionDenied,
            "memory tools need a session id",
        )
    })?;
    Ok(MemoryReader::role(
        workspace_id,
        session_id,
        ctx.role_id.clone().unwrap_or_default(),
    ))
}

fn parse_scope(raw: Option<&str>) -> Option<MemoryScope> {
    match raw.map(str::trim) {
        None | Some("") | Some("session") => Some(MemoryScope::Session),
        Some("project") => Some(MemoryScope::Project),
        // Global is deliberately not reachable from this tool.
        _ => None,
    }
}

fn parse_tags(args: &serde_json::Value) -> Vec<String> {
    args.get("tags")
        .and_then(serde_json::Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

struct MemoryWriteTool;

#[async_trait]
impl Tool for MemoryWriteTool {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "memory_write".to_string(),
            description: "Write a durable fact into long-term memory. Scope \"project\" \
                 is shared with every agent in this workspace; scope \"session\" \
                 (default) is visible to this conversation only. Global memory is \
                 not writable from here — use memory_publish_global instead."
                .to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "content": {
                        "type": "string",
                        "description": "The fact to remember, self-contained and concise."
                    },
                    "scope": {
                        "type": "string",
                        "enum": ["session", "project"],
                        "description": "Where the fact should live. Defaults to session."
                    },
                    "tags": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional retrieval tags."
                    }
                },
                "required": ["content"],
                "additionalProperties": false
            }),
            reproducible: false,
        }
    }

    fn annotations(&self) -> Option<ToolAnnotations> {
        Some(ToolAnnotations::declared(false, false, false, false).with_timeout(5_000))
    }

    async fn call(&self, ctx: &ToolContext, arguments: &serde_json::Value) -> ToolResult {
        let reader = match reader_for(ctx) {
            Ok(reader) => reader,
            Err(error) => return ToolResult::Err(error),
        };
        let Some(content) = arguments
            .get("content")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|c| !c.is_empty())
        else {
            return ToolResult::Err(ToolError::new(
                ToolErrorCode::InvalidArguments,
                "content is required",
            ));
        };
        let Some(scope) = parse_scope(arguments.get("scope").and_then(serde_json::Value::as_str))
        else {
            return ToolResult::Err(ToolError::new(
                ToolErrorCode::InvalidArguments,
                "scope must be \"session\" or \"project\"",
            ));
        };
        let service = MemoryService::new(Arc::clone(&ctx.db_path));
        match service
            .remember_scoped(
                &reader,
                scope,
                content.to_string(),
                ctx.session_id.clone(),
                parse_tags(arguments),
                "note",
                false,
            )
            .await
        {
            Ok(entry) => ToolResult::ok(format!(
                "stored memory {} at {} scope",
                entry.id,
                entry.scope.as_str()
            )),
            Err(error) => ToolResult::Err(ToolError::internal(error.to_string())),
        }
    }
}

struct MemoryPublishGlobalTool;

#[async_trait]
impl Tool for MemoryPublishGlobalTool {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "memory_publish_global".to_string(),
            description: "Request that a fact be remembered across every project. \
                 This does NOT write anything by itself: it files a pending \
                 permission request that the user or the steward must confirm."
                .to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "content": {
                        "type": "string",
                        "description": "The fact that should become global memory."
                    }
                },
                "required": ["content"],
                "additionalProperties": false
            }),
            reproducible: false,
        }
    }

    fn annotations(&self) -> Option<ToolAnnotations> {
        Some(ToolAnnotations::declared(false, false, false, false).with_timeout(5_000))
    }

    async fn call(&self, ctx: &ToolContext, arguments: &serde_json::Value) -> ToolResult {
        let reader = match reader_for(ctx) {
            Ok(reader) => reader,
            Err(error) => return ToolResult::Err(error),
        };
        let Some(content) = arguments
            .get("content")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|c| !c.is_empty())
        else {
            return ToolResult::Err(ToolError::new(
                ToolErrorCode::InvalidArguments,
                "content is required",
            ));
        };
        match crate::services::memory_grants::request_publish_global(
            Arc::clone(&ctx.db_path),
            &reader,
            content.to_string(),
            ctx.session_id.clone(),
        )
        .await
        {
            Ok(grant) => ToolResult::ok(format!(
                "publish request {} is pending approval; nothing was written yet",
                grant.id
            )),
            Err(error) => ToolResult::Err(ToolError::internal(error.to_string())),
        }
    }
}

/// The memory tool set registered for RoleAgent turns.
pub fn memory_tools() -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(MemoryWriteTool) as Arc<dyn Tool>,
        Arc::new(MemoryPublishGlobalTool) as Arc<dyn Tool>,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::migrations;
    use std::sync::atomic::AtomicU32;
    use tokio_util::sync::CancellationToken;

    fn ctx(dir: &tempfile::TempDir) -> ToolContext {
        let path = dir.path().join("tools.db");
        let conn = rusqlite::Connection::open(&path).unwrap();
        migrations::run(&conn).unwrap();
        // memory_entries.source_session_id is a real FK: the turn's session
        // must exist before a scoped write can reference it.
        conn.execute(
            "INSERT INTO sessions (id, title, created_at, updated_at, workspace_id)
             VALUES ('s1', 't', 0, 0, 'ws1')",
            [],
        )
        .unwrap();
        ToolContext {
            db_path: Arc::from(path.to_string_lossy().to_string()),
            secrets: Arc::new(crate::providers::MemorySecretStore::default()),
            session_id: Some("s1".into()),
            workspace_id: Some("ws1".into()),
            role_id: Some("role-a".into()),
            bus: None,
            budget: Arc::new(AtomicU32::new(0)),
            cancel: CancellationToken::new(),
            authorization_handled: true,
        }
    }

    #[tokio::test]
    async fn write_defaults_to_session_scope_and_rejects_global() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(&dir);
        let ok = MemoryWriteTool
            .call(&ctx, &serde_json::json!({"content": "fact"}))
            .await;
        assert!(
            matches!(ok, ToolResult::Ok { .. }),
            "session write must succeed"
        );

        let bad = MemoryWriteTool
            .call(
                &ctx,
                &serde_json::json!({"content": "fact", "scope": "global"}),
            )
            .await;
        assert!(
            matches!(bad, ToolResult::Err(_)),
            "global scope must be refused"
        );
    }

    #[tokio::test]
    async fn publish_global_only_files_a_pending_grant() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(&dir);
        let out = MemoryPublishGlobalTool
            .call(&ctx, &serde_json::json!({"content": "shared fact"}))
            .await;
        assert!(matches!(out, ToolResult::Ok { .. }));
        let svc = MemoryService::new(Arc::clone(&ctx.db_path));
        let steward = MemoryReader::steward("ws1", "steward-sess", "role_steward_main");
        assert!(
            svc.list_scoped(&steward, 20).await.unwrap().is_empty(),
            "nothing may be written before confirmation"
        );
        assert_eq!(
            crate::services::memory_grants::list_pending(Arc::clone(&ctx.db_path), None)
                .await
                .unwrap()
                .len(),
            1
        );
    }
}
