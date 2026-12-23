//! Reference pre-check & two-phase delete service (module C).
//!
//! Scans referencing entities before delete and nullifies references
//! in a single transaction (D5 / ADR 0011).
//! SPEC: docs/specs/settings-integration/spec.md (AC6)

use rusqlite::{params, Connection};

use crate::store::StoreError;

/// Hint that a Role's provider binding is missing (AC6 runtime detection).
#[derive(Debug, Clone)]
pub struct MissingProviderHint {
    pub role_id: String,
    pub role_name: String,
}

/// Detects whether a Role lacks a provider binding and has no
/// `agent_profile_id` fallback. Returns `Some(hint)` when the user should
/// be prompted to configure a provider for this role.
///
/// `provider_ids` counts as bound: the legacy `provider_id` column may be
/// NULL after a provider deletion even though other bindings remain
/// (ADR-0049 K6).
pub fn detect_missing_provider(role: &crate::domain::Role) -> Option<MissingProviderHint> {
    let has_agent_profile = role
        .params
        .get("agent_profile_id")
        .and_then(serde_json::Value::as_str)
        .is_some();
    let has_provider = role.provider_id.is_some() || !role.provider_ids.is_empty();
    if !has_provider && !has_agent_profile {
        Some(MissingProviderHint {
            role_id: role.id.clone(),
            role_name: role.name.clone(),
        })
    } else {
        None
    }
}

/// Entities referencing a Provider or Role.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct EntityRefs {
    pub roles: Vec<String>,
    pub teams: Vec<String>,
    pub sessions: Vec<String>,
}

impl EntityRefs {
    pub fn is_empty(&self) -> bool {
        self.roles.is_empty() && self.teams.is_empty() && self.sessions.is_empty()
    }
}

/// Scans for entities referencing a Provider (`roles.provider_id` /
/// `roles.provider_ids`).
pub fn check_provider_refs(conn: &Connection, provider_id: &str) -> Result<EntityRefs, StoreError> {
    let mut refs = EntityRefs::default();

    let mut stmt = conn.prepare("SELECT id FROM roles WHERE provider_id = ?1")?;
    let rows = stmt.query_map(params![provider_id], |row| row.get::<_, String>(0))?;
    for row in rows {
        refs.roles.push(row?);
    }

    let pattern = format!("%\"{}\"%", provider_id);
    let mut stmt = conn.prepare("SELECT id FROM roles WHERE provider_ids LIKE ?1")?;
    let rows = stmt.query_map(params![pattern], |row| row.get::<_, String>(0))?;
    for row in rows {
        let id = row?;
        if !refs.roles.contains(&id) {
            refs.roles.push(id);
        }
    }

    Ok(refs)
}

/// Scans for entities referencing a Role (`teams.member_role_ids` /
/// `conversation_participants`).
pub fn check_role_refs(conn: &Connection, role_id: &str) -> Result<EntityRefs, StoreError> {
    let mut refs = EntityRefs::default();

    let pattern = format!("%\"{}\"%", role_id);
    let mut stmt = conn.prepare("SELECT id FROM teams WHERE member_role_ids LIKE ?1")?;
    let rows = stmt.query_map(params![pattern], |row| row.get::<_, String>(0))?;
    for row in rows {
        refs.teams.push(row?);
    }

    // ADR 0013: 引用检查从 sessions.agent_kind 改为 conversation_participants。
    let mut stmt = conn.prepare(
        "SELECT DISTINCT session_id FROM conversation_participants WHERE agent_kind = 'role' AND agent_ref_id = ?1",
    )?;
    let rows = stmt.query_map(params![role_id], |row| row.get::<_, String>(0))?;
    for row in rows {
        refs.sessions.push(row?);
    }

    Ok(refs)
}

/// Deletes a provider and nullifies all references in a single transaction.
pub fn delete_and_nullify_provider_refs(
    conn: &mut Connection,
    provider_id: &str,
) -> Result<(), StoreError> {
    let tx = conn.transaction()?;

    // Nullify / re-point references BEFORE deleting the provider (FK).
    // ADR-0049 K5: when the deleted provider was the legacy `provider_id`
    // pin but other `provider_ids` remain, promote the first remaining id
    // instead of leaving `provider_id = NULL` (which used to make a still
    // bound role look unbound and silently fall back to the default).
    let pattern = format!("%\"{}\"%", provider_id);
    let role_rows: Vec<(String, Option<String>, String)> = {
        let mut stmt = tx.prepare(
            "SELECT id, provider_id, provider_ids FROM roles \
             WHERE provider_id = ?1 OR provider_ids LIKE ?2",
        )?;
        let rows = stmt.query_map(params![provider_id, pattern], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    // Candidate ids must still exist in provider_configs: roles may carry
    // stale ids left by earlier deletes, and `provider_id` is a FK column —
    // backfilling a missing id would fail the whole delete transaction.
    let existing_provider_ids: Vec<String> = {
        let mut stmt = tx.prepare("SELECT id FROM provider_configs")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    for (role_id, current_provider_id, ids_json) in role_rows {
        // Malformed JSON must not wipe the binding list. Best-effort: strip
        // the deleted id textually and re-validate; only when that still does
        // not parse keep `provider_ids` untouched (and clear just the dangling
        // legacy pin so the FK delete can proceed).
        let mut ids = match serde_json::from_str::<Vec<String>>(&ids_json) {
            Ok(ids) => ids,
            Err(_) => {
                let scrubbed = ids_json.replace(&format!("\"{provider_id}\""), "");
                match serde_json::from_str::<Vec<String>>(&scrubbed) {
                    Ok(ids) => ids,
                    Err(_) => {
                        tracing::warn!(
                            role_id = %role_id,
                            "roles.provider_ids is not valid JSON; leaving it untouched"
                        );
                        if current_provider_id.as_deref() == Some(provider_id) {
                            tx.execute(
                                "UPDATE roles SET provider_id = NULL WHERE id = ?1",
                                params![role_id],
                            )?;
                        }
                        continue;
                    }
                }
            }
        };
        ids.retain(|x| x != provider_id);
        let new_json = serde_json::to_string(&ids)?;
        let new_provider_id = match current_provider_id {
            Some(ref current) if current != provider_id => Some(current.clone()),
            _ => ids
                .iter()
                .find(|id| existing_provider_ids.contains(id))
                .cloned(),
        };
        tx.execute(
            "UPDATE roles SET provider_id = ?1, provider_ids = ?2 WHERE id = ?3",
            params![new_provider_id, new_json, role_id],
        )?;
    }

    tx.execute(
        "DELETE FROM provider_configs WHERE id = ?1",
        params![provider_id],
    )?;

    tx.commit()?;
    Ok(())
}

/// Deletes a role and nullifies all references in a single transaction.
pub fn delete_and_nullify_role_refs(
    conn: &mut Connection,
    role_id: &str,
) -> Result<(), StoreError> {
    let tx = conn.transaction()?;

    // Nullify references BEFORE deleting the role (FK constraint).
    let pattern = format!("%\"{}\"%", role_id);
    let team_rows: Vec<(String, String)> = {
        let mut stmt =
            tx.prepare("SELECT id, member_role_ids FROM teams WHERE member_role_ids LIKE ?1")?;
        let rows = stmt.query_map(params![pattern], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    for (team_id, ids_json) in team_rows {
        if let Ok(mut ids) = serde_json::from_str::<Vec<String>>(&ids_json) {
            ids.retain(|x| x != role_id);
            let new_json = serde_json::to_string(&ids)?;
            tx.execute(
                "UPDATE teams SET member_role_ids = ?1 WHERE id = ?2",
                params![new_json, team_id],
            )?;
        }
    }

    // ADR 0013: 级联清空从 sessions.agent_kind 改为 conversation_participants。
    tx.execute(
        "DELETE FROM conversation_participants WHERE agent_kind = 'role' AND agent_ref_id = ?1",
        params![role_id],
    )?;

    tx.execute("DELETE FROM roles WHERE id = ?1", params![role_id])?;

    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::migrations;

    fn temp_db() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("r.db");
        let conn = rusqlite::Connection::open(&file).unwrap();
        migrations::run(&conn).unwrap();
        (dir, file)
    }

    #[test]
    fn check_provider_refs_finds_role_with_provider_id() {
        let (_dir, file) = temp_db();
        let conn = rusqlite::Connection::open(&file).unwrap();
        let provider = crate::domain::ProviderConfig {
            id: "p1".into(),
            name: "primary".into(),
            protocol: crate::domain::ProviderProtocol::OpenAiCompatible,
            base_url: "http://x".into(),
            keyring_ref: None,
            capabilities: vec![],
            is_master: false,
            params: serde_json::json!({}),
            created_at: 1,
            updated_at: 1,
        };
        crate::store::repos::providers::insert_provider(&conn, &provider).unwrap();
        let role = crate::domain::Role {
            id: "r1".into(),
            name: "coder".into(),
            provider_id: Some("p1".into()),
            provider_ids: vec![],
            system_prompt_override: None,
            tool_allowlist: vec![],
            required_capabilities: vec![],
            temperature: None,
            max_tokens: None,
            params: serde_json::json!({}),
            builtin: false,
            generated: false,
            ephemeral: false,
            source: None,
            created_at: 1,
            updated_at: 1,
        };
        crate::store::repos::roles::insert(&conn, &role).unwrap();

        let refs = check_provider_refs(&conn, "p1").unwrap();
        assert_eq!(refs.roles, vec!["r1".to_string()]);
        assert!(!refs.is_empty());
    }

    #[test]
    fn check_provider_refs_finds_role_with_provider_ids_array() {
        let (_dir, file) = temp_db();
        let conn = rusqlite::Connection::open(&file).unwrap();
        let role = crate::domain::Role {
            id: "r1".into(),
            name: "coder".into(),
            provider_id: None,
            provider_ids: vec!["p1".into(), "p2".into()],
            system_prompt_override: None,
            tool_allowlist: vec![],
            required_capabilities: vec![],
            temperature: None,
            max_tokens: None,
            params: serde_json::json!({}),
            builtin: false,
            generated: false,
            ephemeral: false,
            source: None,
            created_at: 1,
            updated_at: 1,
        };
        crate::store::repos::roles::insert(&conn, &role).unwrap();

        let refs = check_provider_refs(&conn, "p1").unwrap();
        assert!(refs.roles.contains(&"r1".to_string()));
    }

    #[test]
    fn check_provider_refs_empty_when_no_refs() {
        let (_dir, file) = temp_db();
        let conn = rusqlite::Connection::open(&file).unwrap();
        let refs = check_provider_refs(&conn, "p1").unwrap();
        assert!(refs.is_empty());
    }

    #[test]
    fn delete_and_nullify_provider_removes_refs() {
        let (_dir, file) = temp_db();
        let mut conn = rusqlite::Connection::open(&file).unwrap();
        let provider = crate::domain::ProviderConfig {
            id: "p1".into(),
            name: "primary".into(),
            protocol: crate::domain::ProviderProtocol::OpenAiCompatible,
            base_url: "http://x".into(),
            keyring_ref: None,
            capabilities: vec![],
            is_master: false,
            params: serde_json::json!({}),
            created_at: 1,
            updated_at: 1,
        };
        crate::store::repos::providers::insert_provider(&conn, &provider).unwrap();
        let role = crate::domain::Role {
            id: "r1".into(),
            name: "coder".into(),
            provider_id: Some("p1".into()),
            provider_ids: vec!["p1".into()],
            system_prompt_override: None,
            tool_allowlist: vec![],
            required_capabilities: vec![],
            temperature: None,
            max_tokens: None,
            params: serde_json::json!({}),
            builtin: false,
            generated: false,
            ephemeral: false,
            source: None,
            created_at: 1,
            updated_at: 1,
        };
        crate::store::repos::roles::insert(&conn, &role).unwrap();

        delete_and_nullify_provider_refs(&mut conn, "p1").unwrap();

        let refs = check_provider_refs(&conn, "p1").unwrap();
        assert!(refs.is_empty());
        let updated_role = crate::store::repos::roles::get(&conn, "r1").unwrap();
        assert!(updated_role.provider_id.is_none());
        assert!(updated_role.provider_ids.is_empty());
    }

    fn provider(id: &str) -> crate::domain::ProviderConfig {
        crate::domain::ProviderConfig {
            id: id.into(),
            name: id.into(),
            protocol: crate::domain::ProviderProtocol::OpenAiCompatible,
            base_url: "http://x".into(),
            keyring_ref: None,
            capabilities: vec![],
            is_master: false,
            params: serde_json::json!({}),
            created_at: 1,
            updated_at: 1,
        }
    }

    fn role_with(id: &str, legacy: Option<&str>, ids: Vec<&str>) -> crate::domain::Role {
        crate::domain::Role {
            id: id.into(),
            name: id.into(),
            provider_id: legacy.map(str::to_string),
            provider_ids: ids.into_iter().map(str::to_string).collect(),
            system_prompt_override: None,
            tool_allowlist: vec![],
            required_capabilities: vec![],
            temperature: None,
            max_tokens: None,
            params: serde_json::json!({}),
            builtin: false,
            generated: false,
            ephemeral: false,
            source: None,
            created_at: 1,
            updated_at: 1,
        }
    }

    #[test]
    fn delete_provider_backfills_only_existing_candidates() {
        let (_dir, file) = temp_db();
        let mut conn = rusqlite::Connection::open(&file).unwrap();
        for id in ["p1", "p2"] {
            crate::store::repos::providers::insert_provider(&conn, &provider(id)).unwrap();
        }
        let role = role_with("r1", Some("p1"), vec!["ghost", "p2", "p1"]);
        crate::store::repos::roles::insert(&conn, &role).unwrap();

        delete_and_nullify_provider_refs(&mut conn, "p1").unwrap();
        let updated = crate::store::repos::roles::get(&conn, "r1").unwrap();
        assert_eq!(updated.provider_id.as_deref(), Some("p2"));
        assert_eq!(
            updated.provider_ids,
            vec!["ghost".to_string(), "p2".to_string()]
        );

        // Deleting the last real candidate must not backfill the stale
        // `ghost` id (provider_id is a FK column; the old backfill broke the
        // whole delete transaction).
        delete_and_nullify_provider_refs(&mut conn, "p2").unwrap();
        let updated = crate::store::repos::roles::get(&conn, "r1").unwrap();
        assert!(updated.provider_id.is_none());
        assert_eq!(updated.provider_ids, vec!["ghost".to_string()]);
    }

    #[test]
    fn delete_provider_scrubs_deleted_id_from_malformed_provider_ids() {
        let (_dir, file) = temp_db();
        let mut conn = rusqlite::Connection::open(&file).unwrap();
        for id in ["p1", "p2"] {
            crate::store::repos::providers::insert_provider(&conn, &provider(id)).unwrap();
        }
        let role = role_with("r1", Some("p1"), vec!["p1"]);
        crate::store::repos::roles::insert(&conn, &role).unwrap();
        // Missing comma → invalid JSON, but scrub-able by removing the id.
        conn.execute(
            "UPDATE roles SET provider_ids = ?1 WHERE id = 'r1'",
            [r#"["p2" "p1"]"#],
        )
        .unwrap();
        delete_and_nullify_provider_refs(&mut conn, "p1").unwrap();
        let updated = crate::store::repos::roles::get(&conn, "r1").unwrap();
        assert_eq!(updated.provider_ids, vec!["p2".to_string()]);
        assert_eq!(updated.provider_id.as_deref(), Some("p2"));
    }

    #[test]
    fn delete_provider_preserves_unrepairable_provider_ids_and_clears_pin() {
        let (_dir, file) = temp_db();
        let mut conn = rusqlite::Connection::open(&file).unwrap();
        crate::store::repos::providers::insert_provider(&conn, &provider("p1")).unwrap();
        let role = role_with("r1", Some("p1"), vec!["p1"]);
        crate::store::repos::roles::insert(&conn, &role).unwrap();
        conn.execute(
            "UPDATE roles SET provider_ids = 'not json' WHERE id = 'r1'",
            [],
        )
        .unwrap();
        delete_and_nullify_provider_refs(&mut conn, "p1").unwrap();
        // The malformed column is preserved verbatim (roles::get cannot
        // deserialize it), and only the dangling legacy pin is cleared.
        let ids_json: String = conn
            .query_row(
                "SELECT provider_ids FROM roles WHERE id = 'r1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(ids_json, "not json");
        let legacy: Option<String> = conn
            .query_row("SELECT provider_id FROM roles WHERE id = 'r1'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert!(legacy.is_none());
    }
}
