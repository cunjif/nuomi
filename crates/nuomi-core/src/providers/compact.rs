//! Structured compaction: nine-section / handoff summaries, iterative
//! update and a local PTL retry (ADR-0043 P1, research doc §3.2).
//!
//! This stays **zero extra LLM calls**: nuomi's existing fold summary was
//! already a local structured summary, so P1 upgrades it to a nine-section
//! template with user quotes, a transcript pointer and provenance, adds
//! iterative carry-forward, and implements "drop the oldest API turn" as a
//! *local* budget retry instead of a provider round-trip. A future L3 can
//! feed [`render_llm_prompt`] to a provider without changing the pipeline.

use std::collections::HashSet;

use crate::providers::client::LlmProvider;
use crate::providers::context::{
    estimate_tokens, group_messages, offload_placeholder, repair_message_sequence, Group,
};
use crate::providers::types::{CacheRetention, ChatMessage, ChatRequest, MessageRole, ToolDef};

/// Token budget allowed for the summary input (the middle being replaced).
pub const DEFAULT_SUMMARY_BUDGET_TOKENS: usize = 4_096;
const PER_QUOTE_CHARS: usize = 200;
const MAX_USER_QUOTES: usize = 64;
const MAX_LIST_ITEMS: usize = 24;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CompactTemplate {
    /// Claude Code's nine sections — seamless continuation of the SAME
    /// session, so user quotes and current work are preserved verbatim.
    #[default]
    NineSection,
    /// Codex handoff — a different LLM resumes, so decisions, constraints
    /// and remaining steps dominate.
    Handoff,
}

#[derive(Debug, Clone)]
pub struct CompactInput<'a> {
    /// The continuous middle region being replaced by the summary.
    pub middle: &'a [ChatMessage],
    /// Summary produced by the previous generation (iterative update).
    pub previous_summary: Option<&'a str>,
    pub session_id: &'a str,
    pub generation: u32,
    /// (start, end) message indices of the shadowed region — the pointer
    /// back into the append-only event log.
    pub shadowed: (usize, usize),
    pub budget_tokens: usize,
}

#[derive(Debug, Clone)]
pub struct CompactedSummary {
    /// One user message carrying the rendered summary.
    pub message: ChatMessage,
    /// API turns dropped by the local PTL retry.
    pub dropped_groups: usize,
    pub kept_user_quotes: usize,
    pub tokens: usize,
    /// Whether the static fallback was used (input still too large).
    pub used_fallback: bool,
}

impl CompactedSummary {
    pub fn text(&self) -> &str {
        &self.message.content
    }
}

/// Builds a structured summary, dropping the oldest API turns until the
/// middle fits `budget_tokens` (research doc §3.2(5)). If even one turn does
/// not fit, a static fallback keeps only the irreplaceable facts.
pub fn build_summary(input: &CompactInput, template: CompactTemplate) -> CompactedSummary {
    let mut groups: Vec<Group> = group_messages(input.middle);
    let mut dropped_groups = 0usize;
    while estimate_tokens(&flatten(&groups)) > input.budget_tokens && groups.len() > 1 {
        groups.remove(0);
        dropped_groups += 1;
    }

    let msgs = flatten(&groups);
    let used_fallback = estimate_tokens(&msgs) > input.budget_tokens;
    // Facts from the WHOLE middle (including turns dropped by the PTL retry)
    // must survive: irreplaceable information is not allowed to disappear
    // just because its API turn was the oldest one (research §3.2(3)).
    let global = extract(input.middle);
    let (text, kept_user_quotes) = if used_fallback {
        (static_fallback(input.middle, input), 0)
    } else {
        let carried = input
            .previous_summary
            .map(parse_carried)
            .unwrap_or_default();
        render(&msgs, &global, input, template, &carried)
    };

    let message = ChatMessage::user(text);
    let tokens = estimate_tokens(std::slice::from_ref(&message));
    CompactedSummary {
        message,
        dropped_groups,
        kept_user_quotes,
        tokens,
        used_fallback,
    }
}

fn flatten(groups: &[Group]) -> Vec<ChatMessage> {
    groups
        .iter()
        .flat_map(|g| g.messages.iter().cloned())
        .collect()
}

/// Optional L3 hook: a prompt a caller may send to a provider for a
/// model-written summary. The local pipeline never calls it (ADR-0043:
/// zero extra LLM calls, no cache-breaking compaction request).
pub fn render_llm_prompt(input: &CompactInput, template: CompactTemplate) -> String {
    let msgs = flatten(&group_messages(input.middle));
    let global = extract(input.middle);
    let (rendered, _) = render(&msgs, &global, input, template, &Carried::default());
    let instructions = match template {
        CompactTemplate::NineSection => {
            "Produce a nine-section continuation summary. Preserve every user \
             message verbatim, all file paths, error codes and acceptance \
             criteria. Move completed items out of in-progress, keep numbering, \
             and delete only clearly stale information."
        }
        CompactTemplate::Handoff => {
            "Create a handoff summary for another LLM that will resume the \
             task. Include current progress and key decisions, important \
             context / constraints / user preferences, what remains to be \
             done, and critical data or references. Be concise and structured."
        }
    };
    format!(
        "You are performing a CONTEXT CHECKPOINT COMPACTION.\n{instructions}\n\n\
         Draft (local, zero-LLM) summary to refine:\n{rendered}\n\n\
         Transcript pointer: session {} generation {} shadowed [{}, {}). \
         Original text stays in the append-only event log.",
        input.session_id, input.generation, input.shadowed.0, input.shadowed.1
    )
}

// ---------------------------------------------------------------- rendering

#[derive(Debug, Default)]
struct Carried {
    goal: String,
    user_quotes: Vec<String>,
    files: Vec<String>,
    errors: Vec<String>,
    completed: Vec<String>,
}

/// Parses our own `## N. ...` / `- ...` structure back into the
/// irreplaceable facts. This is what makes the update *iterative*: the
/// previous summary is carried forward instead of rewritten from zero,
/// avoiding brevity bias and context collapse (research doc §3.2(4)).
fn parse_carried(previous: &str) -> Carried {
    let mut out = Carried::default();
    let mut section = "";
    for line in previous.lines() {
        if let Some(rest) = line.strip_prefix("## ") {
            section = rest;
            continue;
        }
        let Some(item) = line.strip_prefix("- ") else {
            // The goal may be a plain paragraph under section 1.
            if section.starts_with("1.") && !line.trim().is_empty() && out.goal.is_empty() {
                out.goal = line.trim().to_string();
            }
            continue;
        };
        if section.starts_with("6.") {
            out.user_quotes.push(item.to_string());
        } else if section.starts_with("3.") || section.starts_with("Files") {
            out.files.push(item.to_string());
        } else if section.starts_with("4.") || section.starts_with("Errors") {
            out.errors.push(item.to_string());
        } else if section.starts_with("5.") || section.starts_with("Completed") {
            out.completed.push(item.to_string());
        }
    }
    out
}

struct Extracted {
    first_user: String,
    user_quotes: Vec<String>,
    tool_names: Vec<String>,
    files: Vec<String>,
    errors: Vec<String>,
    assistant_lines: Vec<String>,
    pending: Vec<String>,
    last_assistant: String,
    last_user: String,
}

fn extract(msgs: &[ChatMessage]) -> Extracted {
    let mut out = Extracted {
        first_user: String::new(),
        user_quotes: Vec::new(),
        tool_names: Vec::new(),
        files: Vec::new(),
        errors: Vec::new(),
        assistant_lines: Vec::new(),
        pending: Vec::new(),
        last_assistant: String::new(),
        last_user: String::new(),
    };
    for m in msgs {
        out.files.extend(extract_paths(&m.content));
        match m.role {
            MessageRole::User if m.tool_call_id.is_none() => {
                let q = prefix(m.content.trim(), PER_QUOTE_CHARS);
                if !q.is_empty() {
                    if out.first_user.is_empty() {
                        out.first_user = q.clone();
                    }
                    out.last_user = q.clone();
                    out.user_quotes.push(q);
                }
            }
            MessageRole::Assistant => {
                let c = m.content.trim();
                if !c.is_empty() {
                    out.last_assistant = truncate(c, PER_QUOTE_CHARS);
                    out.assistant_lines.push(truncate(c, PER_QUOTE_CHARS));
                    for line in c.lines() {
                        let l = line.trim();
                        if l.contains("TODO") || l.contains("待办") || l.contains("下一步") {
                            out.pending.push(truncate(l, PER_QUOTE_CHARS));
                        }
                    }
                }
                for call in &m.tool_calls {
                    out.tool_names.push(call.name.clone());
                    if let Some(path) = primary_argument(Some(&call.arguments)) {
                        out.files.push(path);
                    }
                }
            }
            MessageRole::Tool => {
                for line in m.content.lines().take(8) {
                    let l = line.trim();
                    if l.contains("error") || l.contains("Error") || l.contains("exit 1") {
                        out.errors.push(truncate(l, PER_QUOTE_CHARS));
                    }
                }
            }
            _ => {}
        }
    }
    dedup(&mut out.user_quotes);
    dedup(&mut out.tool_names);
    dedup(&mut out.files);
    dedup(&mut out.errors);
    dedup(&mut out.assistant_lines);
    dedup(&mut out.pending);
    out
}

fn primary_argument(arguments: Option<&serde_json::Value>) -> Option<String> {
    let obj = arguments?.as_object()?;
    for key in [
        "file_path",
        "path",
        "file",
        "filename",
        "url",
        "query",
        "pattern",
    ] {
        if let Some(v) = obj.get(key).and_then(|v| v.as_str()) {
            return Some(truncate(v, 80));
        }
    }
    None
}

const PATH_EXTS: &[&str] = &[
    ".rs", ".ts", ".tsx", ".js", ".jsx", ".py", ".json", ".md", ".sql", ".toml", ".yaml", ".yml",
    ".go", ".java", ".css", ".html",
];

/// Explicit file paths are irreplaceable facts. Shared by the summary
/// renderer and the quality gate so both sides use the same entity set.
fn extract_paths(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for tok in text.split(|c: char| c.is_whitespace() || c == ',' || c == ';') {
        let t = tok.trim_matches(|c: char| {
            !c.is_alphanumeric() && c != '/' && c != '.' && c != '-' && c != '_'
        });
        if t.contains('/') && PATH_EXTS.iter().any(|ext| t.ends_with(ext)) {
            out.push(truncate(t, 80));
        }
    }
    out
}

fn dedup(items: &mut Vec<String>) {
    let mut seen = HashSet::new();
    items.retain(|s| seen.insert(s.clone()));
    items.truncate(MAX_LIST_ITEMS);
}

fn merge(carried: &[String], fresh: &[String], global: &[String], cap: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    for s in carried.iter().chain(fresh.iter()).chain(global.iter()) {
        if seen.insert(s.clone()) {
            out.push(s.clone());
        }
        if out.len() >= cap {
            break;
        }
    }
    out
}

fn bullets(items: &[String], empty: &str) -> String {
    if items.is_empty() {
        return format!("- {empty}");
    }
    items
        .iter()
        .map(|l| format!("- {l}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn render(
    msgs: &[ChatMessage],
    global: &Extracted,
    input: &CompactInput,
    template: CompactTemplate,
    carried: &Carried,
) -> (String, usize) {
    let e = extract(msgs);
    let goal = if carried.goal.is_empty() {
        &e.first_user
    } else {
        &carried.goal
    };
    let quotes = merge(
        &carried.user_quotes,
        &e.user_quotes,
        &global.user_quotes,
        MAX_USER_QUOTES,
    );
    let files = merge(&carried.files, &e.files, &global.files, MAX_LIST_ITEMS);
    let errors = merge(&carried.errors, &e.errors, &global.errors, MAX_LIST_ITEMS);
    let tool_names = merge(&[], &e.tool_names, &global.tool_names, MAX_LIST_ITEMS);
    let completed = merge(
        &carried.completed,
        &tool_names
            .iter()
            .map(|n| format!("called {n}"))
            .collect::<Vec<_>>(),
        &[],
        MAX_LIST_ITEMS,
    );
    let header = format!(
        "[Context compacted — generation {}; session {}]\n\
         Transcript pointer: shadowed messages [{}, {}) — original text remains \
         in the append-only event log (message_received / tool_result events).",
        input.generation, input.session_id, input.shadowed.0, input.shadowed.1
    );

    let body = match template {
        CompactTemplate::NineSection => format!(
            "## 1. Primary Request and Intent\n{}\n\
             ## 2. Key Technical Concepts\n{}\n\
             ## 3. Files and Code Sections\n{}\n\
             ## 4. Errors and fixes\n{}\n\
             ## 5. Problem Solving\n{}\n\
             ## 6. All user messages\n{}\n\
             ## 7. Pending Tasks\n{}\n\
             ## 8. Current Work\n{}\n\
             ## 9. Optional Next Step\n{}\n\
             ## Provenance\nsession={} generation={} shadowed=[{}, {})",
            if goal.is_empty() {
                "(not recorded)"
            } else {
                goal
            },
            bullets(&tool_names, "(no tool activity)"),
            bullets(&files, "(none recorded)"),
            bullets(&errors, "(none recorded)"),
            bullets(
                &merge(
                    &[],
                    &e.assistant_lines,
                    &global.assistant_lines,
                    MAX_LIST_ITEMS
                ),
                "(no assistant notes)"
            ),
            bullets(&quotes, "(no user messages)"),
            bullets(&e.pending, "(none recorded)"),
            if e.last_assistant.is_empty() {
                "(tool cycle in progress)".to_string()
            } else {
                e.last_assistant.clone()
            },
            if e.last_user.is_empty() {
                "(continue from Current Work)".to_string()
            } else {
                format!("Resume from the latest user request: {}", e.last_user)
            },
            input.session_id,
            input.generation,
            input.shadowed.0,
            input.shadowed.1,
        ),
        CompactTemplate::Handoff => format!(
            "## Current progress and key decisions\n{}\n\
             ## Important context / constraints / user preferences\n{}\n\
             ## What remains to be done\n{}\n\
             ## Critical data, examples, references\n{}\n\
             ## All user messages\n{}\n\
             ## Provenance\nsession={} generation={} shadowed=[{}, {})",
            bullets(&completed, "(none recorded)"),
            bullets(&files, "(none recorded)"),
            bullets(&e.pending, "(continue from Current Work)"),
            bullets(&errors, "(none recorded)"),
            bullets(&quotes, "(no user messages)"),
            input.session_id,
            input.generation,
            input.shadowed.0,
            input.shadowed.1,
        ),
    };

    (format!("{header}\n{body}"), quotes.len())
}

/// Last-resort summary: keep irreplaceable facts only (research doc §3.2(5)).
fn static_fallback(msgs: &[ChatMessage], input: &CompactInput) -> String {
    let e = extract(msgs);
    format!(
        "[Context compacted — STATIC FALLBACK, generation {}]\n\
         Input exceeded the summary budget; only irreplaceable facts and the \
         recovery pointer are kept.\n\
         ## All user messages\n{}\n\
         ## Files\n{}\n\
         ## Recovery pointer\nsession={} shadowed=[{}, {}) — replay the \
         append-only event log to recover the full transcript.",
        input.generation,
        bullets(&e.user_quotes, "(no user messages)"),
        bullets(&e.files, "(none recorded)"),
        input.session_id,
        input.shadowed.0,
        input.shadowed.1,
    )
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let cut: String = s.chars().take(max).collect();
    format!("{cut}…")
}

/// First `max` characters with no ellipsis — used for entity matching so the
/// prefix is literally contained in the original message too.
fn prefix(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

// ---------------------------------------------------------------- L3 refinement

/// Optional L3 refinement (ADR-0043 P3): asks the bound provider to rewrite
/// the local summary into a tighter one. One retry with a halved draft covers
/// the common "summary request itself too long" failure; any provider error
/// or empty reply returns `None`, so the caller keeps the zero-LLM summary.
/// This is one-shot and deliberately does NOT request prompt caching.
pub async fn refine_summary(
    provider: &dyn LlmProvider,
    model: &str,
    local_summary: &str,
) -> Option<String> {
    let total = local_summary.chars().count();
    for attempt in 0..2 {
        let budget = if attempt == 0 {
            total
        } else {
            (total / 2).max(1)
        };
        let draft: String = local_summary.chars().take(budget).collect();
        let request = ChatRequest {
            model: model.to_string(),
            system_prompt: Some(
                "Rewrite the following draft into a tighter continuation summary. \
                 Keep every user quote, file path, error and next step verbatim; \
                 drop only clearly stale detail. Reply with the summary only."
                    .to_string(),
            ),
            messages: vec![ChatMessage::user(draft)],
            tools: Vec::new(),
            temperature: None,
            top_p: None,
            max_tokens: Some(1_500),
            reasoning_effort: None,
            skip_model_defaults: true,
            cache_retention: CacheRetention::None,
            cache_scope: None,
            external_session_id: None,
        };
        if let Ok(response) = provider.complete(&request).await {
            let text = response.content.trim();
            if !text.is_empty() {
                return Some(text.to_string());
            }
        }
    }
    None
}

// ---------------------------------------------------------------- cost ladder

/// Protect the first N complete API turns (head) and the most recent
/// `tail_ratio` of the budget; only the continuous middle is compacted.
pub const DEFAULT_PROTECT_HEAD: usize = 2;
pub const DEFAULT_TAIL_RATIO: f64 = 0.25;

#[derive(Debug, Clone)]
pub struct SurfaceCompactRequest<'a> {
    /// The current frozen send view (the "old" surface).
    pub surface: &'a [ChatMessage],
    pub budget_tokens: usize,
    pub tool_defs: &'a [ToolDef],
    pub session_id: &'a str,
    pub generation: u32,
    pub template: CompactTemplate,
    pub previous_summary: Option<&'a str>,
    pub protect_head: usize,
    pub tail_ratio: f64,
}

#[derive(Debug, Clone)]
pub struct SurfaceCompactResult {
    /// The validated, repaired surface to commit atomically.
    pub surface: Vec<ChatMessage>,
    /// (start, end) MESSAGE indices replaced by the summary — the pointer
    /// back into the append-only event log.
    pub shadowed: (usize, usize),
    pub summary: String,
    pub dropped_groups: usize,
    pub freed_tokens: usize,
    /// True when L1 (placeholder pruning) alone was enough and no summary
    /// was produced — the cheapest possible compaction.
    pub l1_only: bool,
}

fn find_call<'a>(
    surface: &'a [ChatMessage],
    call_id: Option<&str>,
) -> (String, Option<&'a serde_json::Value>) {
    let Some(id) = call_id else {
        return ("unknown".into(), None);
    };
    for m in surface {
        if m.role == MessageRole::Assistant {
            for c in &m.tool_calls {
                if c.id == id {
                    return (c.name.clone(), Some(&c.arguments));
                }
            }
        }
    }
    ("unknown".into(), None)
}

/// Runs the L0→L4 cost ladder on a surface (research doc §3.2):
/// L1 clears reproducible tool results to semantic placeholders; if that
/// alone fits the budget we stop there (no summary, no LLM). Otherwise L2
/// protects head/tail, L3 replaces the middle with a structured summary,
/// and L4 keeps the stable head plus the live tail around it. The four
/// quality gates in [`commit_compaction`] decide whether the result may be
/// committed at all.
pub fn compact_surface(
    req: &SurfaceCompactRequest<'_>,
) -> Result<SurfaceCompactResult, CompactRejection> {
    let groups = group_messages(req.surface);
    let head_end = req.protect_head.min(groups.len());
    let tail_budget = (req.budget_tokens as f64 * req.tail_ratio) as usize;
    let mut tail_start = groups.len();
    let mut used = 0usize;
    for i in (head_end..groups.len()).rev() {
        let t = estimate_tokens(&groups[i].messages);
        if used + t > tail_budget && i < groups.len() - 1 {
            break;
        }
        used += t;
        tail_start = i;
    }
    if tail_start <= head_end {
        return Err(CompactRejection::NotSmaller {
            old: estimate_tokens(req.surface),
            new: estimate_tokens(req.surface),
        });
    }

    let head = flatten(&groups[..head_end]);
    let middle = flatten(&groups[head_end..tail_start]);
    let tail = flatten(&groups[tail_start..]);
    let shadowed = (head.len(), head.len() + middle.len());
    let old_tokens = estimate_tokens(req.surface);

    // ---- L1: reproducible tool results → semantic placeholder only.
    let mut l1_middle = middle.clone();
    for m in l1_middle.iter_mut() {
        if m.role != MessageRole::Tool || m.content.len() <= 64 || m.content.starts_with('[') {
            continue;
        }
        let (name, args) = find_call(req.surface, m.tool_call_id.as_deref());
        let reproducible = req
            .tool_defs
            .iter()
            .any(|d| d.name == name && d.reproducible);
        if reproducible {
            m.content = offload_placeholder(&name, args, &m.content);
        }
    }
    let l1_changed = estimate_tokens(&l1_middle) < estimate_tokens(&middle);
    let mut l1_candidate = head.clone();
    l1_candidate.extend(l1_middle);
    l1_candidate.extend(tail.clone());
    if l1_changed && estimate_tokens(&l1_candidate) <= req.budget_tokens {
        let must_keep = must_keep_from(req.surface);
        let committed = commit_compaction(req.surface, &l1_candidate, &must_keep)?;
        let new_tokens = estimate_tokens(&committed);
        return Ok(SurfaceCompactResult {
            surface: committed,
            shadowed,
            summary: String::new(),
            dropped_groups: 0,
            freed_tokens: old_tokens.saturating_sub(new_tokens),
            l1_only: true,
        });
    }

    // ---- L2/L3: structured summary replaces the continuous middle.
    let input = CompactInput {
        middle: &middle,
        previous_summary: req.previous_summary,
        session_id: req.session_id,
        generation: req.generation,
        shadowed,
        budget_tokens: req.budget_tokens,
    };
    let built = build_summary(&input, req.template);
    let summary_text = built.text().to_string();
    let dropped_groups = built.dropped_groups;
    let mut candidate = head;
    candidate.push(built.message);
    candidate.extend(tail);
    let must_keep = must_keep_from(req.surface);
    let committed = commit_compaction(req.surface, &candidate, &must_keep)?;
    let new_tokens = estimate_tokens(&committed);
    Ok(SurfaceCompactResult {
        surface: committed,
        shadowed,
        summary: summary_text,
        dropped_groups,
        freed_tokens: old_tokens.saturating_sub(new_tokens),
        l1_only: false,
    })
}

// ---------------------------------------------------------------- quality gate

#[derive(Debug, Clone, PartialEq)]
pub enum CompactRejection {
    /// The "compressed" surface is not meaningfully smaller.
    NotSmaller { old: usize, new: usize },
    /// Tool call/result pairing or role alternation was broken.
    SequenceBroken(&'static str),
    /// Irreplaceable facts were dropped by the summary.
    CriticalInfoLost { recall: f64, missing: Vec<String> },
}

impl std::fmt::Display for CompactRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotSmaller { old, new } => write!(f, "not smaller: {old} -> {new} tokens"),
            Self::SequenceBroken(why) => write!(f, "sequence broken: {why}"),
            Self::CriticalInfoLost { recall, missing } => {
                write!(f, "critical info lost (recall {recall:.2}): {missing:?}")
            }
        }
    }
}

/// Entities that must survive a compaction verbatim (research doc §6.3).
/// Deliberately narrow: user quotes, explicit file paths and error lines.
/// Extracting "every number" would make the 0.95 recall gate reject almost
/// every legitimate compaction.
pub fn must_keep_from(messages: &[ChatMessage]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for m in messages {
        if m.role == MessageRole::User && m.tool_call_id.is_none() && !m.content.trim().is_empty() {
            // Prefix WITHOUT an ellipsis: the same text must be findable both
            // in the rendered summary and in the original head/tail messages
            // (an appended "…" would make `contains` fail against originals).
            out.push(prefix(m.content.trim(), PER_QUOTE_CHARS));
        }
        out.extend(extract_paths(&m.content));
        if m.role == MessageRole::Tool {
            for line in m.content.lines().take(8) {
                let l = line.trim();
                if l.contains("error") || l.contains("Error") || l.contains("exit 1") {
                    out.push(truncate(l, PER_QUOTE_CHARS));
                }
            }
        }
    }
    dedup(&mut out);
    out
}

/// Every tool call has its result and every result answers a call.
fn pairs_intact(messages: &[ChatMessage]) -> bool {
    let mut calls: Vec<String> = Vec::new();
    let mut results: Vec<String> = Vec::new();
    for m in messages {
        if m.role == MessageRole::Assistant {
            calls.extend(m.tool_calls.iter().map(|c| c.id.clone()));
        }
        if m.role == MessageRole::Tool {
            match m.tool_call_id.as_deref() {
                Some(id) => results.push(id.to_string()),
                None => return false,
            }
        }
    }
    calls.iter().all(|c| results.contains(c)) && results.iter().all(|r| calls.contains(r))
}

/// After `repair_message_sequence`, no two adjacent non-tool messages may
/// share a role (Anthropic's user/assistant alternation requirement).
fn roles_alternate(messages: &[ChatMessage]) -> bool {
    let mut prev: Option<MessageRole> = None;
    for m in messages {
        if matches!(m.role, MessageRole::Tool | MessageRole::System) {
            prev = None;
            continue;
        }
        if prev == Some(m.role) {
            return false;
        }
        prev = Some(m.role);
    }
    true
}

fn recall_of(must_keep: &[String], new_text: &str) -> (f64, Vec<String>) {
    if must_keep.is_empty() {
        return (1.0, Vec::new());
    }
    let mut missing = Vec::new();
    for item in must_keep {
        if !new_text.contains(item.as_str()) {
            missing.push(item.clone());
        }
    }
    let recall = (must_keep.len() - missing.len()) as f64 / must_keep.len() as f64;
    (recall, missing)
}

/// Four gates before a compaction may be committed (research doc §6.3):
/// (1) it must actually save tokens; (2) pairing/alternation intact;
/// (3) irreplaceable entities recalled ≥ 0.95. The returned surface is the
/// repaired form that gate 2 validated — the caller must commit exactly this
/// (gate 4: atomic write, then advance the generation).
pub fn commit_compaction(
    old: &[ChatMessage],
    new: &[ChatMessage],
    must_keep: &[String],
) -> Result<Vec<ChatMessage>, CompactRejection> {
    let old_tokens = estimate_tokens(old);
    let new_tokens = estimate_tokens(new);
    if new_tokens >= old_tokens * 9 / 10 {
        return Err(CompactRejection::NotSmaller {
            old: old_tokens,
            new: new_tokens,
        });
    }
    // Gate 2 runs on the repaired form: adjacent same-role messages are a
    // legitimate product of cutting a middle out, not a broken sequence.
    let repaired = repair_message_sequence(new.to_vec());
    if !pairs_intact(&repaired) {
        return Err(CompactRejection::SequenceBroken("tool call/result pairing"));
    }
    if !roles_alternate(&repaired) {
        return Err(CompactRejection::SequenceBroken("role alternation"));
    }
    let new_text: String = repaired
        .iter()
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let (recall, missing) = recall_of(must_keep, &new_text);
    if recall < 0.95 {
        return Err(CompactRejection::CriticalInfoLost { recall, missing });
    }
    Ok(repaired)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::types::ToolCall;
    use serde_json::json;

    fn input<'a>(middle: &'a [ChatMessage]) -> CompactInput<'a> {
        CompactInput {
            middle,
            previous_summary: None,
            session_id: "s1",
            generation: 1,
            shadowed: (0, middle.len()),
            budget_tokens: DEFAULT_SUMMARY_BUDGET_TOKENS,
        }
    }

    fn tool_cycle(id: &str, name: &str, args: serde_json::Value, out: &str) -> Vec<ChatMessage> {
        let mut a = ChatMessage::assistant("working");
        a.tool_calls.push(ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: args,
        });
        vec![a, ChatMessage::tool_result(id, out)]
    }

    #[test]
    fn nine_section_keeps_user_quotes_files_and_pointer() {
        let mut msgs = vec![
            ChatMessage::user("first task"),
            ChatMessage::user("second task"),
        ];
        msgs.extend(tool_cycle(
            "c1",
            "read_file",
            json!({"file_path": "src/config.py"}),
            "error: missing key",
        ));
        msgs.push(ChatMessage::assistant("TODO: fix the config loader"));
        let summary = build_summary(&input(&msgs), CompactTemplate::NineSection);
        assert!(summary.text().contains("## 1. Primary Request and Intent"));
        assert!(summary.text().contains("first task"));
        assert!(summary.text().contains("second task"));
        assert!(summary.text().contains("src/config.py"));
        assert!(summary.text().contains("error: missing key"));
        assert!(summary.text().contains("TODO: fix the config loader"));
        assert!(summary.text().contains("[0, 5)"));
        assert_eq!(summary.kept_user_quotes, 2);
    }

    #[test]
    fn handoff_template_emphasizes_decisions_and_remaining_work() {
        let msgs = vec![
            ChatMessage::user("ship it"),
            ChatMessage::assistant("decided to use WAL; next step is migration"),
        ];
        let summary = build_summary(&input(&msgs), CompactTemplate::Handoff);
        assert!(summary
            .text()
            .contains("## Current progress and key decisions"));
        assert!(summary.text().contains("## What remains to be done"));
        assert!(!summary.text().contains("## 9. Optional Next Step"));
    }

    #[test]
    fn ptl_retry_drops_oldest_api_turns() {
        let mut msgs = vec![ChatMessage::user("q")];
        for i in 0..8 {
            msgs.extend(tool_cycle(
                &format!("c{i}"),
                "terminal",
                json!({"command": "make"}),
                &"x".repeat(2_000),
            ));
        }
        let inp = CompactInput {
            budget_tokens: 2_000,
            ..input(&msgs)
        };
        let summary = build_summary(&inp, CompactTemplate::NineSection);
        assert!(summary.dropped_groups > 0, "oldest turns must be dropped");
        assert!(summary.tokens <= 2_000 + 400, "{}", summary.tokens);
        assert!(summary.text().contains("q"));
    }

    #[test]
    fn static_fallback_keeps_user_quotes_when_one_turn_is_oversized() {
        let msgs = vec![
            ChatMessage::user("do not lose this request"),
            ChatMessage::tool_result("c1", "y".repeat(40_000)),
        ];
        let inp = CompactInput {
            budget_tokens: 100,
            ..input(&msgs)
        };
        let summary = build_summary(&inp, CompactTemplate::NineSection);
        assert!(summary.used_fallback);
        assert!(summary.text().contains("STATIC FALLBACK"));
        assert!(summary.text().contains("do not lose this request"));
        assert!(summary.text().contains("Recovery pointer"));
    }

    #[test]
    fn iterative_update_carries_forward_irreplaceable_facts() {
        let first = vec![
            ChatMessage::user("original goal: refactor the loader"),
            ChatMessage::assistant("read src/a.py"),
        ];
        let s1 = build_summary(&input(&first), CompactTemplate::NineSection);
        let second = vec![ChatMessage::user("now also fix the tests")];
        let inp = CompactInput {
            previous_summary: Some(s1.text()),
            generation: 2,
            shadowed: (2, 3),
            ..input(&second)
        };
        let s2 = build_summary(&inp, CompactTemplate::NineSection);
        // Goal and the original quote survive; the new quote is appended.
        assert!(s2.text().contains("original goal: refactor the loader"));
        assert!(s2.text().contains("now also fix the tests"));
        assert!(s2.text().contains("generation=2"));
    }

    #[tokio::test]
    async fn refine_summary_returns_the_provider_rewrite() {
        let provider = crate::providers::fake::FakeLlm::new(
            "f",
            vec![crate::providers::ChatResponse {
                content: "refined summary".into(),
                ..crate::providers::ChatResponse::default()
            }],
        );
        let out = refine_summary(&provider, "m", "draft summary").await;
        assert_eq!(out.as_deref(), Some("refined summary"));
    }

    #[test]
    fn llm_prompt_is_available_without_being_called_by_the_pipeline() {
        let msgs = vec![ChatMessage::user("q")];
        let prompt = render_llm_prompt(&input(&msgs), CompactTemplate::Handoff);
        assert!(prompt.contains("CONTEXT CHECKPOINT COMPACTION"));
        assert!(prompt.contains("session s1"));
    }

    #[test]
    fn must_keep_extracts_quotes_paths_and_errors() {
        let mut msgs = vec![ChatMessage::user("fix src/main.rs please")];
        msgs.extend(tool_cycle("c1", "terminal", json!({}), "error: exit 1"));
        let keep = must_keep_from(&msgs);
        assert!(keep.iter().any(|s| s.contains("fix src/main.rs please")));
        assert!(keep.iter().any(|s| s.contains("src/main.rs")));
        assert!(keep.iter().any(|s| s.contains("error: exit 1")));
    }

    #[test]
    fn gate_rejects_a_not_smaller_surface() {
        let old = vec![ChatMessage::user("x".repeat(4_000))];
        let new = vec![ChatMessage::user("x".repeat(3_900))];
        assert!(matches!(
            commit_compaction(&old, &new, &[]),
            Err(CompactRejection::NotSmaller { .. })
        ));
    }

    #[test]
    fn gate_rejects_a_broken_tool_pair() {
        let mut asst = ChatMessage::assistant("calling");
        asst.tool_calls.push(ToolCall {
            id: "c1".into(),
            name: "terminal".into(),
            arguments: json!({}),
        });
        let old = vec![
            ChatMessage::user("q"),
            asst,
            ChatMessage::tool_result("c1", "x".repeat(4_000)),
        ];
        // The result was cut away but the call remains → pairing broken.
        let new = vec![ChatMessage::user("q"), ChatMessage::assistant("calling")];
        // Restore tool_calls on the new assistant to exercise the pair check.
        let mut broken = new;
        if let Some(m) = broken.iter_mut().find(|m| m.role == MessageRole::Assistant) {
            m.tool_calls.push(ToolCall {
                id: "c1".into(),
                name: "terminal".into(),
                arguments: json!({}),
            });
        }
        assert!(matches!(
            commit_compaction(&old, &broken, &[]),
            Err(CompactRejection::SequenceBroken(_))
        ));
    }

    #[test]
    fn gate_rejects_lost_critical_entities() {
        let old = vec![
            ChatMessage::user("please keep src/important.rs and the number 4096"),
            ChatMessage::assistant("x".repeat(4_000)),
        ];
        let new = vec![ChatMessage::user("summary without the critical path")];
        let keep = must_keep_from(&old);
        assert!(matches!(
            commit_compaction(&old, &new, &keep),
            Err(CompactRejection::CriticalInfoLost { .. })
        ));
    }

    #[test]
    fn gate_accepts_a_valid_compaction_and_returns_the_repaired_surface() {
        let old = vec![
            ChatMessage::user("fix src/main.rs"),
            ChatMessage::tool_result("c1", "x".repeat(8_000)),
        ];
        let mut new = vec![ChatMessage::user(
            "fix src/main.rs — full output is in the event log",
        )];
        new.push(ChatMessage::user("adjacent user message to be merged"));
        let keep = must_keep_from(&old);
        let committed = commit_compaction(&old, &new, &keep).expect("gate accepts");
        // Gate 2 repairs adjacent same-role messages; the returned surface is
        // exactly what the caller must commit atomically.
        assert_eq!(committed.len(), 1);
        assert!(committed[0].content.contains("adjacent user message"));
        assert!(committed[0].content.contains("fix src/main.rs"));
    }

    fn surface_request<'a>(
        surface: &'a [ChatMessage],
        tool_defs: &'a [ToolDef],
        budget_tokens: usize,
    ) -> SurfaceCompactRequest<'a> {
        SurfaceCompactRequest {
            surface,
            budget_tokens,
            tool_defs,
            session_id: "s1",
            generation: 1,
            template: CompactTemplate::NineSection,
            previous_summary: None,
            protect_head: DEFAULT_PROTECT_HEAD,
            tail_ratio: DEFAULT_TAIL_RATIO,
        }
    }

    #[test]
    fn compact_surface_stops_at_l1_when_reproducible_results_are_the_bloat() {
        let mut a = ChatMessage::assistant("reading");
        a.tool_calls.push(ToolCall {
            id: "c1".into(),
            name: "read_file".into(),
            arguments: json!({"file_path": "src/a.rs"}),
        });
        let surface = vec![
            ChatMessage::user("first task"),
            ChatMessage::assistant("ack"),
            ChatMessage::user("second task"),
            ChatMessage::assistant("ack2"),
            a,
            ChatMessage::tool_result("c1", "z".repeat(8_000)),
            ChatMessage::user("latest task"),
        ];
        let defs = vec![ToolDef {
            name: "read_file".into(),
            description: String::new(),
            parameters: json!({}),
            reproducible: true,
        }];
        let req = surface_request(&surface, &defs, 2_000);
        let result = compact_surface(&req).expect("L1 compaction commits");
        assert!(result.l1_only, "no summary needed");
        assert!(result.freed_tokens > 0);
        assert!(result
            .surface
            .iter()
            .any(|m| m.content.contains("↳ full output retained")));
        assert!(result.surface.iter().any(|m| m.content == "latest task"));
    }

    #[test]
    fn compact_surface_summarizes_middle_and_passes_all_four_gates() {
        let mut msgs = vec![
            ChatMessage::user("first task"),
            ChatMessage::assistant("ack"),
            ChatMessage::user("second task please keep src/keep.rs"),
        ];
        for i in 0..6 {
            let mut a = ChatMessage::assistant("working");
            a.tool_calls.push(ToolCall {
                id: format!("c{i}"),
                name: "terminal".into(),
                arguments: json!({"command": "make"}),
            });
            msgs.push(a);
            msgs.push(ChatMessage::tool_result(format!("c{i}"), "y".repeat(2_000)));
        }
        msgs.push(ChatMessage::user("latest task"));
        let defs: Vec<ToolDef> = Vec::new(); // no reproducible tools → straight to L3
        let req = surface_request(&msgs, &defs, 1_500);
        let result = compact_surface(&req).expect("gates accept");
        assert!(!result.l1_only);
        assert!(!result.summary.is_empty());
        assert!(result
            .summary
            .contains("second task please keep src/keep.rs"));
        assert!(result.summary.contains("src/keep.rs"));
        assert!(result
            .surface
            .iter()
            .any(|m| m.content.contains("latest task")));
        assert!(result.freed_tokens > 0);
    }

    #[test]
    fn compact_surface_refuses_when_the_head_tail_split_leaves_no_middle() {
        let msgs = vec![ChatMessage::user("only one message")];
        let defs: Vec<ToolDef> = Vec::new();
        let req = surface_request(&msgs, &defs, 1_000);
        assert!(matches!(
            compact_surface(&req),
            Err(CompactRejection::NotSmaller { .. })
        ));
    }
}
