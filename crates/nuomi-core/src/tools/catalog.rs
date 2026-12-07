//! Tool catalog + on-demand discovery (ADR-0045 P2 / T2.1).
//!
//! Above a size threshold the request only carries a small core set plus the
//! `tool_search` tool; the rest stay deferred until discovered. Ranking is a
//! small BM25 implementation over name/description/parameter names, so no
//! embedding endpoint is required for the keyword path (ADR-0044 embeddings
//! may be layered on later without changing this interface).

use std::collections::HashMap;

use crate::tools::ToolDescriptor;

/// One discoverable tool.
#[derive(Debug, Clone)]
pub struct CatalogEntry {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
    /// Lowercased search document (name weighted by repetition).
    document: Vec<String>,
    length: usize,
}

/// BM25 tunables (standard defaults).
const K1: f32 = 1.2;
const B: f32 = 0.75;

#[derive(Debug, Clone, Default)]
pub struct ToolCatalog {
    entries: Vec<CatalogEntry>,
    avg_length: f32,
    doc_freq: HashMap<String, usize>,
}

impl ToolCatalog {
    pub fn from_descriptors(descriptors: Vec<ToolDescriptor>) -> Self {
        let entries: Vec<CatalogEntry> = descriptors
            .into_iter()
            .map(|descriptor| {
                let parameter_names = parameter_names(&descriptor.parameters);
                let mut document = Vec::new();
                for _ in 0..3 {
                    document.extend(tokenize(&descriptor.name));
                }
                document.extend(tokenize(&descriptor.description));
                for name in &parameter_names {
                    document.extend(tokenize(name));
                }
                let length = document.len().max(1);
                CatalogEntry {
                    name: descriptor.name,
                    description: descriptor.description,
                    parameters: descriptor.parameters,
                    document,
                    length,
                }
            })
            .collect();
        let avg_length = if entries.is_empty() {
            0.0
        } else {
            entries.iter().map(|entry| entry.length).sum::<usize>() as f32 / entries.len() as f32
        };
        let mut doc_freq: HashMap<String, usize> = HashMap::new();
        for entry in &entries {
            let unique: std::collections::HashSet<&String> = entry.document.iter().collect();
            for term in unique {
                *doc_freq.entry(term.clone()).or_insert(0) += 1;
            }
        }
        Self {
            entries,
            avg_length,
            doc_freq,
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn entry(&self, name: &str) -> Option<&CatalogEntry> {
        self.entries.iter().find(|entry| entry.name == name)
    }

    /// Ranks entries for `query`; an empty query returns the first `limit`.
    pub fn search(&self, query: &str, limit: usize) -> Vec<&CatalogEntry> {
        let terms = tokenize(query);
        if terms.is_empty() {
            return self.entries.iter().take(limit).collect();
        }
        let mut scored: Vec<(f32, &CatalogEntry)> = self
            .entries
            .iter()
            .filter_map(|entry| {
                let score = self.score(entry, &terms);
                (score > 0.0).then_some((score, entry))
            })
            .collect();
        scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        scored
            .into_iter()
            .take(limit)
            .map(|(_, entry)| entry)
            .collect()
    }

    fn score(&self, entry: &CatalogEntry, terms: &[String]) -> f32 {
        let total = self.entries.len().max(1) as f32;
        let mut frequencies: HashMap<&str, usize> = HashMap::new();
        for token in &entry.document {
            *frequencies.entry(token.as_str()).or_insert(0) += 1;
        }
        let mut score = 0.0;
        for term in terms {
            let Some(frequency) = frequencies.get(term.as_str()).copied() else {
                continue;
            };
            let df = self.doc_freq.get(term).copied().unwrap_or(0) as f32;
            let idf = ((total - df + 0.5) / (df + 0.5) + 1.0).ln();
            let norm = 1.0 - B + B * (entry.length as f32 / self.avg_length.max(1.0));
            score += idf * (frequency as f32 * (K1 + 1.0)) / (frequency as f32 + K1 * norm);
        }
        score
    }
}

/// Lowercased alphanumeric tokens (snake_case names split into words).
pub fn tokenize(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .map(|token| token.to_lowercase())
        .collect()
}

fn parameter_names(schema: &serde_json::Value) -> Vec<String> {
    schema
        .get("properties")
        .and_then(|properties| properties.as_object())
        .map(|properties| properties.keys().cloned().collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::ToolDef;
    use crate::tools::ToolAnnotations;

    fn descriptor(name: &str, description: &str, params: serde_json::Value) -> ToolDescriptor {
        ToolDescriptor::from_def(
            ToolDef::new(name, description, params),
            Some(ToolAnnotations::declared(true, false, true, false)),
        )
    }

    fn catalog() -> ToolCatalog {
        ToolCatalog::from_descriptors(vec![
            descriptor(
                "read_file",
                "Read a text file from disk",
                serde_json::json!({"type": "object", "properties": {"path": {"type": "string"}}}),
            ),
            descriptor(
                "grep",
                "Search file contents with a regular expression",
                serde_json::json!({"type": "object", "properties": {"pattern": {"type": "string"}}}),
            ),
            descriptor(
                "send_email",
                "Send an email message to a recipient",
                serde_json::json!({"type": "object", "properties": {"to": {"type": "string"}}}),
            ),
        ])
    }

    #[test]
    fn ranks_the_matching_tool_first() {
        let catalog = catalog();
        let hits = catalog.search("regular expression search", 2);
        assert!(!hits.is_empty());
        assert_eq!(hits[0].name, "grep");
    }

    #[test]
    fn name_matches_outrank_description_matches() {
        let catalog = catalog();
        let hits = catalog.search("file", 3);
        assert!(!hits.is_empty());
        assert_eq!(hits[0].name, "read_file");
    }

    #[test]
    fn empty_query_returns_the_prefix_and_no_match_returns_empty() {
        let catalog = catalog();
        assert_eq!(catalog.search("", 2).len(), 2);
        assert!(catalog.search("zzzz", 5).is_empty());
    }

    #[test]
    fn parameter_names_are_searchable() {
        let catalog = catalog();
        let hits = catalog.search("recipient", 1);
        assert_eq!(hits[0].name, "send_email");
    }
}
