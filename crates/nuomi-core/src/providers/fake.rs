//! Deterministic fake provider for tests and demo mode.
//!
//! Plays back a scripted sequence of responses; extra calls receive the
//! last entry repeatedly.

use async_trait::async_trait;
use futures::stream::BoxStream;
use futures::StreamExt;
use std::collections::VecDeque;
use std::sync::Mutex;

use super::client::LlmProvider;
use super::types::{ChatRequest, ChatResponse, StreamEvent};
use super::ProviderError;

pub struct FakeLlm {
    tag: String,
    script: Mutex<VecDeque<ChatResponse>>,
    /// Optional reasoning chunks emitted before the next text delta.
    reasoning: Mutex<VecDeque<String>>,
    pub requests: Mutex<Vec<ChatRequest>>,
}

impl FakeLlm {
    pub fn new(tag: impl Into<String>, script: Vec<ChatResponse>) -> Self {
        Self {
            tag: tag.into(),
            script: Mutex::new(VecDeque::from(script)),
            reasoning: Mutex::new(VecDeque::new()),
            requests: Mutex::new(Vec::new()),
        }
    }

    pub fn response(content: &str) -> ChatResponse {
        ChatResponse {
            content: content.to_string(),
            ..ChatResponse::default()
        }
    }

    /// Queues one reasoning/thinking chunk emitted before the next reply.
    pub fn with_reasoning(self, reasoning: impl Into<String>) -> Self {
        self.reasoning.lock().unwrap().push_back(reasoning.into());
        self
    }

    /// Appends responses to the script (test convenience).
    pub fn extend_script(&self, extra: impl IntoIterator<Item = ChatResponse>) {
        self.script.lock().unwrap().extend(extra);
    }
}

impl FakeLlm {
    fn next(&self, request: &ChatRequest) -> ChatResponse {
        self.requests.lock().unwrap().push(request.clone());
        self.script.lock().unwrap().pop_front().unwrap_or_default()
    }
}

#[async_trait]
impl LlmProvider for FakeLlm {
    fn id(&self) -> &str {
        &self.tag
    }

    async fn complete(&self, request: &ChatRequest) -> Result<ChatResponse, ProviderError> {
        Ok(self.next(request))
    }

    fn stream(
        &self,
        request: &ChatRequest,
    ) -> BoxStream<'static, Result<StreamEvent, ProviderError>> {
        let resp = self.next(request);
        let mut items = Vec::new();
        if let Some(reasoning) = self.reasoning.lock().unwrap().pop_front() {
            items.push(Ok(StreamEvent::ReasoningDelta(reasoning)));
        }
        items.push(Ok(StreamEvent::TextDelta(resp.content.clone())));
        items.push(Ok(StreamEvent::Completed(resp)));
        futures::stream::iter(items).boxed()
    }
}
