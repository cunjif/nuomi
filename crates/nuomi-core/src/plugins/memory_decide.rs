//! Write-path decision for long-term memory (ADR-0043 P3, research §6.4).
//!
//! Blindly appending every turn to `memory_entries` pollutes recall with
//! duplicates and stale facts. This module adds the cheapest viable gate:
//!
//! 1. `extract_facts` pulls candidate statements out of a user turn locally
//!    (no LLM).
//! 2. Only when a similar candidate already exists does `decide` ask the
//!    bound provider for one of ADD / UPDATE / DELETE / NOOP.
//! 3. Any provider failure, timeout, unparsable reply or missing binding
//!    degrades to ADD — memory is never silently dropped.
//!
//! The LLM call is deliberately confined to the "candidate exists" branch:
//! the common case (first time a fact is seen) costs nothing.

use serde::Deserialize;

use crate::domain::MemoryEntry;
use crate::plugins::memory::MemoryService;
use crate::providers::{ChatRequest, LlmProvider};
use crate::store::StoreError;

/// Max facts extracted from one turn; keeps the write path bounded.
pub const MAX_FACTS_PER_TURN: usize = 3;
/// Minimum characters for a statement to count as a fact.
const MIN_FACT_CHARS: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryOp {
    Add,
    Update { target: String },
    Delete { target: String },
    NoOp,
}

impl MemoryOp {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Add => "add",
            Self::Update { .. } => "update",
            Self::Delete { .. } => "delete",
            Self::NoOp => "noop",
        }
    }
}

/// Splits a turn into short declarative statements. Questions, greetings and
/// fragments are dropped; anything that survives is a candidate fact.
pub fn extract_facts(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in text.split(['\n', '。', '！', '？', '!', '?', '.']) {
        let s = raw.trim();
        if s.chars().count() < MIN_FACT_CHARS {
            continue;
        }
        if is_question(s) {
            continue;
        }
        if !out.iter().any(|existing: &String| existing == s) {
            out.push(s.to_string());
            if out.len() >= MAX_FACTS_PER_TURN {
                break;
            }
        }
    }
    out
}

fn is_question(s: &str) -> bool {
    let lower = s.to_lowercase();
    const Q_HEADS: &[&str] = &[
        "how ", "what ", "why ", "when ", "where ", "who ", "can ", "could ", "should ", "would ",
        "is it", "are you", "do you", "does ",
    ];
    Q_HEADS.iter().any(|h| lower.starts_with(h))
        || lower.starts_with("怎么")
        || lower.starts_with("什么")
        || lower.starts_with("为什么")
        || lower.starts_with("如何")
        || lower.starts_with("能否")
        || lower.starts_with("是否")
}

#[derive(Debug, Deserialize)]
struct RawDecision {
    op: String,
    #[serde(default)]
    target: Option<String>,
}

/// Asks the provider how the new fact relates to existing candidates.
/// Falls back to ADD on any failure (binding missing, provider error,
/// timeout, unparsable reply, unknown op).
pub async fn decide(
    provider: Option<&dyn LlmProvider>,
    model: &str,
    fact: &str,
    candidates: &[MemoryEntry],
) -> MemoryOp {
    let Some(provider) = provider else {
        return MemoryOp::Add;
    };
    if candidates.is_empty() {
        return MemoryOp::Add;
    }
    let listing = candidates
        .iter()
        .enumerate()
        .map(|(i, c)| format!("[{i}] id={} content={}", c.id, c.content))
        .collect::<Vec<_>>()
        .join("\n");
    let system = "You maintain a long-term memory store. Reply with JSON only.";
    let user = format!(
        "New fact:\n{fact}\n\nExisting candidates:\n{listing}\n\n\
         Choose one operation:\n\
         - {{\"op\":\"add\"}} when the new fact is genuinely new\n\
         - {{\"op\":\"update\",\"target\":\"<candidate id>\"}} when it supersedes a candidate\n\
         - {{\"op\":\"delete\",\"target\":\"<candidate id>\"}} when it retracts a candidate\n\
         - {{\"op\":\"noop\"}} when a candidate already says the same thing\n\
         Prefer noop over add when the meaning is already present."
    );
    let request = ChatRequest::simple(model, system, &user);
    let Ok(response) = provider.complete(&request).await else {
        return MemoryOp::Add;
    };
    parse_decision(&response.content, candidates)
}

/// Parses a decision reply; unknown ids or malformed JSON degrade to ADD.
pub fn parse_decision(reply: &str, candidates: &[MemoryEntry]) -> MemoryOp {
    // Models sometimes wrap JSON in prose or fences; take the first object.
    let Some(start) = reply.find('{') else {
        return MemoryOp::Add;
    };
    let Some(end) = reply.rfind('}') else {
        return MemoryOp::Add;
    };
    let Ok(raw) = serde_json::from_str::<RawDecision>(&reply[start..=end]) else {
        return MemoryOp::Add;
    };
    match raw.op.as_str() {
        "add" => MemoryOp::Add,
        "noop" | "no_op" | "none" => MemoryOp::NoOp,
        "update" | "delete" => {
            let Some(target) = raw.target else {
                return MemoryOp::Add;
            };
            if !candidates.iter().any(|c| c.id == target) {
                return MemoryOp::Add;
            }
            if raw.op == "update" {
                MemoryOp::Update { target }
            } else {
                MemoryOp::Delete { target }
            }
        }
        _ => MemoryOp::Add,
    }
}

/// Applies a decision. UPDATE invalidates the superseded row then appends the
/// new fact; DELETE only invalidates (bitemporal, never a hard delete).
pub async fn apply(
    mem: &MemoryService,
    op: &MemoryOp,
    fact: String,
    source_session_id: Option<String>,
    tags: Vec<String>,
    role_id: Option<String>,
) -> Result<(), StoreError> {
    match op {
        MemoryOp::NoOp => Ok(()),
        MemoryOp::Delete { target } => {
            let _ = mem.invalidate(target.clone()).await;
            Ok(())
        }
        MemoryOp::Update { target } => {
            let _ = mem.invalidate(target.clone()).await;
            remember(mem, fact, source_session_id, tags, role_id).await
        }
        MemoryOp::Add => remember(mem, fact, source_session_id, tags, role_id).await,
    }
}

async fn remember(
    mem: &MemoryService,
    fact: String,
    source_session_id: Option<String>,
    tags: Vec<String>,
    role_id: Option<String>,
) -> Result<(), StoreError> {
    mem.remember(
        fact,
        source_session_id,
        tags,
        "turn_user_input",
        false,
        role_id,
    )
    .await
    .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(id: &str, content: &str) -> MemoryEntry {
        MemoryEntry {
            id: id.into(),
            content: content.into(),
            source_session_id: None,
            tags: vec![],
            kind: "turn_user_input".into(),
            user_profile: false,
            created_at: 1,
            updated_at: 1,
            role_id: None,
            layer: "episodic".into(),
            valid_from: 1,
            valid_to: None,
        }
    }

    #[test]
    fn extract_keeps_declarative_statements_only() {
        let facts =
            extract_facts("我喜欢用 Rust。你觉得呢？how do I test this? 项目用 SQLite 存储。");
        assert_eq!(facts, vec!["我喜欢用 Rust", "项目用 SQLite 存储"]);
    }

    #[test]
    fn extract_caps_the_number_of_facts() {
        let text = "fact one is here. fact two is here. fact three is here. fact four is here.";
        assert_eq!(extract_facts(text).len(), MAX_FACTS_PER_TURN);
    }

    #[test]
    fn parse_add_and_noop() {
        let cs = vec![candidate("m1", "likes rust")];
        assert_eq!(parse_decision(r#"{"op":"add"}"#, &cs), MemoryOp::Add);
        assert_eq!(parse_decision(r#"{"op":"noop"}"#, &cs), MemoryOp::NoOp);
    }

    #[test]
    fn parse_update_and_delete_require_a_known_target() {
        let cs = vec![candidate("m1", "likes rust")];
        assert_eq!(
            parse_decision(r#"{"op":"update","target":"m1"}"#, &cs),
            MemoryOp::Update {
                target: "m1".into()
            }
        );
        assert_eq!(
            parse_decision(r#"{"op":"delete","target":"m1"}"#, &cs),
            MemoryOp::Delete {
                target: "m1".into()
            }
        );
        // Unknown target degrades to ADD (never deletes a random row).
        assert_eq!(
            parse_decision(r#"{"op":"delete","target":"ghost"}"#, &cs),
            MemoryOp::Add
        );
    }

    #[test]
    fn unparsable_reply_degrades_to_add() {
        let cs = vec![candidate("m1", "likes rust")];
        assert_eq!(parse_decision("sure, I updated it", &cs), MemoryOp::Add);
        assert_eq!(parse_decision(r#"{"op":"explode"}"#, &cs), MemoryOp::Add);
    }

    #[tokio::test]
    async fn no_provider_or_no_candidate_is_add_without_an_llm_call() {
        let cs = vec![candidate("m1", "likes rust")];
        assert_eq!(decide(None, "m", "new fact", &cs).await, MemoryOp::Add);
        assert_eq!(decide(None, "m", "new fact", &[]).await, MemoryOp::Add);
    }
}
