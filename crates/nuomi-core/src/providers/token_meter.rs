//! Real-token budget metering and compaction triggering (ADR-0043 P1,
//! research doc §3.1 / §4.3).
//!
//! `chars/4` is a trend signal, not a billing truth. The meter prefers the
//! provider-reported `Usage` from the previous request and falls back to the
//! estimator when none is available. Triggering uses the **BodyAfterPrefix**
//! discipline: only the tokens *after* the cached prefix count toward the
//! threshold, so a large stable cached prefix does not cause a compaction
//! that would itself invalidate the cache.

use crate::providers::context::estimate_tokens;
use crate::providers::types::{ChatMessage, Usage};

/// Default context window used when the caller does not supply one.
pub const DEFAULT_WINDOW_TOKENS: usize = 32_768;
/// Reserve for the model's reply (and for the compaction request itself).
pub const DEFAULT_MAX_OUTPUT_TOKENS: usize = 8_192;
/// Consecutive compaction failures before the session gives up (Claude Code
/// production finding: unbounded retries waste ~250k API calls/day).
pub const DEFAULT_MAX_COMPACT_FAILURES: u32 = 3;
/// Windows below this size get a higher water mark so compaction can still
/// fire (Hermes `pct = 0.75 if window < 512K`).
const SMALL_WINDOW_CUTOFF: usize = 512_000;

/// Where a request originates — compaction requests must never trigger a
/// nested compaction (recursion guard).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum QuerySource {
    #[default]
    Normal,
    Compact,
    SessionMemory,
}

impl QuerySource {
    fn is_recursive(self) -> bool {
        matches!(self, Self::Compact | Self::SessionMemory)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MeterConfig {
    pub window_tokens: usize,
    pub max_output_tokens: usize,
    pub max_compact_failures: u32,
}

impl Default for MeterConfig {
    fn default() -> Self {
        Self {
            window_tokens: DEFAULT_WINDOW_TOKENS,
            max_output_tokens: DEFAULT_MAX_OUTPUT_TOKENS,
            max_compact_failures: DEFAULT_MAX_COMPACT_FAILURES,
        }
    }
}

/// A running budget meter for one conversation.
#[derive(Debug, Clone)]
pub struct TokenMeter {
    pub config: MeterConfig,
    /// Exact input accounting from the last provider response, when reported.
    last_usage: Option<Usage>,
    pub consecutive_failures: u32,
    /// Tokens freed by L0/L1 pruning since the last compaction check, so a
    /// fresh prune does not immediately re-trigger (Claude Code
    /// `snipTokensFreed`).
    pub snip_freed: usize,
}

impl Default for TokenMeter {
    fn default() -> Self {
        Self::new(MeterConfig::default())
    }
}

impl TokenMeter {
    pub fn new(config: MeterConfig) -> Self {
        Self {
            config,
            last_usage: None,
            consecutive_failures: 0,
            snip_freed: 0,
        }
    }

    /// Feed the provider's usage back in after each LLM call.
    pub fn observe(&mut self, usage: Option<&Usage>) {
        self.last_usage = usage.cloned();
    }

    /// Estimate a message view with the same chars/4 ruler used everywhere
    /// else. Used for before/after size comparisons (quality gate 1), where
    /// both sides must be measured with the same instrument.
    pub fn estimate(&self, messages: &[ChatMessage]) -> usize {
        estimate_tokens(messages)
    }

    /// Provider-reported total input tokens, or `None` when unavailable.
    pub fn reported_input(&self) -> Option<usize> {
        self.last_usage.as_ref().map(total_input)
    }

    /// Effective budget: window minus an output reserve, with a water mark
    /// that keeps small windows from never reaching the threshold.
    pub fn effective_budget(&self) -> usize {
        let eff = self
            .config
            .window_tokens
            .saturating_sub(self.config.max_output_tokens);
        let pct = if self.config.window_tokens < SMALL_WINDOW_CUTOFF {
            0.75
        } else {
            0.50
        };
        let threshold = (eff as f64 * pct) as usize;
        if threshold >= self.config.window_tokens {
            (self.config.window_tokens as f64 * 0.85) as usize
        } else {
            threshold
        }
    }

    /// Tokens *after* the cached prefix (BodyAfterPrefix).
    ///
    /// Anthropic's `input_tokens` already excludes cache reads, so their
    /// active input is `prompt + cache_write`; OpenAI-compatible
    /// `prompt_tokens` includes the cached part, so `cache_read` is deducted.
    pub fn active_tokens(&self, messages: &[ChatMessage]) -> usize {
        match &self.last_usage {
            Some(usage) => active_input(usage),
            None => self.estimate(messages),
        }
    }

    /// The core trigger (research doc §3.1 `should_compact`).
    pub fn should_compact(&self, messages: &[ChatMessage], query_source: QuerySource) -> bool {
        if query_source.is_recursive() {
            return false;
        }
        if self.consecutive_failures >= self.config.max_compact_failures {
            return false;
        }
        let active = self.active_tokens(messages).saturating_sub(self.snip_freed);
        active >= self.effective_budget()
    }

    pub fn record_success(&mut self) {
        self.consecutive_failures = 0;
    }

    pub fn record_failure(&mut self) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
    }
}

/// Total input tokens as the provider bills them.
fn total_input(usage: &Usage) -> usize {
    let prompt = usage.prompt_tokens.max(0) as usize;
    let read = usage.cache_read_tokens.unwrap_or(0).max(0) as usize;
    let write = usage.cache_write_tokens.unwrap_or(0).max(0) as usize;
    match usage.cache_write_tokens {
        Some(_) => prompt + read + write, // Anthropic: input_tokens excludes cache traffic
        None => prompt.max(read),         // OpenAI: prompt_tokens already includes cached
    }
}

fn active_input(usage: &Usage) -> usize {
    let prompt = usage.prompt_tokens.max(0) as usize;
    let read = usage.cache_read_tokens.unwrap_or(0).max(0) as usize;
    let write = usage.cache_write_tokens.unwrap_or(0).max(0) as usize;
    match usage.cache_write_tokens {
        Some(_) => prompt + write,
        None => prompt.saturating_sub(read),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(prompt: i64, read: Option<i64>, write: Option<i64>) -> Usage {
        Usage {
            prompt_tokens: prompt,
            completion_tokens: 0,
            cache_read_tokens: read,
            cache_write_tokens: write,
        }
    }

    fn messages(chars: usize) -> Vec<ChatMessage> {
        vec![ChatMessage::user("x".repeat(chars))]
    }

    #[test]
    fn falls_back_to_estimation_without_provider_usage() {
        let meter = TokenMeter::default();
        assert_eq!(meter.reported_input(), None);
        assert_eq!(meter.estimate(&messages(4000)), 1000);
        assert_eq!(meter.active_tokens(&messages(4000)), 1000);
    }

    #[test]
    fn provider_usage_is_preferred_over_estimation() {
        let mut meter = TokenMeter::default();
        meter.observe(Some(&usage(30_000, None, None)));
        assert_eq!(meter.reported_input(), Some(30_000));
        // The view is tiny but the real request was large.
        assert_eq!(meter.active_tokens(&messages(4)), 30_000);
    }

    #[test]
    fn body_after_prefix_excludes_cached_input() {
        let mut meter = TokenMeter::default();
        // OpenAI: 30k prompt of which 20k came from cache → 10k active.
        meter.observe(Some(&usage(30_000, Some(20_000), None)));
        assert_eq!(meter.active_tokens(&messages(4)), 10_000);
        // A large cached prefix must NOT trigger a compaction.
        assert!(!meter.should_compact(&messages(4), QuerySource::Normal));

        // Anthropic: input_tokens=10k + 1k cache write, 20k cache read.
        meter.observe(Some(&usage(10_000, Some(20_000), Some(1_000))));
        assert_eq!(meter.reported_input(), Some(31_000));
        assert_eq!(meter.active_tokens(&messages(4)), 11_000);
        assert!(!meter.should_compact(&messages(4), QuerySource::Normal));
    }

    #[test]
    fn effective_budget_reserves_output_and_uses_small_window_water_mark() {
        let meter = TokenMeter::default();
        // (32768 - 8192) * 0.75 = 18432
        assert_eq!(meter.effective_budget(), 18_432);

        let big = TokenMeter::new(MeterConfig {
            window_tokens: 1_000_000,
            ..MeterConfig::default()
        });
        // (1M - 8k) * 0.50 ≈ 495_904, below the window
        assert_eq!(big.effective_budget(), 495_904);
    }

    #[test]
    fn fires_at_the_water_mark() {
        let mut meter = TokenMeter::default();
        meter.observe(Some(&usage(18_432, None, None)));
        assert!(meter.should_compact(&messages(4), QuerySource::Normal));
        meter.observe(Some(&usage(18_431, None, None)));
        assert!(!meter.should_compact(&messages(4), QuerySource::Normal));
    }

    #[test]
    fn recursion_guard_blocks_nested_compaction() {
        let mut meter = TokenMeter::default();
        meter.observe(Some(&usage(100_000, None, None)));
        assert!(!meter.should_compact(&messages(4), QuerySource::Compact));
        assert!(!meter.should_compact(&messages(4), QuerySource::SessionMemory));
    }

    #[test]
    fn circuit_breaker_stops_after_three_failures() {
        let mut meter = TokenMeter::default();
        meter.observe(Some(&usage(100_000, None, None)));
        assert!(meter.should_compact(&messages(4), QuerySource::Normal));
        meter.record_failure();
        meter.record_failure();
        assert!(meter.should_compact(&messages(4), QuerySource::Normal));
        meter.record_failure();
        assert!(!meter.should_compact(&messages(4), QuerySource::Normal));
        meter.record_success();
        assert!(meter.should_compact(&messages(4), QuerySource::Normal));
    }

    #[test]
    fn snip_freed_prevents_an_immediate_retrigger() {
        let mut meter = TokenMeter::default();
        meter.observe(Some(&usage(20_000, None, None)));
        assert!(meter.should_compact(&messages(4), QuerySource::Normal));
        meter.snip_freed = 5_000;
        assert!(!meter.should_compact(&messages(4), QuerySource::Normal));
    }
}
