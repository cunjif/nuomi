//! Rank fusion for hybrid memory retrieval (ADR-0044 P2).
//!
//! Reciprocal-rank fusion is chosen over a weighted score sum because cosine
//! similarity (0..1, model-dependent distribution) and FTS5 `rank` (a b32
//! magnitude, lower is better) have no comparable scale: a weighted sum needs
//! a tuned alpha that changes with every embedding model, while RRF only looks
//! at positions.

use std::collections::HashMap;

use crate::domain::MemoryEntry;
use crate::store::repos::memory::MemorySearchHit;

/// One fused result with its RRF score (kept for tests/diagnostics).
pub struct FusedHit {
    pub entry: MemoryEntry,
    pub score: f64,
}

/// Fuses the keyword/FTS channel and the semantic channel.
///
/// `rrf_k` is the smoothing constant (60 per ADR-0044). Ranks are 1-based:
/// a document that is first in both channels scores `2 / (k + 1)`.
/// Ordering is deterministic — score desc, layer (semantic > episodic >
/// working), recency desc, id asc — so the same query over the same database
/// always produces the same sequence (ADR-0043 K6).
pub fn fuse(
    fts: Vec<MemorySearchHit>,
    vector: Vec<(MemoryEntry, f32)>,
    rrf_k: u32,
    limit: u32,
) -> Vec<MemoryEntry> {
    let k = f64::from(rrf_k.max(1));
    let mut scores: HashMap<String, FusedHit> = HashMap::new();

    for (position, hit) in fts.into_iter().enumerate() {
        let rank = position as f64 + 1.0;
        let slot = scores.entry(hit.entry.id.clone()).or_insert(FusedHit {
            entry: hit.entry,
            score: 0.0,
        });
        slot.score += 1.0 / (k + rank);
    }
    for (position, (entry, _similarity)) in vector.into_iter().enumerate() {
        let rank = position as f64 + 1.0;
        let slot = scores
            .entry(entry.id.clone())
            .or_insert(FusedHit { entry, score: 0.0 });
        slot.score += 1.0 / (k + rank);
    }

    let mut fused: Vec<FusedHit> = scores.into_values().collect();
    fused.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| layer_rank(&a.entry.layer).cmp(&layer_rank(&b.entry.layer)))
            .then_with(|| b.entry.created_at.cmp(&a.entry.created_at))
            .then_with(|| a.entry.id.cmp(&b.entry.id))
    });
    fused.truncate(limit as usize);
    fused.into_iter().map(|hit| hit.entry).collect()
}

/// Semantic facts outrank episodic events; working scratch comes last.
fn layer_rank(layer: &str) -> u8 {
    match layer {
        "semantic" => 0,
        "episodic" => 1,
        _ => 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, layer: &str, at: i64) -> MemoryEntry {
        MemoryEntry {
            id: id.into(),
            content: format!("content {id}"),
            source_session_id: None,
            tags: Vec::new(),
            kind: "note".into(),
            user_profile: false,
            created_at: at,
            updated_at: at,
            role_id: None,
            layer: layer.into(),
            valid_from: at,
            valid_to: None,
            scope: crate::domain::MemoryScope::Global,
            workspace_id: None,
            session_id: None,
            origin_memory_id: None,
            grant_id: None,
            last_recalled_at: None,
            invalidated_at: None,
        }
    }

    fn fts(id: &str, rank: f64) -> MemorySearchHit {
        MemorySearchHit {
            entry: entry(id, "episodic", 1),
            rank,
        }
    }

    #[test]
    fn document_hit_by_both_channels_wins() {
        let fused = fuse(
            vec![fts("a", -1.0), fts("b", -2.0)],
            vec![
                (entry("b", "episodic", 2), 0.9),
                (entry("c", "episodic", 3), 0.8),
            ],
            60,
            10,
        );
        let ids: Vec<&str> = fused.iter().map(|e| e.id.as_str()).collect();
        // b is rank 2 + rank 1 -> 1/62 + 1/61 > a's 1/61
        assert_eq!(ids, vec!["b", "a", "c"]);
    }

    #[test]
    fn single_channel_results_keep_their_order() {
        let fused = fuse(
            Vec::new(),
            vec![
                (entry("x", "episodic", 1), 0.9),
                (entry("y", "episodic", 2), 0.5),
            ],
            60,
            10,
        );
        assert_eq!(
            fused.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
            vec!["x", "y"]
        );
    }

    #[test]
    fn layer_breaks_score_ties() {
        // Identical RRF scores (each first in exactly one channel), different layers.
        let fused = fuse(
            vec![fts("epi", -1.0)],
            vec![(entry("sem", "semantic", 1), 0.9)],
            60,
            10,
        );
        assert_eq!(fused[0].id, "sem");
    }

    #[test]
    fn ordering_is_deterministic_across_runs() {
        let build = || {
            fuse(
                vec![fts("a", -1.0), fts("b", -1.5)],
                vec![
                    (entry("b", "episodic", 5), 0.7),
                    (entry("a", "episodic", 5), 0.6),
                ],
                60,
                10,
            )
            .into_iter()
            .map(|e| e.id)
            .collect::<Vec<_>>()
        };
        assert_eq!(build(), build());
    }

    #[test]
    fn limit_truncates_after_sorting() {
        let fused = fuse(
            vec![fts("a", -1.0), fts("b", -2.0), fts("c", -3.0)],
            Vec::new(),
            60,
            2,
        );
        assert_eq!(fused.len(), 2);
        assert_eq!(fused[0].id, "a");
    }
}
