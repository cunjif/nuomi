//! SDK & Runtime Environment plugin registry (ADR-0035).
//!
//! Central registry for language runtime configs, build configs, and LSP
//! detection strategies — all contributed by plugins (builtin or sideloaded)
//! via the `Plugin::init` → `Context::register_service` pattern.
//!
//! This aligns SDK & runtime configuration with the Cordis "everything is a
//! plugin" principle: the 9 built-in languages + 7 build types are
//! contributed by `BuiltinSdkPlugin`, and third-party plugins can add new
//! languages via `[[sdk]]` manifest entries.

use std::collections::HashMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;

use crate::lsp::types::{LspLanguageId, LspServerConfig};

/// Source of an SDK entry — for display and conflict resolution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SdkSource {
    /// Built into the nuomi binary (`BuiltinSdkPlugin`).
    Builtin,
    /// Contributed by a sideloaded NPP plugin.
    Sideloaded(String),
}

/// Runtime configuration for a language (how to run code).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeConfig {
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

fn default_true() -> bool {
    true
}

/// Build configuration for a language (how to build/compile).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildConfig {
    pub command: String,
    #[serde(default)]
    pub args: String,
    #[serde(default)]
    pub pre_run_command: Option<String>,
    #[serde(default)]
    pub working_dir: Option<String>,
}

/// A project-level build type (ADR-0035 §3): how to build a project detected
/// by a manifest file (`Cargo.toml`, `package.json`, …). Distinct from
/// [`BuildConfig`], which is the per-language "build this file" action.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildType {
    /// Stable key (`node`, `cargo`, …).
    pub id: String,
    /// Human-readable label for UI display.
    pub label: String,
    /// Project marker file whose presence selects this build type.
    pub manifest_file: String,
    /// Build command to run at the project root.
    pub command: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Where the build writes its artifacts (relative to the project root).
    #[serde(default)]
    pub output_dir: Option<String>,
    pub source: SdkSource,
}

/// LSP contribution within an SDK entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LspContribution {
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
}

/// A complete SDK entry for one language, contributed by a plugin.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SdkEntry {
    pub language: String,
    pub label: String,
    #[serde(default)]
    pub file_extensions: Vec<String>,
    #[serde(default)]
    pub runtime: Option<RuntimeConfig>,
    #[serde(default)]
    pub build: Option<BuildConfig>,
    #[serde(default)]
    pub lsp: Option<LspContribution>,
    pub source: SdkSource,
}

/// Trait for language-specific LSP detection strategies.
///
/// Each language's detector probes PATH and well-known SDK installation
/// locations to find an available Language Server. Built-in detectors are
/// registered by `BuiltinSdkPlugin`; third-party detectors come from
/// sideloaded plugins via `[[sdk.lsp.detection]]`.
pub trait LanguageDetector: Send + Sync {
    /// The language this detector handles (e.g. "python", "java").
    fn language(&self) -> &str;

    /// Probe for an available LSP server. Returns `None` when no candidate
    /// is found, letting the caller fall back to the registry default.
    fn detect(&self) -> Option<LspServerConfig>;
}

/// Host-side detector for a plugin-declared candidate list
/// (`[[sdk.lsp.detection]]`). Probes PATH first, then each declared
/// environment variable's bin directory, returning the first hit.
///
/// This is the alternative to `sdk/detect` for plugins that only need a
/// static candidate list: the host probes directly, with no process
/// round-trip per detection.
pub struct CandidateDetector {
    language: String,
    candidates: Vec<String>,
    env_bin_dirs: Vec<String>,
    args: Vec<String>,
}

impl CandidateDetector {
    pub fn new(
        language: impl Into<String>,
        candidates: Vec<String>,
        env_bin_dirs: Vec<String>,
        args: Vec<String>,
    ) -> Self {
        Self {
            language: language.into(),
            candidates,
            env_bin_dirs,
            args,
        }
    }
}

impl LanguageDetector for CandidateDetector {
    fn language(&self) -> &str {
        &self.language
    }

    fn detect(&self) -> Option<LspServerConfig> {
        for command in &self.candidates {
            if crate::lsp::detector::is_in_path(command) {
                return Some(
                    LspServerConfig::new(self.language.clone(), command.clone())
                        .with_args(self.args.clone()),
                );
            }
        }
        for env in &self.env_bin_dirs {
            let Some(dir) = std::env::var_os(env) else {
                continue;
            };
            for bin_dir in std::env::split_paths(&dir) {
                for command in &self.candidates {
                    let exe = if cfg!(windows) {
                        format!("{command}.exe")
                    } else {
                        command.clone()
                    };
                    let path = bin_dir.join(exe);
                    if path.is_file() {
                        return Some(
                            LspServerConfig::new(
                                self.language.clone(),
                                path.to_string_lossy().into_owned(),
                            )
                            .with_args(self.args.clone()),
                        );
                    }
                }
            }
        }
        None
    }
}

/// Field-level merge for a language entry (ADR-0038): the incoming
/// (sideloaded) contribution wins for every field it provides; absent fields
/// keep the existing value. Runtime/build/LSP are subsection-level
/// replacements — a provided subsection replaces the existing one whole.
fn merge_entry(base: SdkEntry, incoming: SdkEntry) -> SdkEntry {
    SdkEntry {
        language: base.language,
        label: if incoming.label.trim().is_empty() {
            base.label
        } else {
            incoming.label
        },
        file_extensions: if incoming.file_extensions.is_empty() {
            base.file_extensions
        } else {
            incoming.file_extensions
        },
        runtime: incoming.runtime.or(base.runtime),
        build: incoming.build.or(base.build),
        lsp: incoming.lsp.or(base.lsp),
        source: incoming.source,
    }
}

/// Central registry for SDK & runtime configuration, shared via the plugin
/// Context (same pattern as `ToolRegistry` / `HookRegistry`).
#[derive(Default)]
pub struct SdkRegistry {
    entries: RwLock<HashMap<String, SdkEntry>>,
    /// Keyed by language: one detector per language, later registrations
    /// replace earlier ones (ADR-0038: sideloaded strategies win).
    detectors: RwLock<HashMap<String, Arc<dyn LanguageDetector>>>,
    builds: RwLock<HashMap<String, BuildType>>,
}

impl SdkRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register or replace an SDK entry. User (sideloaded) contributions win
    /// over builtin ones (ADR-0038): when a sideloaded entry targets an
    /// existing language, the fields it provides replace the existing ones,
    /// and absent fields (`None` / empty label / empty file_extensions) keep
    /// the existing value — an override may be a partial tweak. Builtin
    /// contributions never clobber a sideloaded entry.
    pub async fn register_entry(&self, entry: SdkEntry) {
        let mut entries = self.entries.write().await;
        match entries.get(&entry.language) {
            Some(existing) => {
                let incoming_wins = !(existing.source != SdkSource::Builtin
                    && entry.source == SdkSource::Builtin);
                if !incoming_wins {
                    return;
                }
                if existing.source == SdkSource::Builtin
                    && entry.source != SdkSource::Builtin
                {
                    tracing::info!(
                        language = %entry.language,
                        source = ?entry.source,
                        "SDK entry overridden by sideloaded contribution (ADR-0038)"
                    );
                }
                let merged = merge_entry(existing.clone(), entry);
                entries.insert(merged.language.clone(), merged);
            }
            None => {
                entries.insert(entry.language.clone(), entry);
            }
        }
    }

    /// Register or replace a project-level build type. Sideloaded (user)
    /// contributions override builtin ones (ADR-0038); builtin contributions
    /// never clobber a sideloaded override.
    pub async fn register_build(&self, build: BuildType) {
        let mut builds = self.builds.write().await;
        if let Some(existing) = builds.get(&build.id) {
            if existing.source != SdkSource::Builtin && build.source == SdkSource::Builtin {
                return;
            }
            if existing.source == SdkSource::Builtin && build.source != SdkSource::Builtin {
                tracing::info!(
                    build = %build.id,
                    "build type overridden by sideloaded contribution (ADR-0038)"
                );
            }
        }
        builds.insert(build.id.clone(), build);
    }

    /// Get one build type by id.
    pub async fn build(&self, id: &str) -> Option<BuildType> {
        self.builds.read().await.get(id).cloned()
    }

    /// All registered build types, sorted by id for stable listings.
    pub async fn all_builds(&self) -> Vec<BuildType> {
        let builds = self.builds.read().await;
        let mut list: Vec<BuildType> = builds.values().cloned().collect();
        list.sort_by(|a, b| a.id.cmp(&b.id));
        list
    }

    /// Number of registered build types (introspection/testing).
    pub async fn build_count(&self) -> usize {
        self.builds.read().await.len()
    }

    /// Register a language detector. Later registrations for the same
    /// language replace earlier ones — sideloaded strategies (registered
    /// after builtin plugins at boot) override builtin ones (ADR-0038).
    pub async fn register_detector(&self, detector: Arc<dyn LanguageDetector>) {
        let mut detectors = self.detectors.write().await;
        detectors.insert(detector.language().to_string(), detector);
    }

    /// Get the SDK entry for a language.
    pub async fn entry(&self, language: &str) -> Option<SdkEntry> {
        self.entries.read().await.get(language).cloned()
    }

    /// Get all registered SDK entries, sorted by language for stable listings.
    pub async fn all_entries(&self) -> Vec<SdkEntry> {
        let entries = self.entries.read().await;
        let mut list: Vec<SdkEntry> = entries.values().cloned().collect();
        list.sort_by(|a, b| a.language.cmp(&b.language));
        list
    }

    /// Get all registered languages.
    pub async fn languages(&self) -> Vec<String> {
        let entries = self.entries.read().await;
        let mut langs: Vec<String> = entries.keys().cloned().collect();
        langs.sort();
        langs
    }

    /// Run the registered detector for a language, if any (the one detector
    /// per language — later registrations replace earlier ones).
    pub async fn detect(&self, language: &LspLanguageId) -> Option<LspServerConfig> {
        let detectors = self.detectors.read().await;
        detectors
            .get(language.as_str())
            .and_then(|detector| detector.detect())
    }

    /// Get the default LSP config for a language from the SDK entry's LSP
    /// contribution (the registry-default tier in the four-layer resolution).
    pub async fn default_lsp_config(&self, language: &LspLanguageId) -> Option<LspServerConfig> {
        let entries = self.entries.read().await;
        let entry = entries.get(language.as_str())?;
        let lsp = entry.lsp.as_ref()?;
        Some(
            LspServerConfig::new(language.clone(), lsp.server_command.clone())
                .with_args(lsp.server_args.clone())
                .with_enabled(true),
        )
    }

    /// Get the default runtime config for a language.
    pub async fn default_runtime_config(&self, language: &str) -> Option<RuntimeConfig> {
        self.entries
            .read()
            .await
            .get(language)
            .and_then(|e| e.runtime.clone())
    }

    /// Get the default build config for a language.
    pub async fn default_build_config(&self, language: &str) -> Option<BuildConfig> {
        self.entries
            .read()
            .await
            .get(language)
            .and_then(|e| e.build.clone())
    }

    /// Number of registered entries (introspection/testing).
    pub async fn entry_count(&self) -> usize {
        self.entries.read().await.len()
    }

    /// Number of registered detectors (introspection/testing).
    pub async fn detector_count(&self) -> usize {
        self.detectors.read().await.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn register_and_query_entry() {
        let registry = SdkRegistry::new();
        let entry = SdkEntry {
            language: "python".into(),
            label: "Python".into(),
            file_extensions: vec![".py".into()],
            runtime: Some(RuntimeConfig {
                command: "python".into(),
                args: "".into(),
                enabled: true,
                pre_run_command: None,
                working_dir: None,
                env_vars: vec![],
            }),
            build: None,
            lsp: Some(LspContribution {
                server_command: "basedpyright-langserver".into(),
                server_args: vec!["--stdio".into()],
                install_source: Some("pypi".into()),
                install_repo: None,
                install_package: Some("basedpyright".into()),
                asset_glob: None,
                requires_runtime: Some("node".into()),
            }),
            source: SdkSource::Builtin,
        };
        registry.register_entry(entry).await;
        assert_eq!(registry.entry_count().await, 1);
        assert!(registry.entry("python").await.is_some());
        assert!(registry.entry("brainfuck").await.is_none());
    }

    fn runtime(command: &str) -> RuntimeConfig {
        RuntimeConfig {
            command: command.into(),
            args: "".into(),
            enabled: true,
            pre_run_command: None,
            working_dir: None,
            env_vars: vec![],
        }
    }

    fn lsp(server: &str) -> LspContribution {
        LspContribution {
            server_command: server.into(),
            server_args: vec![],
            install_source: None,
            install_repo: None,
            install_package: None,
            asset_glob: None,
            requires_runtime: None,
        }
    }

    #[tokio::test]
    async fn sideloaded_overrides_builtin_entry_field_level() {
        let registry = SdkRegistry::new();
        let builtin = SdkEntry {
            language: "python".into(),
            label: "Python".into(),
            file_extensions: vec![".py".into()],
            runtime: Some(runtime("python")),
            build: None,
            lsp: Some(lsp("basedpyright-langserver")),
            source: SdkSource::Builtin,
        };
        // partial tweak: swaps the runtime command only; label/extensions/lsp
        // are absent and must survive from the builtin entry.
        let sideloaded = SdkEntry {
            language: "python".into(),
            label: "".into(),
            file_extensions: vec![],
            runtime: Some(runtime("python-custom")),
            build: None,
            lsp: None,
            source: SdkSource::Sideloaded("acme-python".into()),
        };
        registry.register_entry(builtin).await;
        registry.register_entry(sideloaded).await;

        let result = registry.entry("python").await.unwrap();
        assert_eq!(result.runtime.unwrap().command, "python-custom");
        assert_eq!(result.label, "Python", "empty label keeps builtin value");
        assert_eq!(result.file_extensions, vec![".py".to_string()]);
        assert!(
            result.lsp.is_some(),
            "absent lsp subsection keeps the builtin one"
        );
        assert_eq!(
            result.source,
            SdkSource::Sideloaded("acme-python".into())
        );
    }

    #[tokio::test]
    async fn builtin_never_clobbers_sideloaded_override() {
        let registry = SdkRegistry::new();
        let user = SdkEntry {
            language: "python".into(),
            label: "Python (custom)".into(),
            file_extensions: vec![],
            runtime: Some(runtime("python-custom")),
            build: None,
            lsp: None,
            source: SdkSource::Sideloaded("acme-python".into()),
        };
        let builtin = SdkEntry {
            language: "python".into(),
            label: "Python".into(),
            file_extensions: vec![".py".into()],
            runtime: Some(runtime("python")),
            build: None,
            lsp: None,
            source: SdkSource::Builtin,
        };
        registry.register_entry(user).await;
        registry.register_entry(builtin).await;

        let result = registry.entry("python").await.unwrap();
        assert_eq!(
            result.runtime.unwrap().command,
            "python-custom",
            "builtin must not clobber a user override"
        );
        assert_eq!(
            result.source,
            SdkSource::Sideloaded("acme-python".into())
        );
    }

    #[tokio::test]
    async fn sideloaded_can_add_new_language() {
        let registry = SdkRegistry::new();
        let entry = SdkEntry {
            language: "elixir".into(),
            label: "Elixir".into(),
            file_extensions: vec![".ex".into()],
            runtime: Some(RuntimeConfig {
                command: "elixir".into(),
                args: "".into(),
                enabled: true,
                pre_run_command: None,
                working_dir: None,
                env_vars: vec![],
            }),
            build: None,
            lsp: None,
            source: SdkSource::Sideloaded("elixir-plugin".into()),
        };
        registry.register_entry(entry).await;
        assert!(registry.entry("elixir").await.is_some());
    }

    struct StubDetector {
        lang: String,
        result: Option<LspServerConfig>,
    }

    impl LanguageDetector for StubDetector {
        fn language(&self) -> &str {
            &self.lang
        }
        fn detect(&self) -> Option<LspServerConfig> {
            self.result.clone()
        }
    }

    #[tokio::test]
    async fn register_and_run_detector() {
        let registry = SdkRegistry::new();
        let detector = Arc::new(StubDetector {
            lang: "python".into(),
            result: Some(
                LspServerConfig::new("python", "basedpyright-langserver")
                    .with_args(vec!["--stdio".into()]),
            ),
        });
        registry.register_detector(detector).await;
        assert_eq!(registry.detector_count().await, 1);

        let result = registry.detect(&LspLanguageId::new("python")).await;
        assert!(result.is_some());
        let cfg = result.unwrap();
        assert_eq!(cfg.command, "basedpyright-langserver");

        assert!(registry.detect(&LspLanguageId::new("rust")).await.is_none());
    }

    #[tokio::test]
    async fn default_lsp_config_from_entry() {
        let registry = SdkRegistry::new();
        let entry = SdkEntry {
            language: "rust".into(),
            label: "Rust".into(),
            file_extensions: vec![".rs".into()],
            runtime: Some(RuntimeConfig {
                command: "cargo run".into(),
                args: "".into(),
                enabled: true,
                pre_run_command: None,
                working_dir: None,
                env_vars: vec![],
            }),
            build: None,
            lsp: Some(LspContribution {
                server_command: "rust-analyzer".into(),
                server_args: vec![],
                install_source: Some("github-release".into()),
                install_repo: Some("rust-lang/rust-analyzer".into()),
                install_package: None,
                asset_glob: None,
                requires_runtime: None,
            }),
            source: SdkSource::Builtin,
        };
        registry.register_entry(entry).await;

        let cfg = registry
            .default_lsp_config(&LspLanguageId::new("rust"))
            .await
            .unwrap();
        assert_eq!(cfg.command, "rust-analyzer");
        assert_eq!(cfg.language.as_str(), "rust");
    }

    #[tokio::test]
    async fn all_entries_sorted_by_language() {
        let registry = SdkRegistry::new();
        for lang in ["python", "rust", "java", "go"] {
            registry
                .register_entry(SdkEntry {
                    language: lang.into(),
                    label: lang.into(),
                    file_extensions: vec![],
                    runtime: None,
                    build: None,
                    lsp: None,
                    source: SdkSource::Builtin,
                })
                .await;
        }
        let entries = registry.all_entries().await;
        let langs: Vec<&str> = entries.iter().map(|e| e.language.as_str()).collect();
        assert_eq!(langs, vec!["go", "java", "python", "rust"]);
    }

    fn build_type(id: &str, source: SdkSource) -> BuildType {
        BuildType {
            id: id.into(),
            label: id.into(),
            manifest_file: "marker".into(),
            command: "build".into(),
            enabled: true,
            output_dir: None,
            source,
        }
    }

    #[tokio::test]
    async fn build_types_register_and_sort() {
        let registry = SdkRegistry::new();
        registry
            .register_build(build_type("node", SdkSource::Builtin))
            .await;
        registry
            .register_build(build_type("cargo", SdkSource::Builtin))
            .await;

        assert_eq!(registry.build_count().await, 2);
        let ids: Vec<String> = registry
            .all_builds()
            .await
            .into_iter()
            .map(|b| b.id)
            .collect();
        assert_eq!(ids, vec!["cargo", "node"]);
        assert!(registry.build("node").await.is_some());
        assert!(registry.build("make").await.is_none());
    }

    #[tokio::test]
    async fn sideloaded_build_type_overrides_builtin() {
        let registry = SdkRegistry::new();
        registry
            .register_build(build_type("node", SdkSource::Builtin))
            .await;
        let mut user = build_type("node", SdkSource::Sideloaded("acme-node".into()));
        user.command = "pnpm build".into();
        registry.register_build(user).await;

        let build = registry.build("node").await.unwrap();
        assert_eq!(build.command, "pnpm build");
        assert_eq!(build.source, SdkSource::Sideloaded("acme-node".into()));

        // a late builtin contribution must not clobber the override
        registry
            .register_build(build_type("node", SdkSource::Builtin))
            .await;
        let build = registry.build("node").await.unwrap();
        assert_eq!(build.command, "pnpm build");
        assert_eq!(build.source, SdkSource::Sideloaded("acme-node".into()));
    }

    #[tokio::test]
    async fn detector_same_language_later_registration_wins() {
        let registry = SdkRegistry::new();
        registry
            .register_detector(Arc::new(StubDetector {
                lang: "python".into(),
                result: Some(LspServerConfig::new("python", "pyright-langserver")),
            }))
            .await;
        registry
            .register_detector(Arc::new(StubDetector {
                lang: "python".into(),
                result: Some(LspServerConfig::new("python", "basedpyright-langserver")),
            }))
            .await;

        assert_eq!(registry.detector_count().await, 1, "one detector per language");
        let cfg = registry
            .detect(&LspLanguageId::new("python"))
            .await
            .unwrap();
        assert_eq!(cfg.command, "basedpyright-langserver");
    }

    #[test]
    fn candidate_detector_probes_path_candidates() {
        // "cargo" is on PATH whenever this test binary runs under cargo;
        // skip rather than fail if the environment is unusual.
        if !crate::lsp::detector::is_in_path("cargo") {
            return;
        }
        let detector = CandidateDetector::new(
            "elixir",
            vec!["does-not-exist-ls".into(), "cargo".into()],
            vec![],
            vec!["--stdio".into()],
        );
        let cfg = detector.detect().expect("cargo is on PATH");
        assert_eq!(detector.language(), "elixir");
        assert_eq!(cfg.command, "cargo");
        assert_eq!(cfg.args, vec!["--stdio"]);
    }
}
