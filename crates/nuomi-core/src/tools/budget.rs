//! Result budget (ADR-0045 T0.8): keep tool output out of the context window
//! unless it earns its place.
//!
//! Three steps, in order: truncate, offload to the artifact store with a
//! read-back hint, and (only inside compaction generations) summarize.

use crate::steward::artifact_store::ArtifactStore;
use crate::tools::{ArtifactRef, ToolAnnotations};

/// What the loop actually appends to the transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmittedResult {
    pub text: String,
    pub artifact: Option<ArtifactRef>,
    pub truncated: bool,
}

pub struct ResultBudget {
    max_chars: usize,
    store: Option<ArtifactStore>,
    session_id: String,
}

impl ResultBudget {
    /// `max_chars == 0` disables the budget (tests, debug).
    pub fn new(max_chars: usize, db_path: &str, session_id: impl Into<String>) -> Self {
        Self {
            max_chars,
            store: Some(ArtifactStore::beside_db(db_path)),
            session_id: session_id.into(),
        }
    }

    pub fn passthrough() -> Self {
        Self {
            max_chars: 0,
            store: None,
            session_id: String::new(),
        }
    }

    pub fn max_chars(&self) -> usize {
        self.max_chars
    }

    /// Applies truncate → offload. `ann.max_output_chars` overrides the
    /// default per tool.
    pub fn admit(&self, tool: &str, ann: &ToolAnnotations, content: String) -> AdmittedResult {
        let limit = ann.max_output_chars.unwrap_or(self.max_chars);
        if limit == 0 || content.chars().count() <= limit {
            return AdmittedResult {
                text: content,
                artifact: None,
                truncated: false,
            };
        }
        let total_chars = content.chars().count();
        let preview: String = content.chars().take(limit).collect();
        let Some(store) = &self.store else {
            return AdmittedResult {
                text: format!(
                    "{preview}\n\n[truncated: {total_chars} chars total; result budget disabled the artifact store]"
                ),
                artifact: None,
                truncated: true,
            };
        };
        let id = format!("{tool}-{}", crate::domain::new_id());
        match store.put(&self.session_id, &id, &content) {
            Ok(id) => AdmittedResult {
                text: format!(
                    "{preview}\n\n[artifact {id}: {total_chars} chars total. Continue with read_artifact(\"{id}\", offset, limit).]"
                ),
                artifact: Some(ArtifactRef {
                    id,
                    total_chars,
                }),
                truncated: true,
            },
            Err(error) => AdmittedResult {
                // I/O failure must not lose the result: keep the preview and
                // say why the handle is missing.
                text: format!("{preview}\n\n[truncated: {total_chars} chars total; artifact write failed: {error}]"),
                artifact: None,
                truncated: true,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    fn budget(dir: &tempfile::TempDir) -> ResultBudget {
        ResultBudget::new(50, dir.path().join("x.db").to_str().unwrap(), "s1")
    }

    #[test]
    fn short_results_pass_through() {
        let d = dir();
        let b = budget(&d);
        let out = b.admit("t", &ToolAnnotations::default(), "hello".into());
        assert_eq!(out.text, "hello");
        assert!(out.artifact.is_none());
        assert!(!out.truncated);
    }

    #[test]
    fn long_results_are_truncated_and_offloaded() {
        let d = dir();
        let b = budget(&d);
        let out = b.admit("t", &ToolAnnotations::default(), "x".repeat(120));
        assert!(out.truncated);
        let artifact = out.artifact.expect("artifact");
        assert_eq!(artifact.total_chars, 120);
        assert!(out.text.contains("read_artifact"));
        let store = ArtifactStore::beside_db(d.path().join("x.db").to_str().unwrap());
        let (chunk, total) = store.read("s1", &artifact.id, 0, 200).unwrap();
        assert_eq!(total, 120);
        assert_eq!(chunk.chars().count(), 120);
    }

    #[test]
    fn per_tool_limit_overrides_default() {
        let d = dir();
        let b = budget(&d);
        let ann = ToolAnnotations::declared(true, false, true, false).with_max_output_chars(200);
        let out = b.admit("t", &ann, "y".repeat(120));
        assert!(!out.truncated);
    }

    #[test]
    fn disabled_budget_is_a_noop() {
        let b = ResultBudget::passthrough();
        let out = b.admit("t", &ToolAnnotations::default(), "z".repeat(10));
        assert!(!out.truncated);
        assert!(out.artifact.is_none());
        assert_eq!(out.text, "z".repeat(10));
    }

    #[test]
    fn character_count_uses_chars_not_bytes() {
        let b = ResultBudget::new(5, "/tmp/x/y.db", "s");
        let out = b.admit(
            "t",
            &ToolAnnotations::default(),
            "中文内容超过五个字".into(),
        );
        assert!(out.truncated);
        assert_eq!(out.text.chars().take(5).collect::<String>(), "中文内容超");
    }
}
