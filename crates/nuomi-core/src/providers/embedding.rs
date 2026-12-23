//! Text-embedding port for semantic / hybrid memory retrieval (ADR-0044).
//!
//! Kept separate from [`super::LlmProvider`]: chat completion carries
//! system/tools/stream/usage semantics, embeddings are batch text to fixed
//! vector. Folding them together would force every provider implementation
//! (CLI agents, fakes) to stub a method it can never honour.

use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};

use super::{ensure_status, join_api_path, ProviderError};

/// Retrieval is a foreground path, so an embedding call never waits longer
/// than this before the caller degrades to the keyword/FTS channels.
pub const EMBEDDING_TIMEOUT: Duration = Duration::from_secs(2);

#[async_trait]
pub trait EmbeddingProvider: Send + Sync {
    /// Model id this provider embeds with (stored alongside every vector).
    fn model_id(&self) -> &str;

    /// Vector dimension when it is known up front. HTTP endpoints only reveal
    /// it in the first response, so they return `None` and the caller learns
    /// it from the vectors instead.
    fn dim(&self) -> Option<usize>;

    /// Embeds every input in order. The returned vector count always equals
    /// `texts.len()`.
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, ProviderError>;
}

/// OpenAI-compatible `/embeddings` client (OpenAI, Ollama, llama.cpp,
/// vLLM and most gateways speak the same shape).
pub struct OpenAiEmbeddingsClient {
    http: reqwest::Client,
    base_url: String,
    api_key: String,
    model: String,
}

impl OpenAiEmbeddingsClient {
    pub fn new(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        Self {
            http: super::pool::shared_client(),
            base_url: base_url.into(),
            api_key: api_key.into(),
            model: model.into(),
        }
    }

    fn endpoint(&self) -> String {
        join_api_path(&self.base_url, "/embeddings")
    }
}

/// Builds the wire body. Exposed for tests.
pub(crate) fn build_body(model: &str, texts: &[String]) -> Value {
    json!({ "model": model, "input": texts })
}

/// Reads `data[].embedding` back into request order. Endpoints are free to
/// return items out of order, so `index` wins over array position; a missing
/// index falls back to position.
pub(crate) fn parse_embeddings(
    value: &Value,
    expected: usize,
) -> Result<Vec<Vec<f32>>, ProviderError> {
    let data =
        value
            .get("data")
            .and_then(Value::as_array)
            .ok_or_else(|| ProviderError::Protocol {
                provider: "embeddings",
                message: "response has no 'data' array".to_string(),
            })?;
    if data.len() != expected {
        return Err(ProviderError::Protocol {
            provider: "embeddings",
            message: format!("expected {expected} embeddings, received {}", data.len()),
        });
    }
    let mut indexed: Vec<(usize, Vec<f32>)> = Vec::with_capacity(data.len());
    let mut dim: Option<usize> = None;
    for (position, item) in data.iter().enumerate() {
        let index = item
            .get("index")
            .and_then(Value::as_u64)
            .map(|i| i as usize)
            .unwrap_or(position);
        let raw = item
            .get("embedding")
            .and_then(Value::as_array)
            .ok_or_else(|| ProviderError::Protocol {
                provider: "embeddings",
                message: format!("item {position} has no 'embedding' array"),
            })?;
        let vector: Vec<f32> = raw
            .iter()
            .map(|v| {
                v.as_f64()
                    .map(|f| f as f32)
                    .ok_or_else(|| ProviderError::Protocol {
                        provider: "embeddings",
                        message: format!("item {position} has a non-numeric value"),
                    })
            })
            .collect::<Result<_, _>>()?;
        if vector.is_empty() {
            return Err(ProviderError::Protocol {
                provider: "embeddings",
                message: format!("item {position} is an empty vector"),
            });
        }
        match dim {
            None => dim = Some(vector.len()),
            Some(d) if d != vector.len() => {
                return Err(ProviderError::Protocol {
                    provider: "embeddings",
                    message: format!("inconsistent dimensions: {d} then {}", vector.len()),
                })
            }
            Some(_) => {}
        }
        indexed.push((index, vector));
    }
    indexed.sort_by_key(|(index, _)| *index);
    Ok(indexed.into_iter().map(|(_, vector)| vector).collect())
}

#[async_trait]
impl EmbeddingProvider for OpenAiEmbeddingsClient {
    fn model_id(&self) -> &str {
        &self.model
    }

    fn dim(&self) -> Option<usize> {
        None
    }

    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, ProviderError> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let url = self.endpoint();
        // Keyless endpoints (auth_mode = none, ADR-0049 D4): omit the empty
        // bearer header instead of sending `Authorization: Bearer `.
        let mut builder = self.http.post(&url).timeout(EMBEDDING_TIMEOUT);
        if !self.api_key.is_empty() {
            builder = builder.bearer_auth(&self.api_key);
        }
        let response = builder.json(&build_body(&self.model, texts)).send().await?;
        let response = ensure_status(response, url).await?;
        let value: Value = response.json().await?;
        parse_embeddings(&value, texts.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts() -> Vec<String> {
        vec!["alpha".to_string(), "beta".to_string()]
    }

    #[test]
    fn body_carries_model_and_input() {
        let body = build_body("m1", &texts());
        assert_eq!(body["model"], "m1");
        assert_eq!(body["input"][0], "alpha");
        assert_eq!(body["input"][1], "beta");
    }

    #[test]
    fn parse_restores_request_order() {
        let value = json!({
            "data": [
                { "index": 1, "embedding": [0.0, 1.0] },
                { "index": 0, "embedding": [1.0, 0.0] }
            ]
        });
        let vectors = parse_embeddings(&value, 2).unwrap();
        assert_eq!(vectors[0], vec![1.0, 0.0]);
        assert_eq!(vectors[1], vec![0.0, 1.0]);
    }

    #[test]
    fn parse_rejects_count_mismatch() {
        let value = json!({ "data": [{ "embedding": [1.0, 0.0] }] });
        let err = parse_embeddings(&value, 2).unwrap_err();
        assert!(matches!(err, ProviderError::Protocol { .. }));
    }

    #[test]
    fn parse_rejects_inconsistent_dimensions() {
        let value = json!({
            "data": [
                { "index": 0, "embedding": [1.0, 0.0] },
                { "index": 1, "embedding": [1.0, 0.0, 0.0] }
            ]
        });
        let err = parse_embeddings(&value, 2).unwrap_err();
        assert!(format!("{err}").contains("inconsistent dimensions"));
    }

    #[test]
    fn parse_without_index_keeps_position() {
        let value = json!({
            "data": [
                { "embedding": [1.0] },
                { "embedding": [2.0] }
            ]
        });
        let vectors = parse_embeddings(&value, 2).unwrap();
        assert_eq!(vectors[0], vec![1.0]);
        assert_eq!(vectors[1], vec![2.0]);
    }
}
