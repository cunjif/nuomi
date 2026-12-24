//! Pending steward -> RoleAgent conversation messages (ADR-0050).
//!
//! `send_conversation_message` writes a `pending` row when it suspends; the
//! confirm IPC consumes it atomically (`claim_and_enqueue`: pending -> sent
//! plus a `message_queue` insert in one transaction) so a replayed or
//! duplicate confirmation can never enqueue twice, and the frontend never
//! supplies the text or target session.

use rusqlite::{params, Connection, OptionalExtension};

use crate::domain::MessageQueueEntry;
use crate::store::repos::message_queue;
use crate::store::StoreError;

pub const STATUS_PENDING: &str = "pending";
pub const STATUS_SENT: &str = "sent";
pub const STATUS_CANCELLED: &str = "cancelled";

/// Row of `steward_pending_messages` (migration 0061).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingConversationMessage {
    pub id: String,
    pub steward_session_id: String,
    pub target_session_id: String,
    pub target_title: String,
    pub target_workspace_label: Option<String>,
    pub text: String,
    pub status: String,
    pub created_at: i64,
    pub resolved_at: Option<i64>,
}

pub fn insert(conn: &Connection, row: &PendingConversationMessage) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO steward_pending_messages
           (id, steward_session_id, target_session_id, target_title,
            target_workspace_label, text, status, created_at, resolved_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            row.id,
            row.steward_session_id,
            row.target_session_id,
            row.target_title,
            row.target_workspace_label,
            row.text,
            row.status,
            row.created_at,
            row.resolved_at,
        ],
    )?;
    Ok(())
}

pub fn get(conn: &Connection, id: &str) -> Result<Option<PendingConversationMessage>, StoreError> {
    conn.query_row(
        "SELECT id, steward_session_id, target_session_id, target_title,
                target_workspace_label, text, status, created_at, resolved_at
         FROM steward_pending_messages WHERE id = ?1",
        params![id],
        row_to_pending,
    )
    .optional()
    .map_err(StoreError::from)
}

/// Marks a pending row `cancelled`. Returns `true` only when the row was
/// still pending (idempotent for repeated cancels / already-resolved rows).
pub fn cancel_pending(conn: &Connection, id: &str, now: i64) -> Result<bool, StoreError> {
    let n = conn.execute(
        "UPDATE steward_pending_messages
         SET status = 'cancelled', resolved_at = ?2
         WHERE id = ?1 AND status = 'pending'",
        params![id, now],
    )?;
    Ok(n > 0)
}

/// Atomically claims a pending row and enqueues its text on the target
/// session in a single transaction. Returns `None` when the row is missing
/// or no longer pending (already sent / cancelled) — single-use semantics.
pub fn claim_and_enqueue(
    conn: &Connection,
    id: &str,
    now: i64,
) -> Result<Option<(PendingConversationMessage, MessageQueueEntry)>, StoreError> {
    conn.execute("BEGIN IMMEDIATE", [])?;
    let result =
        (|| -> Result<Option<(PendingConversationMessage, MessageQueueEntry)>, StoreError> {
            let Some(mut row) = get(conn, id)? else {
                return Ok(None);
            };
            if row.status != STATUS_PENDING {
                return Ok(None);
            }
            let n = conn.execute(
                "UPDATE steward_pending_messages
             SET status = 'sent', resolved_at = ?2
             WHERE id = ?1 AND status = 'pending'",
                params![id, now],
            )?;
            if n == 0 {
                return Ok(None);
            }
            let entry = message_queue::enqueue(conn, &row.target_session_id, &row.text)?;
            row.status = STATUS_SENT.to_string();
            row.resolved_at = Some(now);
            Ok(Some((row, entry)))
        })();
    match result {
        Ok(v) => {
            conn.execute("COMMIT", [])?;
            Ok(v)
        }
        Err(e) => {
            let _ = conn.execute("ROLLBACK", []);
            Err(e)
        }
    }
}

fn row_to_pending(row: &rusqlite::Row<'_>) -> rusqlite::Result<PendingConversationMessage> {
    Ok(PendingConversationMessage {
        id: row.get(0)?,
        steward_session_id: row.get(1)?,
        target_session_id: row.get(2)?,
        target_title: row.get(3)?,
        target_workspace_label: row.get(4)?,
        text: row.get(5)?,
        status: row.get(6)?,
        created_at: row.get(7)?,
        resolved_at: row.get(8)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::migrations;

    fn db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        migrations::run(&conn).unwrap();
        conn.execute(
            "INSERT INTO sessions (id, title, created_at, updated_at) VALUES ('s1','target','1','1')",
            [],
        )
        .unwrap();
        conn
    }

    fn pending(id: &str, text: &str) -> PendingConversationMessage {
        PendingConversationMessage {
            id: id.to_string(),
            steward_session_id: "steward-1".to_string(),
            target_session_id: "s1".to_string(),
            target_title: "Target".to_string(),
            target_workspace_label: Some("ws".to_string()),
            text: text.to_string(),
            status: STATUS_PENDING.to_string(),
            created_at: 10,
            resolved_at: None,
        }
    }

    #[test]
    fn insert_get_and_cancel_roundtrip() {
        let conn = db();
        insert(&conn, &pending("p1", "hello")).unwrap();
        let got = get(&conn, "p1").unwrap().unwrap();
        assert_eq!(got.text, "hello");
        assert_eq!(got.status, STATUS_PENDING);
        assert!(cancel_pending(&conn, "p1", 20).unwrap());
        assert!(!cancel_pending(&conn, "p1", 21).unwrap());
        let got = get(&conn, "p1").unwrap().unwrap();
        assert_eq!(got.status, STATUS_CANCELLED);
        assert_eq!(got.resolved_at, Some(20));
    }

    #[test]
    fn claim_and_enqueue_is_single_use() {
        let conn = db();
        insert(&conn, &pending("p1", "do it")).unwrap();
        let (row, entry) = claim_and_enqueue(&conn, "p1", 30).unwrap().unwrap();
        assert_eq!(row.status, STATUS_SENT);
        assert_eq!(row.resolved_at, Some(30));
        assert_eq!(entry.session_id, "s1");
        assert_eq!(entry.text, "do it");
        assert_eq!(message_queue::count_queued(&conn, "s1").unwrap(), 1);
        // Second claim is a no-op (replayed / duplicate confirm).
        assert!(claim_and_enqueue(&conn, "p1", 31).unwrap().is_none());
        assert_eq!(message_queue::count_queued(&conn, "s1").unwrap(), 1);
    }

    #[test]
    fn cancelled_row_cannot_be_claimed() {
        let conn = db();
        insert(&conn, &pending("p1", "hello")).unwrap();
        assert!(cancel_pending(&conn, "p1", 20).unwrap());
        assert!(claim_and_enqueue(&conn, "p1", 30).unwrap().is_none());
        assert_eq!(message_queue::count_queued(&conn, "s1").unwrap(), 0);
    }

    #[test]
    fn missing_row_claims_none() {
        let conn = db();
        assert!(claim_and_enqueue(&conn, "nope", 30).unwrap().is_none());
    }
}
