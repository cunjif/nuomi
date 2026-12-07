//! Host filesystem tools (ADR-0045 T1.1).
//!
//! Eight first-party tools that operate on the session's bound work
//! directory. Path safety is enforced here, not delegated to the model:
//! relative paths resolve against the bound root, every existing target is
//! canonicalized (symlinks resolved), and the canonical path must stay under
//! the root. When the turn carries an interactive authorization gate the
//! policy engine has already decided whether an out-of-root path is allowed,
//! so the tool trusts that decision; without a gate (headless CLI) the root
//! is a hard boundary.

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::providers::ToolDef;
use crate::store::repos::sessions;
use crate::store::Db;
use crate::tools::{Tool, ToolAnnotations, ToolContext, ToolError, ToolErrorCode, ToolResult};

/// Largest file read_file will pull into memory.
pub const MAX_READ_BYTES: usize = 2_000_000;
/// Largest file grep will scan.
pub const MAX_SCAN_BYTES: u64 = 1_000_000;
/// Largest payload write_file/create_file accept.
pub const MAX_WRITE_BYTES: usize = 10_000_000;
const DEFAULT_READ_LINES: usize = 2_000;
const MAX_LIST_ENTRIES: usize = 1_000;
const MAX_RESULTS: usize = 200;
const MAX_WALK_ENTRIES: usize = 20_000;
const MAX_DEPTH: usize = 32;
const SKIP_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    ".venv",
    "__pycache__",
    "dist",
    "build",
];

/// Which filesystem operation a HostFsTool exposes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostToolKind {
    ReadFile,
    WriteFile,
    CreateFile,
    DeleteFile,
    SearchFiles,
    ListDir,
    Glob,
    Grep,
}

impl HostToolKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::ReadFile => "read_file",
            Self::WriteFile => "write_file",
            Self::CreateFile => "create_file",
            Self::DeleteFile => "delete_file",
            Self::SearchFiles => "search_files",
            Self::ListDir => "list_dir",
            Self::Glob => "glob",
            Self::Grep => "grep",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::ReadFile => {
                "Read a UTF-8 text file inside the session's bound work directory. \
                 Supports line offset/limit; oversized files are truncated with a note."
            }
            Self::WriteFile => {
                "Create or overwrite a text file. Parent directories are created. \
                 Requires user approval unless already granted for the session."
            }
            Self::CreateFile => {
                "Create a new text file and fail if it already exists. \
                 Requires user approval unless already granted for the session."
            }
            Self::DeleteFile => {
                "Delete one file (directories are refused). \
                 Requires user approval unless already granted for the session."
            }
            Self::SearchFiles => {
                "Recursively match file NAMES containing the query string, \
                 skipping build/vendor directories."
            }
            Self::ListDir => "List one directory (type, size, name), sorted by name.",
            Self::Glob => {
                "Match files against a glob pattern relative to the work directory, \
                 e.g. \"src/**/*.rs\" or \"**/*.test.ts\"."
            }
            Self::Grep => {
                "Regex-search file CONTENTS under the work directory (or one file), \
                 with line numbers. Optional glob narrows the file set."
            }
        }
    }
    fn parameters(self) -> Value {
        match self {
            Self::ReadFile => json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path (relative to the work directory or absolute)." },
                    "offset": { "type": "integer", "description": "1-based first line (default 1)." },
                    "limit": { "type": "integer", "description": "Maximum lines to return (default 2000)." }
                },
                "required": ["path"]
            }),
            Self::WriteFile | Self::CreateFile => json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path (relative to the work directory or absolute)." },
                    "content": { "type": "string", "description": "Full UTF-8 content to write." }
                },
                "required": ["path", "content"]
            }),
            Self::DeleteFile => json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path to delete." }
                },
                "required": ["path"]
            }),
            Self::SearchFiles => json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Case-insensitive substring matched against file names." },
                    "path": { "type": "string", "description": "Subdirectory to search (default: the work directory)." },
                    "limit": { "type": "integer", "description": "Maximum hits (default 200)." }
                },
                "required": ["query"]
            }),
            Self::ListDir => json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Directory path (default: the work directory)." },
                    "limit": { "type": "integer", "description": "Maximum entries (default 1000)." }
                },
                "required": []
            }),
            Self::Glob => json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Glob pattern like \"src/**/*.rs\"." },
                    "path": { "type": "string", "description": "Directory to search (default: the work directory)." },
                    "limit": { "type": "integer", "description": "Maximum hits (default 200)." }
                },
                "required": ["pattern"]
            }),
            Self::Grep => json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Regular expression matched per line." },
                    "path": { "type": "string", "description": "File or directory to search (default: the work directory)." },
                    "glob": { "type": "string", "description": "Optional glob limiting which files are scanned." },
                    "limit": { "type": "integer", "description": "Maximum matching lines (default 200)." }
                },
                "required": ["pattern"]
            }),
        }
    }

    fn annotations(self) -> ToolAnnotations {
        match self {
            Self::ReadFile | Self::ListDir | Self::Glob | Self::Grep | Self::SearchFiles => {
                ToolAnnotations::declared(true, false, true, false).with_max_output_chars(12_000)
            }
            Self::WriteFile | Self::CreateFile | Self::DeleteFile => {
                ToolAnnotations::declared(false, true, false, false).with_timeout(60_000)
            }
        }
    }
}

/// One host filesystem tool.
pub struct HostFsTool {
    kind: HostToolKind,
}

impl HostFsTool {
    pub fn new(kind: HostToolKind) -> Self {
        Self { kind }
    }
}

#[async_trait]
impl Tool for HostFsTool {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: self.kind.name().to_string(),
            description: self.kind.description().to_string(),
            parameters: self.kind.parameters(),
            reproducible: true,
        }
    }

    fn annotations(&self) -> Option<ToolAnnotations> {
        Some(self.kind.annotations())
    }

    async fn call(&self, ctx: &ToolContext, arguments: &serde_json::Value) -> ToolResult {
        match execute(self.kind, ctx, arguments) {
            Ok(content) => ToolResult::ok(content),
            Err(error) => ToolResult::Err(error),
        }
    }
}

/// All eight host filesystem tools.
pub fn host_tools() -> Vec<Arc<dyn Tool>> {
    [
        HostToolKind::ReadFile,
        HostToolKind::WriteFile,
        HostToolKind::CreateFile,
        HostToolKind::DeleteFile,
        HostToolKind::SearchFiles,
        HostToolKind::ListDir,
        HostToolKind::Glob,
        HostToolKind::Grep,
    ]
    .into_iter()
    .map(|kind| Arc::new(HostFsTool::new(kind)) as Arc<dyn Tool>)
    .collect()
}
/// Resolved, containment-checked work scope for one call.
struct Scope {
    root: PathBuf,
    allow_outside: bool,
}

impl Scope {
    fn new(ctx: &ToolContext) -> Result<Self, ToolError> {
        Ok(Self {
            root: bound_root(ctx)?,
            allow_outside: ctx.authorization_handled,
        })
    }

    /// Resolves raw and canonicalizes it. must_exist is true for reads and
    /// deletes; writes may target a file that does not exist yet, in which
    /// case the nearest existing ancestor must be inside the root.
    fn resolve(&self, raw: &str, must_exist: bool) -> Result<PathBuf, ToolError> {
        if raw.trim().is_empty() {
            return Err(ToolError::invalid_arguments("path must not be empty"));
        }
        let raw_path = Path::new(raw);
        let candidate = if raw_path.is_absolute() {
            raw_path.to_path_buf()
        } else {
            self.root.join(raw_path)
        };
        let normalized = lexical_normalize(&candidate);
        if must_exist {
            let canonical = dunce::canonicalize(&normalized).map_err(map_io)?;
            self.check(&canonical)?;
            return Ok(canonical);
        }
        let (existing, tail) = split_existing(&normalized)?;
        let canonical = dunce::canonicalize(&existing).map_err(map_io)?;
        self.check(&canonical)?;
        let mut target = canonical;
        // tail was collected deepest-first; rebuild in path order.
        for component in tail.into_iter().rev() {
            target.push(component);
        }
        Ok(target)
    }

    fn check(&self, canonical: &Path) -> Result<(), ToolError> {
        if self.allow_outside || path_within(&self.root, canonical) {
            Ok(())
        } else {
            Err(ToolError::permission_denied(format!(
                "path '{}' is outside the session work directory '{}'",
                canonical.display(),
                self.root.display()
            ))
            .with_hint("ask the user for access to this path, or bind it as a work directory"))
        }
    }
}

fn bound_root(ctx: &ToolContext) -> Result<PathBuf, ToolError> {
    let session_id = ctx
        .session_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| {
            ToolError::permission_denied(
                "no session is attached to this tool call; host filesystem tools need one",
            )
        })?;
    let db = Db::open(&ctx.db_path).map_err(map_store)?;
    let binding = sessions::get_work_directory_binding(&db.0, session_id).map_err(map_store)?;
    let directory = binding
        .and_then(|binding| binding.directory)
        .ok_or_else(|| {
            ToolError::permission_denied(
            "no work directory is bound to this session; host filesystem tools are confined to it",
        )
        .with_hint("bind a work directory in the session settings, then retry")
        })?;
    dunce::canonicalize(&directory.abs_path).map_err(|error| {
        ToolError::new(
            ToolErrorCode::Unavailable,
            format!(
                "bound work directory '{}' is unavailable: {error}",
                directory.abs_path
            ),
        )
    })
}

/// Removes . and .. without touching the filesystem. .. may pop a normal
/// component but never a root or prefix, so the result is still absolute.
fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(component);
                }
            }
            other => out.push(other),
        }
    }
    out
}

/// Splits a non-existent target into its nearest existing ancestor and the
/// components still to be created.
fn split_existing(path: &Path) -> Result<(PathBuf, Vec<PathBuf>), ToolError> {
    let mut current = path.to_path_buf();
    let mut tail: Vec<PathBuf> = Vec::new();
    loop {
        if current.exists() {
            return Ok((current, tail));
        }
        let Some(name) = current.file_name().map(PathBuf::from) else {
            return Err(ToolError::invalid_arguments(format!(
                "cannot resolve path '{}'",
                path.display()
            )));
        };
        if !current.pop() {
            return Err(ToolError::invalid_arguments(format!(
                "path '{}' has no existing ancestor",
                path.display()
            )));
        }
        tail.push(name);
    }
}

fn path_within(base: &Path, target: &Path) -> bool {
    let base = display_path(base);
    let target = display_path(target);
    if base == target {
        return true;
    }
    let prefix = if base.ends_with('/') {
        base
    } else {
        format!("{base}/")
    };
    target.starts_with(&prefix)
}

/// Normalizes separators, . and .. (and on Windows case) for comparisons.
fn display_path(path: &Path) -> String {
    let normalized = lexical_normalize(path);
    let mut text = normalized.to_string_lossy().replace('\\', "/");
    while text.ends_with('/') && text.len() > 1 {
        text.pop();
    }
    if cfg!(windows) {
        text = text.to_lowercase();
    }
    text
}

fn map_io(error: std::io::Error) -> ToolError {
    let code = match error.kind() {
        std::io::ErrorKind::NotFound => ToolErrorCode::NotFound,
        std::io::ErrorKind::PermissionDenied => ToolErrorCode::PermissionDenied,
        std::io::ErrorKind::AlreadyExists => ToolErrorCode::InvalidArguments,
        _ => ToolErrorCode::Internal,
    };
    ToolError::new(code, error.to_string())
}

fn map_store(error: crate::store::StoreError) -> ToolError {
    ToolError::new(
        ToolErrorCode::Internal,
        format!("store unavailable: {error}"),
    )
}

fn arg_str<'a>(args: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

fn required_str<'a>(args: &'a serde_json::Value, key: &str) -> Result<&'a str, ToolError> {
    arg_str(args, key).ok_or_else(|| {
        ToolError::invalid_arguments(format!("missing or invalid '{key}' (expected a string)"))
    })
}

fn arg_usize(args: &serde_json::Value, key: &str) -> Option<usize> {
    args.get(key)
        .and_then(Value::as_u64)
        .map(|value| value as usize)
}

fn execute(
    kind: HostToolKind,
    ctx: &ToolContext,
    args: &serde_json::Value,
) -> Result<String, ToolError> {
    let scope = Scope::new(ctx)?;
    match kind {
        HostToolKind::ReadFile => read_file(&scope, args),
        HostToolKind::WriteFile => write_file(&scope, args, false),
        HostToolKind::CreateFile => write_file(&scope, args, true),
        HostToolKind::DeleteFile => delete_file(&scope, args),
        HostToolKind::SearchFiles => search_files(&scope, args),
        HostToolKind::ListDir => list_dir(&scope, args),
        HostToolKind::Glob => glob_files(&scope, args),
        HostToolKind::Grep => grep_files(&scope, args),
    }
}
fn read_file(scope: &Scope, args: &serde_json::Value) -> Result<String, ToolError> {
    let path = scope.resolve(required_str(args, "path")?, true)?;
    if !path.is_file() {
        return Err(ToolError::invalid_arguments(format!(
            "'{}' is not a regular file",
            path.display()
        )));
    }
    let bytes = fs::read(&path).map_err(map_io)?;
    if bytes.iter().take(8_192).any(|byte| *byte == 0) {
        return Err(ToolError::invalid_arguments(format!(
            "'{}' looks binary (NUL bytes); read_file only handles text",
            path.display()
        )));
    }
    let (bytes, dropped) = if bytes.len() > MAX_READ_BYTES {
        (&bytes[..MAX_READ_BYTES], true)
    } else {
        (&bytes[..], false)
    };
    let text = String::from_utf8_lossy(bytes);
    let lines: Vec<&str> = text.lines().collect();
    let offset = arg_usize(args, "offset").unwrap_or(1).max(1);
    let limit = arg_usize(args, "limit")
        .unwrap_or(DEFAULT_READ_LINES)
        .max(1);
    let start = (offset - 1).min(lines.len());
    let end = start.saturating_add(limit).min(lines.len());
    let body = lines[start..end].join("\n");
    let mut out = String::new();
    if start > 0 || end < lines.len() {
        out.push_str(&format!(
            "[lines {}-{} of {}]\n",
            start + 1,
            end,
            lines.len()
        ));
    }
    out.push_str(&body);
    if dropped {
        out.push_str(&format!(
            "\n[truncated at {} bytes; re-run with offset/limit to read the rest]",
            MAX_READ_BYTES
        ));
    }
    Ok(out)
}

fn write_file(
    scope: &Scope,
    args: &serde_json::Value,
    exclusive: bool,
) -> Result<String, ToolError> {
    let path = scope.resolve(required_str(args, "path")?, false)?;
    let content = required_str(args, "content")?;
    if content.len() > MAX_WRITE_BYTES {
        return Err(ToolError::invalid_arguments(format!(
            "content is {} bytes; the limit is {MAX_WRITE_BYTES}",
            content.len()
        )));
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(map_io)?;
    }
    if exclusive {
        use std::io::Write as _;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(map_io)?;
        file.write_all(content.as_bytes()).map_err(map_io)?;
    } else {
        fs::write(&path, content).map_err(map_io)?;
    }
    Ok(format!(
        "{} {} ({} bytes)",
        if exclusive { "created" } else { "wrote" },
        path.display(),
        content.len()
    ))
}

fn delete_file(scope: &Scope, args: &serde_json::Value) -> Result<String, ToolError> {
    let path = scope.resolve(required_str(args, "path")?, true)?;
    if !path.is_file() {
        return Err(ToolError::invalid_arguments(format!(
            "'{}' is not a regular file; directories are refused",
            path.display()
        )));
    }
    fs::remove_file(&path).map_err(map_io)?;
    Ok(format!("deleted {}", path.display()))
}

fn search_files(scope: &Scope, args: &serde_json::Value) -> Result<String, ToolError> {
    let query = required_str(args, "query")?.to_lowercase();
    let base = match arg_str(args, "path") {
        Some(path) => scope.resolve(path, true)?,
        None => scope.root.clone(),
    };
    if !base.is_dir() {
        return Err(ToolError::invalid_arguments(format!(
            "'{}' is not a directory",
            base.display()
        )));
    }
    let limit = arg_usize(args, "limit")
        .unwrap_or(MAX_RESULTS)
        .min(MAX_RESULTS);
    let mut hits: Vec<String> = Vec::new();
    walk_files(&base, &mut |path| {
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        if name.contains(&query) {
            hits.push(relative_display(&scope.root, path));
        }
        hits.len() < limit
    })?;
    if hits.is_empty() {
        return Ok(format!("no file names matched '{query}'"));
    }
    Ok(format!("{} match(es):\n{}", hits.len(), hits.join("\n")))
}

fn list_dir(scope: &Scope, args: &serde_json::Value) -> Result<String, ToolError> {
    let path = match arg_str(args, "path") {
        Some(raw) => scope.resolve(raw, true)?,
        None => scope.root.clone(),
    };
    if !path.is_dir() {
        return Err(ToolError::invalid_arguments(format!(
            "'{}' is not a directory",
            path.display()
        )));
    }
    let limit = arg_usize(args, "limit")
        .unwrap_or(MAX_LIST_ENTRIES)
        .min(MAX_LIST_ENTRIES);
    let mut entries: Vec<(bool, u64, String)> = Vec::new();
    for entry in fs::read_dir(&path).map_err(map_io)? {
        let entry = entry.map_err(map_io)?;
        let metadata = entry.metadata().map_err(map_io)?;
        entries.push((
            metadata.is_dir(),
            metadata.len(),
            entry.file_name().to_string_lossy().to_string(),
        ));
        if entries.len() >= MAX_WALK_ENTRIES {
            break;
        }
    }
    entries.sort_by(|a, b| a.2.to_lowercase().cmp(&b.2.to_lowercase()));
    if entries.is_empty() {
        return Ok(format!("{} is empty", path.display()));
    }
    let mut out = String::new();
    for (is_dir, size, name) in entries.iter().take(limit) {
        out.push_str(&format!(
            "{} {:>10} {}\n",
            if *is_dir { "d" } else { "f" },
            size,
            name
        ));
    }
    if entries.len() > limit {
        out.push_str(&format!(
            "[{} more entries omitted]\n",
            entries.len() - limit
        ));
    }
    Ok(out.trim_end().to_string())
}

fn glob_files(scope: &Scope, args: &serde_json::Value) -> Result<String, ToolError> {
    let pattern = required_str(args, "pattern")?;
    let matcher = globset::Glob::new(pattern)
        .map_err(|error| ToolError::invalid_arguments(format!("invalid glob: {error}")))?
        .compile_matcher();
    let base = match arg_str(args, "path") {
        Some(raw) => scope.resolve(raw, true)?,
        None => scope.root.clone(),
    };
    if !base.is_dir() {
        return Err(ToolError::invalid_arguments(format!(
            "'{}' is not a directory",
            base.display()
        )));
    }
    let limit = arg_usize(args, "limit")
        .unwrap_or(MAX_RESULTS)
        .min(MAX_RESULTS);
    let mut hits: Vec<String> = Vec::new();
    walk_files(&base, &mut |path| {
        let relative = relative_display(&base, path);
        if matcher.is_match(&relative) {
            hits.push(relative_display(&scope.root, path));
        }
        hits.len() < limit
    })?;
    if hits.is_empty() {
        return Ok(format!("no files matched '{pattern}'"));
    }
    Ok(format!("{} match(es):\n{}", hits.len(), hits.join("\n")))
}

fn grep_files(scope: &Scope, args: &serde_json::Value) -> Result<String, ToolError> {
    let pattern = required_str(args, "pattern")?;
    let regex = regex::Regex::new(pattern)
        .map_err(|error| ToolError::invalid_arguments(format!("invalid regex: {error}")))?;
    let matcher = match arg_str(args, "glob") {
        Some(glob) => Some(
            globset::Glob::new(glob)
                .map_err(|error| ToolError::invalid_arguments(format!("invalid glob: {error}")))?
                .compile_matcher(),
        ),
        None => None,
    };
    let base = match arg_str(args, "path") {
        Some(raw) => scope.resolve(raw, true)?,
        None => scope.root.clone(),
    };
    let limit = arg_usize(args, "limit")
        .unwrap_or(MAX_RESULTS)
        .min(MAX_RESULTS);
    let mut hits: Vec<String> = Vec::new();
    {
        let mut scan = |path: &Path| -> Result<bool, ToolError> {
            if let Some(matcher) = &matcher {
                if !matcher.is_match(relative_display(&base, path)) {
                    return Ok(true);
                }
            }
            let metadata = fs::metadata(path).map_err(map_io)?;
            if metadata.len() > MAX_SCAN_BYTES {
                return Ok(true);
            }
            let bytes = match fs::read(path) {
                Ok(bytes) => bytes,
                Err(_) => return Ok(true),
            };
            if bytes.iter().take(8_192).any(|byte| *byte == 0) {
                return Ok(true);
            }
            let text = String::from_utf8_lossy(&bytes);
            for (number, line) in text.lines().enumerate() {
                if regex.is_match(line) {
                    hits.push(format!(
                        "{}:{}:{}",
                        relative_display(&scope.root, path),
                        number + 1,
                        line.trim_end()
                    ));
                    if hits.len() >= limit {
                        return Ok(false);
                    }
                }
            }
            Ok(true)
        };
        if base.is_file() {
            let _ = scan(&base)?;
        } else if base.is_dir() {
            walk_files(&base, &mut |path| scan(path).unwrap_or(false))?;
        } else {
            return Err(ToolError::invalid_arguments(format!(
                "'{}' is neither a file nor a directory",
                base.display()
            )));
        }
    }
    if hits.is_empty() {
        return Ok(format!("no lines matched '{pattern}'"));
    }
    Ok(format!("{} match(es):\n{}", hits.len(), hits.join("\n")))
}

/// Walks regular files under root, skipping vendored/build directories.
/// The visitor returns false to stop early. Symlinks are never followed.
fn walk_files(root: &Path, visitor: &mut impl FnMut(&Path) -> bool) -> Result<(), ToolError> {
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    let mut seen = 0usize;
    while let Some((dir, depth)) = stack.pop() {
        if depth > MAX_DEPTH {
            continue;
        }
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for entry in entries {
            let Ok(entry) = entry else { continue };
            let path = entry.path();
            let Ok(metadata) = fs::symlink_metadata(&path) else {
                continue;
            };
            if metadata.file_type().is_symlink() {
                continue;
            }
            seen += 1;
            if seen > MAX_WALK_ENTRIES {
                return Ok(());
            }
            if metadata.is_dir() {
                let name = path
                    .file_name()
                    .map(|name| name.to_string_lossy().to_string())
                    .unwrap_or_default();
                if SKIP_DIRS.contains(&name.as_str()) {
                    continue;
                }
                stack.push((path, depth + 1));
            } else if metadata.is_file() && !visitor(&path) {
                return Ok(());
            }
        }
    }
    Ok(())
}

fn relative_display(root: &Path, path: &Path) -> String {
    let relative = path.strip_prefix(root).unwrap_or(path);
    relative.to_string_lossy().replace('\\', "/")
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::Session;
    use crate::store::migrations;
    use crate::store::repos::workspaces::WorkspaceEntry;
    use crate::store::repos::{sessions as session_repo, work_directories, workspaces};

    fn seed(db_path: &str, session_id: &str, root: &Path) {
        let db = Db::open(db_path).expect("open db");
        migrations::run(&db.0).expect("migrate");
        session_repo::insert(&db.0, &Session::new_chat(session_id.into(), "t".into(), 1))
            .expect("session");
        session_repo::set_workspace_id(&db.0, session_id, "w1").expect("workspace");
        workspaces::insert(
            &db.0,
            &WorkspaceEntry {
                id: "w1".into(),
                root_path: root.to_string_lossy().to_string(),
                color_tag: "paper-yellow".into(),
                created_at: 1,
                is_active: false,
                is_pinned: false,
                name: None,
            },
        )
        .expect("workspace row");
        work_directories::add(&db.0, "w1", &root.to_string_lossy(), "dir").expect("dir");
        let dir = work_directories::find_by_path(&db.0, &root.to_string_lossy())
            .expect("find dir")
            .expect("dir exists");
        session_repo::set_work_directory(&db.0, session_id, &dir.id).expect("bind");
    }

    fn ctx(db_path: &str, allow_outside: bool) -> ToolContext {
        let mut ctx = ToolContext::minimal(db_path);
        ctx.session_id = Some("s1".into());
        ctx.authorization_handled = allow_outside;
        ctx
    }

    fn run(kind: HostToolKind, ctx: &ToolContext, args: Value) -> Result<String, ToolError> {
        execute(kind, ctx, &args)
    }

    #[test]
    fn reads_relative_and_absolute_paths_inside_bound_root() {
        let tmp = tempfile::tempdir().expect("tmp");
        let db_path = tmp.path().join("nuomi.db").to_string_lossy().to_string();
        seed(&db_path, "s1", tmp.path());
        fs::write(tmp.path().join("note.txt"), "alpha\nbeta\n").expect("write");
        let ctx = ctx(&db_path, false);
        let relative =
            run(HostToolKind::ReadFile, &ctx, json!({"path": "note.txt"})).expect("relative read");
        assert_eq!(relative, "alpha\nbeta");
        let absolute = run(
            HostToolKind::ReadFile,
            &ctx,
            json!({"path": tmp.path().join("note.txt").to_string_lossy()}),
        )
        .expect("absolute read");
        assert_eq!(absolute, "alpha\nbeta");
    }

    #[test]
    fn denies_paths_outside_the_bound_root() {
        let tmp = tempfile::tempdir().expect("tmp");
        let parent = tmp.path().parent().expect("parent");
        let outside = tempfile::Builder::new()
            .prefix("nuomi-outside-")
            .tempdir_in(parent)
            .expect("outside");
        let db_path = tmp.path().join("nuomi.db").to_string_lossy().to_string();
        seed(&db_path, "s1", tmp.path());
        fs::write(outside.path().join("secret.txt"), "nope").expect("write");
        let ctx = ctx(&db_path, false);
        let error = run(
            HostToolKind::ReadFile,
            &ctx,
            json!({"path": outside.path().join("secret.txt").to_string_lossy()}),
        )
        .expect_err("outside read must fail");
        assert_eq!(error.code, ToolErrorCode::PermissionDenied);
        let escaped = format!(
            "../{}/secret.txt",
            outside.path().file_name().expect("name").to_string_lossy()
        );
        let traversal = run(HostToolKind::ReadFile, &ctx, json!({"path": escaped}))
            .expect_err("traversal must fail");
        assert_eq!(traversal.code, ToolErrorCode::PermissionDenied);
    }

    #[test]
    fn authorization_handled_permits_outside_access() {
        let tmp = tempfile::tempdir().expect("tmp");
        let parent = tmp.path().parent().expect("parent");
        let outside = tempfile::Builder::new()
            .prefix("nuomi-granted-")
            .tempdir_in(parent)
            .expect("outside");
        let db_path = tmp.path().join("nuomi.db").to_string_lossy().to_string();
        seed(&db_path, "s1", tmp.path());
        let target = outside.path().join("granted.txt");
        fs::write(&target, "granted").expect("write");
        let ctx = ctx(&db_path, true);
        let text = run(
            HostToolKind::ReadFile,
            &ctx,
            json!({"path": target.to_string_lossy()}),
        )
        .expect("authorized read");
        assert_eq!(text, "granted");
    }

    #[test]
    fn writes_create_parents_and_create_file_is_exclusive() {
        let tmp = tempfile::tempdir().expect("tmp");
        let db_path = tmp.path().join("nuomi.db").to_string_lossy().to_string();
        seed(&db_path, "s1", tmp.path());
        let ctx = ctx(&db_path, true);
        run(
            HostToolKind::WriteFile,
            &ctx,
            json!({"path": "src/deep/a.txt", "content": "hello"}),
        )
        .expect("write");
        assert_eq!(
            fs::read_to_string(tmp.path().join("src/deep/a.txt")).expect("read"),
            "hello"
        );
        run(
            HostToolKind::CreateFile,
            &ctx,
            json!({"path": "src/deep/a.txt", "content": "again"}),
        )
        .expect_err("create_file must not overwrite");
        let created = run(
            HostToolKind::CreateFile,
            &ctx,
            json!({"path": "src/deep/b.txt", "content": "new"}),
        )
        .expect("create");
        assert!(created.starts_with("created "));
    }

    #[test]
    fn deletes_files_but_refuses_directories() {
        let tmp = tempfile::tempdir().expect("tmp");
        let db_path = tmp.path().join("nuomi.db").to_string_lossy().to_string();
        seed(&db_path, "s1", tmp.path());
        fs::write(tmp.path().join("gone.txt"), "x").expect("write");
        fs::create_dir_all(tmp.path().join("src")).expect("mkdir");
        let ctx = ctx(&db_path, true);
        run(HostToolKind::DeleteFile, &ctx, json!({"path": "gone.txt"})).expect("delete");
        assert!(!tmp.path().join("gone.txt").exists());
        let error = run(HostToolKind::DeleteFile, &ctx, json!({"path": "src"}))
            .expect_err("directories refused");
        assert_eq!(error.code, ToolErrorCode::InvalidArguments);
    }

    #[test]
    fn lists_searches_globs_and_greps() {
        let tmp = tempfile::tempdir().expect("tmp");
        let db_path = tmp.path().join("nuomi.db").to_string_lossy().to_string();
        seed(&db_path, "s1", tmp.path());
        fs::create_dir_all(tmp.path().join("src/nested")).expect("mkdir");
        fs::write(tmp.path().join("src/main.rs"), "fn main() {}\n").expect("write");
        fs::write(tmp.path().join("src/nested/lib.rs"), "pub fn helper() {}\n").expect("write");
        let ctx = ctx(&db_path, false);

        let listing = run(HostToolKind::ListDir, &ctx, json!({"path": "src"})).expect("list");
        assert!(listing.contains("main.rs"));
        assert!(listing.contains("nested"));

        let found = run(
            HostToolKind::SearchFiles,
            &ctx,
            json!({"query": "lib", "path": "src"}),
        )
        .expect("search");
        assert!(found.contains("src/nested/lib.rs"));

        let globbed =
            run(HostToolKind::Glob, &ctx, json!({"pattern": "src/**/*.rs"})).expect("glob");
        assert!(globbed.contains("src/main.rs"));
        assert!(globbed.contains("src/nested/lib.rs"));

        let grepped = run(
            HostToolKind::Grep,
            &ctx,
            json!({"pattern": "fn ", "path": "src"}),
        )
        .expect("grep");
        assert!(grepped.contains("src/main.rs:1:"));
        assert!(grepped.contains("src/nested/lib.rs:1:"));
    }

    #[test]
    fn read_file_truncates_oversized_payloads() {
        let tmp = tempfile::tempdir().expect("tmp");
        let db_path = tmp.path().join("nuomi.db").to_string_lossy().to_string();
        seed(&db_path, "s1", tmp.path());
        fs::write(tmp.path().join("big.txt"), "x".repeat(MAX_READ_BYTES + 10)).expect("write");
        let ctx = ctx(&db_path, false);
        let text = run(
            HostToolKind::ReadFile,
            &ctx,
            json!({"path": "big.txt", "limit": 2}),
        )
        .expect("read");
        assert!(text.contains("truncated"));
    }

    #[test]
    fn sessions_without_a_bound_directory_are_refused() {
        let tmp = tempfile::tempdir().expect("tmp");
        let db_path = tmp.path().join("nuomi.db").to_string_lossy().to_string();
        let db = Db::open(&db_path).expect("open");
        migrations::run(&db.0).expect("migrate");
        session_repo::insert(&db.0, &Session::new_chat("s2".into(), "t".into(), 1))
            .expect("session");
        let mut ctx = ToolContext::minimal(db_path);
        ctx.session_id = Some("s2".into());
        let error = run(HostToolKind::ListDir, &ctx, json!({})).expect_err("unbound");
        assert_eq!(error.code, ToolErrorCode::PermissionDenied);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_escapes_are_rejected() {
        let tmp = tempfile::tempdir().expect("tmp");
        let parent = tmp.path().parent().expect("parent");
        let outside = tempfile::Builder::new()
            .prefix("nuomi-link-")
            .tempdir_in(parent)
            .expect("outside");
        let db_path = tmp.path().join("nuomi.db").to_string_lossy().to_string();
        seed(&db_path, "s1", tmp.path());
        fs::write(outside.path().join("secret.txt"), "nope").expect("write");
        std::os::unix::fs::symlink(
            outside.path().join("secret.txt"),
            tmp.path().join("link.txt"),
        )
        .expect("symlink");
        let ctx = ctx(&db_path, false);
        let error = run(HostToolKind::ReadFile, &ctx, json!({"path": "link.txt"}))
            .expect_err("symlink escape");
        assert_eq!(error.code, ToolErrorCode::PermissionDenied);
    }

    #[test]
    fn writes_outside_the_bound_root_are_denied_without_a_gate() {
        let tmp = tempfile::tempdir().expect("tmp");
        let parent = tmp.path().parent().expect("parent");
        let outside = tempfile::Builder::new()
            .prefix("nuomi-write-")
            .tempdir_in(parent)
            .expect("outside");
        let db_path = tmp.path().join("nuomi.db").to_string_lossy().to_string();
        seed(&db_path, "s1", tmp.path());
        let ctx = ctx(&db_path, false);
        let error = run(
            HostToolKind::WriteFile,
            &ctx,
            json!({"path": outside.path().join("x.txt").to_string_lossy(), "content": "x"}),
        )
        .expect_err("outside write");
        assert_eq!(error.code, ToolErrorCode::PermissionDenied);
        assert!(!outside.path().join("x.txt").exists());
    }

    #[test]
    fn deletes_outside_the_bound_root_are_denied_without_a_gate() {
        let tmp = tempfile::tempdir().expect("tmp");
        let parent = tmp.path().parent().expect("parent");
        let outside = tempfile::Builder::new()
            .prefix("nuomi-delete-")
            .tempdir_in(parent)
            .expect("outside");
        let target = outside.path().join("keep.txt");
        fs::write(&target, "keep").expect("write");
        let db_path = tmp.path().join("nuomi.db").to_string_lossy().to_string();
        seed(&db_path, "s1", tmp.path());
        let ctx = ctx(&db_path, false);
        let error = run(
            HostToolKind::DeleteFile,
            &ctx,
            json!({"path": target.to_string_lossy()}),
        )
        .expect_err("outside delete");
        assert_eq!(error.code, ToolErrorCode::PermissionDenied);
        assert!(target.exists());
    }
}
