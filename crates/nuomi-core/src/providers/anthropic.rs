//! Anthropic-compatible messages client.

use async_trait::async_trait;
use futures::stream::BoxStream;
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};

use super::client::LlmProvider;
use super::sse;
use super::types::{
    CacheCapability, CacheRetention, ChatRequest, ChatResponse, MessageRole, StreamEvent, ToolCall,
    Usage,
};
use super::{ensure_status, ProviderError};

pub struct AnthropicCompatibleClient {
    http: reqwest::Client,
    base_url: String,
    api_key: String,
}

impl AnthropicCompatibleClient {
    pub fn new(base_url: impl Into<String>, api_key: impl Into<String>) -> Self {
        Self {
            // Shared process-wide pool: DNS/TLS/connections are reused
            // across every provider client and HTTP outlet.
            http: super::pool::shared_client(),
            base_url: base_url.into(),
            api_key: api_key.into(),
        }
    }

    /// Overrides the HTTP client — used for per-provider proxy routing
    /// (see `pool::client_for_endpoint`).
    pub fn with_http_client(mut self, http: reqwest::Client) -> Self {
        self.http = http;
        self
    }

    fn endpoint(&self) -> String {
        // Tolerate both bare origins (`https://host`) and `/v1`-suffixed
        // base URLs — see `super::join_api_path`. The `/v1` segment is
        // prepended only for bare origins, so it is never doubled.
        super::join_api_path(&self.base_url, "/messages")
    }
}

fn cache_control(retention: CacheRetention) -> Value {
    match retention {
        CacheRetention::Long => json!({ "type": "ephemeral", "ttl": "1h" }),
        _ => json!({ "type": "ephemeral" }),
    }
}

/// Marks the system prompt and the last message with `cache_control` so the
/// provider caches the stable prefix (system + latest turn boundary).
fn apply_cache_marks(body: &mut Value, retention: CacheRetention) {
    let marker = cache_control(retention);
    if let Some(system) = body
        .get("system")
        .and_then(Value::as_str)
        .map(str::to_string)
    {
        body["system"] = json!([{
            "type": "text",
            "text": system,
            "cache_control": marker,
        }]);
    }
    if let Some(last) = body
        .get_mut("messages")
        .and_then(Value::as_array_mut)
        .and_then(|a| a.last_mut())
    {
        match last.get_mut("content") {
            Some(Value::Array(blocks)) => {
                if let Some(block) = blocks.last_mut() {
                    block["cache_control"] = marker;
                }
            }
            Some(Value::String(text)) => {
                let text = text.clone();
                last["content"] =
                    json!([{ "type": "text", "text": text, "cache_control": marker }]);
            }
            _ => {}
        }
    }
}

/// Builds the wire body. Exposed for tests.
///
/// Note: `ChatRequest::cache_scope` is intentionally unused here. Anthropic
/// buckets its prompt cache by exact content prefix, so the cached prefix
/// itself is the scope — there is no routing parameter to set (no-op).
pub(crate) fn build_body(request: &ChatRequest, stream: bool) -> Value {
    let mut messages = Vec::new();
    for m in &request.messages {
        match m.role {
            MessageRole::System | MessageRole::User => {
                // Multimodal input (task 4.1): images force the content-array
                // form (`text` + `image` blocks with base64 sources). Without
                // images the plain string form stays — byte-level compatible
                // with the pre-multimodal wire format.
                if m.image_parts.is_empty() {
                    messages.push(json!({ "role": "user", "content": m.content }));
                } else {
                    let mut blocks = vec![json!({ "type": "text", "text": m.content })];
                    for img in &m.image_parts {
                        blocks.push(json!({
                            "type": "image",
                            "source": {
                                "type": "base64",
                                "media_type": img.mime_type,
                                "data": img.base64,
                            },
                        }));
                    }
                    messages.push(json!({ "role": "user", "content": blocks }));
                }
            }
            MessageRole::Tool => {
                // Tool results are user-turn content blocks in Anthropic protocol.
                messages.push(json!({
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": m.tool_call_id.clone().unwrap_or_default(),
                        "content": m.content,
                    }],
                }));
            }
            MessageRole::Assistant => {
                let mut content = Vec::new();
                if !m.content.is_empty() {
                    content.push(json!({ "type": "text", "text": m.content }));
                }
                for tc in &m.tool_calls {
                    content.push(json!({
                        "type": "tool_use", "id": tc.id, "name": tc.name, "input": tc.arguments,
                    }));
                }
                if content.is_empty() {
                    content.push(json!({ "type": "text", "text": "" }));
                }
                messages.push(json!({ "role": "assistant", "content": content }));
            }
        }
    }

    let mut body = json!({
        "model": request.model,
        "messages": messages,
        "stream": stream,
    });
    if let Some(system) = &request.system_prompt {
        body["system"] = json!(system);
    }
    if !request.tools.is_empty() {
        body["tools"] = json!(request
            .tools
            .iter()
            .map(|t| json!({
                "name": t.name, "description": t.description, "input_schema": t.parameters,
            }))
            .collect::<Vec<_>>());
    }
    // Anthropic extended thinking needs budget_tokens >= 1024 and strictly
    // less than max_tokens. Reserve at least 1024 output tokens when the
    // caller set an explicit cap; never raise that explicit cap. Extra levels
    // are capped at the High budget because Anthropic providers only expose
    // low/medium/high by default.
    let thinking = request.reasoning_effort.and_then(|effort| {
        let desired = match effort {
            crate::domain::ReasoningEffort::Low => 1024,
            crate::domain::ReasoningEffort::Medium => 2048,
            crate::domain::ReasoningEffort::High
            | crate::domain::ReasoningEffort::XHigh
            | crate::domain::ReasoningEffort::Max
            | crate::domain::ReasoningEffort::Ultra => 4096,
        };
        match request.max_tokens {
            Some(mt) => {
                let budget = desired.min(mt.saturating_sub(1024));
                (budget >= 1024).then_some((budget, mt))
            }
            None => Some((desired, 4096.max(desired + 1024))),
        }
    });
    if thinking.is_none() {
        if let Some(t) = request.temperature {
            body["temperature"] = json!(t);
        }
        if let Some(p) = request.top_p {
            body["top_p"] = json!(p);
        }
    }
    if let Some((budget, max_tokens)) = thinking {
        body["thinking"] = json!({ "type": "enabled", "budget_tokens": budget });
        body["max_tokens"] = json!(max_tokens);
    } else if let Some(mt) = request.max_tokens {
        body["max_tokens"] = json!(mt);
    } else {
        // Anthropic requires max_tokens.
        body["max_tokens"] = json!(4096);
    }
    if request.cache_retention != CacheRetention::None {
        apply_cache_marks(&mut body, request.cache_retention);
    }
    body
}

fn parse_usage(v: Option<&Value>) -> Option<Usage> {
    let usage = v?;
    Some(Usage {
        prompt_tokens: usage
            .get("input_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        completion_tokens: usage
            .get("output_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        cache_read_tokens: usage.get("cache_read_input_tokens").and_then(Value::as_i64),
        cache_write_tokens: usage
            .get("cache_creation_input_tokens")
            .and_then(Value::as_i64),
    })
}

/// Parses a non-streaming response body.
/// Extracts an Anthropic `thinking_delta` payload from an SSE event.
pub(crate) fn stream_thinking_delta(event: &Value) -> Option<&str> {
    event.get("delta")?.get("thinking").and_then(Value::as_str)
}

pub(crate) fn parse_response(body: &Value) -> Result<ChatResponse, ProviderError> {
    if let Some(err) = body.get("error") {
        return Err(ProviderError::Protocol {
            provider: "anthropic_compatible",
            message: err.to_string(),
        });
    }
    let content = body
        .get("content")
        .and_then(Value::as_array)
        .ok_or(ProviderError::Protocol {
            provider: "anthropic_compatible",
            message: format!("missing content array: {body}"),
        })?;
    let mut text = String::new();
    let mut tool_calls = Vec::new();
    for block in content {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(t) = block.get("text").and_then(Value::as_str) {
                    text.push_str(t);
                }
            }
            Some("tool_use") => {
                tool_calls.push(ToolCall {
                    id: block
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    name: block
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    arguments: block.get("input").cloned().unwrap_or(Value::Null),
                });
            }
            _ => {}
        }
    }
    Ok(ChatResponse {
        content: text,
        tool_calls,
        usage: parse_usage(body.get("usage")),
        finish_reason: body
            .get("stop_reason")
            .and_then(Value::as_str)
            .map(str::to_string),
        cli_session_id: None,
    })
}

#[async_trait]
impl LlmProvider for AnthropicCompatibleClient {
    fn id(&self) -> &str {
        "anthropic_compatible"
    }

    /// Anthropic needs explicit `cache_control` breakpoints; short TTL (5m)
    /// matches interactive desktop cadence without paying the 1h write premium.
    fn cache_capability(&self) -> CacheCapability {
        CacheCapability::ExplicitBreakpoints(CacheRetention::Short)
    }

    async fn complete(&self, request: &ChatRequest) -> Result<ChatResponse, ProviderError> {
        // Keyless endpoints (auth_mode = none, ADR-0049 D4) must not send an
        // empty `x-api-key` header.
        let mut builder = self
            .http
            .post(self.endpoint())
            .header("anthropic-version", "2023-06-01");
        if !self.api_key.is_empty() {
            builder = builder.header("x-api-key", &self.api_key);
        }
        let response = builder.json(&build_body(request, false)).send().await?;
        let response = ensure_status(response, self.endpoint()).await?;
        let body: Value = response.json().await?;
        parse_response(&body)
    }

    fn stream(
        &self,
        request: &ChatRequest,
    ) -> BoxStream<'static, Result<StreamEvent, ProviderError>> {
        let http = self.http.clone();
        let url = self.endpoint();
        let api_key = self.api_key.clone();
        let body = build_body(request, true);

        let (mut tx, rx) =
            futures::channel::mpsc::channel::<Result<StreamEvent, ProviderError>>(64);
        let cancel = tokio_util::sync::CancellationToken::new();
        let task_cancel = cancel.clone();
        tokio::spawn(async move {
            async fn run(
                http: reqwest::Client,
                url: String,
                api_key: String,
                body: Value,
                cancel: &tokio_util::sync::CancellationToken,
                tx: &mut futures::channel::mpsc::Sender<Result<StreamEvent, ProviderError>>,
            ) -> Result<(), ProviderError> {
                let mut request = http
                    .post(url.clone())
                    .header("anthropic-version", "2023-06-01");
                if !api_key.is_empty() {
                    request = request.header("x-api-key", api_key);
                }
                let response = tokio::select! {
                    _ = cancel.cancelled() => return Ok(()),
                    response = request.json(&body).send() => response?,
                };
                let response = ensure_status(response, url).await?;
                let mut state = ChatResponse::default();
                let mut emitted = 0usize;
                let mut data = sse::data_payloads(Box::pin(response.bytes_stream()));
                loop {
                    let payload = tokio::select! {
                        _ = cancel.cancelled() => return Ok(()),
                        next = data.next() => match next {
                            Some(payload) => payload,
                            None => break,
                        },
                    };
                    let Ok(event) = serde_json::from_str::<Value>(&payload) else {
                        continue;
                    };
                    match event.get("type").and_then(Value::as_str) {
                        Some("content_block_delta") => {
                            let delta = event.get("delta");
                            // Anthropic extended thinking streams as
                            // `thinking_delta` with the text under `thinking`.
                            if let Some(thinking) = stream_thinking_delta(&event) {
                                if !thinking.is_empty()
                                    && tx
                                        .send(Ok(StreamEvent::ReasoningDelta(thinking.to_string())))
                                        .await
                                        .is_err()
                                {
                                    return Ok(());
                                }
                            }
                            if let Some(text) =
                                delta.and_then(|d| d.get("text")).and_then(Value::as_str)
                            {
                                state.content.push_str(text);
                                let new_len = state.content.len();
                                let piece = state.content[emitted..].to_string();
                                emitted = new_len;
                                if tx.send(Ok(StreamEvent::TextDelta(piece))).await.is_err() {
                                    return Ok(());
                                }
                            }
                            if let Some(partial) = delta
                                .and_then(|d| d.get("partial_json"))
                                .and_then(Value::as_str)
                            {
                                // Tool-use input arrives as JSON fragments; buffer
                                // into a synthetic pending call slot.
                                if state.tool_calls.is_empty() {
                                    state.tool_calls.push(ToolCall {
                                        id: String::new(),
                                        name: String::new(),
                                        arguments: Value::Null,
                                    });
                                }
                                let Some(slot) = state.tool_calls.last_mut() else {
                                    continue;
                                };
                                if !matches!(slot.arguments, Value::String(_) | Value::Null) {
                                    slot.arguments = Value::Null;
                                }
                                let existing = match std::mem::take(&mut slot.arguments) {
                                    Value::String(s) => s,
                                    _ => String::new(),
                                };
                                slot.arguments = Value::String(existing + partial);
                            }
                        }
                        Some("content_block_start") => {
                            let block = event.get("content_block");
                            if block.and_then(|b| b.get("type")).and_then(Value::as_str)
                                == Some("tool_use")
                            {
                                state.tool_calls.push(ToolCall {
                                    id: block
                                        .and_then(|b| b.get("id"))
                                        .and_then(Value::as_str)
                                        .unwrap_or_default()
                                        .to_string(),
                                    name: block
                                        .and_then(|b| b.get("name"))
                                        .and_then(Value::as_str)
                                        .unwrap_or_default()
                                        .to_string(),
                                    arguments: Value::Null,
                                });
                            }
                        }
                        Some("message_delta") => {
                            if let Some(reason) = event
                                .get("delta")
                                .and_then(|d| d.get("stop_reason"))
                                .and_then(Value::as_str)
                            {
                                state.finish_reason = Some(reason.to_string());
                            }
                            state.usage =
                                parse_usage(event.get("usage")).or_else(|| state.usage.take());
                        }
                        Some("message_stop") => break,
                        _ => {}
                    }
                    if state.finish_reason.is_some() {
                        break;
                    }
                }
                finalize_tool_args(&mut state);
                let _ = tx.send(Ok(StreamEvent::Completed(state))).await;
                Ok(())
            }

            if let Err(e) = run(http, url, api_key, body, &task_cancel, &mut tx).await {
                if !tx.is_closed() {
                    let _ = tx.send(Err(e)).await;
                }
            }
        });

        sse::CancelOnDropStream::new(rx, cancel).boxed()
    }
}

fn finalize_tool_args(state: &mut ChatResponse) {
    for call in &mut state.tool_calls {
        call.arguments = match &call.arguments {
            Value::String(s) => serde_json::from_str(s).unwrap_or(Value::Null),
            other => other.clone(),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::types::ChatImagePart;

    #[test]
    fn user_images_translate_to_anthropic_blocks() {
        let mut request = ChatRequest::simple("claude", "sys", "看看这张图");
        request.messages[0].image_parts = vec![ChatImagePart {
            mime_type: "image/jpeg".into(),
            base64: "aGk=".into(),
        }];
        let body = build_body(&request, false);
        // Anthropic keeps the system prompt top-level; messages[0] is the
        // user turn carrying the content blocks.
        let content = &body["messages"][0]["content"];
        assert!(content.is_array());
        assert_eq!(content[0], json!({ "type": "text", "text": "看看这张图" }));
        assert_eq!(
            content[1],
            json!({
                "type": "image",
                "source": { "type": "base64", "media_type": "image/jpeg", "data": "aGk=" },
            })
        );
    }

    #[test]
    fn empty_images_keep_plain_string_content() {
        let request = ChatRequest::simple("claude", "sys", "hi");
        let body = build_body(&request, false);
        // Byte-level compatibility: without images the wire body equals the
        // pre-multimodal legacy shape exactly (plain string content, forced
        // max_tokens default).
        let legacy = json!({
            "model": "claude",
            "messages": [{ "role": "user", "content": "hi" }],
            "stream": false,
            "system": "sys",
            "max_tokens": 4096,
        });
        assert_eq!(body, legacy);
        assert!(body["messages"][0]["content"].is_string());
    }

    #[test]
    fn reasoning_effort_maps_to_thinking_budget_and_top_p_maps_when_plain() {
        let mut request = ChatRequest::simple("claude", "sys", "hi");
        request.temperature = Some(0.7);
        request.top_p = Some(0.9);
        let body = build_body(&request, false);
        assert_eq!(body["temperature"], 0.7);
        assert_eq!(body["top_p"], 0.9);
        assert!(body.get("thinking").is_none());

        request.reasoning_effort = Some(crate::domain::ReasoningEffort::High);
        request.max_tokens = Some(4096);
        let body = build_body(&request, false);
        // Explicit max_tokens stays untouched; budget fits below it while
        // reserving 1024 output tokens.
        assert_eq!(
            body["thinking"],
            json!({ "type": "enabled", "budget_tokens": 3072 })
        );
        assert_eq!(body["max_tokens"], 4096);
        assert!(body.get("temperature").is_none());
        assert!(body.get("top_p").is_none());

        // No explicit max_tokens: default grows just enough for the budget.
        request.max_tokens = None;
        let body = build_body(&request, false);
        assert_eq!(
            body["thinking"],
            json!({ "type": "enabled", "budget_tokens": 4096 })
        );
        assert_eq!(body["max_tokens"], 5120);

        // Extra levels are capped at the same safe Anthropic budget.
        request.reasoning_effort = Some(crate::domain::ReasoningEffort::Ultra);
        let body = build_body(&request, false);
        assert_eq!(
            body["thinking"],
            json!({ "type": "enabled", "budget_tokens": 4096 })
        );
        assert_eq!(body["max_tokens"], 5120);
    }

    #[test]
    fn tight_max_tokens_does_not_enable_thinking_or_override_cap() {
        let mut request = ChatRequest::simple("claude", "sys", "hi");
        request.temperature = Some(0.7);
        request.top_p = Some(0.9);
        request.max_tokens = Some(1500);
        request.reasoning_effort = Some(crate::domain::ReasoningEffort::High);
        let body = build_body(&request, false);
        assert!(body.get("thinking").is_none());
        assert_eq!(body["max_tokens"], 1500);
        assert_eq!(body["temperature"], 0.7);
        assert_eq!(body["top_p"], 0.9);
    }

    #[test]
    fn cache_marks_are_applied_only_when_retention_is_requested() {
        // ADR-0043: a provider that reports `ExplicitBreakpoints(Short)`
        // must actually see cache_control on the wire, while `None` keeps
        // the legacy byte shape (verified above).
        let mut request = ChatRequest::simple("claude", "sys", "hi");
        request.cache_retention = CacheRetention::Short;
        let body = build_body(&request, false);
        assert!(body["system"].is_array());
        assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(
            body["messages"][0]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );

        request.cache_retention = CacheRetention::Long;
        let long = build_body(&request, false);
        assert_eq!(long["system"][0]["cache_control"]["ttl"], "1h");
    }

    #[test]
    fn stream_thinking_delta_reads_thinking_field() {
        let event = json!({"type":"content_block_delta","delta":{"type":"thinking_delta","thinking":"step"}});
        assert_eq!(stream_thinking_delta(&event), Some("step"));
        let text = json!({"type":"content_block_delta","delta":{"type":"text_delta","text":"hi"}});
        assert_eq!(stream_thinking_delta(&text), None);
    }
}
