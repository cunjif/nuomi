//! `plugin.toml` manifest: parsing, validation, unknown-key warnings.
//!
//! Format reference: docs/plugins/plugin-format.md (ADR 0009).

use std::path::{Path, PathBuf};

use serde::Deserialize;

use super::protocol::NPP_API_VERSION;

/// Manifest parse/validation failure. Never crashes boot — the loader turns
/// these into `LoadOutcome::Failed` entries.
#[derive(Debug, thiserror::Error)]
#[error("invalid plugin manifest: {0}")]
pub struct ManifestError(pub String);

fn invalid<T>(msg: impl Into<String>) -> Result<T, ManifestError> {
    Err(ManifestError(msg.into()))
}

/// `[permissions]` — v1: declared + displayed, not enforced (ADR 0009 §5).
/// TOML dotted keys (`fs.read`) nest, hence the two-level struct.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Permissions {
    #[serde(default)]
    pub fs: FsPermissions,
    #[serde(default)]
    pub network: Vec<String>,
    #[serde(default)]
    pub shell: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct FsPermissions {
    #[serde(default)]
    pub read: Vec<String>,
    #[serde(default)]
    pub write: Vec<String>,
}

/// ADR-0045: scheduling/approval metadata declared in the manifest. First
/// party tools must declare it; NPP tools may omit it (strict mode then
/// skips the tool instead of rejecting the whole plugin).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ToolAnnotationsSpec {
    pub read_only: bool,
    pub destructive: bool,
    pub idempotent: bool,
    pub open_world: bool,
    #[serde(default)]
    pub requires_approval: Option<bool>,
    #[serde(default)]
    pub max_output_chars: Option<usize>,
}

/// One `[[tools]]` entry. `input` is a JSON Schema object.
#[derive(Debug, Clone, Deserialize)]
pub struct ToolContribution {
    pub name: String,
    #[serde(default)]
    pub annotations: Option<ToolAnnotationsSpec>,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_input_schema")]
    pub input: serde_json::Value,
    #[serde(default = "default_tool_timeout_ms")]
    pub timeout_ms: u64,
}

fn default_input_schema() -> serde_json::Value {
    serde_json::json!({ "type": "object" })
}

fn default_tool_timeout_ms() -> u64 {
    10_000
}

/// Hook points mirror `plugins::hooks::HookPoint` but are parsed from strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookPointSpec {
    PreToolCall,
    PostToolCall,
    SessionStart,
    SessionEnd,
}

impl HookPointSpec {
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        match raw {
            "pre_tool_call" => Some(Self::PreToolCall),
            "post_tool_call" => Some(Self::PostToolCall),
            "session_start" => Some(Self::SessionStart),
            "session_end" => Some(Self::SessionEnd),
            _ => None,
        }
    }

    /// Maps onto the kernel hook point for `HookRegistry::add`.
    pub fn to_kernel(self) -> crate::plugins::hooks::HookPoint {
        match self {
            Self::PreToolCall => crate::plugins::hooks::HookPoint::PreToolCall,
            Self::PostToolCall => crate::plugins::hooks::HookPoint::PostToolCall,
            Self::SessionStart => crate::plugins::hooks::HookPoint::SessionStart,
            Self::SessionEnd => crate::plugins::hooks::HookPoint::SessionEnd,
        }
    }
}

/// One `[[hooks]]` entry.
#[derive(Debug, Clone, Deserialize)]
pub struct HookContribution {
    pub point: String,
    #[serde(default = "default_hook_order")]
    pub order: u32,
}

fn default_hook_order() -> u32 {
    100
}

/// One `[[events]]` entry. Supports `*`, exact, dot-prefix (`session`) and
/// the documented trailing-wildcard spelling (`session.*`).
#[derive(Debug, Clone, Deserialize)]
pub struct EventSubscription {
    pub topic: String,
}

/// One `[[editor.commands]]` entry: a slash command backed by an existing
/// `[[tools]]` entry (the mapping is enforced at validation time).
#[derive(Debug, Clone, Deserialize)]
pub struct EditorCommandContribution {
    /// Slash-command name; exposed to the user as `/<plugin_id>.<name>`.
    pub name: String,
    #[serde(default)]
    pub title: String,
    /// Bare tool name from this plugin's `[[tools]]`.
    pub tool: String,
}

/// One `[[editor.overlays]]` entry: a URL the shell renders in a sandboxed
/// iframe overlay. Only `https://` or loopback `http://` URLs are accepted.
#[derive(Debug, Clone, Deserialize)]
pub struct EditorOverlayContribution {
    pub id: String,
    #[serde(default)]
    pub title: String,
    pub url: String,
    #[serde(default = "default_overlay_width")]
    pub width: u32,
    #[serde(default = "default_overlay_height")]
    pub height: u32,
}

fn default_overlay_width() -> u32 {
    320
}

fn default_overlay_height() -> u32 {
    240
}

/// The `[config]` section: declares the plugin provides a configuration page
/// (ADR 0036). When present, the host shows a "Configure" button on the
/// plugin card and the plugin must implement `config/schema`, `config/get`,
/// `config/set` NPP methods. v1 is a presence-only flag.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ConfigSection {}

/// The `[editor]` section: editor-extension contributions served over the
/// additive NPP v1 methods `editor/hover` / `editor/symbols` / `editor/command`
/// (host→plugin; see `editor_bridge.rs`). Declared capabilities are the
/// permission boundary — the host never calls a method the manifest omitted.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct EditorSection {
    /// Monaco language ids the hover/symbol providers serve; `["*"]` = all.
    #[serde(default)]
    pub languages: Vec<String>,
    /// Plugin implements `editor/hover`.
    #[serde(default)]
    pub hover: bool,
    /// Plugin implements `editor/symbols`.
    #[serde(default)]
    pub symbols: bool,
    #[serde(default)]
    pub commands: Vec<EditorCommandContribution>,
    #[serde(default)]
    pub overlays: Vec<EditorOverlayContribution>,
}

impl EditorSection {
    /// True when the section declares no contributions at all. Note that
    /// `languages` alone is NOT a contribution — it only scopes hover/symbols,
    /// so `[editor] languages = ["markdown"]` with nothing else reports `true`
    /// and the plugin is never registered on the editor bridge.
    pub fn has_no_contributions(&self) -> bool {
        !self.hover && !self.symbols && self.commands.is_empty() && self.overlays.is_empty()
    }
}

/// Overlay URLs must be `https://…` or plain-http loopback only (dev servers).
fn is_allowed_overlay_url(url: &str) -> bool {
    if let Some(rest) = url.strip_prefix("https://") {
        return !rest.is_empty();
    }
    if let Some(rest) = url.strip_prefix("http://") {
        let host = rest.split(['/', ':', '?', '#']).next().unwrap_or("");
        return host == "localhost" || host == "127.0.0.1";
    }
    false
}

fn default_true() -> bool {
    true
}

/// One `[[sdk]]` entry: declares a language runtime/build/LSP contribution
/// (ADR-0035). A plugin may contribute multiple languages, each with
/// optional runtime, build, and LSP sub-sections.
#[derive(Debug, Clone, Deserialize)]
pub struct SdkContribution {
    /// Language identifier (e.g. "python", "elixir").
    pub language: String,
    /// Human-readable label for UI display.
    #[serde(default)]
    pub label: String,
    /// File extensions associated with this language.
    #[serde(default)]
    pub file_extensions: Vec<String>,
    /// Runtime configuration (how to run code).
    #[serde(default)]
    pub runtime: Option<SdkRuntimeContribution>,
    /// Build configuration (how to build/compile).
    #[serde(default)]
    pub build: Option<SdkBuildContribution>,
    /// LSP configuration (server command, args, install source).
    #[serde(default)]
    pub lsp: Option<SdkLspContribution>,
}

/// `[sdk.runtime]` sub-section.
#[derive(Debug, Clone, Deserialize)]
pub struct SdkRuntimeContribution {
    pub command: String,
    #[serde(default)]
    pub args: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub pre_run_command: Option<String>,
    #[serde(default)]
    pub working_dir: Option<String>,
    #[serde(default)]
    pub env_vars: Vec<(String, String)>,
}

/// `[sdk.build]` sub-section.
#[derive(Debug, Clone, Deserialize)]
pub struct SdkBuildContribution {
    pub command: String,
    #[serde(default)]
    pub args: String,
    #[serde(default)]
    pub pre_run_command: Option<String>,
    #[serde(default)]
    pub working_dir: Option<String>,
}

/// `[sdk.lsp]` sub-section.
#[derive(Debug, Clone, Deserialize)]
pub struct SdkLspContribution {
    pub server_command: String,
    #[serde(default)]
    pub server_args: Vec<String>,
    #[serde(default)]
    pub install_source: Option<String>,
    #[serde(default)]
    pub install_repo: Option<String>,
    #[serde(default)]
    pub install_package: Option<String>,
    #[serde(default)]
    pub asset_glob: Option<String>,
    #[serde(default)]
    pub requires_runtime: Option<String>,
    /// Optional host-side detection strategy (ADR-0035 §4). When present the
    /// host probes these candidates itself instead of calling `sdk/detect`.
    #[serde(default)]
    pub detection: Option<SdkLspDetection>,
}

/// `[sdk.lsp.detection]` sub-section: a static detection strategy the host
/// can execute without a process round-trip.
#[derive(Debug, Clone, Deserialize)]
pub struct SdkLspDetection {
    /// Commands to probe on `PATH`, in priority order.
    #[serde(default)]
    pub candidates: Vec<String>,
    /// Environment variables holding additional bin directories to probe.
    /// A variable may be a single directory or a PATH-style list.
    #[serde(default)]
    pub env_bin_dirs: Vec<String>,
}

/// ADR-0039: lazy activation. When `lazy = true` the plugin process is only
/// spawned on first use and unloaded after the idle timeout; manifest static
/// contributions (SDK entries, tool declarations, [config]/[editor] capability
/// bits) register at boot without a process. Plugins declaring hooks or
/// events are always eager (hot-path dispatch must not eat a spawn), as are
/// plugins with `keep_alive = true`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ActivationSection {
    #[serde(default)]
    pub lazy: bool,
}

/// The parsed manifest. Field order follows docs/plugins/plugin-format.md.
#[derive(Debug, Clone, Deserialize)]
pub struct PluginManifest {
    pub id: String,
    pub name: String,
    pub version: String,
    pub api_version: u32,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub authors: Vec<String>,
    #[serde(default)]
    pub license: Option<String>,
    pub entry: Vec<String>,
    #[serde(default)]
    pub permissions: Permissions,
    #[serde(default)]
    pub tools: Vec<ToolContribution>,
    #[serde(default)]
    pub hooks: Vec<HookContribution>,
    #[serde(default)]
    pub events: Vec<EventSubscription>,
    #[serde(default)]
    pub editor: Option<EditorSection>,
    /// ADR-0036: plugin configuration page. When present, the host shows a
    /// "Configure" button and the plugin must implement config NPP methods.
    #[serde(default)]
    pub config: Option<ConfigSection>,
    /// ADR-0035: SDK & runtime environment contributions.
    #[serde(default)]
    pub sdk: Vec<SdkContribution>,
    /// ADR-0039: lazy activation policy. Absent = eager (pre-ADR behavior).
    #[serde(default)]
    pub activation: Option<ActivationSection>,
    /// ADR-0039: opt out of lazy activation explicitly (keeps the process
    /// resident even if `[activation] lazy = true` is set).
    #[serde(default)]
    pub keep_alive: bool,
    /// ADR-0025 §3 Slice 4: tracks which evolution snapshot produced this
    /// plugin. `None` for manually-installed plugins; `Some(id)` for
    /// self-evolution-generated plugins in `.nuomi/plugins/evolved/`.
    #[serde(default)]
    pub evolution_snapshot_id: Option<String>,
}

/// Bare-key charset shared by `id` and tool names (kebab-case).
fn is_kebab(raw: &str) -> bool {
    let mut chars = raw.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase())
        && raw
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

impl PluginManifest {
    /// Parses and validates `plugin.toml` inside `dir`; unknown top-level /
    /// permissions keys are warned (forward compatibility), not rejected.
    pub fn load(dir: &Path) -> Result<Self, ManifestError> {
        let path = dir.join("plugin.toml");
        let raw = std::fs::read_to_string(&path)
            .map_err(|e| ManifestError(format!("{} unreadable: {e}", path.display())))?;
        let table: toml::Table = raw
            .parse()
            .map_err(|e| ManifestError(format!("{} is not valid TOML: {e}", path.display())))?;
        Self::warn_unknown_keys(&table);
        let manifest: PluginManifest = table
            .clone()
            .try_into()
            .map_err(|e| ManifestError(format!("{} schema mismatch: {e}", path.display())))?;
        manifest.validate()?;
        Ok(manifest)
    }

    fn warn_unknown_keys(table: &toml::Table) {
        const KNOWN: &[&str] = &[
            "id",
            "name",
            "version",
            "api_version",
            "description",
            "authors",
            "license",
            "entry",
            "permissions",
            "tools",
            "hooks",
            "events",
            "editor",
            "config",
            "sdk",
            "activation",
            "keep_alive",
        ];
        for key in table.keys() {
            if !KNOWN.contains(&key.as_str()) {
                tracing::warn!(
                    "plugin.toml: unknown top-level key '{key}' ignored (forward compat)"
                );
            }
        }
        if let Some(perms) = table.get("permissions").and_then(|v| v.as_table()) {
            for key in perms.keys() {
                if !matches!(key.as_str(), "fs" | "network" | "shell") {
                    tracing::warn!(
                        "plugin.toml: unknown permissions key '{key}' ignored (forward compat)"
                    );
                }
            }
        }
    }

    /// ADR-0039: true when this plugin should be lazily activated. Hooks and
    /// events force eager (hot-path dispatch), as does `keep_alive`.
    pub fn is_lazy(&self) -> bool {
        self.activation.as_ref().is_some_and(|a| a.lazy)
            && !self.keep_alive
            && self.hooks.is_empty()
            && self.events.is_empty()
    }

    fn validate(&self) -> Result<(), ManifestError> {
        if self.activation.as_ref().is_some_and(|a| a.lazy)
            && (!self.hooks.is_empty() || !self.events.is_empty())
        {
            tracing::warn!(
                plugin = %self.id,
                "plugin.toml requests [activation] lazy but declares hooks/events; \
                 hot-path plugins stay eager (ADR-0039)"
            );
        }
        if !is_kebab(&self.id) {
            return invalid(format!("id '{}' must match ^[a-z][a-z0-9-]*$", self.id));
        }
        if self.name.trim().is_empty() {
            return invalid("name must not be empty");
        }
        if self.api_version == 0 || self.api_version > NPP_API_VERSION {
            return invalid(format!(
                "api_version {} unsupported (host speaks <= {NPP_API_VERSION})",
                self.api_version
            ));
        }
        if self.entry.is_empty() || self.entry.iter().any(String::is_empty) {
            return invalid("entry must be a non-empty argv array (no empty elements)");
        }
        for tool in &self.tools {
            if !is_kebab(&tool.name) {
                return invalid(format!("tool name '{}' must be kebab-case", tool.name));
            }
            if tool.timeout_ms == 0 {
                return invalid(format!("tool '{}' timeout_ms must be > 0", tool.name));
            }
        }
        for hook in &self.hooks {
            if HookPointSpec::parse(&hook.point).is_none() {
                return invalid(format!(
                    "hook point '{}' must be one of pre_tool_call|post_tool_call|session_start|session_end",
                    hook.point
                ));
            }
        }
        for event in &self.events {
            if event.topic.trim().is_empty() {
                return invalid("event topic must not be empty");
            }
        }
        if let Some(editor) = &self.editor {
            self.validate_editor(editor)?;
        }
        for sdk in &self.sdk {
            if sdk.language.trim().is_empty() {
                return invalid("sdk language must not be empty");
            }
            if let Some(runtime) = &sdk.runtime {
                if runtime.command.trim().is_empty() {
                    return invalid(format!(
                        "sdk.runtime.command for '{}' must not be empty",
                        sdk.language
                    ));
                }
            }
            if let Some(build) = &sdk.build {
                if build.command.trim().is_empty() {
                    return invalid(format!(
                        "sdk.build.command for '{}' must not be empty",
                        sdk.language
                    ));
                }
            }
            if let Some(lsp) = &sdk.lsp {
                if lsp.server_command.trim().is_empty() {
                    return invalid(format!(
                        "sdk.lsp.server_command for '{}' must not be empty",
                        sdk.language
                    ));
                }
                if let Some(detection) = &lsp.detection {
                    let empty = detection
                        .candidates
                        .iter()
                        .any(|candidate| candidate.trim().is_empty());
                    if empty
                        || (detection.candidates.is_empty() && detection.env_bin_dirs.is_empty())
                    {
                        return invalid(format!(
                            "sdk.lsp.detection for '{}' needs non-empty candidates",
                            sdk.language
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    fn validate_editor(&self, editor: &EditorSection) -> Result<(), ManifestError> {
        if (editor.hover || editor.symbols) && editor.languages.is_empty() {
            return invalid("editor.hover/symbols require a non-empty editor.languages list");
        }
        let mut command_names = std::collections::HashSet::new();
        for command in &editor.commands {
            if !is_kebab(&command.name) {
                return invalid(format!(
                    "editor command name '{}' must be kebab-case",
                    command.name
                ));
            }
            if !command_names.insert(command.name.as_str()) {
                return invalid(format!(
                    "editor command '{}' is declared twice",
                    command.name
                ));
            }
            if !self.tools.iter().any(|t| t.name == command.tool) {
                return invalid(format!(
                    "editor command '{}' maps to undeclared tool '{}'",
                    command.name, command.tool
                ));
            }
        }
        let mut overlay_ids = std::collections::HashSet::new();
        for overlay in &editor.overlays {
            if overlay.id.trim().is_empty() {
                return invalid("editor overlay id must not be empty");
            }
            if !overlay_ids.insert(overlay.id.as_str()) {
                return invalid(format!("editor overlay '{}' is declared twice", overlay.id));
            }
            if !is_allowed_overlay_url(&overlay.url) {
                return invalid(format!(
                    "editor overlay '{}' url must be https:// or http://localhost",
                    overlay.id
                ));
            }
        }
        Ok(())
    }

    /// The argv for the plugin process. Paths are used as authored: the
    /// program name resolves via PATH, and relative entry paths resolve
    /// against the plugin directory because the process is spawned with
    /// `current_dir` set to it (`PluginProcess::spawn`).
    pub fn resolved_entry(&self, _dir: &Path) -> Vec<PathBuf> {
        self.entry.iter().map(PathBuf::from).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_manifest(dir: &Path, body: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("plugin.toml"), body).unwrap();
    }

    #[test]
    fn parses_full_manifest() {
        let dir = tempfile::tempdir().unwrap();
        write_manifest(
            dir.path(),
            r#"
id = "upper"
name = "Upper"
version = "0.1.0"
api_version = 1
entry = ["node", "plugin.cjs"]
[permissions]
fs.read = ["./data/**"]
network = ["api.example.com"]
shell = false
[[tools]]
name = "upper"
description = "up"
input = { type = "object" }
timeout_ms = 2000
[[hooks]]
point = "post_tool_call"
order = 42
[[events]]
topic = "session.*"
"#,
        );
        let manifest = PluginManifest::load(dir.path()).unwrap();
        assert_eq!(manifest.id, "upper");
        assert_eq!(manifest.tools.len(), 1);
        assert_eq!(manifest.tools[0].timeout_ms, 2000);
        assert_eq!(manifest.hooks[0].order, 42);
        assert_eq!(manifest.permissions.fs.read, vec!["./data/**".to_string()]);
        let entry = manifest.resolved_entry(dir.path());
        assert_eq!(entry[1], Path::new("plugin.cjs"));
    }

    #[test]
    fn unknown_keys_are_ignored_not_rejected() {
        let dir = tempfile::tempdir().unwrap();
        write_manifest(
            dir.path(),
            r#"
id = "fut"
name = "Future"
version = "0.1.0"
api_version = 1
entry = ["run"]
brand_new_capability = true
"#,
        );
        assert!(PluginManifest::load(dir.path()).is_ok());
    }

    #[test]
    fn rejects_bad_id_and_api_version_and_entry() {
        let base = r#"
id = "ok"
name = "X"
version = "0.1.0"
api_version = 1
entry = ["run"]
"#;
        let bodies = [
            (base.replace("id = \"ok\"", "id = \"UPPER\""), "id"),
            (
                base.replace("api_version = 1", "api_version = 99"),
                "api_version",
            ),
            (base.replace("entry = [\"run\"]", "entry = []"), "entry"),
        ];
        for (body, needle) in bodies {
            let dir = tempfile::tempdir().unwrap();
            write_manifest(dir.path(), &body);
            let err = PluginManifest::load(dir.path()).unwrap_err().to_string();
            assert!(err.contains(needle), "{err}");
        }
    }

    #[test]
    fn hook_point_must_be_known() {
        let dir = tempfile::tempdir().unwrap();
        write_manifest(
            dir.path(),
            r#"
id = "h"
name = "H"
version = "0.1.0"
api_version = 1
entry = ["run"]
[[hooks]]
point = "lunchtime"
"#,
        );
        let err = PluginManifest::load(dir.path()).unwrap_err().to_string();
        assert!(err.contains("hook point"), "{err}");
    }

    #[test]
    fn parses_editor_section() {
        let dir = tempfile::tempdir().unwrap();
        write_manifest(
            dir.path(),
            r#"
id = "mdx"
name = "Mdx"
version = "0.1.0"
api_version = 1
entry = ["python", "plugin.py"]
[[tools]]
name = "to-upper"
[editor]
languages = ["markdown"]
hover = true
symbols = true
[[editor.commands]]
name = "ask"
title = "Ask mdx"
tool = "to-upper"
[[editor.overlays]]
id = "stats"
title = "Stats"
url = "https://plugins.example.com/stats"
width = 400
height = 300
"#,
        );
        let manifest = PluginManifest::load(dir.path()).unwrap();
        let editor = manifest.editor.expect("editor section parsed");
        assert_eq!(editor.languages, vec!["markdown".to_string()]);
        assert!(editor.hover && editor.symbols);
        assert_eq!(editor.commands.len(), 1);
        assert_eq!(editor.commands[0].tool, "to-upper");
        assert_eq!(editor.overlays[0].width, 400);
        assert_eq!(editor.overlays[0].height, 300);
        assert!(!editor.has_no_contributions());
    }

    #[test]
    fn editor_languages_alone_is_not_a_contribution() {
        let dir = tempfile::tempdir().unwrap();
        write_manifest(
            dir.path(),
            r#"
id = "e"
name = "E"
version = "0.1.0"
api_version = 1
entry = ["run"]
[editor]
languages = ["markdown"]
"#,
        );
        // `languages` only scopes hover/symbols — it contributes nothing on
        // its own, so the plugin must not be registered on the editor bridge.
        let manifest = PluginManifest::load(dir.path()).unwrap();
        assert!(manifest.editor.unwrap().has_no_contributions());
    }

    #[test]
    fn editor_without_section_is_none() {
        let dir = tempfile::tempdir().unwrap();
        write_manifest(
            dir.path(),
            r#"
id = "plain"
name = "P"
version = "0.1.0"
api_version = 1
entry = ["run"]
"#,
        );
        let manifest = PluginManifest::load(dir.path()).unwrap();
        assert!(manifest.editor.is_none());
    }

    #[test]
    fn editor_command_must_map_to_declared_tool() {
        let base = r#"
id = "e"
name = "E"
version = "0.1.0"
api_version = 1
entry = ["run"]
[editor]
languages = ["*"]
[[editor.commands]]
name = "ask"
tool = "ghost"
"#;
        let dir = tempfile::tempdir().unwrap();
        write_manifest(dir.path(), base);
        let err = PluginManifest::load(dir.path()).unwrap_err().to_string();
        assert!(err.contains("undeclared tool"), "{err}");
    }

    #[test]
    fn editor_hover_requires_languages() {
        let dir = tempfile::tempdir().unwrap();
        write_manifest(
            dir.path(),
            r#"
id = "e"
name = "E"
version = "0.1.0"
api_version = 1
entry = ["run"]
[editor]
hover = true
"#,
        );
        let err = PluginManifest::load(dir.path()).unwrap_err().to_string();
        assert!(err.contains("languages"), "{err}");
    }

    #[test]
    fn editor_overlay_url_must_be_https_or_loopback() {
        let make = |url: &str| {
            format!(
                r#"
id = "e"
name = "E"
version = "0.1.0"
api_version = 1
entry = ["run"]
[editor]
[[editor.overlays]]
id = "panel"
url = "{url}"
"#
            )
        };
        for (url, ok) in [
            ("https://plugins.example.com/stats", true),
            ("http://localhost:5173/panel", true),
            ("http://127.0.0.1:3000", true),
            ("http://evil.example.com", false),
            ("file:///etc/passwd", false),
            ("javascript:alert(1)", false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            write_manifest(dir.path(), &make(url));
            assert_eq!(
                PluginManifest::load(dir.path()).is_ok(),
                ok,
                "url {url} should be {}",
                if ok { "allowed" } else { "rejected" }
            );
        }
    }

    #[test]
    fn parses_sdk_section() {
        let dir = tempfile::tempdir().unwrap();
        write_manifest(
            dir.path(),
            r#"
id = "elixir-plugin"
name = "Elixir"
version = "0.1.0"
api_version = 1
entry = ["python", "plugin.py"]
[[sdk]]
language = "elixir"
label = "Elixir"
file_extensions = [".ex", ".exs"]
[sdk.runtime]
command = "elixir"
args = ""
enabled = true
[sdk.lsp]
server_command = "elixir-ls"
server_args = []
install_source = "github-release"
install_repo = "elixir-lsp/elixir-ls"
"#,
        );
        let manifest = PluginManifest::load(dir.path()).unwrap();
        assert_eq!(manifest.sdk.len(), 1);
        let sdk = &manifest.sdk[0];
        assert_eq!(sdk.language, "elixir");
        assert_eq!(sdk.label, "Elixir");
        assert_eq!(sdk.file_extensions, vec![".ex", ".exs"]);
        assert!(sdk.runtime.is_some());
        assert!(sdk.lsp.is_some());
        assert!(sdk.build.is_none());
        let runtime = sdk.runtime.as_ref().unwrap();
        assert_eq!(runtime.command, "elixir");
        let lsp = sdk.lsp.as_ref().unwrap();
        assert_eq!(lsp.server_command, "elixir-ls");
        assert_eq!(lsp.install_repo.as_deref(), Some("elixir-lsp/elixir-ls"));
    }

    #[test]
    fn sdk_section_is_optional() {
        let dir = tempfile::tempdir().unwrap();
        write_manifest(
            dir.path(),
            r#"
id = "plain"
name = "P"
version = "0.1.0"
api_version = 1
entry = ["run"]
"#,
        );
        let manifest = PluginManifest::load(dir.path()).unwrap();
        assert!(manifest.sdk.is_empty());
    }

    #[test]
    fn sdk_runtime_command_must_not_be_empty() {
        let dir = tempfile::tempdir().unwrap();
        write_manifest(
            dir.path(),
            r#"
id = "bad"
name = "B"
version = "0.1.0"
api_version = 1
entry = ["run"]
[[sdk]]
language = "python"
[sdk.runtime]
command = ""
"#,
        );
        let err = PluginManifest::load(dir.path()).unwrap_err().to_string();
        assert!(err.contains("must not be empty"), "{err}");
    }

    #[test]
    fn parses_sdk_lsp_detection() {
        let dir = tempfile::tempdir().unwrap();
        write_manifest(
            dir.path(),
            r#"
id = "elixir-plugin"
name = "Elixir"
version = "0.1.0"
api_version = 1
entry = ["python", "plugin.py"]

[[sdk]]
language = "elixir"

[sdk.lsp]
server_command = "elixir-ls"

[sdk.lsp.detection]
candidates = ["elixir-ls", "language_server.sh"]
env_bin_dirs = ["ELIXIR_LS_HOME"]
"#,
        );
        let manifest = PluginManifest::load(dir.path()).unwrap();
        let lsp = manifest.sdk[0].lsp.as_ref().unwrap();
        let detection = lsp.detection.as_ref().unwrap();
        assert_eq!(
            detection.candidates,
            vec!["elixir-ls", "language_server.sh"]
        );
        assert_eq!(detection.env_bin_dirs, vec!["ELIXIR_LS_HOME"]);
    }

    #[test]
    fn sdk_lsp_detection_needs_candidates() {
        let dir = tempfile::tempdir().unwrap();
        write_manifest(
            dir.path(),
            r#"
id = "bad"
name = "B"
version = "0.1.0"
api_version = 1
entry = ["run"]

[[sdk]]
language = "elixir"

[sdk.lsp]
server_command = "elixir-ls"

[sdk.lsp.detection]
candidates = []
"#,
        );
        let err = PluginManifest::load(dir.path()).unwrap_err().to_string();
        assert!(err.contains("sdk.lsp.detection"), "{err}");
    }

    #[test]
    fn parses_activation_section_and_keep_alive() {
        let dir = tempfile::tempdir().unwrap();
        write_manifest(
            dir.path(),
            r#"
id = "lazy-plugin"
name = "Lazy"
version = "0.1.0"
api_version = 1
entry = ["python", "plugin.py"]

[activation]
lazy = true
"#,
        );
        let manifest = PluginManifest::load(dir.path()).unwrap();
        assert!(manifest.activation.as_ref().unwrap().lazy);
        assert!(!manifest.keep_alive);
        assert!(manifest.is_lazy());
    }

    #[test]
    fn activation_defaults_to_eager() {
        let dir = tempfile::tempdir().unwrap();
        write_manifest(
            dir.path(),
            r#"
id = "plain-plugin"
name = "Plain"
version = "0.1.0"
api_version = 1
entry = ["python", "plugin.py"]
"#,
        );
        let manifest = PluginManifest::load(dir.path()).unwrap();
        assert!(manifest.activation.is_none());
        assert!(!manifest.is_lazy());
    }

    #[test]
    fn keep_alive_and_hot_path_plugins_force_eager() {
        // keep_alive overrides the lazy request.
        let dir = tempfile::tempdir().unwrap();
        write_manifest(
            dir.path(),
            r#"
id = "keeper"
name = "Keeper"
version = "0.1.0"
api_version = 1
entry = ["python", "plugin.py"]
keep_alive = true

[activation]
lazy = true
"#,
        );
        assert!(!PluginManifest::load(dir.path()).unwrap().is_lazy());

        // hooks/events are hot-path: lazy is ignored (warn, not error).
        let dir = tempfile::tempdir().unwrap();
        write_manifest(
            dir.path(),
            r#"
id = "hot-plugin"
name = "Hot"
version = "0.1.0"
api_version = 1
entry = ["python", "plugin.py"]

[activation]
lazy = true

[[hooks]]
point = "pre_tool_call"
"#,
        );
        assert!(!PluginManifest::load(dir.path()).unwrap().is_lazy());
    }
}
