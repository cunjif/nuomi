//! Unified tool events (ADR-0045 §5).
//!
//! Every call produces a result event — success, denial, timeout or error —
//! so "no event" can never be misread as "not executed".

use serde_json::json;

use crate::harness::{Event, EventBus};
use crate::tools::{ArtifactRef, ToolAnnotations, ToolError, ToolErrorCode};

/// Where a denial came from; shown to the model in the error hint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DenySource {
    Hook,
    Policy,
    Authorization,
    User,
}

impl DenySource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hook => "hook",
            Self::Policy => "policy",
            Self::Authorization => "authorization",
            Self::User => "user",
        }
    }
}

/// Publishes `tool.*` events on the kernel bus.
#[derive(Clone, Default)]
pub struct ToolEventSink {
    bus: Option<EventBus>,
}

impl ToolEventSink {
    pub fn new(bus: Option<EventBus>) -> Self {
        Self { bus }
    }

    pub fn without_bus() -> Self {
        Self { bus: None }
    }

    /// Publishes an externally-built event (hook audits ride this path).
    pub fn publish(&self, event: Event) {
        if let Some(bus) = &self.bus {
            bus.publish(event);
        }
    }

    fn emit(&self, topic: &str, payload: serde_json::Value) {
        if let Some(bus) = &self.bus {
            bus.publish(Event::new(topic, payload));
        }
    }

    pub fn call(
        &self,
        tool: &str,
        arguments: &serde_json::Value,
        ann: &ToolAnnotations,
        queued: bool,
    ) {
        self.emit(
            "tool.call",
            json!({
                "tool": tool,
                "arguments": arguments,
                "annotations": {
                    "read_only": ann.read_only,
                    "destructive": ann.destructive,
                    "idempotent": ann.idempotent,
                    "open_world": ann.open_world,
                    "source": ann.source,
                },
                "queued": queued,
            }),
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn result(
        &self,
        tool: &str,
        call_id: &str,
        ok: bool,
        code: Option<ToolErrorCode>,
        latency_ms: u64,
        output_chars: usize,
        truncated: bool,
        artifacts: &[ArtifactRef],
    ) {
        self.emit(
            "tool.result",
            json!({
                "tool": tool,
                "tool_call_id": call_id,
                "ok": ok,
                "code": code.map(|c| c.as_str()),
                "latency_ms": latency_ms,
                "output_chars": output_chars,
                "truncated": truncated,
                "artifact_ids": artifacts.iter().map(|a| a.id.clone()).collect::<Vec<_>>(),
            }),
        );
    }

    pub fn denied(&self, tool: &str, call_id: &str, reason: &str, source: DenySource) {
        self.emit(
            "tool.denied",
            json!({ "tool": tool, "tool_call_id": call_id, "reason": reason, "source": source.as_str() }),
        );
    }

    pub fn timeout(&self, tool: &str, call_id: &str, ms: u64) {
        self.emit(
            "tool.timeout",
            json!({ "tool": tool, "tool_call_id": call_id, "timeout_ms": ms }),
        );
    }

    pub fn error(&self, tool: &str, call_id: &str, error: &ToolError) {
        self.emit(
            "tool.error",
            json!({
                "tool": tool,
                "tool_call_id": call_id,
                "code": error.code.as_str(),
                "retryable": error.retryable,
                "message": error.message,
            }),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::AnnotationSource;

    #[test]
    fn sink_without_bus_never_panics() {
        let sink = ToolEventSink::without_bus();
        let ann = ToolAnnotations::declared(true, false, true, false);
        sink.call("t", &json!({}), &ann, false);
        sink.result("t", "c1", true, None, 1, 1, false, &[]);
        sink.denied("t", "c1", "no", DenySource::Policy);
        sink.timeout("t", "c1", 60_000);
        sink.error("t", "c1", &ToolError::internal("x"));
    }

    #[test]
    fn sink_publishes_on_the_bus() {
        let bus = EventBus::new(8);
        let mut rx = bus.subscribe();
        let sink = ToolEventSink::new(Some(bus));
        let ann = ToolAnnotations::declared(true, false, true, false);
        sink.call("t", &json!({"a": 1}), &ann, false);
        let event = rx.try_recv().expect("event");
        assert_eq!(event.topic, "tool.call");
        assert_eq!(event.payload["tool"], "t");
        assert_eq!(event.payload["annotations"]["source"], "declared");
        assert_eq!(ann.source, AnnotationSource::Declared);
    }
}
