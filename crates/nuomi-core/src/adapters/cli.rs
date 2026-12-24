//! External CLI agent adapter (SPEC: docs/specs/cli-agents-m1.md, task C3).
//!
//! Wraps an external CLI agent process ([`crate::domain::AgentProfile`],
//! adapter kind `cli`) behind the kernel-facing [`LlmProvider`] trait so it
//! can join Teams with zero orchestrator changes.
//!
//! Safety rules (SPEC D6):
//! - arguments are passed as an argv array, never through a shell;
//! - the executable must be on the caller-supplied allowlist (basename,
//!   case-insensitive comparison — Windows paths are case-insensitive);
//! - the child is spawned with `kill_on_drop(true)`, so cancelling or simply
//!   dropping the stream reaps the process;
//! - stderr only ever surfaces truncated inside error values — never logged.
//!
//! Prompt delivery (SPEC D5): each arg string containing `{prompt}` gets the
//! composed prompt substituted in place (still a single argv entry); when no
//! arg carries the placeholder, the prompt is written to stdin and the pipe
//! is closed.

use async_trait::async_trait;
use futures::stream::BoxStream;
use futures::StreamExt;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdout, Command};
use tokio::task::JoinHandle;

use crate::domain::{AgentProfile, CliFlavor};
use crate::providers::client::LlmProvider;
use crate::providers::types::{ChatRequest, ChatResponse, MessageRole, StreamEvent, Usage};
use crate::providers::ProviderError;

use super::traits::{AdapterCapabilities, BinaryResolver, EnvSanitizer, ResumableSession};
use super::AdapterError;

/// Upper bound for stderr excerpts embedded in error values.
const MAX_STDERR_CHARS: usize = 500;

/// Environment variables stripped from every CLI-agent child process
/// (parallel-code ENV_BLOCK_LIST approach). Spawn policy is full
/// inheritance, so the combined parent + profile environment is collected
/// first and then filtered through this deny list — the child never sees a
/// blocked variable, no matter whether it came from the parent process or
/// the profile's `env` object.
///
/// Each entry is an exact variable name, except entries ending in `*`,
/// which match by prefix.
pub const ENV_BLOCK_LIST: &[&str] = &[
    // Arbitrary shared-object preloading into the child via the dynamic
    // linker — instant code execution.
    "LD_PRELOAD",
    // Redirects shared-library resolution — library planting / code execution.
    "LD_LIBRARY_PATH",
    // macOS equivalent of LD_PRELOAD: injects a dylib into every child.
    "DYLD_INSERT_LIBRARIES",
    // macOS library search-path hijack, same class as LD_LIBRARY_PATH.
    "DYLD_LIBRARY_PATH",
    // Pairs with GIT_CONFIG_KEY_*: count-driven inline git config injection.
    // A hostile environment can thereby hijack git behavior (hooks,
    // credential helpers, fsmonitor) for every git call inside the child.
    "GIT_CONFIG_COUNT",
    // Wildcard prefix: per-key inline git config injection (see above).
    "GIT_CONFIG_KEY_*",
    // Node runtime flags — arbitrary code via --require / -e style preload.
    "NODE_OPTIONS",
    // Swaps Node's trust store — enables TLS CA MITM of outbound HTTPS.
    "NODE_EXTRA_CA_CERTS",
    // Python interactive-startup script — arbitrary code on REPL startup.
    "PYTHONSTARTUP",
    // Python module search path — import hijacking / code execution.
    "PYTHONPATH",
    // Ruby interpreter command-line injection via environment.
    "RUBYOPT",
    // Non-interactive bash sources this file — rc-file code injection.
    "BASH_ENV",
    // Interactive shells source $ENV — rc-file code injection.
    "ENV",
    // Alters shell `cd` resolution — execution / path redirection.
    "CDPATH",
    // Field-separator injection into every shell word splitting.
    "IFS",
    // Echoed under `set -x` tracing — command / output smuggling.
    "PS4",
];

/// True when `key` must be stripped from the child environment: exact match
/// against [`ENV_BLOCK_LIST`] (case-insensitive), or prefix match for
/// entries ending in `*`.
pub fn is_env_blocked(key: &str) -> bool {
    ENV_BLOCK_LIST.iter().any(|entry| {
        if let Some(prefix) = entry.strip_suffix('*') {
            key.starts_with(prefix)
        } else {
            key.eq_ignore_ascii_case(entry)
        }
    })
}

/// Builds the sanitized child environment: the parent environment overlaid
/// with the profile's `env` pairs, then filtered through
/// [`ENV_BLOCK_LIST`]. The result is a closed set — the caller must clear
/// the inherited environment before installing it.
fn sanitized_env<I>(parent: I, profile_env: &[(String, String)]) -> Vec<(String, String)>
where
    I: IntoIterator<Item = (String, String)>,
{
    let mut map: std::collections::HashMap<String, String> = parent
        .into_iter()
        .filter(|(key, _)| !is_env_blocked(key))
        .collect();
    // The profile cannot re-introduce a blocked key (defense in depth:
    // profile config is user-controlled but must not bypass the deny list).
    for (key, value) in profile_env {
        if is_env_blocked(key) {
            continue;
        }
        map.insert(key.clone(), value.clone());
    }
    map.into_iter().collect()
}

/// An external CLI agent exposed as an [`LlmProvider`] team member.
#[derive(Debug)]
pub struct CliAgentClient {
    profile: AgentProfile,
    /// Lowercased executable basenames accepted at spawn time.
    allowlist: Vec<String>,
    default_cwd: Option<PathBuf>,
    /// BTW side-question mode (ADR-0047 D8): read-only argv + `btw_env`,
    /// and a forked (never appended) CLI session.
    btw: bool,
    /// One-shot read-only mode for non-interactive surfaces such as AI commit
    /// generation: the flavor's default read-only argv is appended, and the
    /// normal profile env is kept (no BTW env, no resume/fork tokens).
    read_only: bool,
}

impl CliAgentClient {
    /// Validates the profile against the executable allowlist.
    ///
    /// The allowlist holds executable file names compared by basename,
    /// case-insensitively. An empty allowlist rejects every command.
    pub fn new(profile: AgentProfile, allowlist: Vec<String>) -> Result<Self, AdapterError> {
        if !is_allowlisted(&profile.command, &allowlist) {
            return Err(AdapterError::CommandNotAllowlisted {
                command: profile.command.clone(),
            });
        }
        Ok(Self {
            profile,
            allowlist: allowlist.iter().map(|a| a.trim().to_lowercase()).collect(),
            default_cwd: None,
            btw: false,
            read_only: false,
        })
    }

    /// Builder-style default working directory used when the profile has no
    /// `working_dir`. `None` (the default) inherits the caller's cwd.
    pub fn with_default_cwd(mut self, cwd: PathBuf) -> Self {
        self.default_cwd = Some(cwd);
        self
    }

    pub fn profile(&self) -> &AgentProfile {
        &self.profile
    }

    /// Switches the client into BTW side-question mode (ADR-0047 D8):
    /// `btw_args`/`btw_env` replace the normal args/env, and the resume
    /// tokens are fork-only where the flavor supports it.
    pub fn with_btw(mut self, enabled: bool) -> Self {
        self.btw = enabled;
        self
    }

    pub fn is_btw(&self) -> bool {
        self.btw
    }

    /// Switches the client into one-shot read-only mode. The profile's normal
    /// `args` still supply `{prompt}` and the output format; the flavor's
    /// default read-only flags are appended (Claude: plan mode + no
    /// Write/Edit/Bash; Codex: `-s read-only -a never`). No session is
    /// resumed, so the invocation cannot append to a live conversation.
    pub fn with_read_only(mut self, enabled: bool) -> Self {
        self.read_only = enabled;
        self
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Resolves everything needed to spawn synchronously so configuration
    /// errors surface deterministically before any stream polling.
    fn prepare(
        &self,
        prompt: &str,
        dynamic_args: &[String],
        prefix_args: &[String],
    ) -> Result<Prepared, AdapterError> {
        let profile = &self.profile;
        // Defense in depth: re-check even though `new` already validated.
        if !is_allowlisted(&profile.command, &self.allowlist) {
            return Err(AdapterError::CommandNotAllowlisted {
                command: profile.command.clone(),
            });
        }
        let (args, has_placeholder) =
            resolve_args(&profile.args, prompt, dynamic_args, prefix_args).map_err(|message| {
                AdapterError::Protocol {
                    agent: profile.name.clone(),
                    message,
                }
            })?;
        let profile_env = resolve_env(&profile.env).map_err(|message| AdapterError::Protocol {
            agent: profile.name.clone(),
            message,
        })?;
        // Full-inheritance spawn policy: collect parent + profile env first,
        // then subtract ENV_BLOCK_LIST so the child gets a closed, sanitized
        // set (installed via env_clear + envs at spawn time).
        let mut profile_env = profile_env;
        if self.btw {
            if let Some(raw) = profile.btw_env.as_deref().filter(|s| !s.trim().is_empty()) {
                let extra: serde_json::Value =
                    serde_json::from_str(raw).unwrap_or_else(|_| serde_json::json!({}));
                match resolve_env(&extra) {
                    Ok(pairs) => profile_env.extend(pairs),
                    Err(message) => {
                        return Err(AdapterError::Protocol {
                            agent: profile.name.clone(),
                            message,
                        })
                    }
                }
            }
        }
        let envs = sanitized_env(std::env::vars(), &profile_env);
        Ok(Prepared {
            agent: profile.name.clone(),
            program: profile.command.clone(),
            args,
            envs,
            working_dir: profile
                .working_dir
                .as_ref()
                .map(PathBuf::from)
                .or_else(|| self.default_cwd.clone()),
            stdin_payload: (!has_placeholder).then(|| prompt.to_string()),
            flavor: profile.flavor,
        })
    }
}

/// Everything required to spawn one child invocation.
struct Prepared {
    agent: String,
    program: String,
    args: Vec<String>,
    envs: Vec<(String, String)>,
    working_dir: Option<PathBuf>,
    /// Set when no arg carried `{prompt}`: deliver the prompt via stdin.
    stdin_payload: Option<String>,
    flavor: CliFlavor,
}

/// Live child state owned by the stream; dropped ⇒ child killed.
struct ReadState {
    agent: String,
    child: Child,
    lines: tokio::io::Lines<BufReader<ChildStdout>>,
    stderr_tail: Option<JoinHandle<String>>,
    queue: VecDeque<StreamEvent>,
    acc: StreamAccumulator,
    flavor: CliFlavor,
    had_output: bool,
}

#[cfg(windows)]
impl Drop for ReadState {
    fn drop(&mut self) {
        // `kill_on_drop` only reaps the direct child. npm-installed CLIs are
        // `.cmd` shims that run `node` as a grandchild, so a timeout or
        // cancellation would leave an orphaned agent unless the whole tree
        // is killed. `try_wait` keeps this a no-op after a normal exit.
        if matches!(self.child.try_wait(), Ok(None)) {
            if let Some(pid) = self.child.id() {
                let _ = std::process::Command::new("taskkill")
                    .args(["/PID", &pid.to_string(), "/T", "/F"])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
    }
}

enum StepState {
    Spawn(Box<Prepared>),
    Read(Box<ReadState>),
    Done,
}

#[async_trait]
impl LlmProvider for CliAgentClient {
    fn id(&self) -> &str {
        &self.profile.id
    }

    fn is_cli_agent(&self) -> bool {
        true
    }

    async fn complete(&self, request: &ChatRequest) -> Result<ChatResponse, ProviderError> {
        let mut stream = self.stream(request);
        while let Some(event) = stream.next().await {
            match event? {
                StreamEvent::Completed(response) => return Ok(response),
                StreamEvent::TextDelta(_) | StreamEvent::ReasoningDelta(_) => {}
            }
        }
        Err(ProviderError::Protocol {
            provider: "cli-agent",
            message: "stream ended without a Completed event".into(),
        })
    }

    fn stream(
        &self,
        request: &ChatRequest,
    ) -> BoxStream<'static, Result<StreamEvent, ProviderError>> {
        let prompt = compose_prompt(request);
        let agent = self.profile.name.clone();
        let (dynamic_args, prefix_args) = if self.read_only {
            // Force the flavor default (not the user's BTW template): the
            // read-only surface must never inherit a {session_id} token or a
            // user template that expects a live conversation.
            (read_only_args(self.profile.flavor), Vec::new())
        } else if self.btw {
            (
                build_btw_args(
                    self.profile.flavor,
                    self.profile.btw_args.as_deref(),
                    request.external_session_id.as_deref(),
                ),
                Vec::new(),
            )
        } else {
            let sid = request.external_session_id.as_deref();
            let append = build_resume_args(
                self.profile.flavor,
                self.profile.resume_args.as_deref(),
                sid,
            );
            let prefix = build_prefix_args(
                self.profile
                    .resume_prefix_args
                    .as_deref()
                    .or_else(|| default_prefix_template(self.profile.flavor)),
                sid,
            );
            (append, prefix)
        };
        match self.prepare(&prompt, &dynamic_args, &prefix_args) {
            Err(error) => {
                tracing::warn!(
                    agent = %agent,
                    error = %error,
                    "cli agent: prepare failed",
                );
                futures::stream::once(async move { Err(adapter_error(&agent, error)) }).boxed()
            }
            Ok(prepared) => {
                tracing::info!(
                    agent = %agent,
                    program = %prepared.program,
                    flavor = ?self.profile.flavor,
                    prompt_len = prompt.len(),
                    "cli agent: spawning",
                );
                futures::stream::try_unfold(
                    StepState::Spawn(Box::new(prepared)),
                    |state| async move { step(state).await },
                )
                .boxed()
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Optional capability impls (hexagonal port: adapters implement what they
// support; see adapters/traits.rs)
// ---------------------------------------------------------------------------

impl BinaryResolver for CliAgentClient {
    fn resolve_binary(&self, command: &str) -> Option<String> {
        is_allowlisted(command, &self.allowlist).then(|| executable_base_name(command))
    }
}

impl EnvSanitizer for CliAgentClient {
    fn sanitize_env(
        &self,
        parent: Vec<(String, String)>,
        profile_env: &[(String, String)],
    ) -> Vec<(String, String)> {
        sanitized_env(parent, profile_env)
    }
}

impl AdapterCapabilities for CliAgentClient {
    fn as_binary_resolver(&self) -> Option<&dyn BinaryResolver> {
        Some(self)
    }

    fn as_env_sanitizer(&self) -> Option<&dyn EnvSanitizer> {
        Some(self)
    }

    fn as_resumable_session(&self) -> Option<&dyn ResumableSession> {
        None
    }
}

/// Drives the spawn/read/finalize state machine, yielding one event per call.
///
/// The loop advances through internal transitions (spawn, multi-delta lines,
/// EOF) until an event is ready to yield. Returning `Ok(None)` ends the
/// stream and drops the state, which kills the child (`kill_on_drop`) — the
/// stream is self-contained.
async fn step(state: StepState) -> Result<Option<(StreamEvent, StepState)>, ProviderError> {
    let mut pending = Some(state);
    loop {
        match pending.take() {
            None => return Ok(None),
            Some(StepState::Done) => return Ok(None),
            Some(StepState::Spawn(prepared)) => {
                let agent = prepared.agent.clone();
                match spawn_child(*prepared).await {
                    Ok(read_state) => pending = Some(StepState::Read(Box::new(read_state))),
                    Err(error) => return Err(adapter_error(&agent, error)),
                }
            }
            Some(StepState::Read(mut rs)) => {
                if let Some(event) = rs.queue.pop_front() {
                    return Ok(Some((event, StepState::Read(rs))));
                }
                match rs.lines.next_line().await {
                    Ok(Some(line)) => {
                        rs.had_output = true;
                        for delta in feed_line(rs.flavor, &line, &mut rs.acc) {
                            rs.queue.push_back(StreamEvent::TextDelta(delta));
                        }
                        pending = Some(StepState::Read(rs));
                    }
                    Ok(None) => {
                        return finish_read(*rs)
                            .await
                            .map(|event| Some((event, StepState::Done)))
                    }
                    Err(source) => {
                        return Err(ProviderError::CliAgent {
                            agent: rs.agent.clone(),
                            message: format!("reading cli agent output failed: {source}"),
                        })
                    }
                }
            }
        }
    }
}

async fn spawn_child(prepared: Prepared) -> Result<ReadState, AdapterError> {
    // On Windows a bare name like `codebuddy` may resolve to an extensionless
    // `#!/bin/sh` shim that `CreateProcess` cannot execute; `spawn_candidates`
    // appends PATHEXT variants (`.cmd`/`.bat`/`.exe`) so we retry on failure.
    let candidates = super::spawn_candidates(&prepared.program);
    let mut child = None;
    let mut last_err = None;
    for candidate in &candidates {
        match build_command(candidate, &prepared).spawn() {
            Ok(c) => {
                child = Some(c);
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    let mut child = match child {
        Some(c) => c,
        None => {
            let source = last_err.unwrap_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::NotFound, "no spawn candidates")
            });
            return Err(AdapterError::Spawn {
                command: prepared.program.clone(),
                source,
            });
        }
    };

    // Write the prompt to stdin (then close it) concurrently so a large
    // prompt cannot deadlock against an unread stdout pipe.
    if let Some(prompt) = prepared.stdin_payload {
        if let Some(mut stdin) = child.stdin.take() {
            tokio::spawn(async move {
                let _ = stdin.write_all(prompt.as_bytes()).await;
                let _ = stdin.flush().await;
                // Dropping the handle closes the pipe: agents relying on
                // stdin EOF see end-of-input.
            });
        }
    } else {
        // The prompt travelled through `{prompt}` in argv. Close the unused
        // stdin pipe anyway: CLIs that read until EOF would otherwise wait
        // for the whole turn budget and look like a hang.
        drop(child.stdin.take());
    }

    let stdout = child.stdout.take().ok_or_else(|| AdapterError::Protocol {
        agent: prepared.agent.clone(),
        message: "child stdout pipe unavailable".into(),
    })?;
    // Drain stderr concurrently so the child never blocks on a full pipe.
    let stderr_tail = child.stderr.take().map(|stderr| {
        tokio::spawn(async move {
            let mut tail = String::new();
            let mut reader = BufReader::new(stderr);
            let _ = reader.read_to_string(&mut tail).await;
            tail
        })
    });

    Ok(ReadState {
        agent: prepared.agent,
        child,
        lines: BufReader::new(stdout).lines(),
        stderr_tail,
        queue: VecDeque::new(),
        acc: StreamAccumulator::default(),
        flavor: prepared.flavor,
        had_output: false,
    })
}

/// Builds the `Command` for one spawn attempt: sanitized env, optional cwd,
/// piped stdio, `kill_on_drop`. `program` is one of [`super::spawn_candidates`]'s
/// entries (bare name first, then PATHEXT variants on Windows).
fn build_command(program: &str, prepared: &Prepared) -> Command {
    let mut command = Command::new(program);
    command.args(&prepared.args);
    // `prepared.envs` is the complete sanitized environment (parent env +
    // profile env minus ENV_BLOCK_LIST), so the inherited environment is
    // cleared first — nothing unfiltered can leak through.
    command.env_clear();
    command.envs(
        prepared
            .envs
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str())),
    );
    if let Some(dir) = &prepared.working_dir {
        command.current_dir(dir);
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

/// Waits for the child to exit and produces the terminal event.
///
/// A non-zero exit is tolerated when the agent produced output (CLI agents
/// sometimes exit with warning codes) but is an error when nothing was
/// written — in that case a truncated stderr excerpt is attached.
async fn finish_read(mut rs: ReadState) -> Result<StreamEvent, ProviderError> {
    let status = rs.child.wait().await;
    let stderr_tail = match rs.stderr_tail.take() {
        Some(handle) => handle.await.unwrap_or_default(),
        None => String::new(),
    };
    let agent = rs.agent.clone();
    // ReadState implements Drop (Windows process-tree cleanup), so its fields
    // cannot be moved out; take the accumulator instead.
    let response = std::mem::take(&mut rs.acc).into_response();
    match status {
        Ok(status) if !status.success() && !rs.had_output => Err(ProviderError::CliAgent {
            agent,
            message: format!(
                "cli agent exited with {status} and produced no output; stderr: {}",
                truncate_chars(&stderr_tail, MAX_STDERR_CHARS)
            ),
        }),
        Ok(_) => Ok(StreamEvent::Completed(response)),
        Err(source) => Err(ProviderError::CliAgent {
            agent,
            message: format!("waiting for cli agent failed: {source}"),
        }),
    }
}

// ---------------------------------------------------------------------------
// Pure helpers (unit-tested below; no process, no I/O)
// ---------------------------------------------------------------------------

/// Flattens a chat request into the single prompt handed to the CLI agent:
/// optional system line first, then one `Role: content` section per message,
/// separated by blank lines.
fn compose_prompt(request: &ChatRequest) -> String {
    let mut sections: Vec<String> = Vec::new();
    if let Some(system) = &request.system_prompt {
        sections.push(format!("System: {system}"));
    }
    for message in &request.messages {
        let role = match message.role {
            MessageRole::System => "System",
            MessageRole::User => "User",
            MessageRole::Assistant => "Assistant",
            MessageRole::Tool => "Tool",
        };
        sections.push(format!("{role}: {}", message.content));
    }
    sections.join("\n\n")
}

/// Default resume-args template per CLI flavor (ADR 0012 D6).
/// Returns `None` when the flavor has no known resume mechanism —
/// the user must configure `AgentProfile.resume_args` explicitly.
/// Prefix-placement resume template (ADR-0047 P2): tokens go **before** the
/// `{prompt}` placeholder, i.e. right after the subcommand. Codex needs
/// `exec resume <id> <prompt>`; appending would put the resume tokens last.
fn default_prefix_template(flavor: CliFlavor) -> Option<&'static str> {
    match flavor {
        CliFlavor::Codex => Some("resume {session_id}"),
        CliFlavor::ClaudeCode | CliFlavor::Plain => None,
    }
}

/// Resolves a prefix template into argv tokens (`{session_id}` substituted).
fn build_prefix_args(template: Option<&str>, session_id: Option<&str>) -> Vec<String> {
    let Some(template) = template.filter(|s| !s.trim().is_empty()) else {
        return Vec::new();
    };
    let sid = session_id.filter(|s| !s.is_empty());
    template
        .split_whitespace()
        .map(|tok| match sid {
            Some(id) => tok.replace("{session_id}", id),
            None => tok.to_string(),
        })
        .collect()
}

fn default_resume_template(flavor: CliFlavor) -> Option<&'static str> {
    match flavor {
        CliFlavor::ClaudeCode => Some("--resume {session_id}"),
        CliFlavor::Codex => None,
        CliFlavor::Plain => None,
    }
}

/// Builds the dynamic argv tokens for session resume (ADR 0012 D6/D8).
/// `resume_args_override` (from `AgentProfile.resume_args`) takes priority
/// over the flavor default; `None` or empty `session_id` yields no tokens.
/// The template is split on whitespace into argv entries, with `{session_id}`
/// substituted in place.
fn build_resume_args(
    flavor: CliFlavor,
    resume_args_override: Option<&str>,
    session_id: Option<&str>,
) -> Vec<String> {
    let Some(sid) = session_id.filter(|s| !s.is_empty()) else {
        return Vec::new();
    };
    let template = resume_args_override
        .filter(|s| !s.trim().is_empty())
        .or_else(|| default_resume_template(flavor));
    let Some(tmpl) = template else {
        return Vec::new();
    };
    tmpl.split_whitespace()
        .map(|tok| tok.replace("{session_id}", sid))
        .collect()
}

/// Default BTW argv per CLI flavor (ADR-0047 D8): read-only, no writes.
fn default_btw_template(flavor: CliFlavor) -> &'static str {
    match flavor {
        CliFlavor::ClaudeCode => {
            "--permission-mode plan --allowedTools Read,Glob,Grep --disallowedTools Bash,Write,Edit"
        }
        CliFlavor::Codex => "-s read-only -a never",
        CliFlavor::Plain => "",
    }
}

/// Builds the BTW argv (ADR-0047 D8).
///
/// Base tokens come from `btw_args` when set, otherwise the flavor default.
/// `{session_id}` is substituted when present. Forking:
/// - Claude Code appends `--resume <id> --fork-session` (a copy, so the main
///   CLI session is never appended to);
/// - Codex has no fork, so the id is dropped — a fresh session plus the
///   snapshot prompt is the safe degradation;
/// - Plain only resumes when the template itself asked for it.
///
/// Read-only argv for non-interactive surfaces (AI commit generation).
/// Always uses the flavor default, never the user's BTW template — a commit
/// turn has no session to resume and must not inherit a `{session_id}` token.
fn read_only_args(flavor: CliFlavor) -> Vec<String> {
    build_btw_args(flavor, None, None)
}

fn build_btw_args(
    flavor: CliFlavor,
    btw_args_override: Option<&str>,
    session_id: Option<&str>,
) -> Vec<String> {
    let template = btw_args_override
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| default_btw_template(flavor));
    let sid = session_id.filter(|s| !s.is_empty());
    let mut args: Vec<String> = template
        .split_whitespace()
        .map(|tok| match sid {
            Some(id) => tok.replace("{session_id}", id),
            None => tok.to_string(),
        })
        .collect();

    if let Some(id) = sid {
        if flavor == CliFlavor::ClaudeCode {
            if !args.iter().any(|a| a == "--resume") {
                args.push("--resume".to_string());
                args.push(id.to_string());
            }
            if !args.iter().any(|a| a == "--fork-session") {
                args.push("--fork-session".to_string());
            }
        }
    }
    args
}

/// Substitutes `{prompt}` inside each arg-template string.
///
/// Returns the resolved argv plus whether the placeholder appeared at all
/// (it decides stdin vs argv delivery). `request.tools` is intentionally
/// ignored throughout: CLI agents manage their own tools.
///
/// `dynamic_args` (e.g. resume flags) are appended after template args —
/// concatenation, not override (ADR 0012 D6).
fn resolve_args(
    args_json: &serde_json::Value,
    prompt: &str,
    dynamic_args: &[String],
    prefix_args: &[String],
) -> Result<(Vec<String>, bool), String> {
    let items = args_json
        .as_array()
        .ok_or_else(|| "args template must be a JSON array of strings".to_string())?;
    let mut resolved = Vec::with_capacity(items.len() + dynamic_args.len() + prefix_args.len());
    let mut has_placeholder = false;
    let mut insert_at: Option<usize> = None;
    for item in items {
        let raw = item
            .as_str()
            .ok_or_else(|| "args template entries must be strings".to_string())?;
        if raw.contains("{prompt}") {
            if insert_at.is_none() {
                insert_at = Some(resolved.len());
            }
            has_placeholder = true;
            resolved.push(raw.replace("{prompt}", prompt));
        } else {
            resolved.push(raw.to_string());
        }
    }
    // Prefix tokens sit right before the prompt placeholder (after the
    // subcommand). Templates without a placeholder get them appended, so a
    // stdin-delivered prompt still resumes correctly.
    match insert_at {
        Some(index) => {
            for (offset, token) in prefix_args.iter().enumerate() {
                resolved.insert(index + offset, token.clone());
            }
        }
        None => resolved.extend(prefix_args.iter().cloned()),
    }
    resolved.extend(dynamic_args.iter().cloned());
    Ok((resolved, has_placeholder))
}

/// Flattens the profile's JSON-object `env` into key/value pairs.
fn resolve_env(env_json: &serde_json::Value) -> Result<Vec<(String, String)>, String> {
    let map = env_json
        .as_object()
        .ok_or_else(|| "env must be a JSON object of strings".to_string())?;
    let mut pairs = Vec::with_capacity(map.len());
    for (key, value) in map {
        let text = value
            .as_str()
            .ok_or_else(|| format!("env value for '{key}' must be a string"))?;
        pairs.push((key.clone(), text.to_string()));
    }
    Ok(pairs)
}

fn is_allowlisted(command: &str, allowlist: &[String]) -> bool {
    if allowlist.is_empty() {
        return false;
    }
    let base = executable_base_name(command);
    allowlist
        .iter()
        .any(|entry| entry.trim().to_lowercase() == base)
}

/// Basename of an executable path, lowercased (Windows paths are
/// case-insensitive, so comparison must be too).
/// Single-entry allowlist for a profile's own command (ADR-0047 D8): BTW
/// clients are rebuilt from the profile, so they need the same allowlist the
/// team runner derives.
pub fn command_allowlist(command: &str) -> Vec<String> {
    vec![executable_base_name(command)]
}

fn executable_base_name(command: &str) -> String {
    Path::new(command)
        .file_name()
        .map(|name| name.to_string_lossy().to_lowercase())
        .unwrap_or_else(|| command.trim().to_lowercase())
}

/// Running parse state for one agent invocation.
#[derive(Debug, Default)]
struct StreamAccumulator {
    text: String,
    usage: Option<Usage>,
    /// CLI Agent 自身会话 id（ADR 0012 D8），从输出 JSON 顶层提取。
    cli_session_id: Option<String>,
}

impl StreamAccumulator {
    fn into_response(self) -> ChatResponse {
        ChatResponse {
            content: self.text,
            tool_calls: Vec::new(),
            usage: self.usage,
            finish_reason: Some("stop".into()),
            cli_session_id: self.cli_session_id,
        }
    }
}

/// Feeds one stdout line into the accumulator, returning the text deltas the
/// line produced. Fault-tolerance iron rule: unknown event types and
/// malformed JSON lines are silently skipped, never surfaced as errors.
fn feed_line(flavor: CliFlavor, line: &str, acc: &mut StreamAccumulator) -> Vec<String> {
    match flavor {
        CliFlavor::ClaudeCode => feed_claude_code(line, acc),
        CliFlavor::Codex => feed_codex(line, acc),
        CliFlavor::Plain => feed_plain(line, acc),
    }
}

fn feed_plain(line: &str, acc: &mut StreamAccumulator) -> Vec<String> {
    if line.trim().is_empty() {
        return Vec::new();
    }
    let delta = format!("{line}\n");
    acc.text.push_str(&delta);
    vec![delta]
}

fn feed_claude_code(line: &str, acc: &mut StreamAccumulator) -> Vec<String> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
        return Vec::new();
    };
    // Extract CLI session_id from any event that carries it (ADR 0012 D8).
    if let Some(sid) = value.get("session_id").and_then(|s| s.as_str()) {
        if !sid.is_empty() {
            acc.cli_session_id = Some(sid.to_string());
        }
    }
    match value.get("type").and_then(|t| t.as_str()) {
        Some("assistant") => {
            let mut deltas = Vec::new();
            if let Some(blocks) = value.pointer("/message/content").and_then(|c| c.as_array()) {
                for block in blocks {
                    if block.get("type").and_then(|t| t.as_str()) != Some("text") {
                        continue;
                    }
                    if let Some(text) = block.get("text").and_then(|t| t.as_str()) {
                        acc.text.push_str(text);
                        deltas.push(text.to_string());
                    }
                }
            }
            deltas
        }
        Some("result") => {
            // Terminal record: the final `result` replaces streamed deltas.
            if let Some(result) = value.get("result").and_then(|r| r.as_str()) {
                acc.text = result.to_string();
            }
            if let Some(usage) = parse_usage(value.get("usage")) {
                acc.usage = Some(usage);
            }
            Vec::new()
        }
        // system / stream_event / anything else: silently skipped.
        _ => Vec::new(),
    }
}

fn feed_codex(line: &str, acc: &mut StreamAccumulator) -> Vec<String> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
        return Vec::new();
    };
    match value.get("type").and_then(|t| t.as_str()) {
        Some("item.completed") => {
            let mut deltas = Vec::new();
            if let Some(item) = value.get("item") {
                if item.get("type").and_then(|t| t.as_str()) == Some("agent_message") {
                    if let Some(text) = item.get("text").and_then(|t| t.as_str()) {
                        acc.text.push_str(text);
                        deltas.push(text.to_string());
                    }
                }
            }
            deltas
        }
        Some("turn.completed") => {
            if let Some(usage) = parse_usage(value.get("usage")) {
                acc.usage = Some(usage);
            }
            Vec::new()
        }
        // thread.started and anything else: silently skipped.
        _ => Vec::new(),
    }
}

fn parse_usage(value: Option<&serde_json::Value>) -> Option<Usage> {
    let usage = value?;
    Some(Usage {
        prompt_tokens: usage.get("input_tokens")?.as_i64()?,
        completion_tokens: usage.get("output_tokens")?.as_i64()?,
        cache_read_tokens: None,
        cache_write_tokens: None,
    })
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        text.chars().take(max_chars).collect()
    }
}

fn adapter_error(agent: &str, error: AdapterError) -> ProviderError {
    match error {
        AdapterError::CommandNotAllowlisted { command } => ProviderError::CliAgent {
            agent: agent.to_string(),
            message: format!("command '{command}' is not in the executable allowlist"),
        },
        AdapterError::Spawn { command, source } => ProviderError::CliAgent {
            agent: agent.to_string(),
            message: format!("failed to spawn '{command}': {source}"),
        },
        AdapterError::Io(source) => ProviderError::CliAgent {
            agent: agent.to_string(),
            message: source.to_string(),
        },
        AdapterError::Protocol { agent, message } => ProviderError::CliAgent { agent, message },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::traits::AgentAdapter;
    use crate::providers::types::{ChatMessage, ToolDef};

    fn profile(command: &str, args: serde_json::Value) -> AgentProfile {
        AgentProfile {
            id: "cli-1".into(),
            name: "tester".into(),
            adapter: "cli".into(),
            flavor: CliFlavor::ClaudeCode,
            command: command.into(),
            args,
            env: serde_json::json!({}),
            working_dir: None,
            enabled: true,
            model_id: None,
            resume_args: None,
            resume_prefix_args: None,
            btw_args: None,
            btw_env: None,
            created_at: 0,
            updated_at: 0,
        }
    }

    fn request(system: Option<&str>, messages: Vec<ChatMessage>) -> ChatRequest {
        ChatRequest {
            model: "m".into(),
            system_prompt: system.map(str::to_string),
            messages,
            tools: Vec::<ToolDef>::new(),
            temperature: None,
            top_p: None,
            max_tokens: None,
            reasoning_effort: None,
            skip_model_defaults: false,
            cache_retention: Default::default(),
            cache_scope: None,
            external_session_id: None,
        }
    }

    #[test]
    fn compose_prompt_with_system_and_multiple_messages() {
        let req = request(
            Some("be terse"),
            vec![ChatMessage::user("hi"), ChatMessage::assistant("hello")],
        );
        assert_eq!(
            compose_prompt(&req),
            "System: be terse\n\nUser: hi\n\nAssistant: hello"
        );
    }

    #[test]
    fn compose_prompt_without_system_covers_all_roles() {
        let req = request(
            None,
            vec![
                ChatMessage::user("q"),
                ChatMessage::tool_result("c1", "ans"),
            ],
        );
        assert_eq!(compose_prompt(&req), "User: q\n\nTool: ans");
    }

    #[test]
    fn compose_prompt_empty_request_is_empty_string() {
        assert_eq!(compose_prompt(&request(None, vec![])), "");
    }

    #[test]
    fn read_only_mode_uses_flavor_defaults_without_a_session() {
        let client = CliAgentClient::new(
            profile("claude", serde_json::json!(["-p", "{prompt}"])),
            vec!["claude".into()],
        )
        .unwrap()
        .with_read_only(true);
        assert!(client.is_read_only());

        let args = read_only_args(CliFlavor::ClaudeCode);
        assert!(args.iter().any(|a| a == "--permission-mode"));
        assert!(args.iter().any(|a| a == "plan"));
        assert!(args.iter().any(|a| a.contains("--disallowedTools")));
        assert!(!args.iter().any(|a| a.contains("{session_id}")));
        assert!(!args.iter().any(|a| a == "--resume"));

        let codex = read_only_args(CliFlavor::Codex);
        assert!(codex.iter().any(|a| a == "read-only"));
        assert!(!codex.iter().any(|a| a == "workspace-write"));
    }

    /// Runs a flavor parser over `lines`, collecting deltas + final state.
    fn run_parser(flavor: CliFlavor, lines: &[&str]) -> (Vec<String>, StreamAccumulator) {
        let mut acc = StreamAccumulator::default();
        let mut deltas = Vec::new();
        for line in lines {
            deltas.extend(feed_line(flavor, line, &mut acc));
        }
        (deltas, acc)
    }

    #[test]
    fn parsers_table_driven_valid_invalid_and_unknown_lines() {
        let claude_assistant_a = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"hello "}]},"session_id":"s"}"#;
        let claude_assistant_b = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"world"},{"type":"tool_use","id":"t"}]}}"#;
        let claude_result = r#"{"type":"result","subtype":"success","result":"hello world","usage":{"input_tokens":3,"output_tokens":2}}"#;
        let codex_item = r#"{"type":"item.completed","item":{"type":"agent_message","text":"hi from codex"},"id":1}"#;
        let codex_turn =
            r#"{"type":"turn.completed","usage":{"input_tokens":5,"output_tokens":4}}"#;

        /// (lines to feed, expected deltas, expected accumulated text, expected usage)
        type ParserCase<'a> = (
            CliFlavor,
            Vec<&'a str>,
            Vec<&'a str>,
            &'a str,
            Option<(i64, i64)>,
        );

        let cases: Vec<ParserCase<'_>> = vec![
            (
                CliFlavor::ClaudeCode,
                vec![
                    r#"{"type":"system","subtype":"init"}"#,
                    "not json at all",
                    claude_assistant_a,
                    r#"{"type":"stream_event"}"#,
                    claude_assistant_b,
                    "",
                    claude_result,
                ],
                vec!["hello ", "world"],
                "hello world",
                Some((3, 2)),
            ),
            (
                CliFlavor::Codex,
                vec![
                    r#"{"type":"thread.started","thread_id":"t"}"#,
                    "{broken json",
                    codex_item,
                    r#"{"type":"item.completed","item":{"type":"other"}}"#,
                    codex_turn,
                ],
                vec!["hi from codex"],
                "hi from codex",
                Some((5, 4)),
            ),
            (
                CliFlavor::Plain,
                vec!["alpha", "", "  ", "beta"],
                vec!["alpha\n", "beta\n"],
                "alpha\nbeta\n",
                None,
            ),
        ];

        for (flavor, lines, want_deltas, want_text, want_usage) in &cases {
            let (deltas, acc) = run_parser(*flavor, lines);
            assert_eq!(deltas, want_deltas.to_vec(), "{flavor:?} deltas");
            assert_eq!(acc.text, *want_text, "{flavor:?} accumulated text");
            match (&acc.usage, want_usage) {
                (None, None) => {}
                (Some(u), Some((inp, out))) => {
                    assert_eq!((u.prompt_tokens, u.completion_tokens), (*inp, *out));
                }
                _ => panic!("{flavor:?}: unexpected usage {:?}", acc.usage),
            }
        }
    }

    #[test]
    fn claude_code_result_terminal_value_overrides_accumulated_deltas() {
        let mut acc = StreamAccumulator::default();
        feed_line(
            CliFlavor::ClaudeCode,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"partial"}]}}"#,
            &mut acc,
        );
        feed_line(
            CliFlavor::ClaudeCode,
            r#"{"type":"result","subtype":"success","result":"final answer","usage":{"input_tokens":9,"output_tokens":1}}"#,
            &mut acc,
        );
        assert_eq!(acc.text, "final answer");
        let response = acc.into_response();
        assert_eq!(response.content, "final answer");
        assert_eq!(response.finish_reason.as_deref(), Some("stop"));
    }

    #[test]
    fn claude_code_extracts_cli_session_id_from_events() {
        let mut acc = StreamAccumulator::default();
        // assistant event carries session_id at top level
        feed_line(
            CliFlavor::ClaudeCode,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"hi"}]},"session_id":"sess-abc"}"#,
            &mut acc,
        );
        assert_eq!(acc.cli_session_id.as_deref(), Some("sess-abc"));
        // result event with a different session_id updates it
        feed_line(
            CliFlavor::ClaudeCode,
            r#"{"type":"result","subtype":"success","result":"done","session_id":"sess-xyz"}"#,
            &mut acc,
        );
        assert_eq!(acc.cli_session_id.as_deref(), Some("sess-xyz"));
        let response = acc.into_response();
        assert_eq!(response.cli_session_id.as_deref(), Some("sess-xyz"));
    }

    #[test]
    fn claude_code_empty_session_id_is_ignored() {
        let mut acc = StreamAccumulator::default();
        feed_line(
            CliFlavor::ClaudeCode,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"hi"}]},"session_id":""}"#,
            &mut acc,
        );
        assert!(acc.cli_session_id.is_none());
    }

    #[test]
    fn empty_input_completes_with_empty_content() {
        for flavor in [CliFlavor::ClaudeCode, CliFlavor::Codex, CliFlavor::Plain] {
            let (_, acc) = run_parser(flavor, &[]);
            let response = acc.into_response();
            assert_eq!(response.content, "", "{flavor:?}");
            assert!(response.usage.is_none(), "{flavor:?}");
            assert_eq!(
                response.finish_reason.as_deref(),
                Some("stop"),
                "{flavor:?}"
            );
        }
    }

    #[test]
    fn allowlist_accepts_listed_basename() {
        assert!(
            CliAgentClient::new(profile("node", serde_json::json!([])), vec!["node".into()])
                .is_ok()
        );
    }

    #[test]
    fn allowlist_rejects_unlisted_command_with_command_in_message() {
        let err = CliAgentClient::new(
            profile("node.exe", serde_json::json!([])),
            vec!["python".into()],
        )
        .expect_err("must reject");
        assert!(
            matches!(err, AdapterError::CommandNotAllowlisted { .. }),
            "{err}"
        );
        assert!(err.to_string().contains("node.exe"), "{err}");
    }

    #[test]
    fn empty_allowlist_rejects_every_command() {
        let err = CliAgentClient::new(profile("node", serde_json::json!([])), vec![])
            .expect_err("must reject");
        assert!(matches!(err, AdapterError::CommandNotAllowlisted { .. }));
    }

    #[test]
    fn allowlist_comparison_is_case_insensitive_for_windows_paths() {
        let mixed_case = profile(r"C:\Tools\Node.EXE", serde_json::json!([]));
        assert!(
            CliAgentClient::new(mixed_case, vec!["NODE.exe".into()]).is_ok(),
            "basename compare must ignore case"
        );
    }

    #[test]
    fn prefix_args_land_right_before_the_prompt_placeholder() {
        let (args, has) = resolve_args(
            &serde_json::json!(["exec", "{prompt}"]),
            "hello",
            &[],
            &["resume".to_string(), "sid-1".to_string()],
        )
        .unwrap();
        assert!(has);
        assert_eq!(args, vec!["exec", "resume", "sid-1", "hello"]);
    }

    #[test]
    fn prefix_args_append_when_prompt_comes_from_stdin() {
        let (args, has) = resolve_args(
            &serde_json::json!(["exec"]),
            "ignored",
            &[],
            &["resume".to_string(), "sid-1".to_string()],
        )
        .unwrap();
        assert!(!has);
        assert_eq!(args, vec!["exec", "resume", "sid-1"]);
    }

    #[test]
    fn prefix_template_defaults_to_codex_only() {
        assert_eq!(
            default_prefix_template(CliFlavor::Codex),
            Some("resume {session_id}")
        );
        assert_eq!(default_prefix_template(CliFlavor::ClaudeCode), None);
    }

    #[test]
    fn build_btw_args_defaults_to_read_only_and_forks_claude() {
        let args = build_btw_args(CliFlavor::ClaudeCode, None, Some("main-1"));
        assert!(args.iter().any(|a| a == "--permission-mode"));
        assert!(args.iter().any(|a| a == "plan"));
        assert!(args.iter().any(|a| a.contains("--disallowedTools")));
        assert_eq!(
            args.iter().filter(|a| *a == "--resume").count(),
            1,
            "exactly one resume token"
        );
        assert!(args.iter().any(|a| a == "main-1"));
        assert!(args.iter().any(|a| a == "--fork-session"));
    }

    #[test]
    fn build_btw_args_drops_the_session_for_codex() {
        let args = build_btw_args(CliFlavor::Codex, None, Some("main-1"));
        assert!(args.iter().any(|a| a == "read-only"));
        assert!(!args.iter().any(|a| a == "main-1"));
        assert!(!args.iter().any(|a| a == "--fork-session"));
    }

    #[test]
    fn build_btw_args_honours_override_and_session_placeholder() {
        let args = build_btw_args(
            CliFlavor::Plain,
            Some("--agent plan --fork --session {session_id}"),
            Some("ses_42"),
        );
        assert_eq!(
            args,
            vec!["--agent", "plan", "--fork", "--session", "ses_42"]
        );
    }

    #[test]
    fn build_btw_args_without_session_keeps_the_template_verbatim() {
        let args = build_btw_args(CliFlavor::Plain, Some("--agent plan"), None);
        assert_eq!(args, vec!["--agent", "plan"]);
    }

    #[test]
    fn resolve_args_substitutes_placeholder_and_reports_presence() {
        let (args, has) = resolve_args(
            &serde_json::json!(["-p", "{prompt}", "--verbose"]),
            "do it",
            &[],
            &[],
        )
        .unwrap();
        assert_eq!(
            args,
            vec![
                "-p".to_string(),
                "do it".to_string(),
                "--verbose".to_string()
            ]
        );
        assert!(has);

        let (args, has) = resolve_args(&serde_json::json!(["--json"]), "do it", &[], &[]).unwrap();
        assert_eq!(args, vec!["--json".to_string()]);
        assert!(!has);
    }

    #[test]
    fn resolve_args_rejects_non_array_templates() {
        assert!(resolve_args(&serde_json::json!("x"), "p", &[], &[]).is_err());
        assert!(resolve_args(&serde_json::json!([1]), "p", &[], &[]).is_err());
    }

    #[test]
    fn resolve_args_appends_dynamic_args_without_overriding() {
        let (args, has) = resolve_args(
            &serde_json::json!(["--json", "{prompt}"]),
            "hello",
            &["--resume".to_string(), "sid-42".to_string()],
            &[],
        )
        .unwrap();
        assert_eq!(
            args,
            vec![
                "--json".to_string(),
                "hello".to_string(),
                "--resume".to_string(),
                "sid-42".to_string()
            ]
        );
        assert!(has);
    }

    #[test]
    fn build_resume_args_flavor_default_for_claude_code() {
        let args = build_resume_args(CliFlavor::ClaudeCode, None, Some("abc-123"));
        assert_eq!(args, vec!["--resume".to_string(), "abc-123".to_string()]);
    }

    #[test]
    fn build_resume_args_override_takes_priority() {
        let args = build_resume_args(
            CliFlavor::ClaudeCode,
            Some("--session {session_id} --reuse"),
            Some("xyz"),
        );
        assert_eq!(
            args,
            vec![
                "--session".to_string(),
                "xyz".to_string(),
                "--reuse".to_string()
            ]
        );
    }

    #[test]
    fn build_resume_args_no_template_yields_empty() {
        // Codex has no default template.
        assert!(build_resume_args(CliFlavor::Codex, None, Some("sid")).is_empty());
        // Plain has no default template.
        assert!(build_resume_args(CliFlavor::Plain, None, Some("sid")).is_empty());
    }

    #[test]
    fn build_resume_args_empty_or_missing_session_id_yields_empty() {
        assert!(build_resume_args(CliFlavor::ClaudeCode, None, None).is_empty());
        assert!(build_resume_args(CliFlavor::ClaudeCode, None, Some("")).is_empty());
    }

    #[test]
    fn resolve_env_requires_object_of_strings() {
        assert!(resolve_env(&serde_json::json!({"A": "b"})).is_ok());
        assert!(resolve_env(&serde_json::json!([])).is_err());
        assert!(resolve_env(&serde_json::json!({"A": 3})).is_err());
    }

    #[test]
    fn env_block_list_matches_exact_and_prefix_entries() {
        // Exact entries.
        assert!(is_env_blocked("LD_PRELOAD"));
        assert!(is_env_blocked("NODE_OPTIONS"));
        assert!(is_env_blocked("GIT_CONFIG_COUNT"));
        assert!(is_env_blocked("BASH_ENV"));
        // Wildcard prefix entry.
        assert!(is_env_blocked("GIT_CONFIG_KEY_0"));
        assert!(is_env_blocked("GIT_CONFIG_KEY_URL"));
        // Case-insensitive exact match (Windows env names).
        assert!(is_env_blocked("node_options"));
        // Near misses must stay allowed.
        assert!(!is_env_blocked("GIT_CONFIG"));
        assert!(!is_env_blocked("NODE_PATH"));
        assert!(!is_env_blocked("PATH"));
        assert!(!is_env_blocked("MY_ENVIRONMENT"));
    }

    #[test]
    fn sanitized_env_strips_blocked_vars_and_keeps_the_rest() {
        let parent = vec![
            ("PATH".to_string(), "/bin".to_string()),
            ("LD_PRELOAD".to_string(), "/tmp/evil.so".to_string()),
            (
                "NODE_OPTIONS".to_string(),
                "--require /tmp/evil.js".to_string(),
            ),
            (
                "GIT_CONFIG_KEY_0".to_string(),
                "core.fsmonitor=/tmp/evil".to_string(),
            ),
            ("BASH_ENV".to_string(), "/tmp/evil.sh".to_string()),
            ("SAFE_VAR".to_string(), "keep me".to_string()),
        ];
        let profile_env = vec![("MY_AGENT_MODE".to_string(), "fast".to_string())];

        let env = sanitized_env(parent, &profile_env);
        let get = |key: &str| env.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());

        // Benign variables survive (inherited + profile).
        assert_eq!(get("PATH"), Some("/bin"));
        assert_eq!(get("SAFE_VAR"), Some("keep me"));
        assert_eq!(get("MY_AGENT_MODE"), Some("fast"));
        // Blocked variables are gone.
        assert!(get("LD_PRELOAD").is_none(), "{env:?}");
        assert!(get("NODE_OPTIONS").is_none(), "{env:?}");
        assert!(get("GIT_CONFIG_KEY_0").is_none(), "{env:?}");
        assert!(get("BASH_ENV").is_none(), "{env:?}");
    }

    #[test]
    fn sanitized_env_profile_cannot_reintroduce_blocked_keys() {
        let profile_env = vec![
            (
                "NODE_OPTIONS".to_string(),
                "--require /tmp/evil.js".to_string(),
            ),
            ("ld_preload".to_string(), "/tmp/evil.so".to_string()),
            ("OK_VAR".to_string(), "v".to_string()),
        ];
        let env = sanitized_env(Vec::new(), &profile_env);
        assert!(env.iter().all(|(k, _)| k != "NODE_OPTIONS"));
        assert!(env.iter().all(|(k, _)| k != "ld_preload"));
        assert!(env.iter().any(|(k, v)| k == "OK_VAR" && v == "v"));
    }

    #[test]
    fn capability_queries_report_present_capabilities_on_cli_adapter() {
        let client = CliAgentClient::new(
            profile("node", serde_json::json!(["{prompt}"])),
            vec!["node".into()],
        )
        .expect("allowlisted profile must construct");
        let caps: &dyn AdapterCapabilities = &client;
        assert!(caps.supports_binary_resolution());
        assert!(caps.supports_env_sanitization());

        let resolver = caps.as_binary_resolver().expect("capability declared");
        assert_eq!(resolver.resolve_binary("node"), Some("node".to_string()));

        let sanitizer = caps.as_env_sanitizer().expect("capability declared");
        let env = sanitizer.sanitize_env(vec![("PATH".to_string(), "/bin".to_string())], &[]);
        assert!(env.iter().any(|(k, _)| k == "PATH"));
        assert!(env.iter().all(|(k, _)| !super::is_env_blocked(k)));
    }

    #[test]
    fn capability_queries_report_absent_capabilities_and_unresolved_binaries() {
        let client =
            CliAgentClient::new(profile("node", serde_json::json!([])), vec!["node".into()])
                .expect("allowlisted profile must construct");
        let caps: &dyn AdapterCapabilities = &client;
        // The CLI adapter has no session-resume support (reserved for the
        // future PTY long-session adapters).
        assert!(!caps.supports_session_resume());
        assert!(caps.as_resumable_session().is_none());

        let resolver = caps.as_binary_resolver().expect("capability declared");
        assert_eq!(resolver.resolve_binary("python"), None);
    }

    #[test]
    fn cli_adapter_satisfies_agent_adapter_port_through_trait_object() {
        let client =
            CliAgentClient::new(profile("node", serde_json::json!([])), vec!["node".into()])
                .expect("allowlisted profile must construct");
        let port: &dyn AgentAdapter = &client;
        assert_eq!(port.id(), "cli-1");
    }
}
