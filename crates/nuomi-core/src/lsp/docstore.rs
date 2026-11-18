//! DocStore: per-document seq-ordered text mirror (ADR-0032 R1 §3.2).
//!
//! The Tauri IPC layer does not guarantee ordering between concurrent
//! `invoke` calls: a `did_change` and a subsequent `hover` may be applied out
//! of order on the Rust side, yielding stale positions. The frontend
//! therefore tags every document with a monotonically increasing `seq` (its
//! own counter, not Monaco's `versionId`), sends incremental
//! `contentChanges`, and stamps every query with the seq it has last sent.
//!
//! The store:
//! - applies changes **strictly in seq order** (out-of-order arrivals park in
//!   a reorder buffer until the missing predecessor lands);
//! - mirrors the resulting text into a `ropey::Rope` (used for crash-recovery
//!   `didOpen` replay and future position math);
//! - lets query paths `wait_applied(req.seq)` with a bounded timeout, so a
//!   hover that raced ahead of its document sync waits instead of answering
//!   from a stale mirror (timeout → `ContentModified`).

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use ropey::Rope;
use serde_json::json;

use super::LspError;

/// One content change in LSP position form (0-based line/UTF-16 character,
/// per the fixed UTF-16 position encoding). `None` range = full-text
/// replacement (the LSP no-range `{text}` shape); a zero-width range is a
/// legitimate insertion and must NOT be confused with it.
#[derive(Debug, Clone)]
pub struct ContentChange {
    pub range: Option<(u32, u32, u32, u32)>,
    pub text: String,
}

impl ContentChange {
    pub fn ranged(sl: u32, sc: u32, el: u32, ec: u32, text: impl Into<String>) -> Self {
        Self {
            range: Some((sl, sc, el, ec)),
            text: text.into(),
        }
    }

    pub fn full_text(text: impl Into<String>) -> Self {
        Self {
            range: None,
            text: text.into(),
        }
    }

    /// LSP `contentChanges` entry shape for forwarding to the server.
    pub fn to_lsp_json(&self) -> serde_json::Value {
        match self.range {
            Some((sl, sc, el, ec)) => json!({
                "range": {
                    "start": { "line": sl, "character": sc },
                    "end": { "line": el, "character": ec },
                },
                "text": self.text,
            }),
            None => json!({ "text": self.text }),
        }
    }
}

/// A contiguous batch of applied changes, ready to forward to the server.
#[derive(Debug, Clone)]
pub struct AppliedBatch {
    pub seq: u64,
    pub changes: Vec<ContentChange>,
}

struct DocState {
    /// Highest seq received from the frontend (may run ahead of applied_seq).
    seq: u64,
    /// Highest seq contiguously applied to the rope.
    applied_seq: u64,
    /// LSP languageId captured on open (needed for crash-recovery replay).
    language_id: String,
    rope: Rope,
    /// Out-of-order arrivals parked here: seq → changes, drained in order.
    pending: BTreeMap<u64, Vec<ContentChange>>,
}

impl DocState {
    fn from_full_text(seq: u64, language_id: &str, text: &str) -> Self {
        Self {
            seq,
            applied_seq: seq,
            language_id: language_id.to_string(),
            rope: Rope::from_str(text),
            pending: BTreeMap::new(),
        }
    }
}

/// Mirrors every open document keyed by normalized URI.
#[derive(Default)]
pub struct DocStore {
    docs: HashMap<String, DocState>,
}

impl DocStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register an opened document (full initial text). Re-opening resets
    /// the state — the frontend always sends seq ≥ 1 on open.
    pub fn did_open(&mut self, uri: &str, seq: u64, language_id: &str, text: &str) {
        self.docs.insert(
            uri.to_string(),
            DocState::from_full_text(seq, language_id, text),
        );
    }

    /// Apply an incremental change batch, strictly in seq order.
    ///
    /// Returns every batch that became applicable after this arrival (the
    /// just-received one plus any unblocked reorder-buffer successors), in
    /// seq order — the caller forwards them to the server in that order.
    pub fn did_change(
        &mut self,
        uri: &str,
        seq: u64,
        changes: Vec<ContentChange>,
    ) -> Vec<AppliedBatch> {
        let Some(doc) = self.docs.get_mut(uri) else {
            // Unknown document: the server also never got a didOpen, so there
            // is nothing to forward — the frontend will re-open on next use.
            return Vec::new();
        };

        if seq <= doc.applied_seq {
            // Already applied (duplicate send) — nothing to do.
            return Vec::new();
        }

        doc.seq = doc.seq.max(seq);
        doc.pending.insert(seq, changes);

        let mut applied = Vec::new();
        while let Some(next) = doc.pending.remove(&(doc.applied_seq + 1)) {
            apply_changes(&mut doc.rope, &next);
            doc.applied_seq += 1;
            applied.push(AppliedBatch {
                seq: doc.applied_seq,
                changes: next,
            });
        }
        applied
    }

    /// Remove an open document.
    pub fn did_close(&mut self, uri: &str) {
        self.docs.remove(uri);
    }

    /// Whether `target_seq` has been applied. Missing document counts as
    /// satisfied (nothing to wait for; the query will fail on its own terms).
    pub fn is_applied(&self, uri: &str, target_seq: u64) -> bool {
        match self.docs.get(uri) {
            Some(doc) => doc.applied_seq >= target_seq,
            None => true,
        }
    }

    /// Current applied seq (None when the document is not open).
    pub fn applied_seq(&self, uri: &str) -> Option<u64> {
        self.docs.get(uri).map(|d| d.applied_seq)
    }

    /// Text snapshot (crash-recovery replay source).
    pub fn text(&self, uri: &str) -> Option<String> {
        self.docs.get(uri).map(|d| d.rope.to_string())
    }

    /// All open documents — the source for re-sending `didOpen` after a
    /// server restart (uri, applied_seq, language_id, full text).
    pub fn open_docs(&self) -> Vec<(String, u64, String, String)> {
        self.docs
            .iter()
            .map(|(uri, doc)| {
                (
                    uri.clone(),
                    doc.applied_seq,
                    doc.language_id.clone(),
                    doc.rope.to_string(),
                )
            })
            .collect()
    }
}

/// Wait until the document has applied `target_seq`, or timeout.
/// Missing documents are satisfied immediately.
pub async fn wait_applied(
    store: &std::sync::Arc<tokio::sync::Mutex<DocStore>>,
    uri: &str,
    target_seq: u64,
    budget: Duration,
) -> Result<(), LspError> {
    let deadline = tokio::time::Instant::now() + budget;
    loop {
        {
            let store = store.lock().await;
            if store.is_applied(uri, target_seq) {
                return Ok(());
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(LspError::ContentModified(format!(
                "seq {target_seq} not applied within {budget:?} for {uri}"
            )));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Apply a change list to the rope in order. Positions are UTF-16 based and
/// clamped defensively (malformed ranges from servers/frontend must never
/// panic the host).
fn apply_changes(rope: &mut Rope, changes: &[ContentChange]) {
    for change in changes {
        let Some((sl, sc, el, ec)) = change.range else {
            // Full-text replacement (no range) — rebuild the rope.
            *rope = Rope::from_str(&change.text);
            continue;
        };

        let start = position_to_char_offset(rope, sl, sc);
        let end = position_to_char_offset(rope, el, ec);
        let (start, end) = if start <= end {
            (start, end)
        } else {
            (end, start)
        };

        if end > start {
            rope.remove(start..end);
        }
        if !change.text.is_empty() {
            rope.insert(start, &change.text);
        }
    }
}

/// LSP position (0-based line + UTF-16 column) → rope char offset.
fn position_to_char_offset(rope: &Rope, line: u32, character: u32) -> usize {
    let line = line as usize;
    if line >= rope.len_lines() {
        return rope.len_chars();
    }
    let line_start = rope.line_to_char(line);
    let slice = rope.line(line);
    let in_line = utf16_to_char_index(slice, character as usize);
    line_start + in_line
}

/// Convert a UTF-16 code-unit offset within a line slice to a char index,
/// clamping to the line length.
fn utf16_to_char_index(slice: ropey::RopeSlice<'_>, target: usize) -> usize {
    let mut u16_acc = 0usize;
    for (idx, ch) in slice.chars().enumerate() {
        if u16_acc >= target {
            return idx;
        }
        if u16_acc + ch.len_utf16() > target {
            // Target lands inside a surrogate pair — clamp to the char.
            return idx;
        }
        u16_acc += ch.len_utf16();
    }
    slice.len_chars()
}

#[cfg(test)]
mod tests {
    use super::*;

    const URI: &str = "file:///C:/proj/a.py";

    fn change(sl: u32, sc: u32, el: u32, ec: u32, text: &str) -> ContentChange {
        ContentChange::ranged(sl, sc, el, ec, text)
    }

    #[test]
    fn in_order_batches_apply() {
        let mut store = DocStore::new();
        store.did_open(URI, 1, "python", "hello\nworld\n");

        let applied = store.did_change(URI, 2, vec![change(0, 5, 0, 5, "!!")]);
        assert_eq!(applied.len(), 1);
        assert_eq!(applied[0].seq, 2);
        assert_eq!(store.text(URI).unwrap(), "hello!!\nworld\n");
        assert_eq!(store.applied_seq(URI), Some(2));
    }

    #[test]
    fn out_of_order_batches_reorder() {
        let mut store = DocStore::new();
        store.did_open(URI, 1, "python", "abc\n");

        // seq 3 arrives before seq 2: parked.
        let applied = store.did_change(URI, 3, vec![change(0, 3, 0, 3, "def")]);
        assert!(applied.is_empty());
        assert_eq!(store.applied_seq(URI), Some(1));

        // seq 2 lands: 2 and 3 drain in order. seq3's positions were authored
        // on the frontend *after* seq2's edit, i.e. against "Xabc" — position
        // 3 is after 'c', so "def" lands between c and the newline.
        let applied = store.did_change(URI, 2, vec![change(0, 0, 0, 0, "X")]);
        assert_eq!(applied.len(), 2);
        assert_eq!(applied[0].seq, 2);
        assert_eq!(applied[1].seq, 3);
        assert_eq!(store.text(URI).unwrap(), "Xabdefc\n");
    }

    #[test]
    fn duplicate_seq_is_noop() {
        let mut store = DocStore::new();
        store.did_open(URI, 1, "python", "abc\n");
        store.did_change(URI, 2, vec![change(0, 0, 0, 0, "X")]);
        let applied = store.did_change(URI, 2, vec![change(0, 0, 0, 0, "Y")]);
        assert!(applied.is_empty());
        assert_eq!(store.text(URI).unwrap(), "Xabc\n");
    }

    #[test]
    fn unknown_document_is_ignored() {
        let mut store = DocStore::new();
        let applied = store.did_change("file:///C:/gone.py", 2, vec![change(0, 0, 0, 0, "x")]);
        assert!(applied.is_empty());
        assert!(store.is_applied("file:///C:/gone.py", 99));
    }

    #[test]
    fn utf16_positions_with_cjk() {
        // 中 is one UTF-16 unit, 😀 is two — LSP character counts UTF-16.
        let mut store = DocStore::new();
        store.did_open(URI, 1, "python", "中😀文\n");

        // Insert after 😀 (UTF-16 col 3 = 中(1) + 😀(2)).
        store.did_change(URI, 2, vec![change(0, 3, 0, 3, "!")]);
        assert_eq!(store.text(URI).unwrap(), "中😀!文\n");
    }

    #[test]
    fn utf16_deletion_across_wide_char() {
        let mut store = DocStore::new();
        store.did_open(URI, 1, "python", "a😀b\n");

        // Delete 😀 (cols 1..3).
        store.did_change(URI, 2, vec![change(0, 1, 0, 3, "")]);
        assert_eq!(store.text(URI).unwrap(), "ab\n");
    }

    #[test]
    fn crlf_lines_positioned() {
        let mut store = DocStore::new();
        store.did_open(URI, 1, "python", "one\r\ntwo\r\n");

        // Replace line 1 entirely.
        store.did_change(URI, 2, vec![change(1, 0, 1, 3, "TWO")]);
        assert_eq!(store.text(URI).unwrap(), "one\r\nTWO\r\n");
    }

    #[test]
    fn multiline_insert() {
        let mut store = DocStore::new();
        store.did_open(URI, 1, "python", "a\nb\n");

        store.did_change(URI, 2, vec![change(1, 0, 1, 0, "x\ny\n")]);
        assert_eq!(store.text(URI).unwrap(), "a\nx\ny\nb\n");
    }

    #[test]
    fn clamped_out_of_range_positions() {
        let mut store = DocStore::new();
        store.did_open(URI, 1, "python", "abc\n");
        // Beyond end of doc — must clamp, not panic.
        store.did_change(URI, 2, vec![change(0, 0, 99, 99, "z")]);
        assert_eq!(store.text(URI).unwrap(), "z");
    }

    #[test]
    fn full_text_replacement_shape() {
        let mut store = DocStore::new();
        store.did_open(URI, 1, "python", "abc\n");
        store.did_change(URI, 2, vec![ContentChange::full_text("完全替换\n")]);
        assert_eq!(store.text(URI).unwrap(), "完全替换\n");
    }

    #[test]
    fn open_docs_replay_source() {
        let mut store = DocStore::new();
        store.did_open(URI, 3, "python", "content\n");
        let docs = store.open_docs();
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].0, URI);
        assert_eq!(docs[0].1, 3);
        assert_eq!(docs[0].2, "python");
        assert_eq!(docs[0].3, "content\n");
        store.did_close(URI);
        assert!(store.open_docs().is_empty());
    }

    #[tokio::test]
    async fn wait_applied_satisfied_immediately() {
        let store = std::sync::Arc::new(tokio::sync::Mutex::new(DocStore::new()));
        wait_applied(&store, URI, 1, Duration::from_millis(100))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn wait_applied_times_out_to_content_modified() {
        let mut inner = DocStore::new();
        inner.did_open(URI, 1, "python", "x\n");
        let store = std::sync::Arc::new(tokio::sync::Mutex::new(inner));

        let err = wait_applied(&store, URI, 5, Duration::from_millis(80))
            .await
            .unwrap_err();
        assert!(matches!(err, LspError::ContentModified(_)));
    }

    #[tokio::test]
    async fn wait_applied_wakes_when_change_lands() {
        let store = std::sync::Arc::new(tokio::sync::Mutex::new(DocStore::new()));
        {
            let mut s = store.lock().await;
            s.did_open(URI, 1, "python", "x\n");
        }
        let s2 = std::sync::Arc::clone(&store);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            s2.lock()
                .await
                .did_change(URI, 2, vec![change(0, 0, 0, 0, "y")]);
        });
        wait_applied(&store, URI, 2, Duration::from_secs(2))
            .await
            .unwrap();
    }

    #[test]
    fn lsp_json_shape() {
        let c = change(0, 1, 2, 3, "text");
        let v = c.to_lsp_json();
        assert_eq!(v["range"]["start"]["line"], 0);
        assert_eq!(v["range"]["start"]["character"], 1);
        assert_eq!(v["range"]["end"]["line"], 2);
        assert_eq!(v["range"]["end"]["character"], 3);
        assert_eq!(v["text"], "text");
    }
}
