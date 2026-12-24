//! OpenAI-compatible chat completions client (works for OpenAI, DeepSeek,
//! vLLM, Ollama's OpenAI endpoint, etc.).

use async_trait::async_trait;
use futures::stream::BoxStream;
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};

use super::client::LlmProvider;
use super::sse;
use super::types::{
    CacheCapability, ChatRequest, ChatResponse, MessageRole, StreamEvent, ToolCall, ToolDef, Usage,
};
use super::{ensure_status, ProviderError};

pub struct OpenAiCompatibleClient {
    http: reqwest::Client,
    base_url: String,
    api_key: String,
}

impl OpenAiCompatibleClient {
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
        // base URLs — see `super::join_api_path`.
        super::join_api_path(&self.base_url, "/chat/completions")
    }
}

/// Builds the wire body. Exposed for tests.
pub(crate) fn build_body(request: &ChatRequest, stream: bool) -> Value {
    let mut messages = Vec::new();
    if let Some(system) = &request.system_prompt {
        messages.push(json!({ "role": "system", "content": system }));
    }
    for m in &request.messages {
        match m.role {
            MessageRole::System => messages.push(json!({ "role": "system", "content": m.content })),
            MessageRole::User => {
                // Multimodal input (task 4.1): images force the content-array
                // form (`text` + `image_url` blocks with data URIs). Without
                // images the plain string form stays — byte-level compatible
                // with the pre-multimodal wire format.
                if m.image_parts.is_empty() {
                    messages.push(json!({ "role": "user", "content": m.content }));
                } else {
                    let mut blocks = vec![json!({ "type": "text", "text": m.content })];
                    for img in &m.image_parts {
                        blocks.push(json!({
                            "type": "image_url",
                            "image_url": { "url": format!("data:{};base64,{}", img.mime_type, img.base64) },
                        }));
                    }
                    messages.push(json!({ "role": "user", "content": blocks }));
                }
            }
            MessageRole::Assistant => {
                let mut msg = json!({ "role": "assistant", "content": m.content });
                if !m.tool_calls.is_empty() {
                    msg["tool_calls"] =
                        json!(m.tool_calls.iter().map(|tc| json!({
                        "id": tc.id,
                        "type": "function",
                        "function": { "name": tc.name, "arguments": tc.arguments.to_string() },
                    })).collect::<Vec<_>>());
                }
                messages.push(msg);
            }
            MessageRole::Tool => {
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": m.tool_call_id.clone().unwrap_or_default(),
                    "content": m.content,
                }));
            }
        }
    }

    let mut body = json!({
        "model": request.model,
        "messages": messages,
        "stream": stream,
    });
    if !request.tools.is_empty() {
        let tools: Vec<Value> = request.tools.iter().map(|t: &ToolDef| json!({
            "type": "function",
            "function": { "name": t.name, "description": t.description, "parameters": t.parameters },
        })).collect();
        body["tools"] = json!(tools);
    }
    if let Some(effort) = request.reasoning_effort {
        body["reasoning_effort"] = json!(effort.as_str());
    } else {
        // Reasoning-enabled requests reject/ignore sampling knobs.
        if let Some(t) = request.temperature {
            body["temperature"] = json!(t);
        }
        if let Some(p) = request.top_p {
            body["top_p"] = json!(p);
        }
    }
    if let Some(mt) = request.max_tokens {
        body["max_tokens"] = json!(mt);
    }
    // `ChatRequest.cache_scope` is deliberately NOT put on the wire here.
    // `prompt_cache_key` belongs to OpenAI's Responses API, not Chat
    // Completions; sending it to /chat/completions is at best ignored and at
    // worst rejected by strict validators. OpenAI-compatible endpoints cache
    // the exact prompt prefix automatically, so a byte-stable prefix is the
    // only requirement (ADR-0043). The lineage still travels in
    // `ChatRequest.cache_scope` for audit and future compat-flagged endpoints.
    body
}

fn parse_tool_call(v: &Value) -> Option<ToolCall> {
    let function = v.get("function")?;
    Some(ToolCall {
        id: v
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        name: function
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        arguments: function
            .get("arguments")
            .and_then(Value::as_str)
            .map(|s| serde_json::from_str(s).unwrap_or(Value::Null))
            .unwrap_or(Value::Null),
    })
}

/// Parses a non-streaming response body.
pub(crate) fn parse_response(body: &Value) -> Result<ChatResponse, ProviderError> {
    let choice = body
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .ok_or(ProviderError::Protocol {
            provider: "openai_compatible",
            message: format!("missing choices in response: {body}"),
        })?;
    let message = choice.get("message").cloned().unwrap_or(Value::Null);
    let tool_calls = message
        .get("tool_calls")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(parse_tool_call).collect())
        .unwrap_or_default();
    Ok(ChatResponse {
        content: message
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        tool_calls,
        usage: parse_usage(body.get("usage")),
        finish_reason: choice
            .get("finish_reason")
            .and_then(Value::as_str)
            .map(str::to_string),
        cli_session_id: None,
    })
}

fn parse_usage(v: Option<&Value>) -> Option<Usage> {
    let usage = v?;
    Some(Usage {
        prompt_tokens: usage
            .get("prompt_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        completion_tokens: usage
            .get("completion_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        cache_read_tokens: usage
            .pointer("/prompt_tokens_details/cached_tokens")
            .and_then(Value::as_i64),
        cache_write_tokens: None,
    })
}

/// Extracts incremental reasoning content from an OpenAI-compatible chunk.
/// DeepSeek-style providers use `delta.reasoning_content`; some gateways
/// expose `delta.reasoning`. Returns `None` for ordinary text chunks.
pub(crate) fn stream_reasoning_delta(chunk: &Value) -> Option<&str> {
    let delta = chunk.get("choices")?.as_array()?.first()?.get("delta")?;
    delta
        .get("reasoning_content")
        .and_then(Value::as_str)
        .or_else(|| delta.get("reasoning").and_then(Value::as_str))
}

/// Applies one streaming chunk to the accumulating response.
pub(crate) fn apply_chunk(state: &mut ChatResponse, chunk: &Value) {
    let Some(choice) = chunk
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
    else {
        return;
    };
    if let Some(delta) = choice.get("delta") {
        if let Some(text) = delta.get("content").and_then(Value::as_str) {
            state.content.push_str(text);
        }
        if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for call in calls {
                let index = call.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                while state.tool_calls.len() <= index {
                    state.tool_calls.push(ToolCall {
                        id: String::new(),
                        name: String::new(),
                        arguments: Value::Null,
                    });
                }
                let slot = &mut state.tool_calls[index];
                if let Some(id) = call.get("id").and_then(Value::as_str) {
                    slot.id.push_str(id);
                }
                if let Some(name) = call
                    .get("function")
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
                {
                    slot.name.push_str(name);
                }
                if let Some(args) = call
                    .get("function")
                    .and_then(|f| f.get("arguments"))
                    .and_then(Value::as_str)
                {
                    if !matches!(slot.arguments, Value::String(_) | Value::Null) {
                        slot.arguments = Value::Null;
                    }
                    let existing = match std::mem::take(&mut slot.arguments) {
                        Value::String(s) => s,
                        _ => String::new(),
                    };
                    slot.arguments = Value::String(existing + args);
                }
            }
        }
    }
    if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
        state.finish_reason = Some(reason.to_string());
    }
    // Usage may arrive on the final chunk when `stream_options.include_usage`.
    state.usage = parse_usage(chunk.get("usage")).or_else(|| state.usage.take());
}

/// Finalizes accumulated string-typed tool arguments into parsed JSON objects.
pub(crate) fn finalize(state: &mut ChatResponse) {
    for call in &mut state.tool_calls {
        call.arguments = match &call.arguments {
            Value::String(s) => serde_json::from_str(s).unwrap_or(Value::Null),
            other => other.clone(),
        };
    }
}

#[async_trait]
impl LlmProvider for OpenAiCompatibleClient {
    fn id(&self) -> &str {
        "openai_compatible"
    }

    /// Chat Completions caches the exact prompt prefix automatically; no
    /// wire marker (and no retention hint) is needed or accepted.
    fn cache_capability(&self) -> CacheCapability {
        CacheCapability::AutomaticPrefix
    }

    async fn complete(&self, request: &ChatRequest) -> Result<ChatResponse, ProviderError> {
        // Keyless endpoints (auth_mode = none, ADR-0049 D4) must not send an
        // empty `Authorization: Bearer ` header.
        let mut builder = self.http.post(self.endpoint());
        if !self.api_key.is_empty() {
            builder = builder.bearer_auth(&self.api_key);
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
                let mut request = http.post(url.clone());
                if !api_key.is_empty() {
                    request = request.bearer_auth(api_key);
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
                    if let Ok(chunk) = serde_json::from_str::<Value>(&payload) {
                        apply_chunk(&mut state, &chunk);
                        if let Some(piece) = stream_reasoning_delta(&chunk) {
                            if !piece.is_empty()
                                && tx
                                    .send(Ok(StreamEvent::ReasoningDelta(piece.to_string())))
                                    .await
                                    .is_err()
                            {
                                return Ok(());
                            }
                        }
                        if state.content.len() > emitted {
                            let delta = state.content[emitted..].to_string();
                            emitted = state.content.len();
                            if tx.send(Ok(StreamEvent::TextDelta(delta))).await.is_err() {
                                return Ok(());
                            }
                        }
                        // finish_reason is terminal for chat-completions:
                        // finalize immediately instead of waiting for a proxy
                        // or local server that keeps the connection open.
                        if state.finish_reason.is_some() {
                            break;
                        }
                    }
                }
                finalize(&mut state);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::types::ChatImagePart;

    #[test]
    fn chat_completions_never_sends_prompt_cache_key() {
        // ADR-0043: `prompt_cache_key` is a Responses API parameter. Sending
        // it on /chat/completions is ignored or rejected, and automatic
        // prefix caching needs no marker at all.
        let mut request = ChatRequest::simple("gpt", "sys", "hi");
        request.cache_scope = Some("lineage-root".into());
        let body = build_body(&request, false);
        assert!(body.get("prompt_cache_key").is_none());

        let request = ChatRequest::simple("gpt", "sys", "hi");
        let body = build_body(&request, false);
        assert!(body.get("prompt_cache_key").is_none());
    }

    #[test]
    fn reasoning_effort_and_top_p_map_to_wire_fields() {
        let mut request = ChatRequest::simple("gpt", "sys", "hi");
        request.temperature = Some(0.7);
        request.top_p = Some(0.9);
        let body = build_body(&request, false);
        assert_eq!(body["temperature"], 0.7);
        assert_eq!(body["top_p"], 0.9);
        assert!(body.get("reasoning_effort").is_none());

        request.reasoning_effort = Some(crate::domain::ReasoningEffort::Medium);
        let body = build_body(&request, false);
        assert_eq!(body["reasoning_effort"], "medium");
        assert!(body.get("temperature").is_none());
        assert!(body.get("top_p").is_none());
    }

    #[test]
    fn cache_capabilities_map_to_retention_hints() {
        let openai = OpenAiCompatibleClient::new("http://localhost", "k");
        assert_eq!(openai.cache_capability(), CacheCapability::AutomaticPrefix);
        assert_eq!(
            openai.cache_capability().retention(),
            crate::providers::types::CacheRetention::None
        );

        let anthropic = crate::providers::AnthropicCompatibleClient::new("http://localhost", "k");
        assert_eq!(
            anthropic.cache_capability(),
            CacheCapability::ExplicitBreakpoints(crate::providers::types::CacheRetention::Short)
        );
        assert_eq!(
            anthropic.cache_capability().retention(),
            crate::providers::types::CacheRetention::Short
        );
    }

    #[test]
    fn user_images_translate_to_openai_content_array() {
        let mut request = ChatRequest::simple("gpt-4o", "sys", "这张图是什么？");
        request.messages[0].image_parts = vec![
            ChatImagePart {
                mime_type: "image/png".into(),
                base64: "aGk=".into(),
            },
            ChatImagePart {
                mime_type: "image/jpeg".into(),
                base64: "eW8=".into(),
            },
        ];
        let body = build_body(&request, false);
        // messages[0] is the system block; the user turn carries the blocks.
        let content = &body["messages"][1]["content"];
        assert!(content.is_array());
        assert_eq!(
            content[0],
            json!({ "type": "text", "text": "这张图是什么？" })
        );
        assert_eq!(
            content[1],
            json!({
                "type": "image_url",
                "image_url": { "url": "data:image/png;base64,aGk=" },
            })
        );
        assert_eq!(
            content[2],
            json!({
                "type": "image_url",
                "image_url": { "url": "data:image/jpeg;base64,eW8=" },
            })
        );
    }

    #[test]
    fn empty_images_keep_plain_string_content() {
        let request = ChatRequest::simple("gpt", "sys", "hi");
        let body = build_body(&request, false);
        // Byte-level compatibility: without images the wire body equals the
        // pre-multimodal legacy shape exactly (plain string content).
        let legacy = json!({
            "model": "gpt",
            "messages": [
                { "role": "system", "content": "sys" },
                { "role": "user", "content": "hi" },
            ],
            "stream": false,
        });
        assert_eq!(body, legacy);
        assert!(body["messages"][1]["content"].is_string());
    }

    #[test]
    fn stream_reasoning_delta_reads_reasoning_content_or_reasoning() {
        let c1 = json!({"choices":[{"delta":{"reasoning_content":"step "}}]});
        assert_eq!(stream_reasoning_delta(&c1), Some("step "));
        let c2 = json!({"choices":[{"delta":{"reasoning":"thought"}}]});
        assert_eq!(stream_reasoning_delta(&c2), Some("thought"));
        let c3 = json!({"choices":[{"delta":{"content":"text"}}]});
        assert_eq!(stream_reasoning_delta(&c3), None);
    }
}
