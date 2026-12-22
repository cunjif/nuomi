//! Per-model hyperparameter defaults applied at the provider boundary.
//!
//! `ProviderSettings.models` stores per-model temperature / top_p / max_tokens
//! and reasoning level, while callers may also pass per-role overrides on
//! `ChatRequest`. The decorator fills only `None` fields for the request's
//! model id, filters reasoning levels against the provider's supported set,
//! and leaves internal helper calls (`skip_model_defaults`) untouched.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use futures::stream::BoxStream;

use super::client::LlmProvider;
use super::types::{CacheCapability, ChatRequest, ChatResponse, StreamEvent};
use super::ProviderError;
use crate::domain::entities::{ModelEntry, ProviderSettings, ReasoningEffort};

/// The subset of a `ModelEntry` that applies to outbound requests.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelParams {
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub max_tokens: Option<i64>,
    pub reasoning_effort: Option<ReasoningEffort>,
}

impl ModelParams {
    pub fn from_entry(entry: &ModelEntry) -> Self {
        Self {
            temperature: entry.temperature,
            top_p: entry.top_p,
            max_tokens: entry.max_tokens,
            reasoning_effort: entry.reasoning_effort,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.temperature.is_none()
            && self.top_p.is_none()
            && self.max_tokens.is_none()
            && self.reasoning_effort.is_none()
    }

    /// Back-fills unset request fields; explicit request values are preserved.
    ///
    /// A model reasoning level is only inherited when the caller/Role did not
    /// already set an explicit sampling override, and once reasoning is active
    /// model sampling defaults are not filled (the provider wire builders omit
    /// sampling fields for reasoning requests).
    pub fn apply(&self, request: &mut ChatRequest) {
        let has_sampling_override = request.temperature.is_some() || request.top_p.is_some();
        if request.reasoning_effort.is_none() && !has_sampling_override {
            request.reasoning_effort = self.reasoning_effort;
        }
        if request.reasoning_effort.is_none() {
            if request.temperature.is_none() {
                request.temperature = self.temperature;
            }
            if request.top_p.is_none() {
                request.top_p = self.top_p;
            }
        }
        if request.max_tokens.is_none() {
            request.max_tokens = self.max_tokens;
        }
    }
}

fn params_map(
    settings: &ProviderSettings,
    supported: &[ReasoningEffort],
) -> HashMap<String, ModelParams> {
    let mut map = HashMap::new();
    for entry in &settings.models {
        let mut params = ModelParams::from_entry(entry);
        if let Some(effort) = params.reasoning_effort {
            if !supported.contains(&effort) {
                params.reasoning_effort = None;
            }
        }
        if !params.is_empty() {
            map.insert(entry.id.clone(), params);
        }
    }
    map
}

/// Wraps `inner` with per-model defaults when the provider has any configured;
/// otherwise returns the original client unchanged.
pub fn wrap_with_model_defaults(
    inner: Arc<dyn LlmProvider>,
    settings: &ProviderSettings,
    supported_efforts: &[ReasoningEffort],
) -> Arc<dyn LlmProvider> {
    let params = params_map(settings, supported_efforts);
    if params.is_empty() {
        return inner;
    }
    Arc::new(ModelDefaultsProvider::new(inner, params))
}

/// Provider decorator that applies per-model defaults per request model id.
pub struct ModelDefaultsProvider {
    inner: Arc<dyn LlmProvider>,
    params: HashMap<String, ModelParams>,
}

impl ModelDefaultsProvider {
    pub fn new(inner: Arc<dyn LlmProvider>, params: HashMap<String, ModelParams>) -> Self {
        Self { inner, params }
    }

    fn with_defaults(&self, request: &ChatRequest) -> ChatRequest {
        let mut next = request.clone();
        if request.skip_model_defaults {
            return next;
        }
        if let Some(params) = self.params.get(&request.model) {
            params.apply(&mut next);
        }
        next
    }
}

#[async_trait]
impl LlmProvider for ModelDefaultsProvider {
    fn id(&self) -> &str {
        self.inner.id()
    }

    fn cache_capability(&self) -> CacheCapability {
        self.inner.cache_capability()
    }

    fn is_cli_agent(&self) -> bool {
        self.inner.is_cli_agent()
    }

    async fn complete(&self, request: &ChatRequest) -> Result<ChatResponse, ProviderError> {
        let request = self.with_defaults(request);
        self.inner.complete(&request).await
    }

    fn stream(
        &self,
        request: &ChatRequest,
    ) -> BoxStream<'static, Result<StreamEvent, ProviderError>> {
        let request = self.with_defaults(request);
        self.inner.stream(&request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::Capability;
    use futures::StreamExt;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Recorder {
        seen: Mutex<Vec<ChatRequest>>,
    }

    impl Recorder {
        fn snapshot(&self) -> Vec<ChatRequest> {
            self.seen.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl LlmProvider for Recorder {
        fn id(&self) -> &str {
            "recorder"
        }

        async fn complete(&self, request: &ChatRequest) -> Result<ChatResponse, ProviderError> {
            self.seen.lock().unwrap().push(request.clone());
            Ok(ChatResponse::default())
        }

        fn stream(
            &self,
            _request: &ChatRequest,
        ) -> BoxStream<'static, Result<StreamEvent, ProviderError>> {
            futures::stream::empty().boxed()
        }
    }

    fn settings_with_model(model: ModelEntry) -> ProviderSettings {
        ProviderSettings {
            models: vec![model],
            ..ProviderSettings::default()
        }
    }

    fn wrap(recorder: &Arc<Recorder>, settings: &ProviderSettings) -> Arc<dyn LlmProvider> {
        let supported =
            settings.effective_reasoning_efforts(crate::domain::ProviderProtocol::OpenAiCompatible);
        wrap_with_model_defaults(recorder.clone(), settings, &supported)
    }

    fn request(model: &str) -> ChatRequest {
        let mut request = ChatRequest::simple(model, "sys", "hi");
        request.skip_model_defaults = false;
        request
    }

    fn model(effort: Option<ReasoningEffort>) -> ModelEntry {
        ModelEntry {
            id: "m-1".into(),
            capabilities: vec![Capability::Reasoning],
            temperature: Some(0.2),
            top_p: Some(0.8),
            max_tokens: Some(2048),
            reasoning_effort: effort,
        }
    }

    #[tokio::test]
    async fn sampling_defaults_apply_when_no_reasoning_level() {
        let settings = settings_with_model(model(None));
        let recorder = Arc::new(Recorder::default());
        wrap(&recorder, &settings)
            .complete(&request("m-1"))
            .await
            .unwrap();

        let seen = recorder.snapshot();
        assert_eq!(seen[0].temperature, Some(0.2));
        assert_eq!(seen[0].top_p, Some(0.8));
        assert_eq!(seen[0].max_tokens, Some(2048));
        assert_eq!(seen[0].reasoning_effort, None);
    }

    #[tokio::test]
    async fn reasoning_level_suppresses_model_sampling_defaults() {
        let settings = settings_with_model(model(Some(ReasoningEffort::High)));
        let recorder = Arc::new(Recorder::default());
        wrap(&recorder, &settings)
            .complete(&request("m-1"))
            .await
            .unwrap();

        let seen = recorder.snapshot();
        assert_eq!(seen[0].temperature, None);
        assert_eq!(seen[0].top_p, None);
        assert_eq!(seen[0].max_tokens, Some(2048));
        assert_eq!(seen[0].reasoning_effort, Some(ReasoningEffort::High));
    }

    #[tokio::test]
    async fn explicit_sampling_override_wins_over_model_reasoning_level() {
        let settings = settings_with_model(model(Some(ReasoningEffort::High)));
        let recorder = Arc::new(Recorder::default());
        let mut request = request("m-1");
        request.temperature = Some(0.3);
        wrap(&recorder, &settings).complete(&request).await.unwrap();

        let seen = recorder.snapshot();
        assert_eq!(seen[0].temperature, Some(0.3));
        assert_eq!(seen[0].top_p, Some(0.8));
        assert_eq!(seen[0].reasoning_effort, None);
    }

    #[tokio::test]
    async fn unsupported_reasoning_level_is_dropped() {
        let settings = settings_with_model(model(Some(ReasoningEffort::Ultra)));
        let recorder = Arc::new(Recorder::default());
        wrap_with_model_defaults(
            recorder.clone(),
            &settings,
            &[
                ReasoningEffort::Low,
                ReasoningEffort::Medium,
                ReasoningEffort::High,
            ],
        )
        .complete(&request("m-1"))
        .await
        .unwrap();

        let seen = recorder.snapshot();
        assert_eq!(seen[0].reasoning_effort, None);
        assert_eq!(seen[0].temperature, Some(0.2));
    }

    #[tokio::test]
    async fn helper_requests_can_skip_model_defaults() {
        let settings = settings_with_model(model(Some(ReasoningEffort::High)));
        let recorder = Arc::new(Recorder::default());
        let mut request = ChatRequest::simple("m-1", "sys", "hi");
        request.skip_model_defaults = true;
        wrap(&recorder, &settings).complete(&request).await.unwrap();

        let seen = recorder.snapshot();
        assert_eq!(seen[0].reasoning_effort, None);
        assert_eq!(seen[0].temperature, None);
        assert_eq!(seen[0].max_tokens, None);
    }

    #[tokio::test]
    async fn other_models_and_empty_settings_are_not_modified() {
        let settings = settings_with_model(model(None));
        let recorder = Arc::new(Recorder::default());
        wrap(&recorder, &settings)
            .complete(&request("other"))
            .await
            .unwrap();
        assert_eq!(recorder.snapshot()[0].temperature, None);

        let bare = ProviderSettings::default();
        let recorder2 = Arc::new(Recorder::default());
        wrap(&recorder2, &bare)
            .complete(&request("m-1"))
            .await
            .unwrap();
        assert_eq!(recorder2.snapshot()[0].temperature, None);
    }
}
