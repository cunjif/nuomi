//! Per (session, role_agent) CLI handles used by **BTW side questions**
//! (ADR-0047 D8). Kept separate from `session_cli_handles` on purpose: a
//! side question may fork or create its own CLI session, and that id must
//! never overwrite the main conversation's resume handle.

use rusqlite::{params, Connection, OptionalExtension};

use crate::domain::SessionBtwCliHandle;
use crate::store::StoreError;

pub fn get(
    conn: &Connection,
    session_id: &str,
    role_agent_id: &str,
) -> Result<Option<SessionBtwCliHandle>, StoreError> {
    conn.query_row(
        "SELECT session_id, role_agent_id, agent_profile_id, cli_session_id, updated_at
         FROM session_btw_cli_handles WHERE session_id = ?1 AND role_agent_id = ?2",
        params![session_id, role_agent_id],
        row_to_handle,
    )
    .optional()
    .map_err(StoreError::from)
}

pub fn upsert(conn: &Connection, h: &SessionBtwCliHandle) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO session_btw_cli_handles
         (session_id, role_agent_id, agent_profile_id, cli_session_id, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(session_id, role_agent_id) DO UPDATE SET
           agent_profile_id = excluded.agent_profile_id,
           cli_session_id = excluded.cli_session_id,
           updated_at = excluded.updated_at",
        params![
            h.session_id,
            h.role_agent_id,
            h.agent_profile_id,
            h.cli_session_id,
            h.updated_at
        ],
    )?;
    Ok(())
}

pub fn clear(conn: &Connection, session_id: &str, role_agent_id: &str) -> Result<bool, StoreError> {
    let n = conn.execute(
        "DELETE FROM session_btw_cli_handles WHERE session_id = ?1 AND role_agent_id = ?2",
        params![session_id, role_agent_id],
    )?;
    Ok(n > 0)
}

fn row_to_handle(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionBtwCliHandle> {
    Ok(SessionBtwCliHandle {
        session_id: row.get(0)?,
        role_agent_id: row.get(1)?,
        agent_profile_id: row.get(2)?,
        cli_session_id: row.get(3)?,
        updated_at: row.get(4)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::migrations;

    fn db() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let conn = Connection::open(dir.path().join("nuomi-test.db")).unwrap();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        migrations::run(&conn).unwrap();
        (dir, conn)
    }

    fn handle(session: &str, role: &str, cli: Option<&str>) -> SessionBtwCliHandle {
        SessionBtwCliHandle {
            session_id: session.into(),
            role_agent_id: role.into(),
            agent_profile_id: "cli-1".into(),
            cli_session_id: cli.map(str::to_string),
            updated_at: 1,
        }
    }

    #[test]
    fn upsert_get_clear_roundtrip() {
        let (_dir, conn) = db();
        assert!(get(&conn, "s1", "r1").unwrap().is_none());

        upsert(&conn, &handle("s1", "r1", Some("btw-sess-a"))).unwrap();
        let got = get(&conn, "s1", "r1").unwrap().unwrap();
        assert_eq!(got.cli_session_id.as_deref(), Some("btw-sess-a"));

        // Upsert replaces the id (a BTW fork may hand back a new session).
        upsert(&conn, &handle("s1", "r1", Some("btw-sess-b"))).unwrap();
        assert_eq!(
            get(&conn, "s1", "r1")
                .unwrap()
                .unwrap()
                .cli_session_id
                .as_deref(),
            Some("btw-sess-b")
        );

        assert!(clear(&conn, "s1", "r1").unwrap());
        assert!(!clear(&conn, "s1", "r1").unwrap());
    }

    #[test]
    fn btw_handle_never_touches_the_main_handle_table() {
        let (_dir, conn) = db();
        crate::store::repos::session_cli_handles::upsert(
            &conn,
            &crate::domain::SessionCliHandle {
                session_id: "s1".into(),
                role_agent_id: "r1".into(),
                agent_profile_id: "cli-1".into(),
                cli_session_id: Some("main-sess".into()),
                updated_at: 1,
            },
        )
        .unwrap();

        upsert(&conn, &handle("s1", "r1", Some("btw-sess"))).unwrap();

        let main = crate::store::repos::session_cli_handles::get(&conn, "s1", "r1")
            .unwrap()
            .unwrap();
        assert_eq!(main.cli_session_id.as_deref(), Some("main-sess"));
    }
}
