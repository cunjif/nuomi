//! On-disk store for oversized tool outputs (ADR-0043 P3, research §3.4(4)).
//!
//! L0 used to replace a giant tool result with a text pointer that could not
//! actually be followed. This module makes the pointer real: the bytes are
//! written to `<db_dir>/.nuomi/artifacts/<session>/<id>.txt` and the model can
//! page them back through the `read_artifact` tool. That converts a context
//! budget into a tool-call budget instead of losing information.
//!
//! The store sits beside the SQLite file (not inside a workspace) so artifacts
//! share the database lifecycle and never escape into an unrelated directory.
//! Session and artifact ids are sanitized to a safe alphabet, and every write
//! is additionally checked to stay under the artifact root.

use std::path::{Path, PathBuf};

/// Tool outputs above this size are offloaded. Measured in characters; the
/// same chars/4 ruler used by the budget pipeline puts it at ~2K tokens.
pub const ARTIFACT_THRESHOLD_CHARS: usize = 8_000;
/// Default page size for `read_artifact`.
pub const DEFAULT_READ_LIMIT: usize = 4_000;
const ARTIFACT_ROOT: &str = ".nuomi/artifacts";

#[derive(Debug, Clone)]
pub struct ArtifactStore {
    root: PathBuf,
}

impl ArtifactStore {
    /// Root derived from the database file's directory.
    pub fn beside_db(db_path: &str) -> Self {
        let dir = Path::new(db_path)
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        Self {
            root: dir.join(ARTIFACT_ROOT),
        }
    }

    pub fn with_root(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn session_dir(&self, session_id: &str) -> PathBuf {
        self.root.join(sanitize_component(session_id))
    }

    fn artifact_path(&self, session_id: &str, id: &str) -> Result<PathBuf, String> {
        let dir = self.session_dir(session_id);
        let path = dir.join(format!("{}.txt", sanitize_component(id)));
        if !path.starts_with(&self.root) {
            return Err("artifact path escapes the store root".to_string());
        }
        Ok(path)
    }

    /// Writes `content` and returns the artifact id that `read_artifact`
    /// accepts. The id is the sanitized input, so callers control naming.
    pub fn put(&self, session_id: &str, id: &str, content: &str) -> Result<String, String> {
        let path = self.artifact_path(session_id, id)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::write(&path, content).map_err(|e| e.to_string())?;
        Ok(sanitize_component(id))
    }

    pub fn exists(&self, session_id: &str, id: &str) -> bool {
        self.artifact_path(session_id, id)
            .map(|p| p.is_file())
            .unwrap_or(false)
    }

    /// Removes every artifact of one session (called when the conversation
    /// history they point into is cleared or the session is deleted).
    /// Returns the number of files removed.
    pub fn clear_session(&self, session_id: &str) -> Result<usize, String> {
        let dir = self.session_dir(session_id);
        if !dir.starts_with(&self.root) || !dir.is_dir() {
            return Ok(0);
        }
        let files = count_txt_files(&dir);
        std::fs::remove_dir_all(&dir).map_err(|e| e.to_string())?;
        Ok(files)
    }

    /// Bounded storage: deletes `.txt` artifacts whose mtime is older than
    /// `max_age_ms` and removes session directories that end up empty.
    /// Returns the number of files removed.
    pub fn gc(&self, max_age_ms: i64) -> Result<usize, String> {
        let cutoff = crate::domain::now_ms().saturating_sub(max_age_ms);
        let sessions = match std::fs::read_dir(&self.root) {
            Ok(rd) => rd,
            Err(_) => return Ok(0), // nothing has been offloaded yet
        };
        let mut removed = 0usize;
        for entry in sessions.flatten() {
            let dir = entry.path();
            if !dir.starts_with(&self.root) || !dir.is_dir() {
                continue;
            }
            let Ok(files) = std::fs::read_dir(&dir) else {
                continue;
            };
            for f in files.flatten() {
                let path = f.path();
                if path.extension().and_then(|e| e.to_str()) != Some("txt") {
                    continue;
                }
                let Ok(modified) = f.metadata().and_then(|m| m.modified()) else {
                    continue;
                };
                let Ok(since_epoch) = modified.duration_since(std::time::UNIX_EPOCH) else {
                    continue;
                };
                if (since_epoch.as_millis() as i64) < cutoff && std::fs::remove_file(&path).is_ok()
                {
                    removed += 1;
                }
            }
            let empty = std::fs::read_dir(&dir)
                .map(|mut it| it.next().is_none())
                .unwrap_or(false);
            if empty {
                let _ = std::fs::remove_dir(&dir);
            }
        }
        Ok(removed)
    }

    /// Pages `limit` characters starting at `offset`. Returns the chunk and
    /// the total character count so the caller can report `has_more`.
    pub fn read(
        &self,
        session_id: &str,
        id: &str,
        offset: usize,
        limit: usize,
    ) -> Result<(String, usize), String> {
        let path = self.artifact_path(session_id, id)?;
        let full = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
        let total = full.chars().count();
        let start = offset.min(total);
        let take = limit.max(1).min(total - start);
        Ok((full.chars().skip(start).take(take).collect(), total))
    }
}

fn count_txt_files(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .filter(|f| f.path().extension().and_then(|e| e.to_str()) == Some("txt"))
                .count()
        })
        .unwrap_or(0)
}

/// Keeps only `[A-Za-z0-9_-]`; everything else becomes `_`. This is the
/// path-traversal guard: `..`, separators and drive colons cannot survive.
fn sanitize_component(raw: &str) -> String {
    let mut out: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() {
        out.push('_');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, ArtifactStore) {
        let dir = tempfile::tempdir().unwrap();
        let s = ArtifactStore::with_root(dir.path().join("artifacts"));
        (dir, s)
    }

    #[test]
    fn put_then_read_pages_the_content() {
        let (_d, s) = store();
        let body = "abcdefghij".repeat(10); // 100 chars
        let id = s.put("s1", "call-1", &body).unwrap();
        assert_eq!(id, "call-1");
        let (chunk, total) = s.read("s1", "call-1", 10, 20).unwrap();
        assert_eq!(total, 100);
        assert_eq!(chunk, body.chars().skip(10).take(20).collect::<String>());
        let (tail, _) = s.read("s1", "call-1", 95, 20).unwrap();
        assert_eq!(tail.chars().count(), 5, "clamped to the end");
    }

    #[test]
    fn path_traversal_is_neutralized() {
        let (_d, s) = store();
        let id = s.put("../../evil", "../escape", "x").unwrap();
        assert_eq!(id, "___escape");
        // The file must stay under the store root.
        let written = s.read("../../evil", "../escape", 0, 10).unwrap();
        assert_eq!(written.0, "x");
        assert!(s.root().is_dir());
    }

    #[test]
    fn missing_artifact_is_an_error() {
        let (_d, s) = store();
        assert!(!s.exists("s1", "nope"));
        assert!(s.read("s1", "nope", 0, 10).is_err());
    }

    #[test]
    fn gc_removes_expired_files_and_keeps_fresh_ones() {
        let (_d, s) = store();
        s.put("s1", "old", "x").unwrap();
        s.put("s1", "fresh", "y").unwrap();
        let old_path = s.root().join("s1").join("old.txt");
        let backdated = std::time::SystemTime::now() - std::time::Duration::from_secs(10 * 86_400);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&old_path)
            .unwrap()
            .set_modified(backdated)
            .unwrap();

        let removed = s.gc(86_400_000).unwrap(); // 1 day
        assert_eq!(removed, 1);
        assert!(!s.exists("s1", "old"));
        assert!(s.exists("s1", "fresh"));
    }

    #[test]
    fn clear_session_removes_only_that_session() {
        let (_d, s) = store();
        s.put("s1", "a", "x").unwrap();
        s.put("s2", "b", "y").unwrap();
        assert_eq!(s.clear_session("s1").unwrap(), 1);
        assert!(!s.exists("s1", "a"));
        assert!(s.exists("s2", "b"));
    }

    #[test]
    fn beside_db_puts_the_store_next_to_the_database() {
        let s = ArtifactStore::beside_db("/tmp/nuomi/app.db");
        assert_eq!(s.root(), Path::new("/tmp/nuomi/.nuomi/artifacts"));
    }
}
