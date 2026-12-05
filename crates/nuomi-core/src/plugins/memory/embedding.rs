//! Embedding index maintenance for long-term memory (ADR-0044 P1).
//!
//! Indexing is a background side effect of `remember`: the write itself never
//! waits on a network call, and a failure only means "this row takes part in
//! the FTS channel until a later write retries". There is deliberately no
//! pending-state table — a missing vector already has a correct meaning.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;

use crate::domain::ProviderConfig;
use crate::harness::EventBus;
use crate::providers::{EmbeddingProvider, OpenAiEmbeddingsClient, SecretStore};
use crate::store::repos;

/// Bounded queue: a burst of writes must never grow memory without limit.
const QUEUE_CAPACITY: usize = 64;
/// Requests per embedding call. Batching amortizes the round trip.
pub(crate) const BATCH_SIZE: usize = 16;
/// Retries after the first failure (200ms, 800ms backoff).
const RETRIES: usize = 2;
/// Consecutive failures before an endpoint is skipped for a while.
const FAILURES_BEFORE_OPEN: u32 = 3;
const BREAKER_WINDOW_MS: i64 = 5 * 60_000;

/// One memory row waiting for a vector.
pub(crate) struct IndexJob {
    pub memory_id: String,
    pub content: String,
    pub content_hash: String,
    pub model_id: String,
    pub provider: Arc<dyn EmbeddingProvider>,
}

/// Process-local health of embedding endpoints (ADR-0044 §7).
///
/// - `open_until`: three consecutive failures skip the endpoint for 5 minutes.
/// - `disabled`: a dimension mismatch is a configuration error, not a blip —
///   the model stays disabled until the process restarts (retrying would only
///   turn a typo into a bill).
#[derive(Default)]
pub(crate) struct BreakerRegistry {
    open: std::sync::Mutex<HashMap<String, OpenState>>,
    disabled: std::sync::Mutex<std::collections::HashSet<String>>,
}

#[derive(Default, Clone, Copy)]
struct OpenState {
    failures: u32,
    open_until: i64,
}

impl BreakerRegistry {
    pub(crate) fn is_open(&self, provider_id: &str) -> bool {
        let now = crate::domain::now_ms();
        self.open
            .lock()
            .map(|map| map.get(provider_id).is_some_and(|s| s.open_until > now))
            .unwrap_or(false)
    }

    pub(crate) fn is_disabled(&self, model_id: &str) -> bool {
        self.disabled
            .lock()
            .map(|set| set.contains(model_id))
            .unwrap_or(false)
    }

    fn disable(&self, model_id: &str) {
        if let Ok(mut set) = self.disabled.lock() {
            set.insert(model_id.to_string());
        }
    }

    pub(crate) fn notify_success(&self, provider_id: &str) {
        if let Ok(mut map) = self.open.lock() {
            map.remove(provider_id);
        }
    }

    pub(crate) fn notify_failure(&self, provider_id: &str) {
        let now = crate::domain::now_ms();
        if let Ok(mut map) = self.open.lock() {
            let state = map.entry(provider_id.to_string()).or_default();
            state.failures += 1;
            if state.failures >= FAILURES_BEFORE_OPEN {
                state.open_until = now + BREAKER_WINDOW_MS;
                state.failures = 0;
            }
        }
    }
}

/// Packs one memory row into a background job queue and drains it.
pub(crate) struct EmbeddingIndexer {
    db_path: Arc<str>,
    breaker: Arc<BreakerRegistry>,
    bus: Arc<tokio::sync::RwLock<Option<EventBus>>>,
    tx: Arc<std::sync::OnceLock<tokio::sync::mpsc::Sender<IndexJob>>>,
}

impl EmbeddingIndexer {
    pub fn new(db_path: Arc<str>, bus: Arc<tokio::sync::RwLock<Option<EventBus>>>) -> Self {
        Self {
            db_path,
            breaker: Arc::new(BreakerRegistry::default()),
            bus,
            tx: Arc::new(std::sync::OnceLock::new()),
        }
    }

    pub fn breaker(&self) -> &Arc<BreakerRegistry> {
        &self.breaker
    }

    /// Synchronous storage used by the explicit `reindex` pass.
    pub(crate) fn write_batch(
        &self,
        jobs: &[IndexJob],
        model_id: &str,
        vectors: &[Vec<f32>],
    ) -> Result<usize, String> {
        store_vectors(&self.db_path, jobs, model_id, vectors)
    }

    /// Queues a job. A full queue drops the job (and the row simply stays on
    /// the FTS channel); blocking a user-visible write to index memory would
    /// be the wrong trade (ADR-0044 §5).
    pub fn enqueue(&self, job: IndexJob) {
        let sender = self.tx.get_or_init(|| {
            let (tx, rx) = tokio::sync::mpsc::channel(QUEUE_CAPACITY);
            let worker = IndexWorker {
                db_path: self.db_path.clone(),
                breaker: self.breaker.clone(),
                bus: self.bus.clone(),
            };
            tokio::spawn(worker.run(rx));
            tx
        });
        if sender.try_send(job).is_err() {
            self.emit(
                "memory.embedding",
                json!({ "ok": false, "skipped": true, "reason": "queue_full" }),
            );
        }
    }

    fn emit(&self, topic: &str, payload: serde_json::Value) {
        if let Ok(guard) = self.bus.try_read() {
            if let Some(bus) = guard.as_ref() {
                bus.publish(crate::harness::Event::new(topic, payload));
            }
        }
    }
}

struct IndexWorker {
    db_path: Arc<str>,
    breaker: Arc<BreakerRegistry>,
    bus: Arc<tokio::sync::RwLock<Option<EventBus>>>,
}

impl IndexWorker {
    async fn run(self, mut rx: tokio::sync::mpsc::Receiver<IndexJob>) {
        while let Some(first) = rx.recv().await {
            let mut batch = vec![first];
            while batch.len() < BATCH_SIZE {
                match rx.try_recv() {
                    Ok(job) => batch.push(job),
                    Err(_) => break,
                }
            }
            self.index_batch(batch).await;
        }
    }

    /// Groups a batch by model (vectors from different models are not
    /// comparable) and indexes each group in chunks.
    async fn index_batch(&self, batch: Vec<IndexJob>) {
        let mut groups: HashMap<String, Vec<IndexJob>> = HashMap::new();
        for job in batch {
            groups.entry(job.model_id.clone()).or_default().push(job);
        }
        for (model_id, jobs) in groups {
            if self.breaker.is_disabled(&model_id) {
                continue;
            }
            let provider = jobs[0].provider.clone();
            self.index_group(&model_id, provider, jobs).await;
        }
    }

    async fn index_group(
        &self,
        model_id: &str,
        provider: Arc<dyn EmbeddingProvider>,
        jobs: Vec<IndexJob>,
    ) {
        // Drop jobs whose stored vector already describes the same content.
        let pending: Vec<IndexJob> = jobs
            .into_iter()
            .filter(|job| !self.already_indexed(job).unwrap_or(false))
            .collect();
        if pending.is_empty() {
            return;
        }

        let started = std::time::Instant::now();
        let mut last_error: Option<String> = None;
        for attempt in 0..=RETRIES {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(200 << (attempt - 1))).await;
            }
            let texts: Vec<String> = pending.iter().map(|job| job.content.clone()).collect();
            match provider.embed(&texts).await {
                Ok(vectors) => {
                    self.breaker.notify_success(model_id);
                    match self.store(&pending, model_id, &vectors) {
                        Ok(written) => {
                            self.emit(
                                "memory.embedding",
                                json!({
                                    "ok": true,
                                    "model_id": model_id,
                                    "count": written,
                                    "dim": vectors.first().map(Vec::len),
                                    "latency_ms": started.elapsed().as_millis() as u64,
                                }),
                            );
                        }
                        Err(error) => {
                            last_error = Some(error);
                            break;
                        }
                    }
                    return;
                }
                Err(error) => {
                    last_error = Some(error.to_string());
                    // A dimension mismatch poisons every future call with this
                    // model: disable instead of retrying into the same error.
                    if is_dimension_error(&last_error) {
                        self.breaker.disable(model_id);
                        break;
                    }
                }
            }
        }
        self.breaker.notify_failure(model_id);
        self.emit(
            "memory.embedding",
            json!({
                "ok": false,
                "model_id": model_id,
                "count": pending.len(),
                "error": last_error,
            }),
        );
    }

    fn already_indexed(&self, job: &IndexJob) -> Option<bool> {
        let conn = crate::store::Db::open(&self.db_path).ok()?;
        let stored = repos::memory::embedding_for(&conn.0, &job.memory_id, &job.model_id).ok()?;
        Some(stored.is_some_and(|(_, hash)| hash == job.content_hash))
    }

    fn store(
        &self,
        jobs: &[IndexJob],
        model_id: &str,
        vectors: &[Vec<f32>],
    ) -> Result<usize, String> {
        store_vectors(&self.db_path, jobs, model_id, vectors)
    }

    fn emit(&self, topic: &str, payload: serde_json::Value) {
        if let Ok(guard) = self.bus.try_read() {
            if let Some(bus) = guard.as_ref() {
                bus.publish(crate::harness::Event::new(topic, payload));
            }
        }
    }
}

/// Stable content fingerprint (first 16 bytes of SHA-256, hex). Truncation is
/// fine: it only decides "same content, reuse vector", and collisions across
/// distinct memories would at worst skip one embedding.
pub(crate) fn content_hash(content: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(content.as_bytes());
    digest[..16].iter().map(|b| format!("{b:02x}")).collect()
}

/// Builds an HTTP embedding provider from a stored provider config.
///
/// Only OpenAI-compatible endpoints expose `/embeddings`; Anthropic-style
/// endpoints and CLI agent profiles have no such route, so they return `None`
/// and retrieval simply stays on the keyword/FTS channels.
pub(crate) fn provider_from_config(
    config: &ProviderConfig,
    model: &str,
    api_key: String,
) -> Option<Arc<dyn EmbeddingProvider>> {
    match config.protocol {
        crate::domain::ProviderProtocol::OpenAiCompatible => Some(Arc::new(
            OpenAiEmbeddingsClient::new(config.base_url.clone(), api_key, model),
        )),
        crate::domain::ProviderProtocol::SenseNova => Some(Arc::new(OpenAiEmbeddingsClient::new(
            crate::providers::sensenova_base_url(&config.base_url),
            api_key,
            model,
        ))),
        crate::domain::ProviderProtocol::AnthropicCompatible => None,
    }
}

/// Resolves the API key for an embedding endpoint through the same keyring /
/// env chain every other provider uses.
pub(crate) async fn api_key(
    secrets: &Arc<dyn SecretStore>,
    config: &ProviderConfig,
) -> Option<String> {
    crate::providers::secrets::resolve_api_key(secrets, config).await
}

fn is_dimension_error(error: &Option<String>) -> bool {
    error
        .as_deref()
        .is_some_and(|e| e.contains("inconsistent dimensions") || e.contains("dimension"))
}

/// Writes vectors for a batch of jobs. Shared by the background worker and
/// the explicit `reindex` pass so both go through one storage path.
fn store_vectors(
    db_path: &Arc<str>,
    jobs: &[IndexJob],
    model_id: &str,
    vectors: &[Vec<f32>],
) -> Result<usize, String> {
    if vectors.len() != jobs.len() {
        return Err(format!(
            "embedding count mismatch: {} jobs, {} vectors",
            jobs.len(),
            vectors.len()
        ));
    }
    let conn = crate::store::Db::open(db_path).map_err(|e| e.to_string())?;
    crate::store::migrations::run(&conn.0).map_err(|e| e.to_string())?;
    let now = crate::domain::now_ms();
    let mut written = 0usize;
    for (job, vector) in jobs.iter().zip(vectors.iter()) {
        // Store normalized vectors; the repository normalizes defensively
        // too, so both entry points agree.
        repos::memory::upsert_embedding(
            &conn.0,
            &job.memory_id,
            model_id,
            vector,
            &job.content_hash,
            now,
        )
        .map_err(|e| e.to_string())?;
        written += 1;
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_hash_is_stable_and_content_sensitive() {
        assert_eq!(content_hash("same"), content_hash("same"));
        assert_ne!(content_hash("same"), content_hash("other"));
        assert_eq!(content_hash("same").len(), 32);
    }

    #[test]
    fn breaker_opens_after_three_failures_and_recovers_on_success() {
        let breaker = BreakerRegistry::default();
        assert!(!breaker.is_open("p"));
        breaker.notify_failure("p");
        breaker.notify_failure("p");
        assert!(!breaker.is_open("p"));
        breaker.notify_failure("p");
        assert!(breaker.is_open("p"));
        breaker.notify_success("p");
        assert!(!breaker.is_open("p"));
    }

    #[test]
    fn dimension_errors_disable_the_model() {
        let breaker = BreakerRegistry::default();
        breaker.disable("m1");
        assert!(breaker.is_disabled("m1"));
        assert!(!breaker.is_disabled("m2"));
    }

    #[test]
    fn dimension_error_detection_matches_provider_messages() {
        assert!(is_dimension_error(&Some(
            "inconsistent dimensions: 1024 then 768".into()
        )));
        assert!(!is_dimension_error(&Some("http status 500".into())));
        assert!(!is_dimension_error(&None));
    }
}
