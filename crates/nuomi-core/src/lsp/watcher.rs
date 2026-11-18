//! File watcher forwarding `workspace/didChangeWatchedFiles` (ADR-0032 R4-d).
//!
//! Servers that dynamically register `didChangeWatchedFiles` watchers (via
//! `client/registerCapability`, recorded since R1) expect to be told about
//! files created/changed/deleted outside the editor — generated code, logs,
//! manifests written by other tools. The watcher:
//! - recursively watches the workspace root with `notify`,
//! - matches every event path against the registered glob patterns
//!   (`globset`; LSP glob syntax `*`, `**`, `?` maps 1:1),
//! - debounces bursts (100ms window, one notification per burst) into a
//!   single `workspace/didChangeWatchedFiles` with deduped changes.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use globset::Glob;
use notify::Watcher;
use tokio::sync::mpsc;

use super::client::LspClient;
use super::uri;
use super::LspError;

/// Debounce window for coalescing filesystem bursts.
const DEBOUNCE_WINDOW: Duration = Duration::from_millis(100);

/// One LSP file change entry (numeric wire type: 1 created, 2 changed, 3 deleted).
#[derive(Debug, Clone, PartialEq)]
pub struct WatchedChange {
    pub uri: String,
    pub change_type: i32,
}

/// Extract watcher glob patterns from the recorded dynamic registrations.
/// `globPattern` may be a plain string or `{ glob: "..." }` (LSP 3.17 relative
/// pattern shape is treated by its `glob` field; baseUri-relative globs are
/// matched against the workspace root, which is what servers register).
pub fn watcher_globs(registrations: &[super::client::DynamicRegistration]) -> Vec<String> {
    let mut globs = Vec::new();
    for reg in registrations {
        if reg.method != "workspace/didChangeWatchedFiles" {
            continue;
        }
        let Some(watchers) = reg
            .register_options
            .get("watchers")
            .and_then(|w| w.as_array())
        else {
            continue;
        };
        for watcher in watchers {
            let pattern = watcher.get("globPattern").and_then(|g| {
                if let Some(s) = g.as_str() {
                    Some(s.to_string())
                } else {
                    g.get("glob").and_then(|g| g.as_str()).map(String::from)
                }
            });
            if let Some(pattern) = pattern {
                if !pattern.is_empty() && !globs.contains(&pattern) {
                    globs.push(pattern);
                }
            }
        }
    }
    globs
}

/// Compile LSP glob patterns to matchers. Patterns that fail to compile are
/// skipped with a debug log (a broken glob must not kill the watcher).
fn compile_globs(patterns: &[String]) -> Vec<globset::GlobMatcher> {
    patterns
        .iter()
        .filter_map(|p| match Glob::new(p) {
            Ok(g) => Some(g.compile_matcher()),
            Err(e) => {
                tracing::debug!(target: "nuomi::lsp", "uncompilable watcher glob `{p}`: {e}");
                None
            }
        })
        .collect()
}

fn to_change_type(kind: notify::EventKind) -> i32 {
    use notify::event::{CreateKind, DataChange, EventKind as K, ModifyKind, RemoveKind};
    match kind {
        K::Create(CreateKind::File | CreateKind::Folder | CreateKind::Any) => 1,
        K::Modify(
            ModifyKind::Data(DataChange::Any)
            | ModifyKind::Any
            | ModifyKind::Metadata(_)
            | ModifyKind::Name(_),
        ) => 2,
        K::Remove(RemoveKind::Any | RemoveKind::File | RemoveKind::Folder) => 3,
        _ => 2,
    }
}

/// Handle keeping the watcher alive. Dropping it stops the watcher and the
/// forwarding task.
pub struct WatcherHandle {
    _watcher: notify::RecommendedWatcher,
    forwarder: tokio::task::JoinHandle<()>,
    root: PathBuf,
}

impl WatcherHandle {
    /// The root this watcher is bound to (skip re-setup when unchanged).
    pub fn root(&self) -> &Path {
        &self.root
    }
}

/// Spawn a watcher for `root` filtered by `patterns`, forwarding coalesced
/// changes to `client` as `workspace/didChangeWatchedFiles`.
pub fn spawn(
    root: PathBuf,
    patterns: Vec<String>,
    client: Arc<LspClient>,
) -> Result<WatcherHandle, LspError> {
    let compiled = compile_globs(&patterns);
    if compiled.is_empty() {
        return Err(LspError::NotAvailable("no usable watcher globs".into()));
    }

    let (tx, mut rx) = mpsc::unbounded_channel::<WatchedChange>();

    let mut watcher =
        notify::recommended_watcher(move |res: Result<notify::Event, notify::Error>| {
            let Ok(event) = res else { return };
            let change_type = to_change_type(event.kind);
            for path in event.paths {
                let as_str = path.to_string_lossy().replace('\\', "/");
                if compiled.iter().any(|m| {
                    m.is_match(&as_str)
                        || m.is_match(
                            path.file_name()
                                .unwrap_or_default()
                                .to_string_lossy()
                                .as_ref(),
                        )
                }) {
                    if let Ok(uri) = uri::path_to_uri(&path) {
                        let _ = tx.send(WatchedChange { uri, change_type });
                    }
                }
            }
        })
        .map_err(|e| LspError::ProcessSpawn(format!("watcher setup failed: {e}")))?;

    watcher
        .watch(&root, notify::RecursiveMode::Recursive)
        .map_err(|e| LspError::ProcessSpawn(format!("watch `{}` failed: {e}", root.display())))?;

    let forwarder = tokio::spawn(async move {
        let mut pending: Vec<WatchedChange> = Vec::new();
        let mut dedup: std::collections::HashSet<(String, i32)> = std::collections::HashSet::new();
        loop {
            match tokio::time::timeout(DEBOUNCE_WINDOW, rx.recv()).await {
                Ok(Some(change)) => {
                    if dedup.insert((change.uri.clone(), change.change_type)) {
                        pending.push(change);
                    }
                }
                Ok(None) => break,
                Err(_elapsed) => {
                    // Window elapsed: flush the coalesced batch.
                    if !pending.is_empty() {
                        let changes: Vec<serde_json::Value> = pending
                            .drain(..)
                            .map(|c| serde_json::json!({ "uri": c.uri, "type": c.change_type }))
                            .collect();
                        dedup.clear();
                        if let Err(e) = client
                            .notify(
                                "workspace/didChangeWatchedFiles",
                                serde_json::json!({ "changes": changes }),
                            )
                            .await
                        {
                            tracing::debug!(target: "nuomi::lsp", "didChangeWatchedFiles forward failed: {e}");
                        }
                    }
                }
            }
        }
    });

    Ok(WatcherHandle {
        _watcher: watcher,
        forwarder,
        root,
    })
}

impl Drop for WatcherHandle {
    fn drop(&mut self) {
        self.forwarder.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reg(
        method: &str,
        register_options: serde_json::Value,
    ) -> super::super::client::DynamicRegistration {
        super::super::client::DynamicRegistration {
            id: "r1".into(),
            method: method.into(),
            register_options,
        }
    }

    #[test]
    fn globs_extracted_from_watchers() {
        let regs = vec![reg(
            "workspace/didChangeWatchedFiles",
            serde_json::json!({ "watchers": [
                { "globPattern": "**/*.rs" },
                { "globPattern": { "glob": "**/Cargo.toml" } },
            ] }),
        )];
        let globs = watcher_globs(&regs);
        assert_eq!(globs, vec!["**/*.rs", "**/Cargo.toml"]);
    }

    #[test]
    fn non_watched_registrations_ignored() {
        let regs = vec![reg(
            "workspace/didChangeConfiguration",
            serde_json::json!({}),
        )];
        assert!(watcher_globs(&regs).is_empty());
    }

    #[test]
    fn glob_compile_and_match() {
        let sets = compile_globs(&["**/*.rs".into(), "**/generated/**".into()]);
        assert!(sets.iter().any(|m| m.is_match("src/deep/mod.rs")));
        assert!(sets.iter().any(|m| m.is_match("target/generated/out.rs")));
        assert!(!sets.iter().any(|m| m.is_match("src/main.py")));
    }

    #[test]
    fn broken_glob_is_skipped_not_fatal() {
        let sets = compile_globs(&["[".into(), "**/*.py".into()]);
        assert_eq!(sets.len(), 1);
    }

    #[test]
    fn event_kind_maps_to_lsp_types() {
        use notify::event::{CreateKind, EventKind, ModifyKind, RemoveKind};
        assert_eq!(to_change_type(EventKind::Create(CreateKind::File)), 1);
        assert_eq!(to_change_type(EventKind::Modify(ModifyKind::Any)), 2);
        assert_eq!(to_change_type(EventKind::Remove(RemoveKind::File)), 3);
    }
}
