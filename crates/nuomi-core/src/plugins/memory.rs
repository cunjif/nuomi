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

use crate::domain::{EvolutionSettings, MemoryEntry, MemoryPolicy, RetrievalStrategy};
use crate::harness::{Context, Event, EventBus, HarnessError, Plugin};
use crate::providers::{EmbeddingProvider, SecretStore};
use crate::store::repos;
use crate::store::StoreError;
use async_trait::async_trait;

use super::super::domain;

/// `app_settings` key holding the serialized [`EvolutionSettings`] JSON.
const EVOLUTION_SETTINGS_KEY: &str = "evolution_settings";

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
        };
        let policy_override = self.memory_policy.clone();
        self.with_db({
            let entry = entry.clone();
            move |c| -> Result<(), StoreError> {
                repos::memory::insert(c, &entry)?;
                // Retention: soft-retire entries older than the policy's
                // window instead of deleting them (ADR-0043 P3 — bitemporal
                // history must stay answerable). The policy is read live from
                // app_settings so settings changes take effect without a
                // restart (ADR 0019 decision 4).
                let retention_days = policy_override
                    .map(|p| p.retention_days)
                    .unwrap_or_else(|| load_memory_policy(c).retention_days);
                let cutoff = domain::now_ms() - (retention_days as i64) * 86_400_000;
                let _ = repos::memory::retire_before(c, cutoff);
                // Bound storage: purge rows invalid for a long time (the
                // retention window plus a 30-day grace period).
                let purge_cutoff = cutoff - 30 * 86_400_000;
                let _ = repos::memory::purge_invalidated_before(c, purge_cutoff);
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

    /// Keyword + tag retrieval for context injection.
    /// Dispatches based on `memory_policy.retrieval` (ADR-0044):
    /// - `Keyword` → LIKE-based `search`
    /// - `Semantic` → vector channel, degrading to FTS when the endpoint is
    ///   unavailable
    /// - `Hybrid` → FTS + vector via reciprocal-rank fusion
    pub async fn recall(
        &self,
        keyword: Option<String>,
        tag: Option<String>,
        role_id: Option<String>,
        limit: u32,
    ) -> Result<Vec<MemoryEntry>, StoreError> {
        let policy = self.effective_policy().await;
        if matches!(policy.retrieval, RetrievalStrategy::Keyword) {
            let first_word = keyword
                .as_deref()
                .and_then(|s| s.split_whitespace().next())
                .map(str::to_string);
            let role = role_id.clone();
            return self
                .with_db(move |c| {
                    repos::memory::search(
                        c,
                        first_word.as_deref(),
                        tag.as_deref(),
                        role.as_deref(),
                        limit,
                    )
                })
                .await;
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
        let role_for_db = role_id.clone();
        let query_for_db = query_vector.clone();

        let results = self
            .with_db(move |c| -> Result<Vec<MemoryEntry>, StoreError> {
                let fts = match keyword_for_db.as_deref().map(str::trim) {
                    Some(q) if !q.is_empty() => {
                        repos::memory::search_fts(c, q, role_for_db.as_deref(), top_k)?
                    }
                    _ => repos::memory::search(
                        c,
                        None,
                        tag.as_deref(),
                        role_for_db.as_deref(),
                        top_k,
                    )?
                    .into_iter()
                    .map(|entry| repos::memory::MemorySearchHit { entry, rank: 0.0 })
                    .collect(),
                };
                let vector = match (&query_for_db, strategy) {
                    (Some(query), RetrievalStrategy::Semantic | RetrievalStrategy::Hybrid) => {
                        repos::memory::search_vector(
                            c,
                            &model_id,
                            query,
                            role_for_db.as_deref(),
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
        self.emit(
            "memory.recall",
            serde_json::json!({
                "channel": channel,
                "hits": results.len(),
                "fallback_reason": fallback,
            }),
        )
        .await;
        Ok(results)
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

    /// Applies the retention policy: soft-retires entries older than
    /// `retention_days`, then hard-purges rows that have been invalid for
    /// longer than a 30-day grace period. Returns (retired, purged).
    pub async fn enforce_retention(&self, retention_days: u32) -> Result<(u64, u64), StoreError> {
        let cutoff = domain::now_ms() - (retention_days as i64) * 86_400_000;
        let purge_cutoff = cutoff - 30 * 86_400_000;
        self.with_db(move |c| {
            let retired = repos::memory::retire_before(c, cutoff)?;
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
}
