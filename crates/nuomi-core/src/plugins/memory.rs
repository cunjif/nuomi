//! Long-term memory plugin: remember / recall across sessions.
//!
//! Retrieval strategies (ADR-0044):
//! - `Keyword` → LIKE substring over content (single token).
//! - `Semantic` → vector channel (cosine), degrading to FTS when no endpoint
//!   is configured or the call fails.
//! - `Hybrid` → FTS + vector fused with reciprocal-rank fusion.
//!
//! Indexing runs on a background queue; recall never blocks on a write and a
//! write never blocks on a network call.

mod embedding;
mod retrieval;

use std::sync::Arc;

use crate::domain::{
    EvolutionSettings, MemoryAudience, MemoryEntry, MemoryPolicy, MemoryReader, MemoryScope,
    RetrievalStrategy,
};
use crate::harness::{Context, Event, EventBus, HarnessError, Plugin};
use crate::providers::{EmbeddingProvider, SecretStore};
use crate::store::repos::{self, memory::MemoryFilter};
use crate::store::StoreError;
use async_trait::async_trait;

use super::super::domain;

/// `app_settings` key holding the serialized [`EvolutionSettings`] JSON.
const EVOLUTION_SETTINGS_KEY: &str = "evolution_settings";

/// Errors raised by the scope-aware memory API (ADR-0048 §2).
#[derive(Debug, thiserror::Error)]
pub enum MemoryError {
    #[error("memory store error: {0}")]
    Store(#[from] StoreError),
    /// The reader's audience cannot touch the requested scope (D4). A Role
    /// Agent that wants a global fact must request a `publish_global` grant.
    #[error("scope not permitted: {0}")]
    ScopeNotPermitted(String),
    /// The reader is missing the workspace/session the target scope needs.
    #[error("reader context missing: {0}")]
    MissingContext(&'static str),
}

/// Loads the memory policy from `app_settings.evolution_settings`.
/// Returns the default policy when the row is missing or malformed,
/// so memory never breaks boot over a settings parse failure.
fn load_memory_policy(conn: &rusqlite::Connection) -> MemoryPolicy {
    let Ok(Some(raw)) = repos::settings::get(conn, EVOLUTION_SETTINGS_KEY) else {
        return MemoryPolicy::default();
    };
    serde_json::from_str::<EvolutionSettings>(&raw)
        .map(|s| s.memory_policy)
        .unwrap_or_default()
}

/// Outcome of one `reindex` pass (ADR-0044 P3).
#[derive(Debug, Clone, Default)]
pub struct ReindexReport {
    pub indexed: u64,
    /// Rows whose embedding call failed in this pass.
    pub failed: u64,
    /// Last failure reason, for the CLI to show instead of a bare zero.
    pub error: Option<String>,
}

/// Service surface registered as `"memory"`.
#[derive(Clone)]
pub struct MemoryService {
    db_path: Arc<str>,
    /// Persistent-memory policy (retention + retrieval strategy). When set it
    /// wins over the row in `app_settings` (tests, explicit construction).
    memory_policy: Option<MemoryPolicy>,
    /// Provider keyring access (ADR-0030). Set by the shell after boot; the OS
    /// keyring is the fallback when nothing was injected.
    secrets: Arc<tokio::sync::RwLock<Option<Arc<dyn SecretStore>>>>,
    /// Kernel event bus, set from the plugin's `init`.
    bus: Arc<tokio::sync::RwLock<Option<EventBus>>>,
    /// Explicit provider used by tests and by embeddings that do not come from
    /// a provider config.
    embedding_override: Option<Arc<dyn EmbeddingProvider>>,
    indexer: Arc<embedding::EmbeddingIndexer>,
}

impl MemoryService {
    pub fn new(db_path: impl Into<Arc<str>>) -> Self {
        let db_path: Arc<str> = db_path.into();
        let bus: Arc<tokio::sync::RwLock<Option<EventBus>>> =
            Arc::new(tokio::sync::RwLock::new(None));
        let indexer = Arc::new(embedding::EmbeddingIndexer::new(
            db_path.clone(),
            bus.clone(),
        ));
        Self {
            db_path,
            memory_policy: None,
            secrets: Arc::new(tokio::sync::RwLock::new(None)),
            bus,
            embedding_override: None,
            indexer,
        }
    }

    /// Attaches a persistent-memory policy. The policy controls retrieval
    /// strategy (keyword vs FTS5 vs vector/hybrid) and retention enforcement.
    pub fn with_memory_policy(mut self, policy: MemoryPolicy) -> Self {
        self.memory_policy = Some(policy);
        self
    }

    /// Injects an embedding provider directly, bypassing provider-config and
    /// keyring resolution (tests, local models wired by embedders).
    pub fn with_embedding(mut self, provider: Arc<dyn EmbeddingProvider>) -> Self {
        self.embedding_override = Some(provider);
        self
    }

    /// Hands the shell's secret store to memory so embedding endpoints resolve
    /// their API keys through the same chain as every other provider.
    pub async fn set_secrets(&self, secrets: Arc<dyn SecretStore>) {
        *self.secrets.write().await = Some(secrets);
    }

    /// Attaches the kernel event bus (called from the plugin's `init`).
    pub async fn set_bus(&self, bus: EventBus) {
        *self.bus.write().await = Some(bus);
    }

    /// Shared DB handle, for callers that need a blocking connection (KV
    /// settings moved out of `memory_entries`, ADR-0048 D6).
    pub fn db_path(&self) -> Arc<str> {
        Arc::clone(&self.db_path)
    }

    /// Returns the attached memory policy, if any.
    pub fn memory_policy(&self) -> Option<&MemoryPolicy> {
        self.memory_policy.as_ref()
    }

    /// Runs `f` with a fresh blocking connection to the shared database.
    async fn with_db<T: Send + 'static>(
        &self,
        f: impl FnOnce(&rusqlite::Connection) -> Result<T, StoreError> + Send + 'static,
    ) -> Result<T, StoreError> {
        let path = self.db_path.clone();
        tokio::task::spawn_blocking(move || {
            let conn = crate::store::Db::open(&path)?;
            migrations_ok(&conn.0)?;
            f(&conn.0)
        })
        .await
        .map_err(|e| StoreError::Sqlite(rusqlite::Error::ToSqlConversionFailure(Box::new(e))))?
    }

    /// Live policy: the constructor override wins, otherwise the row in
    /// `app_settings` (settings changes apply without a restart, ADR-0019).
    async fn effective_policy(&self) -> MemoryPolicy {
        if let Some(policy) = self.memory_policy.clone() {
            return policy;
        }
        self.with_db(|c| Ok(load_memory_policy(c)))
            .await
            .unwrap_or_default()
    }

    /// Builds the embedding client for the policy, or `None` when embedding
    /// is not configured / the endpoint is disabled by the breaker.
    async fn resolve_embedding(&self, policy: &MemoryPolicy) -> Option<Arc<dyn EmbeddingProvider>> {
        let model = policy
            .embedding_model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())?
            .to_string();
        if self.indexer.breaker().is_disabled(&model) {
            return None;
        }
        if let Some(provider) = &self.embedding_override {
            return Some(provider.clone());
        }
        let provider_id = policy
            .embedding_provider_id
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())?
            .to_string();
        if self.indexer.breaker().is_open(&model) {
            return None;
        }
        let config = self
            .with_db(move |c| repos::providers::get_provider(c, &provider_id))
            .await
            .ok()?;
        let secrets = self
            .secrets
            .read()
            .await
            .clone()
            .unwrap_or_else(|| Arc::new(crate::providers::OsKeyring));
        let key = embedding::api_key(&secrets, &config).await?;
        embedding::provider_from_config(&config, &model, key)
    }

    async fn emit(&self, topic: &str, payload: serde_json::Value) {
        if let Some(bus) = self.bus.read().await.as_ref() {
            bus.publish(Event::new(topic, payload));
        }
    }

    pub async fn remember(
        &self,
        content: String,
        source_session_id: Option<String>,
        tags: Vec<String>,
        kind: &str,
        user_profile: bool,
        role_id: Option<String>,
    ) -> Result<MemoryEntry, StoreError> {
        // Pre-0048 behaviour: global row with no workspace/session binding.
        // P1 rewires the turn-end writers onto `remember_scoped`.
        self.insert_entry(
            MemoryScope::Global,
            None,
            None,
            role_id,
            content,
            source_session_id,
            tags,
            kind,
            user_profile,
        )
        .await
    }

    /// Scope-aware write (ADR-0048 §2/§4).
    ///
    /// The audience gate lives here, not in the callers: a Role Agent can
    /// never write global memory directly (D4) — it must request a
    /// `publish_global` grant. Private rows keep the reader's `role_id`;
    /// steward/system writes are shared within their scope.
    #[allow(clippy::too_many_arguments)]
    pub async fn remember_scoped(
        &self,
        reader: &MemoryReader,
        target: MemoryScope,
        content: String,
        source_session_id: Option<String>,
        tags: Vec<String>,
        kind: &str,
        user_profile: bool,
    ) -> Result<MemoryEntry, MemoryError> {
        if reader.audience == MemoryAudience::Role && target == MemoryScope::Global {
            return Err(MemoryError::ScopeNotPermitted(
                "role agents cannot write global memory; request a publish_global grant".into(),
            ));
        }
        let workspace_id = match target {
            MemoryScope::Global => None,
            MemoryScope::Project | MemoryScope::Session => Some(
                reader
                    .workspace_id
                    .clone()
                    .ok_or(MemoryError::MissingContext("workspace_id"))?,
            ),
        };
        let session_id = match target {
            MemoryScope::Session => Some(
                reader
                    .session_id
                    .clone()
                    .ok_or(MemoryError::MissingContext("session_id"))?,
            ),
            _ => None,
        };
        let role_id = match reader.audience {
            MemoryAudience::Role => reader.role_id.clone(),
            _ => None,
        };
        Ok(self
            .insert_entry(
                target,
                workspace_id,
                session_id,
                role_id,
                content,
                source_session_id,
                tags,
                kind,
                user_profile,
            )
            .await?)
    }

    /// Shared insert path: applies the per-scope retention window (ADR-0048 §4)
    /// and enqueues background embedding (ADR-0044 P1).
    #[allow(clippy::too_many_arguments)]
    async fn insert_entry(
        &self,
        scope: MemoryScope,
        workspace_id: Option<String>,
        session_id: Option<String>,
        role_id: Option<String>,
        content: String,
        source_session_id: Option<String>,
        tags: Vec<String>,
        kind: &str,
        user_profile: bool,
    ) -> Result<MemoryEntry, StoreError> {
        let now = domain::now_ms();
        let entry = MemoryEntry {
            id: domain::new_id(),
            content,
            source_session_id,
            tags,
            kind: kind.to_string(),
            user_profile,
            created_at: now,
            updated_at: now,
            role_id,
            // ADR-0043 P2: profile facts are durable semantics; everything
            // else starts as an episodic event (`working` is session-scoped
            // scratch and is never created through this path).
            layer: if user_profile { "semantic" } else { "episodic" }.to_string(),
            valid_from: now,
            valid_to: None,
            scope,
            workspace_id,
            session_id,
            origin_memory_id: None,
            grant_id: None,
            last_recalled_at: None,
            invalidated_at: None,
        };
        let policy_override = self.memory_policy.clone();
        self.with_db({
            let entry = entry.clone();
            move |c| -> Result<(), StoreError> {
                repos::memory::insert(c, &entry)?;
                // Retention is per scope; 0 days (global by default) means
                // "never auto-retire" — only bitemporal invalidation or an
                // explicit user erasure can close such a row.
                let policy = policy_override
                    .clone()
                    .unwrap_or_else(|| load_memory_policy(c));
                let retention_days = policy.retention_days_for(entry.scope);
                if retention_days > 0 {
                    let cutoff = domain::now_ms() - (retention_days as i64) * 86_400_000;
                    let _ = repos::memory::retire_before_scope(c, entry.scope, cutoff);
                    // Bound storage: purge rows invalid for a long time (the
                    // retention window plus a 30-day grace period).
                    let purge_cutoff = cutoff - 30 * 86_400_000;
                    let _ = repos::memory::purge_invalidated_before(c, purge_cutoff);
                }
                Ok(())
            }
        })
        .await?;

        // ADR-0044 P1: index in the background. Best effort by design — a
        // failure only keeps this row on the keyword/FTS channels.
        let policy = self.effective_policy().await;
        if policy.embedding_enabled() {
            if let Some(provider) = self.resolve_embedding(&policy).await {
                self.indexer.enqueue(embedding::IndexJob {
                    memory_id: entry.id.clone(),
                    content: entry.content.clone(),
                    content_hash: embedding::content_hash(&entry.content),
                    model_id: provider.model_id().to_string(),
                    provider,
                });
            }
        }
        Ok(entry)
    }

    /// Pre-0048 recall: no scope predicate, only the legacy role rule.
    pub async fn recall(
        &self,
        keyword: Option<String>,
        tag: Option<String>,
        role_id: Option<String>,
        limit: u32,
    ) -> Result<Vec<MemoryEntry>, StoreError> {
        self.recall_with_filter(&MemoryFilter::legacy(role_id), keyword, tag, limit)
            .await
    }

    /// Scope-aware recall (ADR-0048 §2): the global / project / session
    /// ladder comes from the reader, then results are re-ranked by recency
    /// decay (D12).
    pub async fn recall_scoped(
        &self,
        reader: &MemoryReader,
        keyword: Option<String>,
        tag: Option<String>,
        limit: u32,
    ) -> Result<Vec<MemoryEntry>, MemoryError> {
        Ok(self
            .recall_with_filter(&MemoryFilter::for_reader(reader), keyword, tag, limit)
            .await?)
    }

    /// Keyword + tag retrieval for context injection.
    /// Dispatches based on `memory_policy.retrieval` (ADR-0044):
    /// - `Keyword` → LIKE-based `search`
    /// - `Semantic` → vector channel, degrading to FTS when the endpoint is
    ///   unavailable
    /// - `Hybrid` → FTS + vector via reciprocal-rank fusion
    async fn recall_with_filter(
        &self,
        filter: &MemoryFilter,
        keyword: Option<String>,
        tag: Option<String>,
        limit: u32,
    ) -> Result<Vec<MemoryEntry>, StoreError> {
        let policy = self.effective_policy().await;
        // ADR-0048 D12: decay is evaluated on an hour bucket so the same
        // query yields the same byte sequence within one hour (ADR-0044 K6).
        let now_bucket = decay_bucket(domain::now_ms());

        if matches!(policy.retrieval, RetrievalStrategy::Keyword) {
            let first_word = keyword
                .as_deref()
                .and_then(|s| s.split_whitespace().next())
                .map(str::to_string);
            let filter_db = filter.clone();
            let hits = self
                .with_db(move |c| {
                    repos::memory::search_scoped(
                        c,
                        first_word.as_deref(),
                        tag.as_deref(),
                        &filter_db,
                        limit,
                    )
                })
                .await?;
            let hits = rerank_by_decay(hits, &policy, now_bucket, limit);
            self.touch_recalled(&hits).await;
            self.emit(
                "memory.recall",
                serde_json::json!({
                    "channel": "like",
                    "hits": hits.len(),
                    "fallback_reason": serde_json::Value::Null,
                }),
            )
            .await;
            return Ok(hits);
        }

        // Query embedding first: it is the only step that leaves the machine,
        // and the DB closure below stays fully synchronous.
        let mut fallback: Option<String> = None;
        let mut query_vector: Option<Vec<f32>> = None;
        if let Some(query) = keyword.as_deref().map(str::trim).filter(|q| !q.is_empty()) {
            if let Some(provider) = self.resolve_embedding(&policy).await {
                match provider.embed(&[query.to_string()]).await {
                    Ok(mut vectors) if !vectors.is_empty() => {
                        self.indexer.breaker().notify_success(provider.model_id());
                        query_vector = vectors.drain(..).next();
                    }
                    Ok(_) => {}
                    Err(error) => {
                        self.indexer.breaker().notify_failure(provider.model_id());
                        fallback = Some(error.to_string());
                    }
                }
            } else {
                fallback = Some("embedding endpoint unavailable".to_string());
            }
        }

        let model_id = policy.embedding_model.clone().unwrap_or_default();
        let strategy = policy.retrieval;
        let top_k = policy.embedding_top_k.max(limit);
        let rrf_k = policy.hybrid_rrf_k;
        let min_similarity = policy.min_similarity;
        let keyword_for_db = keyword.clone();
        let filter_for_db = filter.clone();
        let query_for_db = query_vector.clone();
        let tag_for_db = tag.clone();

        let results = self
            .with_db(move |c| -> Result<Vec<MemoryEntry>, StoreError> {
                let fts = match keyword_for_db.as_deref().map(str::trim) {
                    Some(q) if !q.is_empty() => {
                        repos::memory::search_fts_scoped(c, q, &filter_for_db, top_k)?
                    }
                    _ => repos::memory::search_scoped(
                        c,
                        None,
                        tag_for_db.as_deref(),
                        &filter_for_db,
                        top_k,
                    )?
                    .into_iter()
                    .map(|entry| repos::memory::MemorySearchHit { entry, rank: 0.0 })
                    .collect(),
                };
                let vector = match (&query_for_db, strategy) {
                    (Some(query), RetrievalStrategy::Semantic | RetrievalStrategy::Hybrid) => {
                        repos::memory::search_vector_scoped(
                            c,
                            &model_id,
                            query,
                            &filter_for_db,
                            min_similarity,
                            top_k,
                        )?
                    }
                    _ => Vec::new(),
                };
                match strategy {
                    RetrievalStrategy::Semantic => {
                        if query_for_db.is_some() {
                            Ok(vector
                                .into_iter()
                                .take(limit as usize)
                                .map(|(entry, _)| entry)
                                .collect())
                        } else {
                            Ok(fts
                                .into_iter()
                                .take(limit as usize)
                                .map(|h| h.entry)
                                .collect())
                        }
                    }
                    RetrievalStrategy::Hybrid => Ok(retrieval::fuse(fts, vector, rrf_k, limit)),
                    RetrievalStrategy::Keyword => Ok(fts
                        .into_iter()
                        .take(limit as usize)
                        .map(|h| h.entry)
                        .collect()),
                }
            })
            .await?;

        let channel = match (query_vector.is_some(), strategy) {
            (false, _) => "fts",
            (true, RetrievalStrategy::Semantic) => "vector",
            (true, RetrievalStrategy::Hybrid) => "hybrid",
            (true, RetrievalStrategy::Keyword) => "fts",
        };
        let hits = rerank_by_decay(results, &policy, now_bucket, limit);
        self.touch_recalled(&hits).await;
        self.emit(
            "memory.recall",
            serde_json::json!({
                "channel": channel,
                "hits": hits.len(),
                "fallback_reason": fallback,
            }),
        )
        .await;
        Ok(hits)
    }

    /// Best-effort recall refresh (ADR-0048 D12): only the rows that actually
    /// reach the context move their decay anchor, and a failed write never
    /// fails the recall.
    async fn touch_recalled(&self, entries: &[MemoryEntry]) {
        if entries.is_empty() {
            return;
        }
        let ids: Vec<String> = entries.iter().map(|e| e.id.clone()).collect();
        let now = domain::now_ms();
        let _ = self
            .with_db(move |c| repos::memory::touch_recalled(c, &ids, now))
            .await;
    }

    /// Bitemporal invalidation (ADR-0048 D13): world-time end of truth plus
    /// the system time it was noticed. Used by the turn-end memory writer.
    pub async fn invalidate_bitemporal(
        &self,
        id: String,
        valid_to: i64,
        invalidated_at: i64,
    ) -> Result<bool, StoreError> {
        self.with_db(move |c| {
            repos::memory::invalidate_bitemporal(c, &id, valid_to, invalidated_at)
        })
        .await
    }

    /// Lists rows behind an explicit filter (settings-panel scope filter).
    /// Unlike `list_scoped` the caller supplies the predicate, so this stays
    /// for UI surfaces that are not an agent identity.
    pub async fn list_filtered(
        &self,
        filter: MemoryFilter,
        limit: u32,
    ) -> Result<Vec<MemoryEntry>, StoreError> {
        self.with_db(move |c| repos::memory::list_scoped(c, &filter, limit))
            .await
    }

    /// Scope-checked bitemporal invalidation (ADR-0048 D13 + §2): a row the
    /// reader cannot see cannot be closed either, so the UPDATE branch of the
    /// turn-end writer has the same guard as the DELETE branch.
    pub async fn invalidate_bitemporal_scoped(
        &self,
        reader: &MemoryReader,
        id: String,
        valid_to: i64,
        invalidated_at: i64,
    ) -> Result<bool, MemoryError> {
        let filter = MemoryFilter::for_reader(reader);
        Ok(self
            .with_db(move |c| {
                if repos::memory::get_visible(c, &id, &filter)?.is_none() {
                    return Ok(false);
                }
                repos::memory::invalidate_bitemporal(c, &id, valid_to, invalidated_at)
            })
            .await?)
    }

    /// Scope-aware list (ADR-0048 §2).
    pub async fn list_scoped(
        &self,
        reader: &MemoryReader,
        limit: u32,
    ) -> Result<Vec<MemoryEntry>, MemoryError> {
        let filter = MemoryFilter::for_reader(reader);
        Ok(self
            .with_db(move |c| repos::memory::list_scoped(c, &filter, limit))
            .await?)
    }

    /// Scope-aware invalidate: a row outside the reader's view cannot be
    /// invalidated (no id guessing across scopes).
    pub async fn invalidate_scoped(
        &self,
        reader: &MemoryReader,
        id: String,
    ) -> Result<bool, MemoryError> {
        let filter = MemoryFilter::for_reader(reader);
        let now = domain::now_ms();
        Ok(self
            .with_db(move |c| {
                if repos::memory::get_visible(c, &id, &filter)?.is_none() {
                    return Ok(false);
                }
                repos::memory::invalidate(c, &id, now)
            })
            .await?)
    }

    pub async fn user_profile(&self) -> Result<Vec<MemoryEntry>, StoreError> {
        self.with_db(repos::memory::list_user_profile).await
    }

    /// Lists memory entries with optional role_id filter and limit.
    pub async fn list(
        &self,
        role_id: Option<String>,
        limit: u32,
    ) -> Result<Vec<MemoryEntry>, StoreError> {
        self.with_db(move |c| repos::memory::list(c, role_id.as_deref(), limit))
            .await
    }

    /// Deletes a memory entry by id.
    pub async fn delete(&self, id: String) -> Result<bool, StoreError> {
        self.with_db(move |c| repos::memory::delete(c, &id)).await
    }

    /// Soft-invalidates a memory entry without deleting it (ADR-0043 P2).
    /// Recall stops returning it; the historical row stays queryable.
    pub async fn invalidate(&self, id: String) -> Result<bool, StoreError> {
        let now = domain::now_ms();
        self.with_db(move |c| repos::memory::invalidate(c, &id, now))
            .await
    }

    /// Applies the per-scope retention policy (ADR-0048 §4 / D11).
    ///
    /// Each scope uses its own window from the persisted policy. A TTL of 0
    /// (global by default) is skipped entirely: global facts are only ever
    /// closed by supersession or an explicit user erasure, never by a
    /// background pass. Retires are soft (bitemporal), so history stays
    /// queryable and only the long-invalid tail is purged.
    pub async fn enforce_retention(&self) -> Result<(u64, u64), StoreError> {
        self.with_db(|c| {
            let policy = load_memory_policy(c);
            let now = domain::now_ms();
            let mut retired = 0u64;
            for scope in [
                MemoryScope::Session,
                MemoryScope::Project,
                MemoryScope::Global,
            ] {
                let days = policy.retention_days_for(scope);
                if days == 0 {
                    continue;
                }
                let cutoff = now - (days as i64) * 86_400_000;
                retired += repos::memory::retire_before_scope(c, scope, cutoff)?;
            }
            let grace_days = policy.retention_days_for(MemoryScope::Project).max(1) as i64;
            let purge_cutoff = now - grace_days * 86_400_000 - 30 * 86_400_000;
            let purged = repos::memory::purge_invalidated_before(c, purge_cutoff)?;
            Ok((retired, purged))
        })
        .await
    }

    /// Consolidates exact duplicates: the newest active row per
    /// (content, role, kind) survives, older copies are invalidated.
    /// Returns the number of rows invalidated.
    pub async fn consolidate(&self) -> Result<u64, StoreError> {
        self.with_db(repos::memory::dedup_active).await
    }

    /// (active rows, rows carrying a vector for the configured model).
    pub async fn embedding_coverage(&self) -> Result<(u64, u64), StoreError> {
        let policy = self.effective_policy().await;
        let model = policy.embedding_model.clone();
        self.with_db(move |c| repos::memory::embedding_coverage(c, None, model.as_deref()))
            .await
    }

    /// Backfills vectors for active rows that do not have one (ADR-0044 P3).
    /// Explicit and bounded: it performs real embedding requests, so it never
    /// runs automatically.
    pub async fn reindex(&self, max_rows: u32) -> Result<ReindexReport, StoreError> {
        let policy = self.effective_policy().await;
        let Some(provider) = self.resolve_embedding(&policy).await else {
            return Ok(ReindexReport {
                error: Some("embedding endpoint not configured".to_string()),
                ..ReindexReport::default()
            });
        };
        let model_id = provider.model_id().to_string();
        let mut report = ReindexReport::default();
        loop {
            let remaining = max_rows.saturating_sub(report.indexed as u32 + report.failed as u32);
            if remaining == 0 {
                break;
            }
            let batch = remaining.min(embedding::BATCH_SIZE as u32);
            let model_for_db = model_id.clone();
            let rows = self
                .with_db(move |c| repos::memory::rows_missing_embedding(c, &model_for_db, batch))
                .await?;
            if rows.is_empty() {
                break;
            }
            let texts: Vec<String> = rows.iter().map(|(_, content)| content.clone()).collect();
            let vectors = match provider.embed(&texts).await {
                Ok(vectors) => vectors,
                Err(error) => {
                    report.failed += rows.len() as u64;
                    report.error = Some(error.to_string());
                    break;
                }
            };
            let jobs: Vec<embedding::IndexJob> = rows
                .iter()
                .zip(vectors.iter())
                .map(|((id, content), _)| embedding::IndexJob {
                    memory_id: id.clone(),
                    content: content.clone(),
                    content_hash: embedding::content_hash(content),
                    model_id: model_id.clone(),
                    provider: provider.clone(),
                })
                .collect();
            // Reuse the one storage path so reindex and live indexing cannot
            // drift apart (dimension checks, normalization, timestamps).
            let written = self.indexer.write_batch(&jobs, &model_id, &vectors);
            match written {
                Ok(count) => report.indexed += count as u64,
                Err(error) => {
                    report.failed += rows.len() as u64;
                    report.error = Some(error);
                    break;
                }
            }
        }
        Ok(report)
    }
}

/// Hour-bucket quantization for decay (ADR-0048 D12 / ADR-0044 K6).
fn decay_bucket(now_ms: i64) -> i64 {
    now_ms - now_ms.rem_euclid(3_600_000)
}

/// Exponential decay weight; the anchor is the last recall, falling back to
/// the creation time. `half_life_hours == 0` disables decay.
fn decay_weight(entry: &MemoryEntry, now_bucket_ms: i64, half_life_hours: u32) -> f64 {
    if half_life_hours == 0 {
        return 1.0;
    }
    let anchor = entry.last_recalled_at.unwrap_or(entry.created_at);
    let age_hours = (now_bucket_ms - anchor).max(0) as f64 / 3_600_000.0;
    0.5_f64.powf(age_hours / half_life_hours as f64)
}

/// Re-ranks a relevance-ordered candidate list by recency decay. Channel
/// scores are already normalized away by RRF / FTS ranking, so position is the
/// relevance proxy: `score = normalized_position × decay`. Ties break by scope
/// specificity (session > project > global), then recency, then id — fully
/// deterministic for a given input.
fn rerank_by_decay(
    entries: Vec<MemoryEntry>,
    policy: &MemoryPolicy,
    now_bucket_ms: i64,
    limit: u32,
) -> Vec<MemoryEntry> {
    let n = entries.len().max(1) as f64;
    let mut scored: Vec<(f64, MemoryEntry)> = entries
        .into_iter()
        .enumerate()
        .map(|(i, entry)| {
            let relevance = 1.0 - (i as f64 / n);
            let score =
                relevance * decay_weight(&entry, now_bucket_ms, policy.decay_half_life_hours);
            (score, entry)
        })
        .collect();
    scored.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.1.scope.specificity().cmp(&b.1.scope.specificity()))
            .then_with(|| b.1.created_at.cmp(&a.1.created_at))
            .then_with(|| a.1.id.cmp(&b.1.id))
    });
    scored.truncate(limit as usize);
    scored.into_iter().map(|(_, entry)| entry).collect()
}

fn migrations_ok(conn: &rusqlite::Connection) -> Result<(), StoreError> {
    crate::store::migrations::run(conn)
}

pub struct MemoryPlugin {
    service: MemoryService,
}

impl MemoryPlugin {
    pub fn new(db_path: impl Into<Arc<str>>) -> Self {
        Self {
            service: MemoryService::new(db_path),
        }
    }
}

#[async_trait]
impl Plugin for MemoryPlugin {
    fn id(&self) -> &str {
        "memory"
    }

    async fn init(&self, ctx: &Context) -> Result<(), HarnessError> {
        // The bus handle lets background indexing and recall publish
        // observability events (ADR-0044 §9) without a session context.
        self.service.set_bus(ctx.bus()).await;
        ctx.register_service("memory", "memory", Arc::new(self.service.clone()))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::migrations;
    use async_trait::async_trait;
    use rusqlite::Connection;

    fn db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        migrations::run(&conn).unwrap();
        conn
    }

    #[test]
    fn load_memory_policy_defaults_when_unset() {
        let conn = db();
        let p = load_memory_policy(&conn);
        assert_eq!(p.retention_days, 90);
        assert_eq!(p.retrieval, RetrievalStrategy::Keyword);
        assert!(!p.embedding_enabled());
    }

    #[test]
    fn load_memory_policy_reads_evolution_settings() {
        let conn = db();
        let settings = EvolutionSettings {
            memory_policy: MemoryPolicy {
                retention_days: 30,
                retrieval: RetrievalStrategy::Semantic,
                ..MemoryPolicy::default()
            },
            ..Default::default()
        };
        let raw = serde_json::to_string(&settings).unwrap();
        repos::settings::set(&conn, EVOLUTION_SETTINGS_KEY, &raw).unwrap();
        let p = load_memory_policy(&conn);
        assert_eq!(p.retention_days, 30);
        assert_eq!(p.retrieval, RetrievalStrategy::Semantic);
    }

    #[test]
    fn load_memory_policy_defaults_on_malformed_json() {
        let conn = db();
        repos::settings::set(&conn, EVOLUTION_SETTINGS_KEY, "not json").unwrap();
        let p = load_memory_policy(&conn);
        assert_eq!(p.retention_days, 90);
        assert_eq!(p.retrieval, RetrievalStrategy::Keyword);
    }

    /// Deterministic 2-D "synonym" embeddings: anything mentioning rust or
    /// language maps to (1, 0); other text maps to (0, 1). This makes a
    /// semantic hit possible where the token sets are disjoint.
    struct FakeEmbedding;

    #[async_trait]
    impl EmbeddingProvider for FakeEmbedding {
        fn model_id(&self) -> &str {
            "fake-embed"
        }

        fn dim(&self) -> Option<usize> {
            Some(2)
        }

        async fn embed(
            &self,
            texts: &[String],
        ) -> Result<Vec<Vec<f32>>, crate::providers::ProviderError> {
            Ok(texts
                .iter()
                .map(|text| {
                    if text.contains("rust") || text.contains("language") {
                        vec![1.0, 0.0]
                    } else {
                        vec![0.0, 1.0]
                    }
                })
                .collect())
        }
    }

    fn hybrid_service(dir: &tempfile::TempDir) -> MemoryService {
        MemoryService::new(dir.path().join("mem.db").to_string_lossy().to_string())
            .with_memory_policy(MemoryPolicy {
                retention_days: 90,
                retrieval: RetrievalStrategy::Hybrid,
                embedding_provider_id: Some("fake".into()),
                embedding_model: Some("fake-embed".into()),
                min_similarity: 0.5,
                ..MemoryPolicy::default()
            })
            .with_embedding(Arc::new(FakeEmbedding))
    }

    async fn wait_for_vectors(service: &MemoryService) {
        for _ in 0..50 {
            if service.embedding_coverage().await.unwrap().1 > 0 {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("background indexing never completed");
    }

    #[tokio::test]
    async fn hybrid_recall_finds_semantic_match_without_shared_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let service = hybrid_service(&dir);
        service
            .remember(
                "prefers rust for systems work".to_string(),
                None,
                vec![],
                "note",
                false,
                None,
            )
            .await
            .unwrap();
        wait_for_vectors(&service).await;

        // The query shares no token with the stored fact ("language" is not in
        // "prefers rust for systems work"), so an FTS-only path returns
        // nothing; the vector channel is what finds it.
        let hits = service
            .recall(Some("language".to_string()), None, None, 5)
            .await
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert!(hits[0].content.contains("rust"));
    }

    #[tokio::test]
    async fn keyword_policy_never_touches_the_embedding_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let service = MemoryService::new(dir.path().join("mem.db").to_string_lossy().to_string());
        service
            .remember("a note".to_string(), None, vec![], "note", false, None)
            .await
            .unwrap();
        let hits = service
            .recall(Some("note".to_string()), None, None, 10)
            .await
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(service.embedding_coverage().await.unwrap(), (1, 0));
    }
    // ---- ADR-0048: scope visibility matrix --------------------------------

    fn temp_service() -> (tempfile::TempDir, MemoryService) {
        let dir = tempfile::tempdir().unwrap();
        let svc = MemoryService::new(dir.path().join("mem.db").to_string_lossy().to_string());
        (dir, svc)
    }

    fn contents(entries: &[MemoryEntry]) -> Vec<String> {
        entries.iter().map(|e| e.content.clone()).collect()
    }

    async fn seed_three_scopes(svc: &MemoryService, steward: &MemoryReader, role: &MemoryReader) {
        svc.remember_scoped(
            steward,
            MemoryScope::Global,
            "global fact".into(),
            None,
            vec![],
            "note",
            false,
        )
        .await
        .unwrap();
        svc.remember_scoped(
            steward,
            MemoryScope::Project,
            "project fact".into(),
            None,
            vec![],
            "note",
            false,
        )
        .await
        .unwrap();
        svc.remember_scoped(
            steward,
            MemoryScope::Session,
            "steward session fact".into(),
            None,
            vec![],
            "note",
            false,
        )
        .await
        .unwrap();
        svc.remember_scoped(
            role,
            MemoryScope::Session,
            "role session fact".into(),
            None,
            vec![],
            "note",
            false,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn steward_reads_global_project_and_its_own_session() {
        let (_dir, svc) = temp_service();
        let steward = MemoryReader::steward("ws1", "steward-sess", "role_steward_main");
        let role = MemoryReader::role("ws1", "sess-1", "role-a");
        seed_three_scopes(&svc, &steward, &role).await;

        let got = contents(&svc.list_scoped(&steward, 50).await.unwrap());
        assert!(got.contains(&"global fact".to_string()));
        assert!(got.contains(&"project fact".to_string()));
        assert!(got.contains(&"steward session fact".to_string()));
        // Another agent's private session stays invisible (D3 / decision 3).
        assert!(!got.contains(&"role session fact".to_string()));
    }

    #[tokio::test]
    async fn role_agent_reads_project_and_own_session_only() {
        let (_dir, svc) = temp_service();
        let steward = MemoryReader::steward("ws1", "steward-sess", "role_steward_main");
        let role = MemoryReader::role("ws1", "sess-1", "role-a");
        seed_three_scopes(&svc, &steward, &role).await;

        let got = contents(&svc.list_scoped(&role, 50).await.unwrap());
        assert!(got.contains(&"project fact".to_string()));
        assert!(got.contains(&"role session fact".to_string()));
        assert!(
            !got.contains(&"global fact".to_string()),
            "global is steward-only (D2)"
        );
        assert!(!got.contains(&"steward session fact".to_string()));
    }

    #[tokio::test]
    async fn role_agent_in_another_workspace_sees_nothing() {
        let (_dir, svc) = temp_service();
        let steward = MemoryReader::steward("ws1", "steward-sess", "role_steward_main");
        let role = MemoryReader::role("ws1", "sess-1", "role-a");
        seed_three_scopes(&svc, &steward, &role).await;

        let outsider = MemoryReader::role("ws2", "sess-9", "role-a");
        assert!(svc.list_scoped(&outsider, 50).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn role_agent_cannot_write_global_memory() {
        let (_dir, svc) = temp_service();
        let role = MemoryReader::role("ws1", "sess-1", "role-a");
        let err = svc
            .remember_scoped(
                &role,
                MemoryScope::Global,
                "wants to be global".into(),
                None,
                vec![],
                "note",
                false,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, MemoryError::ScopeNotPermitted(_)));
    }

    #[tokio::test]
    async fn session_scope_requires_a_session_and_project_a_workspace() {
        let (_dir, svc) = temp_service();
        let no_session = MemoryReader {
            audience: MemoryAudience::Role,
            workspace_id: Some("ws1".into()),
            session_id: None,
            role_id: Some("role-a".into()),
        };
        let err = svc
            .remember_scoped(
                &no_session,
                MemoryScope::Session,
                "x".into(),
                None,
                vec![],
                "note",
                false,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, MemoryError::MissingContext("session_id")));
    }

    #[tokio::test]
    async fn recall_refreshes_the_decay_anchor() {
        let (_dir, svc) = temp_service();
        let role = MemoryReader::role("ws1", "sess-1", "role-a");
        svc.remember_scoped(
            &role,
            MemoryScope::Session,
            "rust fact".into(),
            None,
            vec![],
            "note",
            false,
        )
        .await
        .unwrap();
        let hits = svc
            .recall_scoped(&role, Some("rust".into()), None, 5)
            .await
            .unwrap();
        assert_eq!(hits.len(), 1);
        let rows = svc.list_scoped(&role, 10).await.unwrap();
        assert!(
            rows[0].last_recalled_at.is_some(),
            "top-k recall must move the decay anchor"
        );
    }

    #[tokio::test]
    async fn invalidate_is_scope_checked() {
        let (_dir, svc) = temp_service();
        let steward = MemoryReader::steward("ws1", "steward-sess", "role_steward_main");
        let role = MemoryReader::role("ws1", "sess-1", "role-a");
        let global = svc
            .remember_scoped(
                &steward,
                MemoryScope::Global,
                "global fact".into(),
                None,
                vec![],
                "note",
                false,
            )
            .await
            .unwrap();
        // A role agent cannot invalidate a row it cannot see.
        assert!(!svc
            .invalidate_scoped(&role, global.id.clone())
            .await
            .unwrap());
        assert!(svc
            .invalidate_scoped(&steward, global.id.clone())
            .await
            .unwrap());
    }

    async fn write_row(
        svc: &MemoryService,
        reader: &MemoryReader,
        scope: MemoryScope,
        content: &str,
        kind: &str,
    ) {
        svc.remember_scoped(reader, scope, content.into(), None, vec![], kind, false)
            .await
            .unwrap();
    }

    async fn assert_visible(svc: &MemoryService, reader: MemoryReader, label: &str, want: &[&str]) {
        let mut got = contents(&svc.list_scoped(&reader, 50).await.unwrap());
        got.sort();
        let mut want: Vec<String> = want.iter().map(|s| s.to_string()).collect();
        want.sort();
        assert_eq!(got, want, "visibility mismatch for {label}");
    }

    /// Table-driven visibility matrix (ADR-0048 §2): audience × scope ×
    /// role_id × workspace. One seeded dataset, five readers, exact sets.
    #[tokio::test]
    async fn visibility_matrix_table() {
        let (_dir, svc) = temp_service();
        let steward_ws1 = MemoryReader::steward("ws1", "steward-sess", "role_steward_main");
        let steward_ws2 = MemoryReader::steward("ws2", "steward-sess-2", "role_steward_main");
        let role_a_s1 = MemoryReader::role("ws1", "s1", "role-a");
        let role_b_s1 = MemoryReader::role("ws1", "s1", "role-b");
        let role_a_s2 = MemoryReader::role("ws1", "s2", "role-a");

        write_row(&svc, &steward_ws1, MemoryScope::Global, "g", "note").await;
        write_row(&svc, &steward_ws1, MemoryScope::Project, "p-shared", "note").await;
        write_row(&svc, &role_a_s1, MemoryScope::Project, "p-a", "note").await;
        write_row(&svc, &role_a_s1, MemoryScope::Session, "s1-a", "note").await;
        write_row(&svc, &steward_ws2, MemoryScope::Project, "ws2-p", "note").await;
        write_row(
            &svc,
            &steward_ws1,
            MemoryScope::Project,
            "setting",
            "setting",
        )
        .await;

        // Steward: global + own-workspace project, never another role's rows,
        // never another session's session rows, never setting KV rows.
        assert_visible(&svc, steward_ws1.clone(), "steward ws1", &["g", "p-shared"]).await;
        // RoleAgent: project + own session only; no global (D2).
        assert_visible(
            &svc,
            role_a_s1.clone(),
            "role-a s1",
            &["p-shared", "p-a", "s1-a"],
        )
        .await;
        // Role private rows stay with their owner.
        assert_visible(&svc, role_b_s1.clone(), "role-b s1", &["p-shared"]).await;
        // Project rows are workspace-wide, session rows are not.
        assert_visible(&svc, role_a_s2.clone(), "role-a s2", &["p-shared", "p-a"]).await;
        // System path (cleanse / reflection / research) sees everything.
        assert_visible(
            &svc,
            MemoryReader::system(),
            "system",
            &["g", "p-shared", "p-a", "s1-a", "ws2-p", "setting"],
        )
        .await;
    }

    #[test]
    fn decay_bucket_is_stable_within_the_hour() {
        assert_eq!(decay_bucket(3_600_000), 3_600_000);
        assert_eq!(decay_bucket(3_600_000 + 3_599_999), 3_600_000);
        assert_eq!(decay_bucket(7_200_000), 7_200_000);
    }

    fn decay_entry(id: &str, created: i64) -> MemoryEntry {
        MemoryEntry {
            id: id.into(),
            content: id.into(),
            source_session_id: None,
            tags: vec![],
            kind: "note".into(),
            user_profile: false,
            created_at: created,
            updated_at: created,
            role_id: None,
            layer: "episodic".into(),
            valid_from: created,
            valid_to: None,
            scope: MemoryScope::Project,
            workspace_id: Some("ws1".into()),
            session_id: None,
            origin_memory_id: None,
            grant_id: None,
            last_recalled_at: None,
            invalidated_at: None,
        }
    }

    #[test]
    fn decay_promotes_recent_rows_over_equally_ranked_stale_ones() {
        let now = 100 * 3_600_000;
        let policy = MemoryPolicy {
            decay_half_life_hours: 1,
            ..MemoryPolicy::default()
        };
        // Stale row is ranked first by the retrieval channel; decay must flip it.
        let ranked = vec![
            decay_entry("stale", now - 72 * 3_600_000),
            decay_entry("fresh", now),
        ];
        let out = rerank_by_decay(ranked, &policy, now, 2);
        assert_eq!(out[0].id, "fresh");
    }

    #[test]
    fn zero_half_life_disables_decay() {
        let now = 100 * 3_600_000;
        let policy = MemoryPolicy {
            decay_half_life_hours: 0,
            ..MemoryPolicy::default()
        };
        let ranked = vec![
            decay_entry("first", now - 72 * 3_600_000),
            decay_entry("second", now),
        ];
        let out = rerank_by_decay(ranked, &policy, now, 2);
        assert_eq!(out[0].id, "first", "relevance order preserved");
    }

    fn aged_entry(scope: MemoryScope, id: &str, created: i64) -> MemoryEntry {
        MemoryEntry {
            id: id.into(),
            content: format!("content {id}"),
            source_session_id: None,
            tags: vec![],
            kind: "note".into(),
            user_profile: false,
            created_at: created,
            updated_at: created,
            role_id: None,
            layer: "episodic".into(),
            valid_from: created,
            valid_to: None,
            scope,
            workspace_id: match scope {
                MemoryScope::Global => None,
                _ => Some("ws1".into()),
            },
            session_id: match scope {
                MemoryScope::Session => Some("sess-1".into()),
                _ => None,
            },
            origin_memory_id: None,
            grant_id: None,
            last_recalled_at: None,
            invalidated_at: None,
        }
    }

    /// ADR-0048 D11: retention is per scope, and a zero TTL (global) means never.
    #[tokio::test]
    async fn retention_is_per_scope_and_never_retires_global() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ret.db");
        let svc = MemoryService::new(path.to_string_lossy().to_string());
        let old = crate::domain::now_ms() - 200 * 86_400_000;
        {
            let db = crate::store::Db::open(path.to_string_lossy().as_ref()).unwrap();
            crate::store::migrations::run(&db.0).unwrap();
            for entry in [
                aged_entry(MemoryScope::Global, "g", old),
                aged_entry(MemoryScope::Project, "p", old),
            ] {
                crate::store::repos::memory::insert(&db.0, &entry).unwrap();
            }
        }
        let (retired, _) = svc.enforce_retention().await.unwrap();
        assert_eq!(retired, 1, "only the project row is past its 90-day window");
        let steward = MemoryReader::steward("ws1", "sess-1", "role_steward_main");
        let ids: Vec<String> = svc
            .list_scoped(&steward, 20)
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(ids, vec!["g".to_string()], "global must survive retention");
    }

    /// ADR-0048 §2: the UPDATE branch cannot close a row it cannot see.
    #[tokio::test]
    async fn invisible_rows_cannot_be_closed_bitemporally() {
        let (_dir, svc) = temp_service();
        let steward = MemoryReader::steward("ws1", "steward-sess", "role_steward_main");
        let role = MemoryReader::role("ws1", "sess-1", "role-a");
        let global = svc
            .remember_scoped(
                &steward,
                MemoryScope::Global,
                "global fact".into(),
                None,
                vec![],
                "note",
                false,
            )
            .await
            .unwrap();
        let now = crate::domain::now_ms();
        assert!(!svc
            .invalidate_bitemporal_scoped(&role, global.id.clone(), now, now)
            .await
            .unwrap());
        assert!(svc
            .invalidate_bitemporal_scoped(&steward, global.id.clone(), now, now)
            .await
            .unwrap());
    }
}
