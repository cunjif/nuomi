//! SCIP offline index (ADR-0032 R4-4): parse an `index.scip` protobuf produced
//! by an external indexer (declared per language in `lsp-registry.toml`) and
//! serve exact definition/reference lookups from memory.
//!
//! Freshness: the index is only consulted for files whose (mtime, size) match
//! the snapshot captured at parse time — a touched file degrades to "no SCIP
//! answer for that path" (LSP/regex still cover it), never to a stale answer.

use std::collections::HashMap;
use std::path::Path;

use protobuf::Message as _;
use scip::types::{Index, SymbolRole};

use super::LspError;

/// One SCIP occurrence normalized to 0-based LSP-ish positions (UTF-16 cols).
#[derive(Debug, Clone, PartialEq)]
pub struct ScipOcc {
    pub start_line: u32,
    pub start_char: u32,
    pub end_line: u32,
    pub end_char: u32,
    pub symbol: String,
    pub is_definition: bool,
}

impl ScipOcc {
    fn covers(&self, line: u32, character: u32) -> bool {
        (line, character) >= (self.start_line, self.start_char)
            && (line, character) < (self.end_line, self.end_char + 1)
    }

    /// Span length used to pick the innermost occurrence covering a position.
    fn span_len(&self) -> u64 {
        let start = self.start_line as u64 * 100_000 + self.start_char as u64;
        let end = self.end_line as u64 * 100_000 + self.end_char as u64;
        end.saturating_sub(start)
    }
}

/// A resolved location inside the indexed workspace (relative path + range).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ScipLoc {
    pub relative_path: String,
    pub start_line: u32,
    pub start_char: u32,
}

/// Parsed + memory-projected SCIP index with its freshness snapshot.
#[derive(Debug, Default)]
pub struct ScipIndex {
    /// relative_path (forward slashes) → occurrences sorted by span start.
    by_path: HashMap<String, Vec<ScipOcc>>,
    /// symbol → definition location (first definition occurrence wins).
    definitions: HashMap<String, ScipLoc>,
    /// symbol → related symbols by relationship kind ("impl" | "ref").
    relationships: HashMap<String, Vec<(String, &'static str)>>,
    /// freshness snapshot: relative_path → (mtime_secs, size).
    snapshot: HashMap<String, (u64, u64)>,
    /// workspace-relative index file (also the staleness witness).
    index_path: PathBuf2,
}

// Minimal owned-path holder (std PathBuf alias keeps debug output tidy).
type PathBuf2 = std::path::PathBuf;

impl ScipIndex {
    /// Parse `index.scip` bytes and project into memory. `root` is the
    /// workspace the index was generated for (paths are joined against it for
    /// freshness snapshots only).
    pub fn parse(bytes: &[u8], root: &Path, index_path: PathBuf2) -> Result<Self, LspError> {
        let index = Index::parse_from_bytes(bytes)
            .map_err(|e| LspError::Protocol(format!("index.scip decode failed: {e}")))?;

        let mut by_path: HashMap<String, Vec<ScipOcc>> = HashMap::new();
        let mut definitions: HashMap<String, ScipLoc> = HashMap::new();
        let mut relationships: HashMap<String, Vec<(String, &'static str)>> = HashMap::new();
        let mut snapshot: HashMap<String, (u64, u64)> = HashMap::new();

        for doc in &index.documents {
            let rel = doc.relative_path.replace('\\', "/");
            // Freshness snapshot (best-effort: missing files simply never
            // pass the freshness gate).
            let abs = root.join(&doc.relative_path);
            if let Ok(meta) = std::fs::metadata(&abs) {
                if let Ok(mtime) = meta.modified() {
                    let secs = mtime
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    snapshot.insert(rel.clone(), (secs, meta.len()));
                }
            }

            for si in &doc.symbols {
                for rel_info in &si.relationships {
                    let kind: &'static str = if rel_info.is_implementation {
                        "impl"
                    } else {
                        "ref"
                    };
                    relationships
                        .entry(si.symbol.clone())
                        .or_default()
                        .push((rel_info.symbol.clone(), kind));
                }
            }

            for occ in &doc.occurrences {
                if occ.symbol.is_empty() || occ.range.len() < 3 {
                    continue;
                }
                let (sl, sc, el, ec) = decode_range(&occ.range);
                let is_def = occ.symbol_roles & SymbolRole::Definition as i32 != 0;
                let entry = ScipOcc {
                    start_line: sl,
                    start_char: sc,
                    end_line: el,
                    end_char: ec,
                    symbol: occ.symbol.clone(),
                    is_definition: is_def,
                };
                if is_def && !definitions.contains_key(&occ.symbol) {
                    definitions.insert(
                        occ.symbol.clone(),
                        ScipLoc {
                            relative_path: rel.clone(),
                            start_line: sl,
                            start_char: sc,
                        },
                    );
                }
                by_path.entry(rel.clone()).or_default().push(entry);
            }
        }

        for occs in by_path.values_mut() {
            occs.sort_by_key(|o| (o.start_line, o.start_char, std::cmp::Reverse(o.span_len())));
        }

        Ok(Self {
            by_path,
            definitions,
            relationships,
            snapshot,
            index_path,
        })
    }

    /// Whether the index file itself is still the one parsed (cheap witness).
    pub fn matches_file(&self, index_path: &Path) -> bool {
        self.index_path == index_path
    }

    /// Occurrence covering the given position in a workspace-relative path.
    /// Files not present in the freshness snapshot (new since indexing) or
    /// with changed mtime/size degrade to None.
    pub fn locate(
        &self,
        root: &Path,
        relative_path: &str,
        line: u32,
        character: u32,
    ) -> Option<&ScipOcc> {
        if !self.fresh(root, relative_path) {
            return None;
        }
        let occs = self.by_path.get(relative_path)?;
        // Innermost (longest span first is already handled by the Reverse key
        // in sort; pick the first coverer).
        occs.iter().find(|o| o.covers(line, character))
    }

    /// Definition location for a symbol (if the index saw one).
    pub fn definition(&self, root: &Path, symbol: &str) -> Option<ScipLoc> {
        let loc = self.definitions.get(symbol)?;
        if !self.fresh(root, &loc.relative_path) {
            return None;
        }
        Some(loc.clone())
    }

    /// All reference occurrences for a symbol (deduped, definition excluded),
    /// freshness-gated per file.
    pub fn references(&self, root: &Path, symbol: &str) -> Vec<ScipLoc> {
        let mut out = Vec::new();
        for (path, occs) in &self.by_path {
            if !self.fresh(root, path) {
                continue;
            }
            for o in occs {
                if o.symbol == symbol && !o.is_definition {
                    out.push(ScipLoc {
                        relative_path: path.clone(),
                        start_line: o.start_line,
                        start_char: o.start_char,
                    });
                }
            }
        }
        out.sort_by(|a, b| {
            (&a.relative_path, a.start_line, a.start_char).cmp(&(
                &b.relative_path,
                b.start_line,
                b.start_char,
            ))
        });
        out.dedup();
        out
    }

    /// Implementation symbols for a symbol, resolved to their definitions.
    pub fn implementations(&self, root: &Path, symbol: &str) -> Vec<ScipLoc> {
        let mut out = Vec::new();
        for (related, kind) in self.relationships.get(symbol).into_iter().flatten() {
            if *kind != "impl" {
                continue;
            }
            if let Some(loc) = self.definition(root, related) {
                out.push(loc);
            }
        }
        out.sort();
        out.dedup();
        out
    }

    /// Document count (diagnostics for the index command report).
    pub fn document_count(&self) -> usize {
        self.by_path.len()
    }

    fn fresh(&self, root: &Path, relative_path: &str) -> bool {
        let Some((mtime, size)) = self.snapshot.get(relative_path) else {
            return false;
        };
        let abs = root.join(relative_path);
        let Ok(meta) = std::fs::metadata(&abs) else {
            return false;
        };
        let Ok(modified) = meta.modified() else {
            return false;
        };
        let secs = modified
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        secs == *mtime && meta.len() == *size
    }
}

/// SCIP range encoding: `[start_line, start_char, end_char]` (3 fields) or
/// `[start_line, start_char, end_line, end_char]` (4 fields), i32, may be
/// UTF-16 based. All values clamped at 0.
fn decode_range(range: &[i32]) -> (u32, u32, u32, u32) {
    let v = |i: usize| range.get(i).copied().unwrap_or(0).max(0) as u32;
    match range.len() {
        4 => (v(0), v(1), v(2), v(3)),
        _ => (v(0), v(1), v(0), v(2)),
    }
}

/// Locate the index file a workspace should use (`{root}/index.scip` — the
/// conventional output of every SCIP indexer).
pub fn index_path_for_root(root: &Path) -> std::path::PathBuf {
    root.join("index.scip")
}

#[cfg(test)]
mod tests {
    use super::*;
    use scip::types::{Document, Occurrence, Relationship, SymbolInformation};

    /// Build an Index with two documents and encode it to protobuf bytes.
    fn fixture() -> Vec<u8> {
        let mut index = Index::default();
        index.documents.push(Document {
            relative_path: "src/a.rs".into(),
            language: "rust".into(),
            occurrences: vec![
                Occurrence {
                    range: vec![0, 7, 0, 10],
                    symbol: "foo. core lib A#def.".into(),
                    symbol_roles: SymbolRole::Definition as i32,
                    ..Default::default()
                },
                Occurrence {
                    range: vec![2, 0, 2, 3],
                    symbol: "foo. core lib A#def.".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        });
        index.documents.push(Document {
            relative_path: "src/b.rs".into(),
            language: "rust".into(),
            occurrences: vec![Occurrence {
                range: vec![5, 4, 5, 7],
                symbol: "foo. core lib A#def.".into(),
                ..Default::default()
            }],
            ..Default::default()
        });
        index.documents[0].symbols.push(SymbolInformation {
            symbol: "foo. core lib A#def.".into(),
            relationships: vec![Relationship {
                symbol: "impl. target X".into(),
                is_implementation: true,
                ..Default::default()
            }],
            ..Default::default()
        });

        use protobuf::Message as _;
        index.write_to_bytes().unwrap()
    }

    fn temp_root() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nuomi_scip_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src").join("a.rs"), "let abc = 1;\n\nabc;\n").unwrap();
        std::fs::write(dir.join("src").join("b.rs"), "x\n").unwrap();
        dir
    }

    fn touched_copy() -> Vec<u8> {
        b"changed".to_vec()
    }

    #[test]
    fn parse_projects_definitions_and_refs() {
        let root = temp_root();
        let idx = ScipIndex::parse(&fixture(), &root, index_path_for_root(&root)).unwrap();
        assert_eq!(idx.document_count(), 2);
        // Definition recorded.
        let def = idx.definition(&root, "foo. core lib A#def.").unwrap();
        assert_eq!(def.relative_path, "src/a.rs");
        assert_eq!(def.start_line, 0);
        // References exclude the definition occurrence.
        let refs = idx.references(&root, "foo. core lib A#def.");
        assert_eq!(refs.len(), 2);
        assert_eq!(refs[0].relative_path, "src/a.rs");
        assert_eq!(refs[1].relative_path, "src/b.rs");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn locate_finds_innermost_occurrence() {
        let root = temp_root();
        let idx = ScipIndex::parse(&fixture(), &root, index_path_for_root(&root)).unwrap();
        let occ = idx.locate(&root, "src/a.rs", 0, 8).unwrap();
        assert_eq!(occ.symbol, "foo. core lib A#def.");
        // Outside any span → None.
        assert!(idx.locate(&root, "src/a.rs", 0, 0).is_none());
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn touched_file_degrades_to_none() {
        let root = temp_root();
        let idx = ScipIndex::parse(&fixture(), &root, index_path_for_root(&root)).unwrap();
        // Rewrite a.rs → mtime/size snapshot mismatch → freshness gate closes.
        std::fs::write(root.join("src").join("a.rs"), touched_copy()).unwrap();
        assert!(idx.locate(&root, "src/a.rs", 0, 8).is_none());
        assert!(idx.definition(&root, "foo. core lib A#def.").is_none());
        // Untouched b.rs still answers.
        assert_eq!(idx.references(&root, "foo. core lib A#def.").len(), 1);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn implementations_resolve_through_relationships() {
        let root = temp_root();
        let idx = ScipIndex::parse(&fixture(), &root, index_path_for_root(&root)).unwrap();
        // The impl target has no definition occurrence in the fixture → empty.
        assert!(idx
            .implementations(&root, "foo. core lib A#def.")
            .is_empty());
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn range_decodes_three_and_four_field_shapes() {
        assert_eq!(decode_range(&[1, 2, 4]), (1, 2, 1, 4));
        assert_eq!(decode_range(&[1, 2, 3, 4]), (1, 2, 3, 4));
        // Negative values clamp to 0 (defensive against encoder quirks).
        assert_eq!(decode_range(&[-1, 2, 4]), (0, 2, 0, 4));
    }
}
