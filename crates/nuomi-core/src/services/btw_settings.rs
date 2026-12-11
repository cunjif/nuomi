//! BTW side-question settings (ADR-0047 D12).
//!
//! Every key is read best-effort: a missing, empty or malformed value falls
//! back to the documented default, so a hand-edited database can never stop
//! a side question from running. Keys are documented here instead of the
//! Settings UI (ADR-0023/0029 precedent for tuning knobs).

use std::sync::Arc;

use rusqlite::Connection;

use crate::store::repos;

/// Master switch. `0`/`false`/`off`/`no` disables BTW entirely.
pub const ENABLED_KEY: &str = "btw.enabled";
/// Snapshot budget in tokens (shared prefix + in-flight tail).
pub const MAX_SNAPSHOT_TOKENS_KEY: &str = "btw.max_snapshot_tokens";
/// Hard cap on agent-loop steps for one side question.
pub const MAX_STEPS_KEY: &str = "btw.max_steps";
/// Wall-clock budget for one side question (all steps + tool calls).
pub const TIMEOUT_MS_KEY: &str = "btw.timeout_ms";
/// JSON array of extra tool names to deny in addition to the built-in list.
pub const DENY_TOOLS_KEY: &str = "btw.deny_tools";

pub const DEFAULT_MAX_SNAPSHOT_TOKENS: usize = 131_072;
pub const DEFAULT_MAX_STEPS: usize = 12;
pub const DEFAULT_TIMEOUT_MS: u64 = 120_000;

/// Effective BTW configuration for one side question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BtwSettings {
    pub enabled: bool,
    pub max_snapshot_tokens: usize,
    pub max_steps: usize,
    pub timeout_ms: u64,
    /// Extra denied tool names (on top of the built-in deny list).
    pub deny_tools: Vec<String>,
}

impl Default for BtwSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            max_snapshot_tokens: DEFAULT_MAX_SNAPSHOT_TOKENS,
            max_steps: DEFAULT_MAX_STEPS,
            timeout_ms: DEFAULT_TIMEOUT_MS,
            deny_tools: Vec::new(),
        }
    }
}

impl BtwSettings {
    /// Reads the settings from an open connection (best-effort).
    pub fn load(conn: &Connection) -> Self {
        let defaults = Self::default();

        let enabled = repos::settings::get(conn, ENABLED_KEY)
            .ok()
            .flatten()
            .map(|v| parse_bool(&v, defaults.enabled))
            .unwrap_or(defaults.enabled);

        let max_snapshot_tokens = repos::settings::get(conn, MAX_SNAPSHOT_TOKENS_KEY)
            .ok()
            .flatten()
            .and_then(|v| parse_positive(&v))
            .unwrap_or(defaults.max_snapshot_tokens);

        let max_steps = repos::settings::get(conn, MAX_STEPS_KEY)
            .ok()
            .flatten()
            .and_then(|v| parse_positive(&v))
            .unwrap_or(defaults.max_steps);

        let timeout_ms = repos::settings::get(conn, TIMEOUT_MS_KEY)
            .ok()
            .flatten()
            .and_then(|v| parse_positive(&v).map(|n| n as u64))
            .unwrap_or(defaults.timeout_ms);

        let deny_tools = repos::settings::get(conn, DENY_TOOLS_KEY)
            .ok()
            .flatten()
            .map(|v| parse_tool_list(&v))
            .unwrap_or_default();

        Self {
            enabled,
            max_snapshot_tokens,
            max_steps,
            timeout_ms,
            deny_tools,
        }
    }

    /// Async variant for call sites that only hold the database path.
    pub async fn load_async(db_path: &Arc<str>) -> Self {
        let path = Arc::clone(db_path);
        tokio::task::spawn_blocking(move || match crate::store::Db::open(&path) {
            Ok(db) => Self::load(&db.0),
            Err(_) => Self::default(),
        })
        .await
        .unwrap_or_default()
    }
}

fn parse_bool(raw: &str, fallback: bool) -> bool {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => true,
        "0" | "false" | "off" | "no" => false,
        _ => fallback,
    }
}

fn parse_positive(raw: &str) -> Option<usize> {
    raw.trim().parse::<usize>().ok().filter(|n| *n > 0)
}

fn parse_tool_list(raw: &str) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(raw.trim())
        .map(|mut v| {
            for name in &mut v {
                *name = name.trim().to_string();
            }
            v.retain(|name| !name.is_empty());
            v
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{migrations, Db};

    fn seed() -> (tempfile::TempDir, Db) {
        let dir = tempfile::tempdir().unwrap();
        let db_path: Arc<str> = Arc::from(
            dir.path()
                .join("nuomi-test.db")
                .to_string_lossy()
                .to_string(),
        );
        let db = Db::open(&db_path).unwrap();
        migrations::run(&db.0).unwrap();
        (dir, db)
    }

    fn set(conn: &Connection, key: &str, value: &str) {
        repos::settings::set(conn, key, value).unwrap();
    }

    #[test]
    fn migration_seeds_the_documented_defaults() {
        let (_dir, db) = seed();
        let s = BtwSettings::load(&db.0);
        assert_eq!(s, BtwSettings::default());
        assert!(s.enabled);
        assert_eq!(s.max_snapshot_tokens, 131_072);
        assert_eq!(s.max_steps, 12);
        assert_eq!(s.timeout_ms, 120_000);
        assert!(s.deny_tools.is_empty());
    }

    #[test]
    fn explicit_values_win() {
        let (_dir, db) = seed();
        set(&db.0, ENABLED_KEY, "off");
        set(&db.0, MAX_SNAPSHOT_TOKENS_KEY, "4096");
        set(&db.0, MAX_STEPS_KEY, "3");
        set(&db.0, TIMEOUT_MS_KEY, "5000");
        set(
            &db.0,
            DENY_TOOLS_KEY,
            "[\"write_file\", \" \", \"delete_path\"]",
        );
        let s = BtwSettings::load(&db.0);
        assert!(!s.enabled);
        assert_eq!(s.max_snapshot_tokens, 4096);
        assert_eq!(s.max_steps, 3);
        assert_eq!(s.timeout_ms, 5000);
        assert_eq!(s.deny_tools, vec!["write_file", "delete_path"]);
    }

    #[test]
    fn malformed_values_fall_back_to_defaults() {
        let (_dir, db) = seed();
        set(&db.0, ENABLED_KEY, "maybe");
        set(&db.0, MAX_SNAPSHOT_TOKENS_KEY, "0");
        set(&db.0, MAX_STEPS_KEY, "many");
        set(&db.0, TIMEOUT_MS_KEY, "-1");
        set(&db.0, DENY_TOOLS_KEY, "not-json");
        assert_eq!(BtwSettings::load(&db.0), BtwSettings::default());
    }

    #[tokio::test]
    async fn async_loader_reads_the_same_values() {
        let (_dir, db) = seed();
        set(&db.0, MAX_STEPS_KEY, "7");
        let path: Arc<str> = Arc::from(db.0.path().expect("file-backed test db"));
        let s = BtwSettings::load_async(&path).await;
        assert_eq!(s.max_steps, 7);
    }
}
