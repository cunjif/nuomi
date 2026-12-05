//! Non-blocking delegation broker (codeg delegation/broker pattern, research:
//! `docs/research/codeg.md` §2 "非阻塞委托 Broker").
//!
//! - [`DelegationBroker::start`] returns a task id immediately and runs the
//!   task in a background `tokio::spawn`; the parent loop is never blocked.
//! - [`DelegationBroker::wait`] long-polls on a `watch` channel and is woken
//!   on completion — no busy polling.
//! - [`DelegationBroker::cancel`] cancels all descendants recursively
//!   (children first), then the task itself; already-terminal tasks are
//!   untouched.
//! - Completion and cancellation race under one map lock: first writer wins
//!   and terminal states are never overwritten (a late cancel arriving after
//!   completion is a no-op; a late completion after cancel is discarded).

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::{mpsc, watch, Mutex};

use crate::domain::new_id;

/// Identifier of a delegation task (project-wide uuid-v7 string ids).
pub type TaskId = String;

/// Buffered progress events per running task before the receiver is taken.
const EVENT_BUFFER: usize = 64;

/// Structured handoff from a parent agent to a child (ADR-0043 P2,
/// research doc §5.8 / §6.5): the six fields a child needs to start work
/// without inheriting the parent's full transcript.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffEnvelope {
    /// What the child must accomplish.
    pub objective: String,
    /// Hard constraints that must not be violated.
    #[serde(default)]
    pub constraints: Vec<String>,
    /// Decisions already settled by the parent (do not reopen them).
    #[serde(default)]
    pub decisions: Vec<String>,
    /// File paths / URLs / artifact handles the child may need.
    #[serde(default)]
    pub artifacts: Vec<String>,
    /// Questions the child is expected to answer.
    #[serde(default)]
    pub open_questions: Vec<String>,
    /// Where this child came from — the audit trail back to the parent run.
    #[serde(default)]
    pub provenance: Option<HandoffProvenance>,
    /// How the child should shape its reply.
    #[serde(default)]
    pub return_format: ReturnFormat,
    /// Independent cache lineage for this child (ADR-0043: parallel children
    /// must not share a prompt-cache bucket).
    #[serde(default)]
    pub cache_scope: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffProvenance {
    #[serde(default)]
    pub run_id: String,
    #[serde(default)]
    pub parent_task: Option<TaskId>,
    #[serde(default)]
    pub session_id: Option<String>,
}

/// Hard cap on what a child may hand back (research doc §5.8 rule 4:
/// the 1–2K-token summary is a constraint, not a suggestion).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReturnFormat {
    pub max_tokens: usize,
    pub must_include: Vec<String>,
}

impl Default for ReturnFormat {
    fn default() -> Self {
        Self {
            max_tokens: 1_500,
            must_include: vec![
                "findings".into(),
                "evidence".into(),
                "open_questions".into(),
            ],
        }
    }
}

impl HandoffEnvelope {
    pub fn new(objective: impl Into<String>) -> Self {
        Self {
            objective: objective.into(),
            ..Self::default()
        }
    }

    /// Per-child lineage root: `{run}:g0:{child_id}`. Fresh generation 0,
    /// scoped by child id so fan-out siblings never collide.
    pub fn child_lineage(&self, run_id: &str, child_id: &str) -> String {
        format!("{run_id}:g0:{child_id}")
    }

    /// Renders the envelope as the child's context prefix, truncated to
    /// `budget_tokens` (chars/4 ruler, matching the rest of the pipeline).
    pub fn render(&self, budget_tokens: usize) -> String {
        let mut out = String::new();
        out.push_str("[handoff]\n");
        out.push_str(&format!("objective: {}\n", self.objective));
        push_list(&mut out, "constraints", &self.constraints);
        push_list(&mut out, "decisions", &self.decisions);
        push_list(&mut out, "artifacts", &self.artifacts);
        push_list(&mut out, "open_questions", &self.open_questions);
        if let Some(p) = &self.provenance {
            out.push_str(&format!(
                "provenance: run={} parent={} session={}\n",
                p.run_id,
                p.parent_task.as_deref().unwrap_or("-"),
                p.session_id.as_deref().unwrap_or("-")
            ));
        }
        out.push_str(&format!(
            "return_format: max_tokens={} must_include=[{}]\n",
            self.return_format.max_tokens,
            self.return_format.must_include.join(", ")
        ));
        if let Some(scope) = &self.cache_scope {
            out.push_str(&format!("cache_scope: {scope}\n"));
        }
        truncate_chars(&out, budget_tokens * 4)
    }
}

fn push_list(out: &mut String, name: &str, items: &[String]) {
    if items.is_empty() {
        return;
    }
    out.push_str(&format!("{name}:\n"));
    for item in items {
        out.push_str(&format!("- {item}\n"));
    }
}

/// What a parent may see from a child: structured conclusions and pointers,
/// never the child's full transcript (research doc §6.5).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DistilledResult {
    #[serde(default)]
    pub findings: Vec<String>,
    /// Evidence / citation refs or handles.
    #[serde(default)]
    pub evidence: Vec<String>,
    #[serde(default)]
    pub decisions: Vec<String>,
    #[serde(default)]
    pub open_questions: Vec<String>,
    /// Artifact handles only — the bytes stay in the store.
    #[serde(default)]
    pub artifacts: Vec<String>,
}

impl DistilledResult {
    /// Enforces the child's return budget: drop the tails of every list
    /// until the rendered form fits `max_tokens`.
    pub fn clamp(&mut self, max_tokens: usize) {
        let limit = max_tokens.saturating_mul(4);
        for list in [
            &mut self.findings,
            &mut self.evidence,
            &mut self.decisions,
            &mut self.open_questions,
            &mut self.artifacts,
        ] {
            for item in list.iter_mut() {
                *item = truncate_chars(item, 400);
            }
        }
        // Drop from the end of whichever list still has more than one item
        // until the rendered form fits. Two passes keep the borrow disjoint.
        while render_len(self) > limit {
            let mut popped = false;
            for list in [
                &mut self.findings,
                &mut self.evidence,
                &mut self.decisions,
                &mut self.open_questions,
                &mut self.artifacts,
            ] {
                if list.len() > 1 {
                    list.pop();
                    popped = true;
                    break;
                }
            }
            if !popped {
                break;
            }
        }
    }

    /// Stable structured text for the parent prompt.
    pub fn render(&self) -> String {
        let mut out = String::from("[child result]\n");
        push_list(&mut out, "findings", &self.findings);
        push_list(&mut out, "evidence", &self.evidence);
        push_list(&mut out, "decisions", &self.decisions);
        push_list(&mut out, "open_questions", &self.open_questions);
        push_list(&mut out, "artifacts", &self.artifacts);
        out
    }
}

fn render_len(r: &DistilledResult) -> usize {
    r.render().chars().count()
}

/// Turns a child's raw output into a bounded structured result. JSON that
/// already matches [`DistilledResult`] passes through; otherwise paragraphs
/// become findings (never the raw transcript as one blob).
pub fn distill(raw: &str, format: &ReturnFormat) -> DistilledResult {
    if let Ok(mut parsed) = serde_json::from_str::<DistilledResult>(raw) {
        parsed.clamp(format.max_tokens);
        return parsed;
    }
    let mut result = DistilledResult {
        findings: raw
            .split("\n\n")
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(|p| truncate_chars(p, 400))
            .collect(),
        ..DistilledResult::default()
    };
    result.clamp(format.max_tokens);
    result
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let cut: String = s.chars().take(max).collect();
    format!("{cut}…")
}

/// Work handed to a [`DelegateExecutor`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DelegationTask {
    pub title: String,
    pub payload: serde_json::Value,
    /// Structured handoff; `None` keeps the legacy payload-only shape.
    #[serde(default)]
    pub envelope: Option<HandoffEnvelope>,
}

/// Final result of a successful delegation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DelegationOutcome {
    pub summary: String,
    pub output: serde_json::Value,
    /// Structured distillation for the parent; `None` = legacy raw output.
    #[serde(default)]
    pub distilled: Option<DistilledResult>,
}

/// Progress events streamed by an executor while its task runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DelegationEvent {
    Log(String),
}

/// Actual execution body injected by the caller (CLI adapters, providers,
/// test fakes). The broker never blocks on it: it runs behind a `tokio::spawn`
/// and is dropped if the task is cancelled first.
#[async_trait]
pub trait DelegateExecutor: Send + Sync + 'static {
    async fn execute(
        &self,
        task: DelegationTask,
        events: mpsc::Sender<DelegationEvent>,
    ) -> Result<DelegationOutcome, DelegationError>;
}

/// Lifecycle states of a delegation task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum TaskStatus {
    Pending,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

impl TaskStatus {
    /// Terminal states keep their result record forever.
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            TaskStatus::Succeeded | TaskStatus::Failed | TaskStatus::Cancelled
        )
    }

    /// Canonical log/IPC text form (`snake_case`).
    pub fn as_str(self) -> &'static str {
        match self {
            TaskStatus::Pending => "pending",
            TaskStatus::Running => "running",
            TaskStatus::Succeeded => "succeeded",
            TaskStatus::Failed => "failed",
            TaskStatus::Cancelled => "cancelled",
        }
    }
}

impl std::fmt::Display for TaskStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Errors produced by the delegation broker and its executors.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DelegationError {
    #[error(
        "delegation depth limit exceeded: ancestor chain {chain} + 1 exceeds max depth {max_depth}"
    )]
    DepthLimitExceeded { chain: u32, max_depth: u32 },

    #[error("unknown delegation task: {0}")]
    UnknownTask(String),

    #[error("delegation task cancelled")]
    Cancelled,

    #[error("delegation executor failed: {0}")]
    Executor(String),
}

struct TaskEntry {
    parent: Option<TaskId>,
    children: Vec<TaskId>,
    /// Live status mirror; `wait` and the spawned wrapper subscribe to it.
    status: watch::Sender<TaskStatus>,
    /// Kept alive so the channel is never closed: `watch::Sender::send`
    /// neither stores nor notifies once every receiver is dropped, which
    /// would lose a cancel racing the task's first poll.
    status_rx: watch::Receiver<TaskStatus>,
    /// Completion cache, written exactly once when the task reaches a
    /// terminal state (first writer wins the cancel/complete race).
    result: Option<Result<DelegationOutcome, DelegationError>>,
    /// Progress stream, handed out once via [`DelegationBroker::take_events`].
    events: Option<mpsc::Receiver<DelegationEvent>>,
}

struct Inner {
    executor: Arc<dyn DelegateExecutor>,
    max_depth: u32,
    tasks: Mutex<HashMap<TaskId, TaskEntry>>,
    db_path: Option<std::path::PathBuf>,
}

/// Broker for background delegation tasks with depth-limited nesting,
/// long-poll waiting and cascading cancellation.
#[derive(Clone)]
pub struct DelegationBroker {
    inner: Arc<Inner>,
}

impl DelegationBroker {
    pub fn new(executor: Arc<dyn DelegateExecutor>, max_depth: u32) -> Self {
        Self {
            inner: Arc::new(Inner {
                executor,
                max_depth,
                tasks: Mutex::new(HashMap::new()),
                db_path: None,
            }),
        }
    }

    pub fn with_db_path(
        executor: Arc<dyn DelegateExecutor>,
        max_depth: u32,
        db_path: std::path::PathBuf,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                executor,
                max_depth,
                tasks: Mutex::new(HashMap::new()),
                db_path: Some(db_path),
            }),
        }
    }

    pub fn max_depth(&self) -> u32 {
        self.inner.max_depth
    }

    /// Spawns `task` in the background and returns its id immediately.
    ///
    /// When `parent` is set, the ancestor chain is validated first: if
    /// `chain + 1 > max_depth` the delegation is rejected (codeg default
    /// `max_depth = 1`, i.e. a delegated task may not delegate further).
    pub async fn start(
        &self,
        parent: Option<TaskId>,
        mut task: DelegationTask,
    ) -> Result<TaskId, DelegationError> {
        let task_id: TaskId = new_id();
        // ADR-0043 P2: give every child its own prompt-cache lineage so
        // fan-out siblings never share a cache bucket. The executor reads it
        // from the envelope; a caller-provided scope always wins.
        if let Some(env) = task.envelope.as_mut() {
            if env.cache_scope.is_none() {
                let run_id = env
                    .provenance
                    .as_ref()
                    .map(|p| p.run_id.clone())
                    .filter(|r| !r.is_empty())
                    .unwrap_or_else(|| "run".to_string());
                env.cache_scope = Some(env.child_lineage(&run_id, &task_id));
            }
        }
        let mut tasks = self.inner.tasks.lock().await;
        if let Some(parent_id) = &parent {
            let chain = Self::ancestor_chain(&tasks, parent_id)?;
            if chain + 1 > self.inner.max_depth {
                return Err(DelegationError::DepthLimitExceeded {
                    chain,
                    max_depth: self.inner.max_depth,
                });
            }
            if let Some(parent_entry) = tasks.get_mut(parent_id) {
                parent_entry.children.push(task_id.clone());
            }
        }
        let (status, status_rx) = watch::channel(TaskStatus::Pending);
        let (events_tx, events_rx) = mpsc::channel(EVENT_BUFFER);
        tasks.insert(
            task_id.clone(),
            TaskEntry {
                parent: parent.clone(),
                children: Vec::new(),
                status,
                status_rx,
                result: None,
                events: Some(events_rx),
            },
        );
        drop(tasks);
        tokio::spawn(Self::run(
            self.inner.clone(),
            task_id.clone(),
            task,
            events_tx,
        ));
        Ok(task_id)
    }

    /// Length of the ancestor chain above `parent` (parent itself included).
    fn ancestor_chain(
        tasks: &HashMap<TaskId, TaskEntry>,
        parent: &TaskId,
    ) -> Result<u32, DelegationError> {
        let mut chain = 0u32;
        let mut cursor = Some(parent.clone());
        while let Some(id) = cursor {
            let entry = tasks
                .get(&id)
                .ok_or_else(|| DelegationError::UnknownTask(id.clone()))?;
            chain += 1;
            cursor = entry.parent.clone();
        }
        Ok(chain)
    }

    /// Background body: runs the executor, racing its future against the
    /// cancellation signal carried by the task's own status watch.
    async fn run(
        inner: Arc<Inner>,
        task_id: TaskId,
        task: DelegationTask,
        events_tx: mpsc::Sender<DelegationEvent>,
    ) {
        let mut rx = {
            let tasks = inner.tasks.lock().await;
            match tasks.get(&task_id) {
                Some(entry) => {
                    // Cancelled before the task got its first poll: never run.
                    if entry.status.borrow().is_terminal() {
                        return;
                    }
                    let _ = entry.status.send(TaskStatus::Running);
                    entry.status.subscribe()
                }
                None => return,
            }
        };
        let executor = inner.executor.clone();
        tokio::select! {
            outcome = executor.execute(task, events_tx) => {
                Self::finish(&inner, &task_id, outcome).await;
            }
            _ = wait_for_cancelled(&mut rx) => {
                // `cancel` already recorded the terminal Cancelled state;
                // dropping the executor future here is the interruption.
            }
        }
    }

    /// Records the completion; a no-op when cancellation won the race.
    async fn finish(
        inner: &Inner,
        task_id: &TaskId,
        outcome: Result<DelegationOutcome, DelegationError>,
    ) {
        let mut tasks = inner.tasks.lock().await;
        let Some(entry) = tasks.get_mut(task_id) else {
            return;
        };
        if entry.status.borrow().is_terminal() {
            return;
        }
        let status = if outcome.is_ok() {
            TaskStatus::Succeeded
        } else {
            TaskStatus::Failed
        };
        let _ = entry.status.send(status);
        if let Some(db_path) = &inner.db_path {
            if let Ok(outcome_ref) = &outcome {
                persist_subagent_result(db_path, task_id, outcome_ref);
            }
        }
        entry.result = Some(outcome);
    }

    /// Long-polls until the task reaches a terminal state; woken by the
    /// status watch, never busy-polling. Returns the completion cache.
    pub async fn wait(&self, task_id: &TaskId) -> Result<DelegationOutcome, DelegationError> {
        let mut rx = {
            let tasks = self.inner.tasks.lock().await;
            tasks
                .get(task_id)
                .ok_or_else(|| DelegationError::UnknownTask(task_id.clone()))?
                .status
                .subscribe()
        };
        rx.wait_for(|s| s.is_terminal()).await.map_err(|_| {
            DelegationError::Executor("broker dropped before completion".to_string())
        })?;
        let tasks = self.inner.tasks.lock().await;
        match tasks.get(task_id).and_then(|e| e.result.clone()) {
            Some(result) => result,
            None => Err(DelegationError::Executor(
                "terminal task missing completion record".to_string(),
            )),
        }
    }

    /// Current lifecycle state; `Err(UnknownTask)` for unknown ids.
    pub async fn status(&self, task_id: &TaskId) -> Result<TaskStatus, DelegationError> {
        let tasks = self.inner.tasks.lock().await;
        tasks
            .get(task_id)
            .map(|e| *e.status_rx.borrow())
            .ok_or_else(|| DelegationError::UnknownTask(task_id.clone()))
    }

    /// Cancels the task and, recursively, all of its descendants — children
    /// first, then the task itself. Already-terminal tasks are untouched, so
    /// a late cancel never overrides a completed child.
    pub async fn cancel(&self, task_id: &TaskId) -> Result<(), DelegationError> {
        let mut tasks = self.inner.tasks.lock().await;
        if !tasks.contains_key(task_id) {
            return Err(DelegationError::UnknownTask(task_id.clone()));
        }
        let mut order = Vec::new();
        collect_descendants_postorder(&tasks, task_id, &mut order);
        for id in order {
            let Some(entry) = tasks.get_mut(&id) else {
                continue;
            };
            if entry.status.borrow().is_terminal() {
                continue;
            }
            let _ = entry.status.send(TaskStatus::Cancelled);
            entry.result = Some(Err(DelegationError::Cancelled));
        }
        Ok(())
    }

    /// Hands out the task's progress stream receiver (once).
    pub async fn take_events(&self, task_id: &TaskId) -> Option<mpsc::Receiver<DelegationEvent>> {
        let mut tasks = self.inner.tasks.lock().await;
        tasks.get_mut(task_id).and_then(|e| e.events.take())
    }
}

/// Descendants of `root` in post-order (deepest children first, `root` last),
/// matching the cancel order "descendants, then self".
fn collect_descendants_postorder(
    tasks: &HashMap<TaskId, TaskEntry>,
    root: &TaskId,
    out: &mut Vec<TaskId>,
) {
    if let Some(entry) = tasks.get(root) {
        for child in &entry.children {
            collect_descendants_postorder(tasks, child, out);
        }
        out.push(root.clone());
    }
}

/// Resolves as soon as the watched status is `Cancelled`.
async fn wait_for_cancelled(rx: &mut watch::Receiver<TaskStatus>) {
    loop {
        if *rx.borrow_and_update() == TaskStatus::Cancelled {
            return;
        }
        if rx.changed().await.is_err() {
            // Broker dropped; nothing will ever cancel this task again.
            return;
        }
    }
}

fn persist_subagent_result(db_path: &std::path::Path, task_id: &str, outcome: &DelegationOutcome) {
    use crate::services::product_dir::{
        default_ttl_ms, ensure_parent, product_path, Producer, ProducerModule, ProductKind,
    };
    use crate::store::repos;
    use crate::store::{migrations, Db};

    let db = match Db::open(&db_path.to_string_lossy()) {
        Ok(db) => db,
        Err(e) => {
            tracing::warn!(error = %e, "persist_subagent_result: db open failed");
            return;
        }
    };
    if let Err(e) = migrations::run(&db.0) {
        tracing::warn!(error = %e, "persist_subagent_result: migrations failed");
        return;
    }
    let ws = match repos::workspaces::find_active(&db.0) {
        Ok(Some(ws)) => ws,
        _ => {
            tracing::warn!("persist_subagent_result: no active workspace");
            return;
        }
    };
    let root = std::path::PathBuf::from(&ws.root_path);
    let producer = Producer::new(ProducerModule::Steward, task_id);
    let path = product_path(
        &root,
        ProductKind::SubagentResult,
        &producer,
        &format!("{task_id}.json"),
    );

    let payload = match serde_json::to_string(outcome) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(error = %e, "persist_subagent_result: serialize failed");
            return;
        }
    };

    if let Err(e) = ensure_parent(&path) {
        tracing::warn!(error = %e, "persist_subagent_result: create parent failed");
        return;
    }
    if let Err(e) = std::fs::write(&path, &payload) {
        tracing::warn!(error = %e, "persist_subagent_result: write failed");
        return;
    }

    let now = crate::domain::now_ms();
    let ttl = default_ttl_ms(ProductKind::SubagentResult);
    let size = payload.len() as i64;

    if let Err(e) = repos::product_registry::insert(
        &db.0,
        &repos::product_registry::InsertParams {
            kind: ProductKind::SubagentResult,
            producer,
            workspace_id: Some(ws.id),
            session_id: None,
            run_id: None,
            key: task_id.to_string(),
            abs_path: path.to_string_lossy().to_string(),
            size_bytes: size,
            sha256: None,
            created_at: now,
            expires_at: ttl.map(|t| now + t),
            metadata: Some(serde_json::json!({ "summary": outcome.summary })),
        },
    ) {
        tracing::warn!(error = %e, "persist_subagent_result: registry insert failed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap as TestMap;

    /// Fake executor gated by per-title [`tokio::sync::Notify`] handles so
    /// tests control completion timing without real sleeping. A task whose
    /// title has no gate completes immediately; payload `"fail": true` makes
    /// it fail.
    struct GatedExecutor {
        gates: TestMap<String, Arc<tokio::sync::Notify>>,
    }

    impl GatedExecutor {
        fn gated(titles: &[&str]) -> Arc<Self> {
            Arc::new(Self {
                gates: titles
                    .iter()
                    .map(|t| ((*t).to_string(), Arc::new(tokio::sync::Notify::new())))
                    .collect(),
            })
        }

        fn release(&self, title: &str) {
            if let Some(gate) = self.gates.get(title) {
                gate.notify_one();
            }
        }
    }

    #[async_trait]
    impl DelegateExecutor for GatedExecutor {
        async fn execute(
            &self,
            task: DelegationTask,
            events: mpsc::Sender<DelegationEvent>,
        ) -> Result<DelegationOutcome, DelegationError> {
            let _ = events
                .send(DelegationEvent::Log("working".to_string()))
                .await;
            if let Some(gate) = self.gates.get(&task.title) {
                gate.notified().await;
            }
            let fail = task
                .payload
                .get("fail")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            if fail {
                return Err(DelegationError::Executor("boom".to_string()));
            }
            Ok(DelegationOutcome {
                summary: "landed".to_string(),
                output: serde_json::json!({ "ok": true }),
                distilled: None,
            })
        }
    }

    fn broker(titles: &[&str], max_depth: u32) -> (DelegationBroker, Arc<GatedExecutor>) {
        let executor = GatedExecutor::gated(titles);
        (DelegationBroker::new(executor.clone(), max_depth), executor)
    }

    fn task(title: &str, fail: bool) -> DelegationTask {
        DelegationTask {
            title: title.to_string(),
            payload: serde_json::json!({ "fail": fail }),
            envelope: None,
        }
    }

    #[tokio::test]
    async fn start_returns_immediately_and_long_poll_wakes_on_completion() {
        let (b, ex) = broker(&["root"], 1);
        let id = b.start(None, task("root", false)).await.unwrap();
        // start returned while the executor is still parked on its gate
        let status = b.status(&id).await.unwrap();
        assert!(matches!(status, TaskStatus::Pending | TaskStatus::Running));
        // long-poll is woken by the watch when the executor completes
        let waiter = {
            let b = b.clone();
            let id = id.clone();
            tokio::spawn(async move { b.wait(&id).await })
        };
        ex.release("root");
        let outcome = waiter.await.unwrap().unwrap();
        assert_eq!(outcome.summary, "landed");
        assert_eq!(b.status(&id).await.unwrap(), TaskStatus::Succeeded);
    }

    #[tokio::test]
    async fn depth_limit_rejects_over_nested_delegation() {
        let (b, _ex) = broker(&[], 2);
        let root = b.start(None, task("root", false)).await.unwrap();
        let child = b
            .start(Some(root.clone()), task("child", false))
            .await
            .unwrap();
        // chain 2 + 1 > 2 → rejected
        let err = b
            .start(Some(child.clone()), task("grandchild", false))
            .await
            .unwrap_err();
        assert_eq!(
            err,
            DelegationError::DepthLimitExceeded {
                chain: 2,
                max_depth: 2
            }
        );
        // unknown parent is rejected too
        assert!(matches!(
            b.start(Some("missing".to_string()), task("x", false)).await,
            Err(DelegationError::UnknownTask(_))
        ));
    }

    #[tokio::test]
    async fn cancel_cascades_to_grandchildren() {
        let (b, _ex) = broker(&["root", "child", "grandchild"], 3);
        let root = b.start(None, task("root", false)).await.unwrap();
        let child = b
            .start(Some(root.clone()), task("child", false))
            .await
            .unwrap();
        let grandchild = b
            .start(Some(child.clone()), task("grandchild", false))
            .await
            .unwrap();
        b.cancel(&root).await.unwrap();
        for id in [&root, &child, &grandchild] {
            assert_eq!(b.status(id).await.unwrap(), TaskStatus::Cancelled);
            assert_eq!(b.wait(id).await.unwrap_err(), DelegationError::Cancelled);
        }
    }

    #[tokio::test]
    async fn cancel_spares_completed_children() {
        // only root and grandchild are gated; child completes immediately
        let (b, _ex) = broker(&["root", "grandchild"], 3);
        let root = b.start(None, task("root", false)).await.unwrap();
        let child = b
            .start(Some(root.clone()), task("child", false))
            .await
            .unwrap();
        assert_eq!(b.wait(&child).await.unwrap().summary, "landed");
        let grandchild = b
            .start(Some(child.clone()), task("grandchild", false))
            .await
            .unwrap();
        b.cancel(&root).await.unwrap();
        assert_eq!(b.status(&root).await.unwrap(), TaskStatus::Cancelled);
        assert_eq!(b.status(&child).await.unwrap(), TaskStatus::Succeeded);
        assert_eq!(b.status(&grandchild).await.unwrap(), TaskStatus::Cancelled);
    }

    #[tokio::test]
    async fn late_cancel_does_not_override_completion() {
        let (b, _ex) = broker(&[], 1);
        let id = b.start(None, task("root", false)).await.unwrap();
        b.wait(&id).await.unwrap();
        b.cancel(&id).await.unwrap();
        assert_eq!(b.status(&id).await.unwrap(), TaskStatus::Succeeded);
        // the stored completion record is still readable
        assert_eq!(b.wait(&id).await.unwrap().summary, "landed");
    }

    #[tokio::test]
    async fn executor_failure_marks_task_failed() {
        let (b, _ex) = broker(&[], 1);
        let id = b.start(None, task("root", true)).await.unwrap();
        let err = b.wait(&id).await.unwrap_err();
        assert_eq!(err, DelegationError::Executor("boom".to_string()));
        assert_eq!(b.status(&id).await.unwrap(), TaskStatus::Failed);
    }

    #[tokio::test]
    async fn events_are_buffered_until_taken() {
        let (b, _ex) = broker(&[], 1);
        let id = b.start(None, task("root", false)).await.unwrap();
        b.wait(&id).await.unwrap();
        let mut rx = b.take_events(&id).await.unwrap();
        assert_eq!(
            rx.recv().await,
            Some(DelegationEvent::Log("working".to_string()))
        );
        // the receiver is handed out exactly once
        assert!(b.take_events(&id).await.is_none());
    }

    #[tokio::test]
    async fn unknown_task_errors_on_every_operation() {
        let (b, _ex) = broker(&[], 1);
        let id: TaskId = "missing".to_string();
        assert!(matches!(
            b.status(&id).await,
            Err(DelegationError::UnknownTask(_))
        ));
        assert!(matches!(
            b.wait(&id).await,
            Err(DelegationError::UnknownTask(_))
        ));
        assert!(matches!(
            b.cancel(&id).await,
            Err(DelegationError::UnknownTask(_))
        ));
    }

    // ---- ADR-0043 P2: structured handoff + distillation --------------

    #[test]
    fn envelope_renders_all_fields_and_an_isolated_child_lineage() {
        let mut env = HandoffEnvelope::new("audit the migration order");
        env.constraints = vec!["no schema edits".into()];
        env.decisions = vec!["use append-only migrations".into()];
        env.artifacts = vec!["migrations/0050.sql".into()];
        env.open_questions = vec!["does 0051 conflict?".into()];
        env.provenance = Some(HandoffProvenance {
            run_id: "run-1".into(),
            parent_task: Some("task-root".into()),
            session_id: Some("s1".into()),
        });
        env.cache_scope = Some(env.child_lineage("run-1", "child-7"));

        let text = env.render(1_000);
        for expected in [
            "objective: audit the migration order",
            "constraints",
            "no schema edits",
            "use append-only migrations",
            "migrations/0050.sql",
            "does 0051 conflict?",
            "run=run-1 parent=task-root session=s1",
            "cache_scope: run-1:g0:child-7",
        ] {
            assert!(text.contains(expected), "missing {expected}: {text}");
        }
        assert_eq!(env.child_lineage("run-1", "child-8"), "run-1:g0:child-8");
    }

    #[test]
    fn envelope_render_respects_the_token_budget() {
        let mut env = HandoffEnvelope::new("objective");
        env.constraints = (0..50).map(|i| format!("constraint {i}")).collect();
        let text = env.render(20); // 80 chars
        assert!(text.chars().count() <= 81, "{}", text.chars().count());
    }

    #[test]
    fn distill_passes_through_structured_json() {
        let raw = serde_json::json!({
            "findings": ["migration 0050 is last"],
            "evidence": ["migrations/0050_task_source_and_assignee.sql"],
            "open_questions": ["is 0051 free?"],
        })
        .to_string();
        let result = distill(&raw, &ReturnFormat::default());
        assert_eq!(result.findings, vec!["migration 0050 is last"]);
        assert_eq!(
            result.evidence,
            vec!["migrations/0050_task_source_and_assignee.sql"]
        );
        assert_eq!(result.open_questions, vec!["is 0051 free?"]);
    }

    #[tokio::test]
    async fn child_tasks_get_an_isolated_cache_scope() {
        struct Capturing {
            seen: tokio::sync::Mutex<Vec<DelegationTask>>,
        }
        #[async_trait]
        impl DelegateExecutor for Capturing {
            async fn execute(
                &self,
                task: DelegationTask,
                _events: mpsc::Sender<DelegationEvent>,
            ) -> Result<DelegationOutcome, DelegationError> {
                self.seen.lock().await.push(task);
                Ok(DelegationOutcome {
                    summary: "ok".into(),
                    output: serde_json::json!({}),
                    distilled: None,
                })
            }
        }

        let ex = Arc::new(Capturing {
            seen: tokio::sync::Mutex::new(Vec::new()),
        });
        let broker = DelegationBroker::new(ex.clone(), 1);
        let mut env = HandoffEnvelope::new("child work");
        env.provenance = Some(HandoffProvenance {
            run_id: "run-9".into(),
            parent_task: None,
            session_id: None,
        });
        let id = broker
            .start(
                None,
                DelegationTask {
                    title: "child".into(),
                    payload: serde_json::json!({}),
                    envelope: Some(env),
                },
            )
            .await
            .unwrap();
        broker.wait(&id).await.unwrap();

        let seen = ex.seen.lock().await;
        let scope = seen[0]
            .envelope
            .as_ref()
            .and_then(|e| e.cache_scope.clone())
            .expect("child scope filled");
        assert_eq!(scope, format!("run-9:g0:{id}"));
    }

    #[test]
    fn distill_bounds_plain_text_and_never_returns_the_raw_blob() {
        let raw = (0..40)
            .map(|i| format!("paragraph {i} {}", "x".repeat(200)))
            .collect::<Vec<_>>()
            .join("\n\n");
        let format = ReturnFormat {
            max_tokens: 400,
            ..ReturnFormat::default()
        };
        let result = distill(&raw, &format);
        assert!(result.findings.len() > 1);
        let rendered = result.render();
        assert!(
            rendered.chars().count() <= 400 * 4 + 64,
            "rendered {} chars",
            rendered.chars().count()
        );
        // Structured findings, never the original transcript as one blob.
        assert!(rendered.chars().count() < raw.chars().count());
    }
}
