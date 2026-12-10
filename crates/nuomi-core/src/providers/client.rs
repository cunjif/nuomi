//! The provider abstraction used by the kernel and orchestrator.

use async_trait::async_trait;
use futures::stream::BoxStream;

use super::types::{CacheCapability, ChatRequest, ChatResponse, StreamEvent};
use super::ProviderError;

/// A configured, ready-to-call LLM endpoint (protocol already bound).
#[async_trait]
pub trait LlmProvider: Send + Sync {
    /// Stable identifier (usually the ProviderConfig id).
    fn id(&self) -> &str;

    /// Prompt-cache capability of this endpoint (ADR-0043). Overridden by
    /// clients that support caching; the default keeps wire bytes unchanged
    /// for CLI agents, fakes and unknown endpoints.
    fn cache_capability(&self) -> CacheCapability {
        CacheCapability::None
    }

    /// True for adapters that shell out to an external CLI agent (ADR-0047
    /// D9): a running CLI turn cannot be steered mid-flight, so `steerSession`
    /// degrades to the message queue for these providers.
    fn is_cli_agent(&self) -> bool {
        false
    }

    /// One-shot completion.
    async fn complete(&self, request: &ChatRequest) -> Result<ChatResponse, ProviderError>;

    /// Streaming completion; the stream always ends with
    /// `StreamEvent::Completed` on success.
    fn stream(
        &self,
        request: &ChatRequest,
    ) -> BoxStream<'static, Result<StreamEvent, ProviderError>>;
}
