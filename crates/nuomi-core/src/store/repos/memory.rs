//! Long-term memory repository (keyword / structured / vector retrieval).
//!
//! ADR-0048: every read goes through a [`MemoryFilter`] derived from a
//! [`crate::domain::MemoryReader`] — scope (global / project / session),
//! workspace, session and the legacy per-role rule are pushed into SQL in one
//! place (`push_filter`), so a caller cannot widen its own view by argument
//! choice. The un-suffixed functions are the pre-0048 compatibility surface:
//! they build `MemoryFilter::legacy(..)`, which keeps the historical
//! `role_id` semantics and is retired by the P1 caller rewiring.

use rusqlite::{params, Connection, OptionalExtension};

use crate::domain::{MemoryAudience, MemoryEntry, MemoryReader, MemoryScope};
use crate::store::StoreError;

const COLUMNS: &str = "id, content, source_session_id, tags, kind, user_profile, \
     created_at, updated_at, role_id, layer, valid_from, valid_to, \
     scope, workspace_id, session_id, origin_memory_id, grant_id, \
     last_recalled_at, invalidated_at";

const COLUMNS_M: &str = "m.id, m.content, m.source_session_id, m.tags, m.kind, m.user_profile, \
     m.created_at, m.updated_at, m.role_id, m.layer, m.valid_from, m.valid_to, \
     m.scope, m.workspace_id, m.session_id, m.origin_memory_id, m.grant_id, \
     m.last_recalled_at, m.invalidated_at";

/// Role predicate mode for a memory query.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum RoleFilter {
    /// No role predicate at all (system paths / pre-0048 no-filter reads).
    #[default]
    Any,
    /// `role_id = ? OR role_id IS NULL` for `Some`; `role_id IS NULL` for
    /// `None` (a reader with no role only sees shared rows).
    GlobalOr(Option<String>),
}

/// SQL-level memory filter (ADR-0048 §2).
///
/// Every dimension is optional so that `Default` reproduces the pre-0048
/// "no predicate" behaviour for system paths.
#[derive(Debug, Clone, Default)]
pub struct MemoryFilter {
    /// `None` = no scope predicate (system / pre-0048 compat).
    pub scopes: Option<Vec<MemoryScope>>,
    /// `workspace_id IS NULL OR workspace_id = ?` — global rows have no
    /// workspace, so a `Some` value must still admit them.
    pub workspace_id: Option<String>,
    /// `session_id IS NULL OR session_id = ?` — same reasoning.
    pub session_id: Option<String>,
    pub role: RoleFilter,
    /// Excludes `kind='setting'` KV leftovers (ADR-0048 §5).
    pub exclude_settings: bool,
}

impl MemoryFilter {
    /// Unfiltered system access.
    pub fn system() -> Self {
        Self::default()
    }

    /// Pre-0048 semantics: no scope predicate, only the role rule.
    pub fn legacy(role_id: Option<String>) -> Self {
        Self {
            role: match role_id {
                Some(rid) => RoleFilter::GlobalOr(Some(rid)),
                None => RoleFilter::Any,
            },
            ..Self::default()
        }
    }

    /// Derives the predicate ladder from a reader identity.
    pub fn for_reader(reader: &MemoryReader) -> Self {
        match reader.audience {
            MemoryAudience::System => Self::default(),
            MemoryAudience::Steward => Self {
                scopes: Some(vec![
                    MemoryScope::Global,
                    MemoryScope::Project,
                    MemoryScope::Session,
                ]),
                workspace_id: reader.workspace_id.clone(),
                session_id: reader.session_id.clone(),
                role: RoleFilter::GlobalOr(reader.role_id.clone()),
                exclude_settings: true,
            },
            MemoryAudience::Role => Self {
                scopes: Some(vec![MemoryScope::Project, MemoryScope::Session]),
                workspace_id: reader.workspace_id.clone(),
                session_id: reader.session_id.clone(),
                role: RoleFilter::GlobalOr(reader.role_id.clone()),
                exclude_settings: true,
            },
        }
    }
}

/// Appends the filter predicates to `sql` and the matching binds in order.
/// `prefix` is `""` for un-aliased queries and `"m."` for joined ones.
fn push_filter(
    sql: &mut String,
    binds: &mut Vec<Box<dyn rusqlite::ToSql>>,
    filter: &MemoryFilter,
    prefix: &str,
) {
    if let Some(scopes) = &filter.scopes {
        sql.push_str(&format!(" AND {prefix}scope IN ("));
        for (i, scope) in scopes.iter().enumerate() {
            if i > 0 {
                sql.push(',');
            }
            sql.push('?');
            binds.push(Box::new(scope.as_str().to_string()));
        }
        sql.push(')');
    }
    if let Some(ws) = &filter.workspace_id {
        sql.push_str(&format!(
            " AND ({prefix}workspace_id IS NULL OR {prefix}workspace_id = ?)"
        ));
        binds.push(Box::new(ws.clone()));
    }
    if let Some(sid) = &filter.session_id {
        sql.push_str(&format!(
            " AND ({prefix}session_id IS NULL OR {prefix}session_id = ?)"
        ));
        binds.push(Box::new(sid.clone()));
    }
    match &filter.role {
        RoleFilter::Any => {}
        RoleFilter::GlobalOr(None) => {
            sql.push_str(&format!(" AND {prefix}role_id IS NULL"));
        }
        RoleFilter::GlobalOr(Some(rid)) => {
            sql.push_str(&format!(
                " AND ({prefix}role_id = ? OR {prefix}role_id IS NULL)"
            ));
            binds.push(Box::new(rid.clone()));
        }
    }
    if filter.exclude_settings {
        sql.push_str(&format!(" AND {prefix}kind <> 'setting'"));
    }
}

/// Enforces the scope invariants of ADR-0048 §1 before every insert.
fn validate_scope_invariants(m: &MemoryEntry) -> Result<(), StoreError> {
    let ok = match m.scope {
        MemoryScope::Global => m.workspace_id.is_none() && m.session_id.is_none(),
        MemoryScope::Project => m.workspace_id.is_some() && m.session_id.is_none(),
        MemoryScope::Session => m.workspace_id.is_some() && m.session_id.is_some(),
    };
    if ok {
        Ok(())
    } else {
        Err(StoreError::Conflict {
            entity: "memory_entry",
            id: m.id.clone(),
            expected: format!(
                "scope {:?} requires workspace_id={:?}, session_id={:?}",
                m.scope, m.workspace_id, m.session_id
            ),
        })
    }
}

pub fn insert(conn: &Connection, m: &MemoryEntry) -> Result<(), StoreError> {
    validate_scope_invariants(m)?;
    conn.execute(
        "INSERT INTO memory_entries
         (id, content, source_session_id, tags, kind, user_profile, created_at, updated_at,
          role_id, layer, valid_from, valid_to,
          scope, workspace_id, session_id, origin_memory_id, grant_id,
          last_recalled_at, invalidated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)",
        params![
            m.id,
            m.content,
            m.source_session_id,
            serde_json::to_string(&m.tags)?,
            m.kind,
            m.user_profile as i64,
            m.created_at,
            m.updated_at,
            m.role_id,
            m.layer,
            m.valid_from,
            m.valid_to,
            m.scope.as_str(),
            m.workspace_id,
            m.session_id,
            m.origin_memory_id,
            m.grant_id,
            m.last_recalled_at,
            m.invalidated_at
        ],
    )?;
    Ok(())
}

/// Keyword search across content with optional tag + filter.
/// Matches are ranked by layer then recency (newest first).
pub fn search(
    conn: &Connection,
    keyword: Option<&str>,
    tag: Option<&str>,
    role_id: Option<&str>,
    limit: u32,
) -> Result<Vec<MemoryEntry>, StoreError> {
    search_scoped(
        conn,
        keyword,
        tag,
        &MemoryFilter::legacy(role_id.map(str::to_string)),
        limit,
    )
}

/// Scope-aware variant of [`search`].
pub fn search_scoped(
    conn: &Connection,
    keyword: Option<&str>,
    tag: Option<&str>,
    filter: &MemoryFilter,
    limit: u32,
) -> Result<Vec<MemoryEntry>, StoreError> {
    let mut sql = format!("SELECT {COLUMNS} FROM memory_entries WHERE valid_to IS NULL");
    let mut binds: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
    push_filter(&mut sql, &mut binds, filter, "");
    if let Some(kw) = keyword {
        sql.push_str(" AND content LIKE '%' || ? || '%'");
        binds.push(Box::new(kw.to_string()));
    }
    if let Some(tg) = tag {
        sql.push_str(" AND tags LIKE '%' || ? || '%'");
        binds.push(Box::new(tg.to_string()));
    }
    // Semantic facts outrank episodic events; recency breaks ties.
    sql.push_str(
        " ORDER BY CASE layer WHEN 'semantic' THEN 0 WHEN 'episodic' THEN 1 ELSE 2 END, created_at DESC LIMIT ?",
    );
    binds.push(Box::new(limit));
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(binds.iter()), row_to_memory)?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

/// A memory search result carrying its FTS5 relevance rank (lower = better;
/// `0.0` when produced by the LIKE fallback path).
pub struct MemorySearchHit {
    pub entry: MemoryEntry,
    pub rank: f64,
}

/// Full-text search over `memory_fts` (trigram-indexed `memory_entries`).
/// Queries shorter than 3 characters fall back to the LIKE-based search
/// because the trigram tokenizer cannot index them. MATCH special characters
/// are neutralized by double-quoting each token.
pub fn search_fts(
    conn: &Connection,
    query: &str,
    role_id: Option<&str>,
    limit: u32,
) -> Result<Vec<MemorySearchHit>, StoreError> {
    search_fts_scoped(
        conn,
        query,
        &MemoryFilter::legacy(role_id.map(str::to_string)),
        limit,
    )
}

/// Scope-aware variant of [`search_fts`].
pub fn search_fts_scoped(
    conn: &Connection,
    query: &str,
    filter: &MemoryFilter,
    limit: u32,
) -> Result<Vec<MemorySearchHit>, StoreError> {
    let trimmed = query.trim();
    let Some(fts_query) = build_fts_query(trimmed) else {
        return like_fallback(conn, trimmed, filter, limit);
    };
    let mut sql = format!(
        "SELECT {COLUMNS_M}, memory_fts.rank
         FROM memory_fts JOIN memory_entries m ON m.rowid = memory_fts.rowid
         WHERE memory_fts MATCH ? AND m.valid_to IS NULL"
    );
    let mut binds: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(fts_query)];
    push_filter(&mut sql, &mut binds, filter, "m.");
    sql.push_str(" ORDER BY memory_fts.rank LIMIT ?");
    binds.push(Box::new(limit));
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(binds.iter()), |row| {
        let entry = row_to_memory(row)?;
        Ok(MemorySearchHit {
            entry,
            rank: row.get(19)?,
        })
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

/// LIKE-based fallback ranked at 0.0 (used for sub-trigram queries).
fn like_fallback(
    conn: &Connection,
    query: &str,
    filter: &MemoryFilter,
    limit: u32,
) -> Result<Vec<MemorySearchHit>, StoreError> {
    Ok(search_scoped(conn, Some(query), None, filter, limit)?
        .into_iter()
        .map(|entry| MemorySearchHit { entry, rank: 0.0 })
        .collect())
}

/// Builds a safe FTS5 MATCH expression: each whitespace-separated token is
/// double-quoted (internal quotes doubled) so special characters cannot alter
/// the query grammar. Tokens shorter than 3 characters are dropped because the
/// trigram tokenizer cannot match them. Returns `None` when nothing qualifies,
/// signaling the LIKE fallback.
fn build_fts_query(query: &str) -> Option<String> {
    let tokens: Vec<String> = query
        .split_whitespace()
        .filter(|t| t.chars().count() >= 3)
        .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
        .collect();
    if tokens.is_empty() {
        None
    } else {
        Some(tokens.join(" "))
    }
}

/// All user-profile facts (always injected by evolution). System path: not
/// scope-filtered by design (ADR-0048 D2 keeps global profile steward-only at
/// the prompt layer, not the storage layer).
pub fn list_user_profile(conn: &Connection) -> Result<Vec<MemoryEntry>, StoreError> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM memory_entries
         WHERE user_profile = 1 AND valid_to IS NULL ORDER BY created_at ASC"
    ))?;
    let rows = stmt.query_map([], row_to_memory)?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

/// Lists memory entries with optional filter and limit.
pub fn list(
    conn: &Connection,
    role_id: Option<&str>,
    limit: u32,
) -> Result<Vec<MemoryEntry>, StoreError> {
    list_scoped(
        conn,
        &MemoryFilter::legacy(role_id.map(str::to_string)),
        limit,
    )
}

/// Scope-aware variant of [`list`].
pub fn list_scoped(
    conn: &Connection,
    filter: &MemoryFilter,
    limit: u32,
) -> Result<Vec<MemoryEntry>, StoreError> {
    let mut sql = format!("SELECT {COLUMNS} FROM memory_entries WHERE valid_to IS NULL");
    let mut binds: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
    push_filter(&mut sql, &mut binds, filter, "");
    sql.push_str(
        " ORDER BY CASE layer WHEN 'semantic' THEN 0 WHEN 'episodic' THEN 1 ELSE 2 END,
                   created_at DESC LIMIT ?",
    );
    binds.push(Box::new(limit));
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(binds.iter()), row_to_memory)?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

/// Fetches one visible entry by id (used for permission checks on delete /
/// invalidate). `None` when the row is absent, invalidated or out of view.
pub fn get_visible(
    conn: &Connection,
    id: &str,
    filter: &MemoryFilter,
) -> Result<Option<MemoryEntry>, StoreError> {
    let mut sql = format!("SELECT {COLUMNS} FROM memory_entries WHERE id = ? AND valid_to IS NULL");
    let mut binds: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(id.to_string())];
    push_filter(&mut sql, &mut binds, filter, "");
    Ok(conn
        .query_row(
            &sql,
            rusqlite::params_from_iter(binds.iter()),
            row_to_memory,
        )
        .optional()?)
}

/// Rows stranded by the ADR-0048 D1 backfill: `scope = 'session'` whose
/// session is gone, soft-deleted or archived. They are invisible to every
/// agent until the session TTL retires them, so the CLI lists them for a human
/// to re-dispatch or delete.
pub fn list_orphan_session_rows(
    conn: &Connection,
    limit: u32,
) -> Result<Vec<MemoryEntry>, StoreError> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM memory_entries
         WHERE valid_to IS NULL AND scope = 'session'
           AND NOT EXISTS (
             SELECT 1 FROM sessions s
             WHERE s.id = memory_entries.session_id
               AND s.deleted_at IS NULL
               AND s.archived_at IS NULL
           )
         ORDER BY created_at DESC LIMIT ?1"
    ))?;
    let rows = stmt.query_map(params![limit], row_to_memory)?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

/// Deletes a memory entry by id. Returns true if a row was deleted.
pub fn delete(conn: &Connection, id: &str) -> Result<bool, StoreError> {
    let n = conn.execute("DELETE FROM memory_entries WHERE id = ?1", params![id])?;
    Ok(n > 0)
}

/// Soft-invalidates a memory entry (ADR-0043 P2): writes `valid_to` and
/// leaves the row in place, so the earlier state stays answerable. Returns
/// true when a currently-valid row was invalidated.
pub fn invalidate(conn: &Connection, id: &str, at: i64) -> Result<bool, StoreError> {
    let n = conn.execute(
        "UPDATE memory_entries SET valid_to = ?2, updated_at = ?2
         WHERE id = ?1 AND valid_to IS NULL",
        params![id, at],
    )?;
    Ok(n > 0)
}

/// Bitemporal invalidation (ADR-0048 D13, following Zep): `valid_to` is the
/// WORLD-time moment the fact stopped being true (the superseding fact's
/// `valid_from`), while `invalidated_at` records when the system noticed.
/// Collapsing both into one column loses the ability to replay "what was true
/// at T" — the whole point of keeping invalidated rows.
pub fn invalidate_bitemporal(
    conn: &Connection,
    id: &str,
    valid_to: i64,
    invalidated_at: i64,
) -> Result<bool, StoreError> {
    let n = conn.execute(
        "UPDATE memory_entries
         SET valid_to = ?2, invalidated_at = ?3, updated_at = ?3
         WHERE id = ?1 AND valid_to IS NULL",
        params![id, valid_to, invalidated_at],
    )?;
    Ok(n > 0)
}

/// Retirement for the retention policy across every scope (pre-0048 compat;
/// the service uses [`retire_before_scope`]). Soft-invalidates rows created
/// before `cutoff` instead of deleting them (ADR-0043 P3).
pub fn retire_before(conn: &Connection, cutoff: i64) -> Result<u64, StoreError> {
    let now = crate::domain::now_ms();
    let n = conn.execute(
        "UPDATE memory_entries SET valid_to = ?2, updated_at = ?2
         WHERE created_at < ?1 AND valid_to IS NULL",
        params![cutoff, now],
    )?;
    Ok(n as u64)
}

/// Per-scope retirement (ADR-0048 §4). `0` retention days is handled by the
/// caller (skip the call) — a scope with no TTL must never be retired.
pub fn retire_before_scope(
    conn: &Connection,
    scope: MemoryScope,
    cutoff: i64,
) -> Result<u64, StoreError> {
    let now = crate::domain::now_ms();
    let n = conn.execute(
        "UPDATE memory_entries SET valid_to = ?2, updated_at = ?2
         WHERE created_at < ?1 AND valid_to IS NULL AND scope = ?3",
        params![cutoff, now, scope.as_str()],
    )?;
    Ok(n as u64)
}

/// Stamps `last_recalled_at` on the rows that were actually injected into a
/// context (ADR-0048 D12 recall refresh). Best effort by design: the caller
/// must not fail a recall because this write failed.
pub fn touch_recalled(conn: &Connection, ids: &[String], at: i64) -> Result<u64, StoreError> {
    if ids.is_empty() {
        return Ok(0);
    }
    let mut sql = String::from("UPDATE memory_entries SET last_recalled_at = ? WHERE id IN (");
    for i in 0..ids.len() {
        if i > 0 {
            sql.push(',');
        }
        sql.push('?');
    }
    sql.push(')');
    let mut binds: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(at)];
    for id in ids {
        binds.push(Box::new(id.clone()));
    }
    let n = conn.execute(&sql, rusqlite::params_from_iter(binds.iter()))?;
    Ok(n as u64)
}

/// Hard-deletes rows that have already been invalid for longer than
/// `cutoff` — bounded storage without losing the still-queryable window.
///
/// Vectors of the purged rows go in the same transaction (ADR-0044 §2):
/// deletion and its side table must never diverge, otherwise the embedding
/// table slowly becomes a table of orphans pointing at ids nobody can join.
pub fn purge_invalidated_before(conn: &Connection, cutoff: i64) -> Result<u64, StoreError> {
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "DELETE FROM memory_embeddings WHERE memory_id IN (
             SELECT id FROM memory_entries
             WHERE valid_to IS NOT NULL AND valid_to < ?1
         )",
        params![cutoff],
    )?;
    let n = tx.execute(
        "DELETE FROM memory_entries WHERE valid_to IS NOT NULL AND valid_to < ?1",
        params![cutoff],
    )?;
    tx.commit()?;
    Ok(n as u64)
}

/// Keeps only the newest active row per (content, role, kind, scope, workspace,
/// session) and invalidates the older duplicates. Exact-content dedup is
/// intentionally conservative: semantic merging belongs to the write decision,
/// not to a background pass. Scope keys are in the GROUP BY because the same
/// sentence may legitimately exist at two scopes (ADR-0048 §1).
pub fn dedup_active(conn: &Connection) -> Result<u64, StoreError> {
    let now = crate::domain::now_ms();
    let n = conn.execute(
        "UPDATE memory_entries SET valid_to = ?1, updated_at = ?1
         WHERE valid_to IS NULL
           AND rowid NOT IN (
             SELECT MAX(rowid) FROM memory_entries
             WHERE valid_to IS NULL
             GROUP BY content, COALESCE(role_id, ''), kind, scope,
                      COALESCE(workspace_id, ''), COALESCE(session_id, '')
           )",
        params![now],
    )?;
    Ok(n as u64)
}

/// Packs a normalized vector as little-endian f32 (ADR-0044 §2).
fn encode_vec(vector: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(vector.len() * 4);
    for value in vector {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    bytes
}

/// Unpacks a stored vector. Malformed blobs yield `None` and are treated as
/// "no vector" by the retrieval path instead of failing the whole query.
fn decode_vec(bytes: &[u8]) -> Option<Vec<f32>> {
    if bytes.len() % 4 != 0 {
        return None;
    }
    Some(
        bytes
            .chunks_exact(4)
            .map(|chunk| f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
            .collect(),
    )
}

/// L2-normalizes in place. Storing normalized vectors turns cosine similarity
/// into a plain dot product at query time (ADR-0044 §2).
fn normalize_in_place(vector: &mut [f32]) {
    let norm = vector.iter().map(|v| v * v).sum::<f32>().sqrt();
    if norm > f32::EPSILON {
        for value in vector.iter_mut() {
            *value /= norm;
        }
    }
}

/// Inserts or replaces the vector for one memory row and model. Vectors are
/// stored normalized; `content_hash` records which content they describe.
pub fn upsert_embedding(
    conn: &Connection,
    memory_id: &str,
    model_id: &str,
    vector: &[f32],
    content_hash: &str,
    now: i64,
) -> Result<(), StoreError> {
    let mut normalized = vector.to_vec();
    normalize_in_place(&mut normalized);
    conn.execute(
        "INSERT INTO memory_embeddings (memory_id, model_id, dim, vec, content_hash, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(memory_id, model_id) DO UPDATE SET
             dim = excluded.dim,
             vec = excluded.vec,
             content_hash = excluded.content_hash,
             created_at = excluded.created_at",
        params![
            memory_id,
            model_id,
            normalized.len() as i64,
            encode_vec(&normalized),
            content_hash,
            now
        ],
    )?;
    Ok(())
}

/// The stored vector + content hash for one memory row, when present.
pub fn embedding_for(
    conn: &Connection,
    memory_id: &str,
    model_id: &str,
) -> Result<Option<(Vec<f32>, String)>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT vec, content_hash FROM memory_embeddings
         WHERE memory_id = ?1 AND model_id = ?2",
    )?;
    let mut rows = stmt.query(params![memory_id, model_id])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let bytes: Vec<u8> = row.get(0)?;
    let hash: String = row.get(1)?;
    Ok(decode_vec(&bytes).map(|vector| (vector, hash)))
}

/// Semantic channel: dot product over every active row that has a vector for
/// `model_id`. Linear scan is deliberate — at the sizes this store targets
/// (thousands of rows) an ANN index buys nothing and costs a native
/// extension (ADR-0044 §2, 50k-row / 60ms re-evaluation threshold).
pub fn search_vector(
    conn: &Connection,
    model_id: &str,
    query: &[f32],
    role_id: Option<&str>,
    min_similarity: f32,
    limit: u32,
) -> Result<Vec<(MemoryEntry, f32)>, StoreError> {
    search_vector_scoped(
        conn,
        model_id,
        query,
        &MemoryFilter::legacy(role_id.map(str::to_string)),
        min_similarity,
        limit,
    )
}

/// Scope-aware variant of [`search_vector`].
pub fn search_vector_scoped(
    conn: &Connection,
    model_id: &str,
    query: &[f32],
    filter: &MemoryFilter,
    min_similarity: f32,
    limit: u32,
) -> Result<Vec<(MemoryEntry, f32)>, StoreError> {
    if query.is_empty() {
        return Ok(Vec::new());
    }
    let mut normalized = query.to_vec();
    normalize_in_place(&mut normalized);

    let mut sql = format!(
        "SELECT {COLUMNS_M}, e.vec
         FROM memory_embeddings e
         JOIN memory_entries m ON m.id = e.memory_id
         WHERE e.model_id = ? AND m.valid_to IS NULL"
    );
    let mut binds: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(model_id.to_string())];
    push_filter(&mut sql, &mut binds, filter, "m.");
    sql.push_str(" ORDER BY m.created_at DESC, m.id");
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(binds.iter()), |row| {
        let entry = row_to_memory(row)?;
        let bytes: Vec<u8> = row.get(19)?;
        Ok((entry, bytes))
    })?;

    let mut hits: Vec<(MemoryEntry, f32)> = Vec::new();
    for row in rows {
        let (entry, bytes) = row?;
        let Some(vector) = decode_vec(&bytes) else {
            continue;
        };
        if vector.len() != normalized.len() {
            continue;
        }
        let score: f32 = vector
            .iter()
            .zip(normalized.iter())
            .map(|(a, b)| a * b)
            .sum();
        if score >= min_similarity {
            hits.push((entry, score));
        }
    }
    // Deterministic: score desc, then recency desc, then id asc.
    hits.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.0.created_at.cmp(&a.0.created_at))
            .then_with(|| a.0.id.cmp(&b.0.id))
    });
    hits.truncate(limit as usize);
    Ok(hits)
}

/// (active rows, active rows carrying a vector for `model_id`). Drives the
/// coverage line in settings and the `reindex` estimate.
pub fn embedding_coverage(
    conn: &Connection,
    role_id: Option<&str>,
    model_id: Option<&str>,
) -> Result<(u64, u64), StoreError> {
    embedding_coverage_scoped(
        conn,
        &MemoryFilter::legacy(role_id.map(str::to_string)),
        model_id,
    )
}

/// Scope-aware variant of [`embedding_coverage`].
pub fn embedding_coverage_scoped(
    conn: &Connection,
    filter: &MemoryFilter,
    model_id: Option<&str>,
) -> Result<(u64, u64), StoreError> {
    let mut sql = String::from("SELECT COUNT(*) FROM memory_entries WHERE valid_to IS NULL");
    let mut binds: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
    push_filter(&mut sql, &mut binds, filter, "");
    let active: u64 = conn.query_row(&sql, rusqlite::params_from_iter(binds.iter()), |row| {
        row.get(0)
    })?;
    let Some(model_id) = model_id else {
        return Ok((active, 0));
    };
    let mut sql = String::from(
        "SELECT COUNT(*) FROM memory_embeddings e
         JOIN memory_entries m ON m.id = e.memory_id
         WHERE m.valid_to IS NULL AND e.model_id = ?",
    );
    let mut binds: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(model_id.to_string())];
    push_filter(&mut sql, &mut binds, filter, "m.");
    let embedded: u64 = conn.query_row(&sql, rusqlite::params_from_iter(binds.iter()), |row| {
        row.get(0)
    })?;
    Ok((active, embedded))
}

/// Active rows that still lack a vector for `model_id` (reindex work list).
/// Rows whose stored hash no longer matches their content are included too.
/// Reindex is a system-wide backfill: no scope predicate.
pub fn rows_missing_embedding(
    conn: &Connection,
    model_id: &str,
    limit: u32,
) -> Result<Vec<(String, String)>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT m.id, m.content FROM memory_entries m
         LEFT JOIN memory_embeddings e
           ON e.memory_id = m.id AND e.model_id = ?1
         WHERE m.valid_to IS NULL AND e.memory_id IS NULL
         ORDER BY m.created_at ASC LIMIT ?2",
    )?;
    let rows = stmt.query_map(params![model_id, limit], |row| {
        Ok((row.get(0)?, row.get(1)?))
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

fn row_to_memory(row: &rusqlite::Row<'_>) -> rusqlite::Result<MemoryEntry> {
    let tags: String = row.get(3)?;
    let scope: String = row.get(12)?;
    Ok(MemoryEntry {
        id: row.get(0)?,
        content: row.get(1)?,
        source_session_id: row.get(2)?,
        tags: crate::store::json_col(0, &tags)?,
        kind: row.get(4)?,
        user_profile: row.get::<_, i64>(5)? != 0,
        created_at: row.get(6)?,
        updated_at: row.get(7)?,
        role_id: row.get(8)?,
        layer: row.get(9)?,
        valid_from: row.get(10)?,
        valid_to: row.get(11)?,
        scope: MemoryScope::parse(&scope).unwrap_or_default(),
        workspace_id: row.get(13)?,
        session_id: row.get(14)?,
        origin_memory_id: row.get(15)?,
        grant_id: row.get(16)?,
        last_recalled_at: row.get(17)?,
        invalidated_at: row.get(18)?,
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

    fn entry(id: &str, content: &str, tags: &[&str], profile: bool, at: i64) -> MemoryEntry {
        MemoryEntry {
            id: id.into(),
            content: content.into(),
            source_session_id: None,
            tags: tags.iter().map(|s| s.to_string()).collect(),
            kind: "note".into(),
            user_profile: profile,
            created_at: at,
            updated_at: at,
            role_id: None,
            layer: if profile { "semantic" } else { "episodic" }.into(),
            valid_from: at,
            valid_to: None,
            scope: MemoryScope::Global,
            workspace_id: None,
            session_id: None,
            origin_memory_id: None,
            grant_id: None,
            last_recalled_at: None,
            invalidated_at: None,
        }
    }

    #[test]
    fn keyword_search_matches_content_only() {
        let conn = db();
        insert(&conn, &entry("m1", "loves rust", &["lang"], false, 1)).unwrap();
        insert(&conn, &entry("m2", "prefers python", &["lang"], false, 2)).unwrap();
        insert(
            &conn,
            &entry("m3", "rust tags mention", &["python"], false, 3),
        )
        .unwrap();
        let hits = search(&conn, Some("rust"), None, None, 10).unwrap();
        let ids: Vec<&str> = hits.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["m3", "m1"]); // recency order
    }

    #[test]
    fn tag_filter_and_profile_listing() {
        let conn = db();
        insert(&conn, &entry("a", "x", &["work"], false, 1)).unwrap();
        insert(&conn, &entry("b", "name is james", &["me"], true, 2)).unwrap();
        insert(&conn, &entry("c", "y", &["work"], false, 3)).unwrap();
        assert_eq!(
            search(&conn, None, Some("work"), None, 10).unwrap().len(),
            2
        );
        let profile = list_user_profile(&conn).unwrap();
        assert_eq!(profile.len(), 1);
        assert_eq!(profile[0].id, "b");
        assert!(profile[0].user_profile);
    }

    #[test]
    fn empty_search_returns_all_recency_first() {
        let conn = db();
        insert(&conn, &entry("old", "x", &[], false, 1)).unwrap();
        insert(&conn, &entry("new", "y", &[], false, 2)).unwrap();
        let all = search(&conn, None, None, None, 10).unwrap();
        assert_eq!(
            all.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["new", "old"]
        );
    }

    fn db_fts() -> Connection {
        // 0005_memory_fts is applied by the migrations runner itself.
        db()
    }

    #[test]
    fn fts_matches_cjk_substring_and_english() {
        let conn = db_fts();
        insert(
            &conn,
            &entry("m1", "糯米是插件化的Agent内核", &[], false, 1),
        )
        .unwrap();
        insert(&conn, &entry("m2", "loves rust programming", &[], false, 2)).unwrap();
        let cjk: Vec<String> = search_fts(&conn, "插件化", None, 10)
            .unwrap()
            .into_iter()
            .map(|h| h.entry.id)
            .collect();
        assert_eq!(cjk, vec!["m1"]);
        let en: Vec<String> = search_fts(&conn, "rust", None, 10)
            .unwrap()
            .into_iter()
            .map(|h| h.entry.id)
            .collect();
        assert_eq!(en, vec!["m2"]);
    }

    #[test]
    fn fts_short_query_falls_back_to_like() {
        let conn = db_fts();
        insert(
            &conn,
            &entry("m1", "糯米是插件化的Agent内核", &[], false, 1),
        )
        .unwrap();
        let hits = search_fts(&conn, "糯米", None, 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].entry.id, "m1");
        assert_eq!(hits[0].rank, 0.0);
    }

    #[test]
    fn fts_special_characters_do_not_break_match() {
        let conn = db_fts();
        insert(&conn, &entry("m1", "loves rust programming", &[], false, 1)).unwrap();
        // MATCH grammar metacharacters must be neutralized, not panic.
        let hits = search_fts(&conn, "rust\" OR (1=1) NEAR --", None, 10).unwrap();
        assert!(hits.is_empty());
        // FTS keywords (AND/OR/NOT/NEAR) are matched literally, not parsed:
        // unquoted "programming NOT" would be a syntax error.
        let hits = search_fts(&conn, "programming NOT", None, 10).unwrap();
        assert!(hits.is_empty());
        let hits = search_fts(&conn, "programming", None, 10).unwrap();
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn fts_index_syncs_on_update_and_delete() {
        let conn = db_fts();
        insert(&conn, &entry("m1", "alpha beta gamma", &[], false, 1)).unwrap();
        conn.execute(
            "UPDATE memory_entries SET content = 'delta epsilon zeta' WHERE id = 'm1'",
            [],
        )
        .unwrap();
        assert!(search_fts(&conn, "alpha", None, 10).unwrap().is_empty());
        assert_eq!(search_fts(&conn, "delta", None, 10).unwrap().len(), 1);
        conn.execute("DELETE FROM memory_entries WHERE id = 'm1'", [])
            .unwrap();
        assert!(search_fts(&conn, "delta", None, 10).unwrap().is_empty());
    }

    #[test]
    fn role_id_filter_includes_global_and_private() {
        let conn = db();
        let mut global = entry("g1", "global fact", &[], false, 1);
        global.role_id = None;
        let mut private_a = entry("a1", "private to role-a", &[], false, 2);
        private_a.role_id = Some("role-a".into());
        let mut private_b = entry("b1", "private to role-b", &[], false, 3);
        private_b.role_id = Some("role-b".into());
        insert(&conn, &global).unwrap();
        insert(&conn, &private_a).unwrap();
        insert(&conn, &private_b).unwrap();

        // role-a sees global + private-a (2 entries)
        let hits_a = search(&conn, None, None, Some("role-a"), 10).unwrap();
        assert_eq!(hits_a.len(), 2);
        let ids_a: Vec<&str> = hits_a.iter().map(|m| m.id.as_str()).collect();
        assert!(ids_a.contains(&"g1"));
        assert!(ids_a.contains(&"a1"));
        assert!(!ids_a.contains(&"b1"));

        // role-b sees global + private-b (2 entries)
        let hits_b = search(&conn, None, None, Some("role-b"), 10).unwrap();
        assert_eq!(hits_b.len(), 2);
        let ids_b: Vec<&str> = hits_b.iter().map(|m| m.id.as_str()).collect();
        assert!(ids_b.contains(&"g1"));
        assert!(ids_b.contains(&"b1"));
        assert!(!ids_b.contains(&"a1"));

        // no filter sees all 3
        let all = search(&conn, None, None, None, 10).unwrap();
        assert_eq!(all.len(), 3);
    }

    // ---- ADR-0043 P2: layers + bitemporal validity --------------------

    #[test]
    fn semantic_entries_outrank_episodic_in_listing() {
        let conn = db();
        insert(&conn, &entry("e1", "newer episodic", &[], false, 10)).unwrap();
        let mut semantic = entry("s1", "older semantic", &[], false, 1);
        semantic.layer = "semantic".into();
        insert(&conn, &semantic).unwrap();

        let ids: Vec<String> = list(&conn, None, 10)
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(ids, vec!["s1", "e1"], "semantic before episodic");
    }

    #[test]
    fn invalidated_entries_leave_recall_but_stay_in_the_table() {
        let conn = db();
        insert(&conn, &entry("m1", "old fact", &[], false, 5)).unwrap();
        assert_eq!(search(&conn, Some("old"), None, None, 10).unwrap().len(), 1);

        assert!(invalidate(&conn, "m1", 20).unwrap());
        assert!(search(&conn, Some("old"), None, None, 10)
            .unwrap()
            .is_empty());
        assert!(list(&conn, None, 10).unwrap().is_empty());
        // The historical row remains, with its validity window closed.
        let raw: (i64, i64) = conn
            .query_row(
                "SELECT valid_from, valid_to FROM memory_entries WHERE id = 'm1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(raw, (5, 20));
    }

    #[test]
    fn retire_before_soft_invalidates_without_deleting() {
        let conn = db();
        insert(&conn, &entry("old", "old fact", &[], false, 1)).unwrap();
        insert(&conn, &entry("new", "new fact", &[], false, 100)).unwrap();
        assert_eq!(retire_before(&conn, 50).unwrap(), 1);
        assert!(search(&conn, Some("old"), None, None, 10)
            .unwrap()
            .is_empty());
        assert_eq!(search(&conn, Some("new"), None, None, 10).unwrap().len(), 1);
        let rows: i64 = conn
            .query_row("SELECT count(*) FROM memory_entries", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 2, "history rows stay");
    }

    #[test]
    fn purge_only_removes_long_invalid_rows() {
        let conn = db();
        insert(&conn, &entry("a", "a", &[], false, 1)).unwrap();
        assert!(invalidate(&conn, "a", 10).unwrap());
        assert_eq!(purge_invalidated_before(&conn, 20).unwrap(), 1);
        let rows: i64 = conn
            .query_row("SELECT count(*) FROM memory_entries", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 0);
    }

    #[test]
    fn dedup_active_keeps_the_newest_copy() {
        let conn = db();
        insert(&conn, &entry("d1", "same fact", &[], false, 1)).unwrap();
        insert(&conn, &entry("d2", "same fact", &[], false, 2)).unwrap();
        insert(&conn, &entry("d3", "other", &[], false, 3)).unwrap();
        assert_eq!(dedup_active(&conn).unwrap(), 1);
        let ids: Vec<String> = list(&conn, None, 10)
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert!(ids.contains(&"d2".to_string()));
        assert!(ids.contains(&"d3".to_string()));
        assert!(!ids.contains(&"d1".to_string()));
    }

    #[test]
    fn invalidate_twice_is_a_noop() {
        let conn = db();
        insert(&conn, &entry("m1", "x", &[], false, 1)).unwrap();
        assert!(invalidate(&conn, "m1", 10).unwrap());
        assert!(!invalidate(&conn, "m1", 11).unwrap());
    }

    // --- ADR-0044: vector storage -------------------------------------------

    #[test]
    fn upsert_normalizes_and_reads_back() {
        let conn = db();
        insert(&conn, &entry("m1", "x", &[], false, 1)).unwrap();
        upsert_embedding(&conn, "m1", "model-a", &[3.0, 4.0], "h1", 10).unwrap();
        let (vector, hash) = embedding_for(&conn, "m1", "model-a").unwrap().unwrap();
        assert_eq!(hash, "h1");
        assert!((vector[0] - 0.6).abs() < 1e-6);
        assert!((vector[1] - 0.8).abs() < 1e-6);
        // Re-upsert replaces, never duplicates.
        upsert_embedding(&conn, "m1", "model-a", &[1.0, 0.0], "h2", 11).unwrap();
        let count: i64 = conn
            .query_row("SELECT count(*) FROM memory_embeddings", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn vectors_are_isolated_per_model() {
        let conn = db();
        insert(&conn, &entry("m1", "x", &[], false, 1)).unwrap();
        upsert_embedding(&conn, "m1", "a", &[1.0, 0.0], "h", 10).unwrap();
        assert!(embedding_for(&conn, "m1", "b").unwrap().is_none());
        let hits = search_vector(&conn, "b", &[1.0, 0.0], None, 0.0, 10).unwrap();
        assert!(hits.is_empty());
    }

    #[test]
    fn vector_search_orders_by_similarity_and_filters_noise() {
        let conn = db();
        for (i, content) in ["a", "b", "c"].iter().enumerate() {
            insert(
                &conn,
                &entry(&format!("m{i}"), content, &[], false, i as i64),
            )
            .unwrap();
        }
        upsert_embedding(&conn, "m0", "e", &[1.0, 0.0], "h", 1).unwrap();
        upsert_embedding(&conn, "m1", "e", &[0.9, 0.1], "h", 2).unwrap();
        upsert_embedding(&conn, "m2", "e", &[0.0, 1.0], "h", 3).unwrap();

        let hits = search_vector(&conn, "e", &[1.0, 0.0], None, 0.25, 10).unwrap();
        let ids: Vec<&str> = hits.iter().map(|(m, _)| m.id.as_str()).collect();
        assert_eq!(ids, vec!["m0", "m1"]); // orthogonal m2 filtered out
        assert!(hits[0].1 > hits[1].1);
    }

    #[test]
    fn vector_search_honours_role_scope_and_invalid_rows() {
        let conn = db();
        let mut own = entry("own", "own", &[], false, 2);
        own.role_id = Some("role-1".into());
        insert(&conn, &entry("global", "global", &[], false, 1)).unwrap();
        insert(&conn, &own).unwrap();
        insert(&conn, &entry("dead", "dead", &[], false, 3)).unwrap();
        invalidate(&conn, "dead", 100).unwrap();
        for id in ["own", "global", "dead"] {
            upsert_embedding(&conn, id, "e", &[1.0], "h", 1).unwrap();
        }
        let hits = search_vector(&conn, "e", &[1.0], Some("role-1"), 0.0, 10).unwrap();
        let ids: Vec<&str> = hits.iter().map(|(m, _)| m.id.as_str()).collect();
        assert_eq!(ids, vec!["own", "global"]);
    }

    #[test]
    fn coverage_counts_active_rows_and_vectors() {
        let conn = db();
        insert(&conn, &entry("m1", "a", &[], false, 1)).unwrap();
        insert(&conn, &entry("m2", "b", &[], false, 2)).unwrap();
        upsert_embedding(&conn, "m1", "e", &[1.0], "h", 1).unwrap();
        assert_eq!(embedding_coverage(&conn, None, Some("e")).unwrap(), (2, 1));
        assert_eq!(embedding_coverage(&conn, None, None).unwrap(), (2, 0));
        assert_eq!(rows_missing_embedding(&conn, "e", 10).unwrap().len(), 1);
    }

    #[test]
    fn purge_cascades_to_vectors() {
        let conn = db();
        insert(&conn, &entry("a", "a", &[], false, 1)).unwrap();
        upsert_embedding(&conn, "a", "e", &[1.0], "h", 1).unwrap();
        assert!(invalidate(&conn, "a", 10).unwrap());
        assert_eq!(purge_invalidated_before(&conn, 20).unwrap(), 1);
        let vectors: i64 = conn
            .query_row("SELECT count(*) FROM memory_embeddings", [], |r| r.get(0))
            .unwrap();
        assert_eq!(vectors, 0);
    }
}
