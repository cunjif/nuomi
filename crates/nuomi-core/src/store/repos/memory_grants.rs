//! Memory scope grants (ADR-0048 §3, migration 0057).
//!
//! A grant is the only way a fact crosses scopes: confirming it materialises a
//! copy in `memory_entries` (with `origin_memory_id` + `grant_id`), revoking it
//! invalidates that copy. Nothing here widens a read predicate.

use rusqlite::{params, Connection, OptionalExtension};

use crate::domain::{GrantKind, GrantStatus, MemoryGrant};
use crate::store::StoreError;

const COLUMNS: &str = "id, kind, origin_memory_id, target_workspace_id, target_session_id, \
     content, requested_by, decided_by, status, source_session_id, created_at, decided_at";

pub fn insert(conn: &Connection, g: &MemoryGrant) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO memory_grants
           (id, kind, origin_memory_id, target_workspace_id, target_session_id, content,
            requested_by, decided_by, status, source_session_id, created_at, decided_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            g.id,
            g.kind.as_str(),
            g.origin_memory_id,
            g.target_workspace_id,
            g.target_session_id,
            g.content,
            g.requested_by,
            g.decided_by,
            g.status.as_str(),
            g.source_session_id,
            g.created_at,
            g.decided_at
        ],
    )?;
    Ok(())
}

pub fn get(conn: &Connection, id: &str) -> Result<MemoryGrant, StoreError> {
    conn.query_row(
        &format!("SELECT {COLUMNS} FROM memory_grants WHERE id = ?1"),
        params![id],
        row_to_grant,
    )
    .optional()?
    .ok_or_else(|| StoreError::NotFound {
        entity: "memory_grant",
        id: id.to_string(),
    })
}

/// Pending grants, newest first. `workspace` filters to grants targeting that
/// workspace (the approvals inbox view); `None` lists every workspace.
pub fn list_pending(
    conn: &Connection,
    workspace: Option<&str>,
) -> Result<Vec<MemoryGrant>, StoreError> {
    let mut sql = format!("SELECT {COLUMNS} FROM memory_grants WHERE status = 'pending'");
    let mut binds: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
    if let Some(ws) = workspace {
        sql.push_str(" AND target_workspace_id = ?");
        binds.push(Box::new(ws.to_string()));
    }
    sql.push_str(" ORDER BY created_at ASC");
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(binds.iter()), row_to_grant)?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

/// Moves a grant to a new status. Returns false when the row is missing or
/// already in a terminal state that forbids the transition.
pub fn set_status(
    conn: &Connection,
    id: &str,
    status: GrantStatus,
    decided_by: Option<&str>,
    decided_at: Option<i64>,
) -> Result<bool, StoreError> {
    let n = conn.execute(
        "UPDATE memory_grants SET status = ?2, decided_by = COALESCE(?3, decided_by),
                decided_at = COALESCE(?4, decided_at)
         WHERE id = ?1 AND status IN ('pending', 'confirmed')",
        params![id, status.as_str(), decided_by, decided_at],
    )?;
    Ok(n > 0)
}

/// Invalidates every materialised copy of one grant (revoke path). Rows are
/// closed bitemporally, never deleted.
pub fn invalidate_copies(conn: &Connection, grant_id: &str, at: i64) -> Result<u64, StoreError> {
    let n = conn.execute(
        "UPDATE memory_entries SET valid_to = ?2, invalidated_at = ?2, updated_at = ?2
         WHERE grant_id = ?1 AND valid_to IS NULL",
        params![grant_id, at],
    )?;
    Ok(n as u64)
}

fn row_to_grant(row: &rusqlite::Row<'_>) -> rusqlite::Result<MemoryGrant> {
    let kind: String = row.get(1)?;
    let status: String = row.get(8)?;
    Ok(MemoryGrant {
        id: row.get(0)?,
        kind: GrantKind::parse(&kind).unwrap_or(GrantKind::PublishGlobal),
        origin_memory_id: row.get(2)?,
        target_workspace_id: row.get(3)?,
        target_session_id: row.get(4)?,
        content: row.get(5)?,
        requested_by: row.get(6)?,
        decided_by: row.get(7)?,
        status: GrantStatus::parse(&status).unwrap_or(GrantStatus::Pending),
        source_session_id: row.get(9)?,
        created_at: row.get(10)?,
        decided_at: row.get(11)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::migrations;

    fn db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        migrations::run(&conn).unwrap();
        conn
    }

    fn grant(id: &str) -> MemoryGrant {
        MemoryGrant {
            id: id.into(),
            kind: GrantKind::PublishGlobal,
            origin_memory_id: Some("m1".into()),
            target_workspace_id: Some("ws1".into()),
            target_session_id: None,
            content: "fact".into(),
            requested_by: "role:role-a".into(),
            decided_by: None,
            status: GrantStatus::Pending,
            source_session_id: Some("s1".into()),
            created_at: 10,
            decided_at: None,
        }
    }

    #[test]
    fn insert_then_confirm_roundtrip() {
        let conn = db();
        insert(&conn, &grant("g1")).unwrap();
        assert_eq!(list_pending(&conn, Some("ws1")).unwrap().len(), 1);
        assert_eq!(list_pending(&conn, Some("ws2")).unwrap().len(), 0);
        assert!(set_status(&conn, "g1", GrantStatus::Confirmed, Some("user"), Some(20)).unwrap());
        assert!(list_pending(&conn, None).unwrap().is_empty());
        let got = get(&conn, "g1").unwrap();
        assert_eq!(got.status, GrantStatus::Confirmed);
        assert_eq!(got.decided_by.as_deref(), Some("user"));
    }

    #[test]
    fn revoke_invalidates_materialised_copies() {
        let conn = db();
        insert(&conn, &grant("g1")).unwrap();
        conn.execute(
            "INSERT INTO memory_entries
               (id, content, tags, kind, user_profile, created_at, updated_at,
                valid_from, scope, workspace_id, origin_memory_id, grant_id)
             VALUES ('copy', 'fact', '[]', 'note', 0, 10, 10, 10, 'global', NULL, 'm1', 'g1')",
            [],
        )
        .unwrap();
        assert_eq!(invalidate_copies(&conn, "g1", 30).unwrap(), 1);
        let valid_to: Option<i64> = conn
            .query_row(
                "SELECT valid_to FROM memory_entries WHERE id='copy'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(valid_to, Some(30));
    }
}
