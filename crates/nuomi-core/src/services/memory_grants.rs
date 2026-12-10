//! Memory scope grant service (ADR-0048 D2/D4/D8, P1).
//!
//! Grants are the only path across scopes. Confirming one materialises a copy
//! in `memory_entries` (scope = target, `origin_memory_id` + `grant_id` set) and
//! revoking invalidates that copy. Read predicates are never widened, so a
//! leaked grant id cannot expose rows the reader could not otherwise see.

use std::sync::Arc;

use tokio::task::spawn_blocking;

use crate::domain::{
    now_ms, GrantKind, GrantStatus, MemoryEntry, MemoryGrant, MemoryReader, MemoryScope,
};
use crate::store::repos;
use crate::store::StoreError;

#[derive(Debug, thiserror::Error)]
pub enum GrantError {
    #[error("grant store error: {0}")]
    Store(#[from] StoreError),
    #[error("grant {0} is not pending")]
    NotPending(String),
    #[error("grant {0} has no target workspace")]
    MissingTarget(String),
}

fn join_error(e: tokio::task::JoinError) -> StoreError {
    StoreError::Sqlite(rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
}

/// A RoleAgent (or the steward) asks to publish a fact at global scope. The
/// fact is **not** written until a human or the steward confirms it.
pub async fn request_publish_global(
    db_path: Arc<str>,
    reader: &MemoryReader,
    content: String,
    source_session_id: Option<String>,
) -> Result<MemoryGrant, GrantError> {
    let requested_by = match (&reader.audience, &reader.role_id) {
        (crate::domain::MemoryAudience::Role, Some(role)) => format!("role:{role}"),
        (crate::domain::MemoryAudience::Steward, _) => "steward".to_string(),
        _ => "user".to_string(),
    };
    let grant = MemoryGrant {
        id: crate::domain::new_id(),
        kind: GrantKind::PublishGlobal,
        origin_memory_id: None,
        target_workspace_id: None,
        target_session_id: None,
        content,
        requested_by,
        decided_by: None,
        status: GrantStatus::Pending,
        source_session_id,
        created_at: now_ms(),
        decided_at: None,
    };
    let g = grant.clone();
    spawn_blocking(move || {
        let db = crate::store::Db::open(&db_path)?;
        crate::store::migrations::run(&db.0)?;
        repos::memory_grants::insert(&db.0, &g)
    })
    .await
    .map_err(join_error)??;
    Ok(grant)
}

/// The steward dispatches a global fact into one project (ADR-0048 D2).
/// `target_workspace_id` is mandatory: project scope needs an owner.
pub async fn request_dispatch(
    db_path: Arc<str>,
    workspace_id: &str,
    content: String,
    origin_memory_id: Option<String>,
    source_session_id: Option<String>,
) -> Result<MemoryGrant, GrantError> {
    let grant = MemoryGrant {
        id: crate::domain::new_id(),
        kind: GrantKind::DispatchToProject,
        origin_memory_id,
        target_workspace_id: Some(workspace_id.to_string()),
        target_session_id: None,
        content,
        requested_by: "steward".to_string(),
        decided_by: None,
        status: GrantStatus::Pending,
        source_session_id,
        created_at: now_ms(),
        decided_at: None,
    };
    let g = grant.clone();
    spawn_blocking(move || {
        let db = crate::store::Db::open(&db_path)?;
        crate::store::migrations::run(&db.0)?;
        repos::memory_grants::insert(&db.0, &g)
    })
    .await
    .map_err(join_error)??;
    Ok(grant)
}

/// Confirms a pending grant and materialises its copy.
pub async fn confirm(
    db_path: Arc<str>,
    grant_id: &str,
    decided_by: &str,
) -> Result<MemoryEntry, GrantError> {
    let id = grant_id.to_string();
    let by = decided_by.to_string();
    spawn_blocking(move || {
        let db = crate::store::Db::open(&db_path)?;
        crate::store::migrations::run(&db.0)?;
        let grant = repos::memory_grants::get(&db.0, &id)?;
        if grant.status != GrantStatus::Pending {
            return Err(GrantError::NotPending(id));
        }
        let (scope, workspace_id, session_id) = match grant.kind {
            GrantKind::PublishGlobal => (MemoryScope::Global, None, None),
            GrantKind::DispatchToProject => {
                let ws = grant
                    .target_workspace_id
                    .clone()
                    .ok_or_else(|| GrantError::MissingTarget(grant.id.clone()))?;
                (MemoryScope::Project, Some(ws), None)
            }
        };
        let now = now_ms();
        let entry = MemoryEntry {
            id: crate::domain::new_id(),
            content: grant.content.clone(),
            source_session_id: grant.source_session_id.clone(),
            tags: vec!["grant".to_string()],
            kind: "note".to_string(),
            user_profile: false,
            created_at: now,
            updated_at: now,
            // A materialised copy is shared within its scope, never private.
            role_id: None,
            layer: "semantic".to_string(),
            valid_from: now,
            valid_to: None,
            scope,
            workspace_id,
            session_id,
            origin_memory_id: grant.origin_memory_id.clone(),
            grant_id: Some(grant.id.clone()),
            last_recalled_at: None,
            invalidated_at: None,
        };
        repos::memory::insert(&db.0, &entry)?;
        repos::memory_grants::set_status(
            &db.0,
            &grant.id,
            GrantStatus::Confirmed,
            Some(&by),
            Some(now),
        )?;
        Ok(entry)
    })
    .await
    .map_err(join_error)?
}

/// Denies a pending grant; nothing is written.
pub async fn deny(db_path: Arc<str>, grant_id: &str, decided_by: &str) -> Result<bool, GrantError> {
    let id = grant_id.to_string();
    let by = decided_by.to_string();
    let now = now_ms();
    Ok(spawn_blocking(move || {
        let db = crate::store::Db::open(&db_path)?;
        crate::store::migrations::run(&db.0)?;
        repos::memory_grants::set_status(&db.0, &id, GrantStatus::Denied, Some(&by), Some(now))
    })
    .await
    .map_err(join_error)??)
}

/// Revokes a confirmed grant: the status flips and every materialised copy is
/// closed bitemporally (rows stay, recall stops returning them).
pub async fn revoke(db_path: Arc<str>, grant_id: &str) -> Result<u64, GrantError> {
    let id = grant_id.to_string();
    let now = now_ms();
    Ok(spawn_blocking(move || {
        let db = crate::store::Db::open(&db_path)?;
        crate::store::migrations::run(&db.0)?;
        repos::memory_grants::set_status(&db.0, &id, GrantStatus::Revoked, None, Some(now))?;
        repos::memory_grants::invalidate_copies(&db.0, &id, now)
    })
    .await
    .map_err(join_error)??)
}

pub async fn list_pending(
    db_path: Arc<str>,
    workspace: Option<String>,
) -> Result<Vec<MemoryGrant>, GrantError> {
    Ok(spawn_blocking(move || {
        let db = crate::store::Db::open(&db_path)?;
        crate::store::migrations::run(&db.0)?;
        repos::memory_grants::list_pending(&db.0, workspace.as_deref())
    })
    .await
    .map_err(join_error)??)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::migrations;

    fn db_handle(dir: &tempfile::TempDir) -> Arc<str> {
        let path = dir.path().join("grants.db");
        let conn = rusqlite::Connection::open(&path).unwrap();
        migrations::run(&conn).unwrap();
        conn.execute(
            "INSERT INTO sessions (id, title, created_at, updated_at, workspace_id)
             VALUES ('s1', 't', 0, 0, 'ws1')",
            [],
        )
        .unwrap();
        Arc::from(path.to_string_lossy().to_string())
    }

    #[tokio::test]
    async fn confirm_materialises_a_copy_and_revoke_closes_it() {
        let dir = tempfile::tempdir().unwrap();
        let db = db_handle(&dir);
        let reader = MemoryReader::role("ws1", "s1", "role-a");
        let grant =
            request_publish_global(db.clone(), &reader, "global fact".into(), Some("s1".into()))
                .await
                .unwrap();
        assert_eq!(grant.status, GrantStatus::Pending);

        let copy = confirm(db.clone(), &grant.id, "user").await.unwrap();
        assert_eq!(copy.scope, MemoryScope::Global);
        assert_eq!(copy.grant_id.as_deref(), Some(grant.id.as_str()));

        // Visible to a steward reader, invisible to the RoleAgent (D2).
        let svc = crate::plugins::memory::MemoryService::new(db.clone());
        let steward = MemoryReader::steward("ws1", "steward-sess", "role_steward_main");
        assert_eq!(svc.list_scoped(&steward, 20).await.unwrap().len(), 1);
        assert!(svc.list_scoped(&reader, 20).await.unwrap().is_empty());

        let closed = revoke(db.clone(), &grant.id).await.unwrap();
        assert_eq!(closed, 1);
        assert!(svc.list_scoped(&steward, 20).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn confirm_twice_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let db = db_handle(&dir);
        let reader = MemoryReader::role("ws1", "s1", "role-a");
        let grant = request_publish_global(db.clone(), &reader, "fact".into(), None)
            .await
            .unwrap();
        confirm(db.clone(), &grant.id, "user").await.unwrap();
        assert!(matches!(
            confirm(db, &grant.id, "user").await,
            Err(GrantError::NotPending(_))
        ));
    }

    #[tokio::test]
    async fn dispatch_materialises_into_the_target_project() {
        let dir = tempfile::tempdir().unwrap();
        let db = db_handle(&dir);
        let grant = request_dispatch(db.clone(), "ws1", "project fact".into(), None, None)
            .await
            .unwrap();
        let copy = confirm(db.clone(), &grant.id, "steward").await.unwrap();
        assert_eq!(copy.scope, MemoryScope::Project);
        assert_eq!(copy.workspace_id.as_deref(), Some("ws1"));
        // A RoleAgent in that workspace now sees it; one in ws2 does not.
        let svc = crate::plugins::memory::MemoryService::new(db);
        let inside = MemoryReader::role("ws1", "s1", "role-a");
        let outside = MemoryReader::role("ws2", "s2", "role-a");
        assert_eq!(svc.list_scoped(&inside, 20).await.unwrap().len(), 1);
        assert!(svc.list_scoped(&outside, 20).await.unwrap().is_empty());
    }
}
