//! MCP server registry (ADR-0045 T1.2).
//!
//! User configuration plus a discovery cache. Servers start pending until the
//! user approves their tool set; a changed tool hash flips them back to
//! pending so a server cannot silently widen its own surface.

use rusqlite::{params, Connection, OptionalExtension};

use crate::store::StoreError;

/// Approval state values (matches the CHECK constraint in migration 0053).
pub const PENDING: &str = "pending";
pub const APPROVED: &str = "approved";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerEntry {
    pub id: String,
    pub name: String,
    /// JSON: {"kind":"stdio","program":...,"args":[...],"envs":[...]} or
    /// {"kind":"http","url":...,"headers":[...]}.
    pub transport: String,
    pub enabled: bool,
    pub tools_hash: Option<String>,
    pub approval_state: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpToolEntry {
    pub server_id: String,
    pub name: String,
    pub description: String,
    pub input_schema: String,
    pub annotations: Option<String>,
    pub approved: bool,
}

pub fn list(conn: &Connection) -> Result<Vec<McpServerEntry>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT id, name, transport, enabled, tools_hash, approval_state, created_at, updated_at
         FROM mcp_servers ORDER BY name COLLATE NOCASE",
    )?;
    let rows = stmt.query_map([], map_server)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn map_server(row: &rusqlite::Row<'_>) -> rusqlite::Result<McpServerEntry> {
    Ok(McpServerEntry {
        id: row.get(0)?,
        name: row.get(1)?,
        transport: row.get(2)?,
        enabled: row.get(3)?,
        tools_hash: row.get(4)?,
        approval_state: row.get(5)?,
        created_at: row.get(6)?,
        updated_at: row.get(7)?,
    })
}

pub fn find(conn: &Connection, id: &str) -> Result<Option<McpServerEntry>, StoreError> {
    let entry = conn
        .query_row(
            "SELECT id, name, transport, enabled, tools_hash, approval_state, created_at, updated_at
             FROM mcp_servers WHERE id = ?1",
            params![id],
            map_server,
        )
        .optional()?;
    Ok(entry)
}

pub fn find_by_name(conn: &Connection, name: &str) -> Result<Option<McpServerEntry>, StoreError> {
    let entry = conn
        .query_row(
            "SELECT id, name, transport, enabled, tools_hash, approval_state, created_at, updated_at
             FROM mcp_servers WHERE name = ?1",
            params![name],
            map_server,
        )
        .optional()?;
    Ok(entry)
}

/// Inserts or replaces one server row by id. New rows are pending unless the
/// caller explicitly passes an approved state.
pub fn upsert(conn: &Connection, entry: &McpServerEntry) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO mcp_servers
            (id, name, transport, enabled, tools_hash, approval_state, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(id) DO UPDATE SET
            name = excluded.name,
            transport = excluded.transport,
            enabled = excluded.enabled,
            updated_at = excluded.updated_at",
        params![
            entry.id,
            entry.name,
            entry.transport,
            entry.enabled,
            entry.tools_hash,
            entry.approval_state,
            entry.created_at,
            entry.updated_at
        ],
    )?;
    Ok(())
}

pub fn delete(conn: &Connection, id: &str) -> Result<(), StoreError> {
    conn.execute("DELETE FROM mcp_tools WHERE server_id = ?1", params![id])?;
    conn.execute("DELETE FROM mcp_servers WHERE id = ?1", params![id])?;
    Ok(())
}

pub fn set_enabled(conn: &Connection, id: &str, enabled: bool) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE mcp_servers SET enabled = ?2, updated_at = ?3 WHERE id = ?1",
        params![id, enabled, crate::domain::now_ms()],
    )?;
    Ok(())
}

/// Clears approval and the recorded tool hash (transport edit).
pub fn reset_approval(conn: &Connection, id: &str) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE mcp_servers SET approval_state = ?2, tools_hash = NULL, updated_at = ?3 WHERE id = ?1",
        params![id, PENDING, crate::domain::now_ms()],
    )?;
    conn.execute(
        "UPDATE mcp_tools SET approved = 0, updated_at = ?2 WHERE server_id = ?1",
        params![id, crate::domain::now_ms()],
    )?;
    Ok(())
}

pub fn set_approval(
    conn: &Connection,
    id: &str,
    state: &str,
    hash: Option<&str>,
) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE mcp_servers SET approval_state = ?2, tools_hash = COALESCE(?3, tools_hash), updated_at = ?4 WHERE id = ?1",
        params![id, state, hash, crate::domain::now_ms()],
    )?;
    Ok(())
}

/// Replaces the discovery cache of one server and clears per-tool approval
/// when the tool set changed (caller decides whether it did).
pub fn replace_tools(
    conn: &Connection,
    server_id: &str,
    tools: &[McpToolEntry],
) -> Result<(), StoreError> {
    conn.execute(
        "DELETE FROM mcp_tools WHERE server_id = ?1",
        params![server_id],
    )?;
    let now = crate::domain::now_ms();
    let mut stmt = conn.prepare(
        "INSERT INTO mcp_tools (server_id, name, description, input_schema, annotations, approved, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?;
    for tool in tools {
        stmt.execute(params![
            tool.server_id,
            tool.name,
            tool.description,
            tool.input_schema,
            tool.annotations,
            tool.approved,
            now
        ])?;
    }
    Ok(())
}

pub fn list_tools(conn: &Connection, server_id: &str) -> Result<Vec<McpToolEntry>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT server_id, name, description, input_schema, annotations, approved
         FROM mcp_tools WHERE server_id = ?1 ORDER BY name COLLATE NOCASE",
    )?;
    let rows = stmt.query_map(params![server_id], |row| {
        Ok(McpToolEntry {
            server_id: row.get(0)?,
            name: row.get(1)?,
            description: row.get(2)?,
            input_schema: row.get(3)?,
            annotations: row.get(4)?,
            approved: row.get(5)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// Marks every cached tool of a server approved (used by the approval IPC).
pub fn approve_tools(conn: &Connection, server_id: &str) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE mcp_tools SET approved = 1, updated_at = ?2 WHERE server_id = ?1",
        params![server_id, crate::domain::now_ms()],
    )?;
    Ok(())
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

    fn entry(name: &str) -> McpServerEntry {
        McpServerEntry {
            id: format!("id-{name}"),
            name: name.to_string(),
            transport: "{\"kind\":\"http\",\"url\":\"http://localhost\"}".to_string(),
            enabled: true,
            tools_hash: None,
            approval_state: PENDING.to_string(),
            created_at: 1,
            updated_at: 1,
        }
    }

    #[test]
    fn upsert_list_find_and_delete() {
        let conn = db();
        upsert(&conn, &entry("alpha")).unwrap();
        upsert(&conn, &entry("beta")).unwrap();
        assert_eq!(list(&conn).unwrap().len(), 2);
        assert!(find(&conn, "id-alpha").unwrap().is_some());
        assert!(find_by_name(&conn, "beta").unwrap().is_some());
        set_enabled(&conn, "id-alpha", false).unwrap();
        assert!(!find(&conn, "id-alpha").unwrap().unwrap().enabled);
        delete(&conn, "id-alpha").unwrap();
        assert!(find(&conn, "id-alpha").unwrap().is_none());
    }

    #[test]
    fn tool_cache_roundtrip_and_approval() {
        let conn = db();
        upsert(&conn, &entry("alpha")).unwrap();
        let tools = vec![McpToolEntry {
            server_id: "id-alpha".into(),
            name: "search".into(),
            description: "d".into(),
            input_schema: "{}".into(),
            annotations: None,
            approved: false,
        }];
        replace_tools(&conn, "id-alpha", &tools).unwrap();
        let cached = list_tools(&conn, "id-alpha").unwrap();
        assert_eq!(cached.len(), 1);
        assert!(!cached[0].approved);
        approve_tools(&conn, "id-alpha").unwrap();
        assert!(list_tools(&conn, "id-alpha").unwrap()[0].approved);
        delete(&conn, "id-alpha").unwrap();
        assert!(list_tools(&conn, "id-alpha").unwrap().is_empty());
    }

    #[test]
    fn approval_state_is_constrained() {
        let conn = db();
        upsert(&conn, &entry("alpha")).unwrap();
        assert!(set_approval(&conn, "id-alpha", "bogus", None).is_err());
        set_approval(&conn, "id-alpha", APPROVED, Some("hash")).unwrap();
        let saved = find(&conn, "id-alpha").unwrap().unwrap();
        assert_eq!(saved.approval_state, APPROVED);
        assert_eq!(saved.tools_hash.as_deref(), Some("hash"));
    }
}
