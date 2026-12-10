//! Per-session steering queue for group-chat / team turns (ADR-0047 P2).
//!
//! A team run has no LoopEngine step loop, so `steerSession` cannot use the
//! single-role steering handle. The shell registers a queue for the session
//! before dispatch and pushes interjections into it; `GroupChatExecutor`
//! drains it at the top of every round and folds the text into the discussion
//! context, so the next speaker sees it.
//!
//! Global (process-wide) on purpose: the executor is constructed deep inside
//! `run_team` from a `TeamRunInput` that many tests build by hand; threading a
//! queue through every constructor would be a much larger change than this
//! feature warrants. Mirrors `authorization::global_hub` (same trade-off).

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};

pub type SteeringQueue = Arc<Mutex<VecDeque<String>>>;

fn hub() -> &'static Mutex<HashMap<String, SteeringQueue>> {
    static HUB: OnceLock<Mutex<HashMap<String, SteeringQueue>>> = OnceLock::new();
    HUB.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Registers (or reuses) the steering queue of a session and returns it.
pub fn register(session_id: &str) -> SteeringQueue {
    let mut map = lock(hub());
    map.entry(session_id.to_string())
        .or_insert_with(|| Arc::new(Mutex::new(VecDeque::new())))
        .clone()
}

/// Drops the queue; called when the team run finishes.
pub fn deregister(session_id: &str) {
    lock(hub()).remove(session_id);
}

/// Pushes one interjection. Returns false when no team turn is registered
/// (the caller then degrades to the message queue).
pub fn push(session_id: &str, text: impl Into<String>) -> bool {
    let queue = {
        let map = lock(hub());
        map.get(session_id).cloned()
    };
    match queue {
        Some(queue) => {
            lock(&queue).push_back(text.into());
            true
        }
        None => false,
    }
}

/// Drains everything queued so far (round boundary).
pub fn drain(session_id: &str) -> Vec<String> {
    let queue = {
        let map = lock(hub());
        map.get(session_id).cloned()
    };
    match queue {
        Some(queue) => lock(&queue).drain(..).collect(),
        None => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_drain_and_deregister() {
        let q = register("grp-1");
        assert!(push("grp-1", "换方向"));
        assert!(push("grp-1", "再补一句"));
        assert_eq!(drain("grp-1"), vec!["换方向", "再补一句"]);
        assert!(drain("grp-1").is_empty());

        deregister("grp-1");
        assert!(!push("grp-1", "late"));
        assert!(drain("grp-1").is_empty());
        drop(q);
    }

    #[test]
    fn sessions_are_isolated() {
        register("a");
        register("b");
        assert!(push("a", "only-a"));
        assert!(drain("b").is_empty());
        assert_eq!(drain("a"), vec!["only-a"]);
        deregister("a");
        deregister("b");
    }
}
