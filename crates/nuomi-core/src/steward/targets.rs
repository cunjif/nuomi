//! Shared target validation for steward conversation-control actions (ADR-0050).
//!
//! Used by the steward tools (open/close/send) and by the shell confirm IPC
//! so the two boundaries cannot drift on what counts as an actionable
//! RoleAgent conversation.

use rusqlite::Connection;

use crate::domain::Session;
use crate::store::repos::{sessions, steward, workspaces};
use crate::store::StoreError;

use super::StewardError;

/// A RoleAgent conversation the steward is allowed to act on.
#[derive(Debug, Clone)]
pub struct ConversationTarget {
    pub session: Session,
    pub workspace_id: String,
    pub workspace_root: String,
    pub workspace_label: String,
}

/// Display label for a workspace: trimmed `name` when present, else `root_path`.
pub fn workspace_label(entry: &workspaces::WorkspaceEntry) -> String {
    entry
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| entry.root_path.clone())
}

/// Loads and validates a conversation target: exists, not soft-deleted, not
/// archived, not a steward session, and belongs to a registered workspace
/// (legacy `__migrated__` / unregistered workspace rows are rejected so the
/// steward never opens/switches to or sends into an ambiguous workspace).
pub fn load_target_conversation(
    conn: &Connection,
    session_id: &str,
) -> Result<ConversationTarget, StewardError> {
    let session = match sessions::get(conn, session_id) {
        Ok(s) => s,
        Err(StoreError::NotFound { .. }) => {
            return Err(StewardError::NotFound {
                entity: "session",
                id: session_id.to_string(),
            });
        }
        Err(e) => return Err(StewardError::Store(e.to_string())),
    };
    if session.archived_at.is_some() {
        return Err(StewardError::Intent(format!(
            "conversation {session_id} is archived"
        )));
    }
    match steward::get_steward_session(conn, session_id) {
        Ok(_) => {
            return Err(StewardError::Intent(format!(
                "conversation {session_id} is a steward session"
            )));
        }
        Err(StoreError::NotFound { .. }) => {}
        Err(e) => return Err(StewardError::Store(e.to_string())),
    }
    let workspace_id = sessions::workspace_id_of(conn, session_id)?;
    if workspace_id == "__migrated__" {
        return Err(StewardError::Intent(format!(
            "conversation {session_id} has no registered workspace"
        )));
    }
    let Some(ws) = workspaces::find_by_id(conn, &workspace_id)? else {
        return Err(StewardError::Intent(format!(
            "conversation {session_id} has no registered workspace"
        )));
    };
    let workspace_label = workspace_label(&ws);
    Ok(ConversationTarget {
        session,
        workspace_id,
        workspace_root: ws.root_path,
        workspace_label,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::migrations;
    use crate::store::repos::workspaces::WorkspaceEntry;

    fn db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        migrations::run(&conn).unwrap();
        conn
    }

    fn add_workspace(conn: &Connection, id: &str, root: &str, name: Option<&str>) {
        workspaces::insert(
            conn,
            &WorkspaceEntry {
                id: id.to_string(),
                root_path: root.to_string(),
                color_tag: String::new(),
                created_at: 1,
                is_active: false,
                is_pinned: false,
                name: name.map(str::to_string),
            },
        )
        .unwrap();
    }

    fn add_session(conn: &Connection, id: &str, ws: &str) {
        conn.execute(
            "INSERT INTO sessions (id, title, created_at, updated_at) VALUES (?1, 'T', 1, 1)",
            rusqlite::params![id],
        )
        .unwrap();
        sessions::set_workspace_id(conn, id, ws).unwrap();
    }

    #[test]
    fn returns_target_with_workspace_label_and_root() {
        let conn = db();
        add_workspace(&conn, "ws1", "/tmp/ws1", Some("  Main  "));
        add_session(&conn, "s1", "ws1");
        let t = load_target_conversation(&conn, "s1").unwrap();
        assert_eq!(t.workspace_id, "ws1");
        assert_eq!(t.workspace_root, "/tmp/ws1");
        assert_eq!(t.workspace_label, "Main");
        assert_eq!(t.session.id, "s1");
    }

    #[test]
    fn workspace_label_falls_back_to_root_path() {
        let conn = db();
        add_workspace(&conn, "ws1", "/tmp/ws1", Some("   "));
        add_session(&conn, "s1", "ws1");
        let t = load_target_conversation(&conn, "s1").unwrap();
        assert_eq!(t.workspace_label, "/tmp/ws1");
    }

    #[test]
    fn missing_session_maps_to_not_found_variant() {
        let conn = db();
        let err = load_target_conversation(&conn, "nope").unwrap_err();
        assert!(matches!(err, StewardError::NotFound { .. }), "{err:?}");
    }

    #[test]
    fn rejects_archived_session() {
        let conn = db();
        add_workspace(&conn, "ws1", "/tmp/ws1", None);
        add_session(&conn, "s1", "ws1");
        conn.execute("UPDATE sessions SET archived_at = 5 WHERE id = 's1'", [])
            .unwrap();
        let err = load_target_conversation(&conn, "s1").unwrap_err();
        assert!(matches!(err, StewardError::Intent(_)), "{err:?}");
    }

    #[test]
    fn rejects_steward_session() {
        let conn = db();
        add_workspace(&conn, "ws1", "/tmp/ws1", None);
        add_session(&conn, "s1", "ws1");
        conn.execute(
            "INSERT INTO steward_sessions (id, steward_id, title, goal, created_at, updated_at)
             VALUES ('s1', 'st1', '', NULL, 1, 1)",
            [],
        )
        .unwrap();
        let err = load_target_conversation(&conn, "s1").unwrap_err();
        assert!(matches!(err, StewardError::Intent(_)), "{err:?}");
    }

    #[test]
    fn rejects_migrated_or_unregistered_workspace() {
        let conn = db();
        add_session(&conn, "m1", "__migrated__");
        add_session(&conn, "u1", "ws-missing");
        assert!(matches!(
            load_target_conversation(&conn, "m1").unwrap_err(),
            StewardError::Intent(_)
        ));
        assert!(matches!(
            load_target_conversation(&conn, "u1").unwrap_err(),
            StewardError::Intent(_)
        ));
    }
}
