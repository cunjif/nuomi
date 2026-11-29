//! Builtin language SDK plugins (ADR-0037, final form): one parameterized
//! plugin per language (`sdk.lang.<language>`) contributing its runtime/LSP
//! entry, detector, and its owned project build types to the shared
//! `SdkRegistry`.
//!
//! ADR-0035 established the `SdkRegistry`; ADR-0037 splits the former single
//! `BuiltinSdkPlugin` into per-language plugin instances so the Plugins page
//! can list each language as a first-class plugin row with its own config
//! page (the VS Code language-extension model). A language's runtime
//! environment and build environment live in that language's plugin: project
//! build types are keyed by manifest file and do not map 1:1 to languages,
//! so each is owned by the language whose toolchain it belongs to
//! (`package.json` → javascript, `Cargo.toml` → rust, `pom.xml`/
//! `build.gradle` → java, `CMakeLists.txt` → cpp, `Makefile` → c).
//!
//! Config pages ride the same NPP `config/schema|get|set` contract as
//! side-loaded plugins (ADR-0036): builtin plugins implement `ConfigRpc`
//! in-process and register into the shared `ConfigBridgeRegistry`, so the
//! shell's `plugin_config_call` IPC cannot tell the difference between a
//! builtin plugin and an out-of-process one. Config values persist into the
//! existing `sdk_configs` app_settings blob — the same user-override layer
//! the run panel reads — so no new storage is introduced.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Map, Value};

use crate::harness::config_bridge::ConfigRpc;
use crate::harness::{Context, HarnessError, Plugin};
use crate::lsp::types::LspServerConfig;
use crate::sdk::{
    BuildType, LanguageDetector, LspContribution, RuntimeConfig, SdkEntry, SdkRegistry, SdkSource,
};

/// app_settings key holding the frontend-owned `sdk_configs` JSON blob
/// (`{ "languages": {…}, "builds": {…} }`). Shared with `useSdkConfigs.ts`.
pub const SDK_CONFIGS_KEY: &str = "sdk_configs";

/// Build all built-in SDK entries (12 languages: 9 with runtime + 3 LSP-only).
/// Used by the facade to instantiate one `BuiltinLanguagePlugin` per language
/// (ADR-0037) and by tests.
pub fn builtin_entries() -> Vec<SdkEntry> {
    vec![
        SdkEntry {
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
        },
        SdkEntry {
            language: "javascript".into(),
            label: "JavaScript".into(),
            file_extensions: vec![".js".into(), ".mjs".into(), ".cjs".into()],
            runtime: Some(RuntimeConfig {
                command: "node".into(),
                args: "".into(),
                enabled: true,
                pre_run_command: None,
                working_dir: None,
                env_vars: vec![],
            }),
            build: Some(crate::sdk::BuildConfig {
                command: "npm run build".into(),
                args: "".into(),
                pre_run_command: None,
                working_dir: None,
            }),
            lsp: Some(LspContribution {
                server_command: "typescript-language-server".into(),
                server_args: vec!["--stdio".into()],
                install_source: Some("npm".into()),
                install_repo: None,
                install_package: Some("typescript-language-server typescript".into()),
                asset_glob: None,
                requires_runtime: Some("node".into()),
            }),
            source: SdkSource::Builtin,
        },
        SdkEntry {
            language: "typescript".into(),
            label: "TypeScript".into(),
            file_extensions: vec![".ts".into(), ".tsx".into()],
            runtime: Some(RuntimeConfig {
                command: "npx tsx".into(),
                args: "".into(),
                enabled: true,
                pre_run_command: None,
                working_dir: None,
                env_vars: vec![],
            }),
            build: Some(crate::sdk::BuildConfig {
                command: "npm run build".into(),
                args: "".into(),
                pre_run_command: None,
                working_dir: None,
            }),
            lsp: Some(LspContribution {
                server_command: "typescript-language-server".into(),
                server_args: vec!["--stdio".into()],
                install_source: Some("npm".into()),
                install_repo: None,
                install_package: Some("typescript-language-server typescript".into()),
                asset_glob: None,
                requires_runtime: Some("node".into()),
            }),
            source: SdkSource::Builtin,
        },
        SdkEntry {
            language: "go".into(),
            label: "Go".into(),
            file_extensions: vec![".go".into()],
            runtime: Some(RuntimeConfig {
                command: "go run".into(),
                args: "".into(),
                enabled: true,
                pre_run_command: None,
                working_dir: None,
                env_vars: vec![],
            }),
            build: Some(crate::sdk::BuildConfig {
                command: "go build".into(),
                args: "".into(),
                pre_run_command: None,
                working_dir: None,
            }),
            lsp: Some(LspContribution {
                server_command: "gopls".into(),
                server_args: vec!["serve".into()],
                install_source: Some("go-install".into()),
                install_repo: None,
                install_package: Some("golang.org/x/tools/gopls@latest".into()),
                asset_glob: None,
                requires_runtime: None,
            }),
            source: SdkSource::Builtin,
        },
        SdkEntry {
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
            build: Some(crate::sdk::BuildConfig {
                command: "cargo build".into(),
                args: "".into(),
                pre_run_command: None,
                working_dir: None,
            }),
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
        },
        SdkEntry {
            language: "java".into(),
            label: "Java".into(),
            file_extensions: vec![".java".into()],
            runtime: Some(RuntimeConfig {
                command: "java".into(),
                args: "".into(),
                enabled: true,
                pre_run_command: None,
                working_dir: None,
                env_vars: vec![],
            }),
            build: Some(crate::sdk::BuildConfig {
                command: "mvn package".into(),
                args: "".into(),
                pre_run_command: None,
                working_dir: None,
            }),
            lsp: Some(LspContribution {
                server_command: "jdtls".into(),
                server_args: vec![],
                install_source: Some("github-release".into()),
                install_repo: Some("redhat-developer/vscode-java".into()),
                install_package: None,
                asset_glob: Some("java-*.vsix".into()),
                requires_runtime: Some("jdk".into()),
            }),
            source: SdkSource::Builtin,
        },
        SdkEntry {
            language: "c".into(),
            label: "C".into(),
            file_extensions: vec![".c".into()],
            runtime: Some(RuntimeConfig {
                command: "gcc".into(),
                args: r#"-o "${file}.out" && "./${file}.out""#.into(),
                enabled: true,
                pre_run_command: None,
                working_dir: None,
                env_vars: vec![],
            }),
            build: None,
            lsp: Some(LspContribution {
                server_command: "clangd".into(),
                server_args: vec![],
                install_source: Some("github-release".into()),
                install_repo: Some("clangd/clangd".into()),
                install_package: None,
                asset_glob: Some("clangd-*.zip".into()),
                requires_runtime: None,
            }),
            source: SdkSource::Builtin,
        },
        SdkEntry {
            language: "cpp".into(),
            label: "C++".into(),
            file_extensions: vec![".cpp".into(), ".cc".into(), ".cxx".into()],
            runtime: Some(RuntimeConfig {
                command: "g++".into(),
                args: r#"-o "${file}.out" && "./${file}.out""#.into(),
                enabled: true,
                pre_run_command: None,
                working_dir: None,
                env_vars: vec![],
            }),
            build: None,
            lsp: Some(LspContribution {
                server_command: "clangd".into(),
                server_args: vec![],
                install_source: Some("github-release".into()),
                install_repo: Some("clangd/clangd".into()),
                install_package: None,
                asset_glob: Some("clangd-*.zip".into()),
                requires_runtime: None,
            }),
            source: SdkSource::Builtin,
        },
        SdkEntry {
            language: "shell".into(),
            label: "Shell".into(),
            file_extensions: vec![".sh".into(), ".bash".into()],
            runtime: Some(RuntimeConfig {
                command: "bash".into(),
                args: "".into(),
                enabled: true,
                pre_run_command: None,
                working_dir: None,
                env_vars: vec![],
            }),
            build: None,
            lsp: None,
            source: SdkSource::Builtin,
        },
        // LSP-only entries (no runtime config — these languages are
        // web/data formats that have LSP servers but no "run" action).
        SdkEntry {
            language: "html".into(),
            label: "HTML".into(),
            file_extensions: vec![".html".into(), ".htm".into()],
            runtime: None,
            build: None,
            lsp: Some(LspContribution {
                server_command: "vscode-html-language-server".into(),
                server_args: vec!["--stdio".into()],
                install_source: Some("npm".into()),
                install_repo: None,
                install_package: Some("vscode-langservers-extracted".into()),
                asset_glob: None,
                requires_runtime: Some("node".into()),
            }),
            source: SdkSource::Builtin,
        },
        SdkEntry {
            language: "css".into(),
            label: "CSS".into(),
            file_extensions: vec![".css".into()],
            runtime: None,
            build: None,
            lsp: Some(LspContribution {
                server_command: "vscode-css-language-server".into(),
                server_args: vec!["--stdio".into()],
                install_source: Some("npm".into()),
                install_repo: None,
                install_package: Some("vscode-langservers-extracted".into()),
                asset_glob: None,
                requires_runtime: Some("node".into()),
            }),
            source: SdkSource::Builtin,
        },
        SdkEntry {
            language: "json".into(),
            label: "JSON".into(),
            file_extensions: vec![".json".into()],
            runtime: None,
            build: None,
            lsp: Some(LspContribution {
                server_command: "vscode-json-language-server".into(),
                server_args: vec!["--stdio".into()],
                install_source: Some("npm".into()),
                install_repo: None,
                install_package: Some("vscode-langservers-extracted".into()),
                asset_glob: None,
                requires_runtime: Some("node".into()),
            }),
            source: SdkSource::Builtin,
        },
    ]
}

/// Build the 7 built-in project build types (ADR-0035 §3) — the Rust
/// counterpart of the former `DEFAULT_BUILD_CONFIGS` frontend constant.
pub fn builtin_build_types() -> Vec<BuildType> {
    let build =
        |id: &str, label: &str, manifest_file: &str, command: &str, output_dir: Option<&str>| {
            BuildType {
                id: id.into(),
                label: label.into(),
                manifest_file: manifest_file.into(),
                command: command.into(),
                enabled: true,
                output_dir: output_dir.map(Into::into),
                source: SdkSource::Builtin,
            }
        };
    vec![
        build(
            "node",
            "Node.js",
            "package.json",
            "npm run build",
            Some("dist"),
        ),
        build(
            "cargo",
            "Rust (Cargo)",
            "Cargo.toml",
            "cargo build",
            Some("target/debug"),
        ),
        build("go", "Go", "go.mod", "go build", None),
        build(
            "maven",
            "Java (Maven)",
            "pom.xml",
            "mvn package",
            Some("target"),
        ),
        build(
            "gradle",
            "Java (Gradle)",
            "build.gradle",
            "gradle build",
            Some("build"),
        ),
        build("make", "Makefile", "Makefile", "make", None),
        build(
            "cmake",
            "CMake",
            "CMakeLists.txt",
            "cmake --build build",
            Some("build"),
        ),
    ]
}

// ---------- LanguageDetector implementations ----------
// These wrap the existing detector.rs functions, preserving the exact
// detection logic while making them registrable in the SdkRegistry.

use crate::lsp::detector;

struct JavaDetector;
impl LanguageDetector for JavaDetector {
    fn language(&self) -> &str {
        "java"
    }
    fn detect(&self) -> Option<LspServerConfig> {
        detector::detect_java()
    }
}

struct PythonDetector;
impl LanguageDetector for PythonDetector {
    fn language(&self) -> &str {
        "python"
    }
    fn detect(&self) -> Option<LspServerConfig> {
        detector::detect_python()
    }
}

struct TypescriptDetector(&'static str);
impl LanguageDetector for TypescriptDetector {
    fn language(&self) -> &str {
        self.0
    }
    fn detect(&self) -> Option<LspServerConfig> {
        detector::detect_typescript(self.0)
    }
}

struct HtmlDetector;
impl LanguageDetector for HtmlDetector {
    fn language(&self) -> &str {
        "html"
    }
    fn detect(&self) -> Option<LspServerConfig> {
        detector::detect_langserver("html", "vscode-html-language-server")
    }
}

struct CssDetector;
impl LanguageDetector for CssDetector {
    fn language(&self) -> &str {
        "css"
    }
    fn detect(&self) -> Option<LspServerConfig> {
        detector::detect_langserver("css", "vscode-css-language-server")
    }
}

struct JsonDetector;
impl LanguageDetector for JsonDetector {
    fn language(&self) -> &str {
        "json"
    }
    fn detect(&self) -> Option<LspServerConfig> {
        detector::detect_langserver("json", "vscode-json-language-server")
    }
}

struct GoDetector;
impl LanguageDetector for GoDetector {
    fn language(&self) -> &str {
        "go"
    }
    fn detect(&self) -> Option<LspServerConfig> {
        detector::detect_go()
    }
}

struct RustDetector;
impl LanguageDetector for RustDetector {
    fn language(&self) -> &str {
        "rust"
    }
    fn detect(&self) -> Option<LspServerConfig> {
        detector::detect_rust()
    }
}

struct ClangdDetector(&'static str);
impl LanguageDetector for ClangdDetector {
    fn language(&self) -> &str {
        self.0
    }
    fn detect(&self) -> Option<LspServerConfig> {
        detector::detect_clangd(self.0)
    }
}

/// Which language plugin owns each builtin project build type. Build types
/// are keyed by manifest file and do not map 1:1 to languages — ownership
/// goes to the language whose toolchain the build type belongs to. The
/// registry still exposes them under their own build ids; ownership only
/// decides which language plugin contributes and configures them.
fn build_owner(build_id: &str) -> Option<&'static str> {
    match build_id {
        "node" => Some("javascript"),
        "cargo" => Some("rust"),
        "go" => Some("go"),
        "maven" | "gradle" => Some("java"),
        "make" => Some("c"),
        "cmake" => Some("cpp"),
        _ => None,
    }
}

/// The project build types contributed by one language plugin.
fn builtin_build_types_for(language: &str) -> Vec<BuildType> {
    builtin_build_types()
        .into_iter()
        .filter(|b| build_owner(&b.id) == Some(language))
        .collect()
}

/// Resolve the builtin detection strategy for one language. Each plugin
/// instance carries its own detector so per-language registration (ADR-0037)
/// preserves the exact detector set the former monolithic plugin installed.
fn detector_for(language: &str) -> Option<Arc<dyn LanguageDetector>> {
    match language {
        "java" => Some(Arc::new(JavaDetector)),
        "python" => Some(Arc::new(PythonDetector)),
        "typescript" => Some(Arc::new(TypescriptDetector("typescript"))),
        "javascript" => Some(Arc::new(TypescriptDetector("javascript"))),
        "html" => Some(Arc::new(HtmlDetector)),
        "css" => Some(Arc::new(CssDetector)),
        "json" => Some(Arc::new(JsonDetector)),
        "go" => Some(Arc::new(GoDetector)),
        "rust" => Some(Arc::new(RustDetector)),
        "c" => Some(Arc::new(ClangdDetector("c"))),
        "cpp" => Some(Arc::new(ClangdDetector("cpp"))),
        _ => None,
    }
}

/// One builtin language plugin: contributes a single language's entry and
/// detector to the `SdkRegistry`, and (when the language has a runtime
/// config) serves a config page over the in-process `ConfigRpc` surface.
pub struct BuiltinLanguagePlugin {
    plugin_id: String,
    entry: SdkEntry,
    detector: Option<Arc<dyn LanguageDetector>>,
    /// Project build types owned by this language (may be empty).
    builds: Vec<BuildType>,
    /// The shared registry: config defaults are read from the CURRENT
    /// effective entry, so a sideloaded override (ADR-0038) is reflected on
    /// this plugin's config page.
    registry: Arc<SdkRegistry>,
    db_path: Arc<str>,
}

impl BuiltinLanguagePlugin {
    pub fn new(entry: SdkEntry, registry: Arc<SdkRegistry>, db_path: Arc<str>) -> Self {
        let detector = detector_for(&entry.language);
        let plugin_id = format!("sdk.lang.{}", entry.language);
        let builds = builtin_build_types_for(&entry.language);
        Self {
            plugin_id,
            entry,
            detector,
            builds,
            registry,
            db_path,
        }
    }

    /// True when the language has anything to expose on a config page:
    /// a runtime config (run/build fields) or an LSP contribution (the LSP
    /// server panel lives on the same per-language page). LSP-only languages
    /// (html/css/json) get a page with just the LSP panel.
    pub fn configurable(&self) -> bool {
        self.entry.runtime.is_some() || self.entry.lsp.is_some()
    }
}

#[async_trait]
impl Plugin for BuiltinLanguagePlugin {
    fn id(&self) -> &str {
        &self.plugin_id
    }

    async fn init(&self, _ctx: &Context) -> Result<(), HarnessError> {
        // The facade passes the same Arc that it registers under the "sdk"
        // qualifier, so the contribution lands in the shared registry.
        self.registry.register_entry(self.entry.clone()).await;
        if let Some(detector) = &self.detector {
            self.registry.register_detector(Arc::clone(detector)).await;
        }
        for build in &self.builds {
            self.registry.register_build(build.clone()).await;
        }
        Ok(())
    }
}

#[async_trait]
impl ConfigRpc for BuiltinLanguagePlugin {
    async fn rpc_request(&self, method: &str, params: Value) -> Result<Value, HarnessError> {
        match method {
            "config/schema" => Ok(json!({
                "schema": language_plugin_schema(self.entry.runtime.is_some(), &self.builds)
            })),
            "config/get" => {
                let cfg = self.merged_config().await?;
                Ok(json!({ "config": cfg }))
            }
            "config/set" => {
                let submitted = params.get("config").cloned().unwrap_or(Value::Null);
                self.write_config(submitted).await?;
                Ok(json!({ "ok": true }))
            }
            _ => Err(config_err(
                &self.entry.language,
                format!("method '{method}' is not a valid config method"),
            )),
        }
    }
}

impl BuiltinLanguagePlugin {
    /// The user-override-merged runtime config in the form shape the config
    /// page renders (camelCase, envVars as "KEY=VALUE" strings). Defaults come
    /// from the registry's CURRENT effective entry — if a sideloaded plugin
    /// overrode this language (ADR-0038), the page shows what actually runs.
    async fn merged_config(&self) -> Result<Value, HarnessError> {
        let effective = self
            .registry
            .entry(&self.entry.language)
            .await
            .unwrap_or_else(|| self.entry.clone());
        // LSP-only languages have no runtime form fields; the page shows only
        // the LSP panel, so the runtime part is an empty object.
        let mut cfg = match &effective.runtime {
            Some(runtime) => runtime_config_to_form(runtime),
            None => json!({}),
        };
        let blob = load_sdk_blob(&self.db_path, &self.entry.language).await?;
        if let Some(user) = blob
            .get("languages")
            .and_then(|l| l.get(&self.entry.language))
        {
            if let (Some(base), Some(user)) = (cfg.as_object_mut(), user.as_object()) {
                for (k, v) in user {
                    base.insert(k.clone(), v.clone());
                }
            }
        }
        // The KV layer stores envVars as an object (the frontend Record
        // shape); the form contract wants "KEY=VALUE" strings — normalize.
        if let Some(base) = cfg.as_object_mut() {
            if let Some(env) = base.get("envVars") {
                if !env.is_array() {
                    let normalized = env_object_to_form(env);
                    base.insert("envVars".into(), normalized);
                }
            }
        }
        // This language's owned project build types, merged with user
        // overrides from the blob's builds segment. Defaults come from the
        // registry's current build entry (a sideloaded override wins there).
        if !self.builds.is_empty() {
            let mut builds_out = Map::new();
            for owned in &self.builds {
                let build = self
                    .registry
                    .build(&owned.id)
                    .await
                    .unwrap_or_else(|| owned.clone());
                let mut form = build_type_to_form(&build);
                if let Some(user) = blob.get("builds").and_then(|s| s.get(&build.id)) {
                    if let (Some(base), Some(user)) = (form.as_object_mut(), user.as_object()) {
                        for (k, v) in user {
                            base.insert(k.clone(), v.clone());
                        }
                    }
                }
                builds_out.insert(build.id.clone(), form);
            }
            if let Some(base) = cfg.as_object_mut() {
                base.insert("builds".into(), Value::Object(builds_out));
            }
        }
        Ok(cfg)
    }

    /// Writes the submitted form values into the language's own segment of
    /// the `sdk_configs` blob. Other languages' segments are untouched.
    async fn write_config(&self, submitted: Value) -> Result<(), HarnessError> {
        let Some(obj) = submitted.as_object() else {
            return Err(config_err(
                &self.entry.language,
                "config/set expects a JSON object".into(),
            ));
        };
        // LSP-only languages have no runtime fields to persist; the request
        // may still carry the (empty) form object — ignore it.
        let has_runtime = self.entry.runtime.is_some();
        let mut record = Map::new();
        if has_runtime {
            for (k, v) in obj {
                if k == "builds" {
                    continue; // the builds group persists into its own segment
                }
                if k == "envVars" {
                    record.insert("envVars".into(), env_vars_from_form(v));
                } else {
                    record.insert(k.clone(), v.clone());
                }
            }
        }
        let mut blob = load_sdk_blob(&self.db_path, &self.entry.language).await?;
        {
            let Some(root) = blob.as_object_mut() else {
                return Err(config_err(
                    &self.entry.language,
                    "sdk_configs blob is not a JSON object".into(),
                ));
            };
            if has_runtime {
                let seg = root
                    .entry("languages".to_string())
                    .or_insert_with(|| Value::Object(Map::new()));
                let Some(seg_obj) = seg.as_object_mut() else {
                    return Err(config_err(
                        &self.entry.language,
                        "sdk_configs.languages is not a JSON object".into(),
                    ));
                };
                seg_obj.insert(self.entry.language.clone(), Value::Object(record));
            }
            if let Some(submitted_builds) = obj.get("builds").and_then(|v| v.as_object()) {
                let seg = root
                    .entry("builds".to_string())
                    .or_insert_with(|| Value::Object(Map::new()));
                let Some(builds_obj) = seg.as_object_mut() else {
                    return Err(config_err(
                        &self.entry.language,
                        "sdk_configs.builds is not a JSON object".into(),
                    ));
                };
                for build in &self.builds {
                    if let Some(v) = submitted_builds.get(&build.id) {
                        builds_obj.insert(build.id.clone(), v.clone());
                    }
                }
            }
        }
        save_sdk_blob(&self.db_path, blob, &self.entry.language).await
    }
}

// ---------- Config value shapes (the form contract) ----------

/// Registry `RuntimeConfig` → config-page form shape (camelCase, matching
/// the frontend `SdkLanguageConfig` field names).
fn runtime_config_to_form(runtime: &RuntimeConfig) -> Value {
    json!({
        "command": runtime.command,
        "args": runtime.args,
        "enabled": runtime.enabled,
        "preRunCommand": runtime.pre_run_command.clone().unwrap_or_default(),
        "workingDir": runtime.working_dir.clone().unwrap_or_default(),
        "envVars": env_vars_to_form(&runtime.env_vars),
    })
}

/// Registry `BuildType` → config-page form shape (camelCase).
fn build_type_to_form(build: &BuildType) -> Value {
    json!({
        "manifestFile": build.manifest_file,
        "command": build.command,
        "enabled": build.enabled,
        "outputDir": build.output_dir.clone().unwrap_or_default(),
    })
}

/// Vec<(K, V)> → sorted `["K=V", …]` strings (stable form rendering order).
fn env_vars_to_form(vars: &[(String, String)]) -> Vec<String> {
    let mut pairs: Vec<String> = vars.iter().map(|(k, v)| format!("{k}={v}")).collect();
    pairs.sort();
    pairs
}

/// `["K=V", …]` strings → object. Entries without `=` are dropped.
fn env_vars_from_form(value: &Value) -> Value {
    let mut map = Map::new();
    if let Some(items) = value.as_array() {
        for item in items {
            if let Some(s) = item.as_str() {
                if let Some((k, v)) = s.split_once('=') {
                    let key = k.trim();
                    if !key.is_empty() {
                        map.insert(key.to_string(), Value::String(v.to_string()));
                    }
                }
            }
        }
    }
    Value::Object(map)
}

/// KV Record object → sorted `["K=V", …]` form strings.
fn env_object_to_form(value: &Value) -> Value {
    let mut pairs: Vec<String> = value
        .as_object()
        .map(|m| {
            m.iter()
                .map(|(k, v)| match v.as_str() {
                    Some(s) => format!("{k}={s}"),
                    None => k.to_string(),
                })
                .collect()
        })
        .unwrap_or_default();
    pairs.sort();
    Value::Array(pairs.into_iter().map(Value::String).collect())
}

/// JSON Schema for one language's runtime config page. All language plugins
/// share the same template — their fields are isomorphic (ADR-0037 §3).
fn language_config_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "enabled": {
                "type": "boolean",
                "description": "Whether this language's run entry is active"
            },
            "command": {
                "type": "string",
                "description": "Base command to execute (e.g. python, cargo run)"
            },
            "args": {
                "type": "string",
                "description": "Extra arguments inserted before the file path"
            },
            "preRunCommand": {
                "type": "string",
                "description": "Command to run before the main run command (compile step)"
            },
            "workingDir": {
                "type": "string",
                "description": "Working directory (defaults to the file's directory)"
            },
            "envVars": {
                "type": "array",
                "items": { "type": "string" },
                "description": "Environment variables as KEY=VALUE strings"
            }
        },
        "required": ["command"]
    })
}

/// JSON Schema for one build type's fields.
fn build_schema_object() -> Value {
    json!({
        "type": "object",
        "properties": {
            "manifestFile": { "type": "string" },
            "command": { "type": "string" },
            "enabled": { "type": "boolean" },
            "outputDir": { "type": "string" }
        },
        "required": ["manifestFile", "command"]
    })
}

/// JSON Schema for one language plugin's config page: the language's runtime
/// fields plus a `builds` group for the project build types it owns.
/// Runtime-less entries (LSP-only languages) get an empty form — their page
/// is driven by the LSP panel instead.
fn language_plugin_schema(has_runtime: bool, builds: &[BuildType]) -> Value {
    let mut schema = if has_runtime {
        language_config_schema()
    } else {
        json!({ "type": "object", "properties": {} })
    };
    if builds.is_empty() {
        return schema;
    }
    let Some(object) = schema.as_object_mut() else {
        return schema;
    };
    let Some(props) = object.get_mut("properties").and_then(|p| p.as_object_mut()) else {
        return schema;
    };
    let mut build_props = Map::new();
    for build in builds {
        build_props.insert(build.id.clone(), build_schema_object());
    }
    props.insert(
        "builds".into(),
        json!({ "type": "object", "properties": build_props }),
    );
    schema
}

// ---------- sdk_configs blob persistence ----------

fn config_err(plugin: &str, message: String) -> HarnessError {
    HarnessError::PluginFailed {
        plugin: plugin.to_string(),
        phase: "config",
        message,
    }
}

/// Loads and normalizes the `sdk_configs` blob (missing/corrupt → `{}`).
async fn load_sdk_blob(db_path: &Arc<str>, plugin: &str) -> Result<Value, HarnessError> {
    let path = Arc::clone(db_path);
    let plugin_owned = plugin.to_string();
    let raw = tokio::task::spawn_blocking(move || -> Result<Option<String>, String> {
        let db = crate::store::Db::open(&path).map_err(|e| e.to_string())?;
        crate::store::repos::settings::get(&db.0, SDK_CONFIGS_KEY).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| config_err(&plugin_owned, e.to_string()))?
    .map_err(|e| config_err(&plugin_owned, e))?;
    let blob = match raw {
        Some(s) if !s.trim().is_empty() => serde_json::from_str(&s).unwrap_or_else(|_| json!({})),
        _ => json!({}),
    };
    Ok(if blob.is_object() { blob } else { json!({}) })
}

/// Persists the `sdk_configs` blob (UPSERT on the single KV key).
async fn save_sdk_blob(db_path: &Arc<str>, blob: Value, plugin: &str) -> Result<(), HarnessError> {
    let path = Arc::clone(db_path);
    let plugin_owned = plugin.to_string();
    let raw = serde_json::to_string(&blob).map_err(|e| config_err(&plugin_owned, e.to_string()))?;
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        let db = crate::store::Db::open(&path).map_err(|e| e.to_string())?;
        crate::store::repos::settings::set(&db.0, SDK_CONFIGS_KEY, &raw).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| config_err(&plugin_owned, e.to_string()))?
    .map_err(|e| config_err(&plugin_owned, e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::migrations;

    async fn init_db(path: &Arc<str>) {
        let p = Arc::clone(path);
        tokio::task::spawn_blocking(move || {
            let db = crate::store::Db::open(&p).unwrap();
            migrations::run(&db.0).unwrap();
        })
        .await
        .unwrap();
    }

    fn temp_db() -> (tempfile::TempDir, Arc<str>) {
        let dir = tempfile::tempdir().unwrap();
        let path: Arc<str> = Arc::from(dir.path().join("test.db").to_string_lossy().to_string());
        (dir, path)
    }

    async fn ctx_with_registry() -> (Context, Arc<SdkRegistry>) {
        let registry = Arc::new(SdkRegistry::new());
        let ctx = Context::default();
        ctx.register_service("sdk", "sdk", Arc::clone(&registry))
            .await
            .unwrap();
        (ctx, registry)
    }

    fn entry_for(language: &str) -> SdkEntry {
        builtin_entries()
            .into_iter()
            .find(|e| e.language == language)
            .unwrap_or_else(|| panic!("no builtin entry for {language}"))
    }

    fn build_ids(plugin: &BuiltinLanguagePlugin) -> Vec<&str> {
        let mut ids: Vec<&str> = plugin.builds.iter().map(|b| b.id.as_str()).collect();
        ids.sort_unstable();
        ids
    }

    #[tokio::test]
    async fn language_plugins_contribute_entries_detectors_and_owned_builds() {
        let (ctx, registry) = ctx_with_registry().await;
        for entry in builtin_entries() {
            let plugin =
                BuiltinLanguagePlugin::new(entry, Arc::clone(&registry), Arc::from("unused"));
            plugin.init(&ctx).await.unwrap();
        }

        assert_eq!(registry.entry_count().await, 12); // 9 runtime + 3 LSP-only
        assert_eq!(registry.detector_count().await, 11);
        assert_eq!(registry.build_count().await, 7); // distributed across owners
        let langs = registry.languages().await;
        for expected in [
            "c",
            "cpp",
            "css",
            "go",
            "html",
            "java",
            "javascript",
            "json",
            "python",
            "rust",
            "shell",
            "typescript",
        ] {
            assert!(
                langs.contains(&expected.into()),
                "missing language: {expected}"
            );
        }
        let python = registry.entry("python").await.unwrap();
        assert_eq!(python.runtime.unwrap().command, "python");
        let html = registry.entry("html").await.unwrap();
        assert!(html.runtime.is_none());
        assert!(html.lsp.is_some());
        // build types land under their own ids regardless of contributing plugin
        let java = registry.build("maven").await.unwrap();
        assert_eq!(java.manifest_file, "pom.xml");
        let cargo = registry.build("cargo").await.unwrap();
        assert_eq!(cargo.manifest_file, "Cargo.toml");
    }

    #[tokio::test]
    async fn build_types_follow_their_language_owner() {
        let java = BuiltinLanguagePlugin::new(
            entry_for("java"),
            Arc::new(SdkRegistry::new()),
            Arc::from("unused"),
        );
        assert_eq!(build_ids(&java), vec!["gradle", "maven"]);
        let js = BuiltinLanguagePlugin::new(
            entry_for("javascript"),
            Arc::new(SdkRegistry::new()),
            Arc::from("unused"),
        );
        assert_eq!(build_ids(&js), vec!["node"]);
        let rust = BuiltinLanguagePlugin::new(
            entry_for("rust"),
            Arc::new(SdkRegistry::new()),
            Arc::from("unused"),
        );
        assert_eq!(build_ids(&rust), vec!["cargo"]);
        let go = BuiltinLanguagePlugin::new(
            entry_for("go"),
            Arc::new(SdkRegistry::new()),
            Arc::from("unused"),
        );
        assert_eq!(build_ids(&go), vec!["go"]);
        let c = BuiltinLanguagePlugin::new(
            entry_for("c"),
            Arc::new(SdkRegistry::new()),
            Arc::from("unused"),
        );
        assert_eq!(build_ids(&c), vec!["make"]);
        let cpp = BuiltinLanguagePlugin::new(
            entry_for("cpp"),
            Arc::new(SdkRegistry::new()),
            Arc::from("unused"),
        );
        assert_eq!(build_ids(&cpp), vec!["cmake"]);
        let python = BuiltinLanguagePlugin::new(
            entry_for("python"),
            Arc::new(SdkRegistry::new()),
            Arc::from("unused"),
        );
        assert!(python.builds.is_empty());

        // every builtin build type has exactly one owning language plugin
        let total: usize = builtin_entries()
            .iter()
            .map(|e| builtin_build_types_for(&e.language).len())
            .sum();
        assert_eq!(total, builtin_build_types().len());
    }

    #[tokio::test]
    async fn plugin_ids_use_sdk_lang_prefix() {
        let python = BuiltinLanguagePlugin::new(
            entry_for("python"),
            Arc::new(SdkRegistry::new()),
            Arc::from("unused"),
        );
        assert_eq!(python.id(), "sdk.lang.python");
    }

    #[tokio::test]
    async fn configurable_covers_runtime_and_lsp_only_languages() {
        let python = BuiltinLanguagePlugin::new(
            entry_for("python"),
            Arc::new(SdkRegistry::new()),
            Arc::from("unused"),
        );
        let html = BuiltinLanguagePlugin::new(
            entry_for("html"),
            Arc::new(SdkRegistry::new()),
            Arc::from("unused"),
        );
        assert!(python.configurable());
        // LSP-only languages get a page too (LSP panel; empty runtime form).
        assert!(html.configurable());
    }

    #[tokio::test]
    async fn lsp_only_language_has_empty_schema_and_config() {
        let (_dir, path) = temp_db();
        init_db(&path).await;
        let html = BuiltinLanguagePlugin::new(
            entry_for("html"),
            Arc::new(SdkRegistry::new()),
            Arc::clone(&path),
        );
        let schema = html.rpc_request("config/schema", json!({})).await.unwrap();
        let props = schema["schema"]["properties"].as_object().unwrap();
        assert!(props.is_empty(), "LSP-only languages expose no form fields");
        assert!(schema["schema"].get("required").is_none());
        let cfg = html.rpc_request("config/get", json!({})).await.unwrap();
        assert_eq!(cfg["config"], json!({}));
        // save is a no-op that succeeds (the form submits an empty object)
        html.rpc_request("config/set", json!({ "config": {} }))
            .await
            .unwrap();
        let blob = load_sdk_blob(&path, "test").await.unwrap();
        assert!(
            blob.get("languages").is_none(),
            "nothing persisted for LSP-only"
        );
    }

    #[tokio::test]
    async fn config_schema_includes_owned_builds_only() {
        let java = BuiltinLanguagePlugin::new(
            entry_for("java"),
            Arc::new(SdkRegistry::new()),
            Arc::from("unused"),
        );
        let result = java.rpc_request("config/schema", json!({})).await.unwrap();
        let props = result["schema"]["properties"].as_object().unwrap();
        for key in [
            "command",
            "args",
            "enabled",
            "preRunCommand",
            "workingDir",
            "envVars",
        ] {
            assert!(props.contains_key(key), "schema missing {key}");
        }
        let builds = props["builds"]["properties"].as_object().unwrap();
        assert!(builds.contains_key("maven"));
        assert!(builds.contains_key("gradle"));
        assert!(
            !builds.contains_key("cargo"),
            "must not leak other owners' builds"
        );

        let python = BuiltinLanguagePlugin::new(
            entry_for("python"),
            Arc::new(SdkRegistry::new()),
            Arc::from("unused"),
        );
        let result = python
            .rpc_request("config/schema", json!({}))
            .await
            .unwrap();
        assert!(result["schema"]["properties"].get("builds").is_none());
    }

    #[tokio::test]
    async fn config_get_returns_defaults_without_kv() {
        let (_dir, path) = temp_db();
        init_db(&path).await;
        let python = BuiltinLanguagePlugin::new(
            entry_for("python"),
            Arc::new(SdkRegistry::new()),
            path.clone(),
        );
        let result = python.rpc_request("config/get", json!({})).await.unwrap();
        assert_eq!(result["config"]["command"], "python");
        assert_eq!(result["config"]["enabled"], true);
        assert_eq!(result["config"]["envVars"], json!([]));

        let java =
            BuiltinLanguagePlugin::new(entry_for("java"), Arc::new(SdkRegistry::new()), path);
        let result = java.rpc_request("config/get", json!({})).await.unwrap();
        assert_eq!(
            result["config"]["builds"]["maven"]["command"],
            "mvn package"
        );
        assert_eq!(result["config"]["builds"]["gradle"]["enabled"], true);
    }

    #[tokio::test]
    async fn config_get_reflects_sideloaded_override() {
        let (_dir, path) = temp_db();
        init_db(&path).await;
        let registry = Arc::new(SdkRegistry::new());
        let python = BuiltinLanguagePlugin::new(entry_for("python"), Arc::clone(&registry), path);
        python.init(&Context::default()).await.unwrap();

        // A sideloaded plugin overrides the python runtime (ADR-0038).
        registry
            .register_entry(SdkEntry {
                language: "python".into(),
                label: "".into(),
                file_extensions: vec![],
                runtime: Some(RuntimeConfig {
                    command: "python-custom".into(),
                    args: "-u".into(),
                    enabled: true,
                    pre_run_command: None,
                    working_dir: None,
                    env_vars: vec![],
                }),
                build: None,
                lsp: None,
                source: SdkSource::Sideloaded("acme-python".into()),
            })
            .await;

        let result = python.rpc_request("config/get", json!({})).await.unwrap();
        assert_eq!(result["config"]["command"], "python-custom");
        assert_eq!(result["config"]["args"], "-u");
    }

    #[tokio::test]
    async fn config_get_builds_reflect_effective_override() {
        let (_dir, path) = temp_db();
        init_db(&path).await;
        let registry = Arc::new(SdkRegistry::new());
        let java = BuiltinLanguagePlugin::new(entry_for("java"), Arc::clone(&registry), path);
        java.init(&Context::default()).await.unwrap();

        registry
            .register_build(BuildType {
                id: "maven".into(),
                label: "Java (Maven)".into(),
                manifest_file: "pom.xml".into(),
                command: "mvn -q package".into(),
                enabled: false,
                output_dir: None,
                source: SdkSource::Sideloaded("acme-java".into()),
            })
            .await;

        let result = java.rpc_request("config/get", json!({})).await.unwrap();
        assert_eq!(
            result["config"]["builds"]["maven"]["command"],
            "mvn -q package"
        );
        assert_eq!(result["config"]["builds"]["maven"]["enabled"], false);
        // an untouched sibling keeps its builtin defaults
        assert_eq!(
            result["config"]["builds"]["gradle"]["command"],
            "gradle build"
        );
    }

    #[tokio::test]
    async fn config_set_writes_only_own_segments() {
        let (_dir, path) = temp_db();
        init_db(&path).await;
        let java = BuiltinLanguagePlugin::new(
            entry_for("java"),
            Arc::new(SdkRegistry::new()),
            Arc::clone(&path),
        );
        java.rpc_request(
            "config/set",
            json!({ "config": {
                "command": "java17", "args": "", "enabled": false,
                "envVars": ["JAVA_TOOL_OPTIONS=-Xmx1g"],
                "builds": {
                    "maven": { "manifestFile": "pom.xml", "command": "mvn -q package",
                               "enabled": true, "outputDir": "target" },
                    "cargo": { "manifestFile": "Cargo.toml", "command": "hijack",
                               "enabled": true, "outputDir": "" }
                }
            } }),
        )
        .await
        .unwrap();

        // config/get reflects the java runtime + maven overrides
        let result = java.rpc_request("config/get", json!({})).await.unwrap();
        assert_eq!(result["config"]["command"], "java17");
        assert_eq!(result["config"]["enabled"], false);
        assert_eq!(
            result["config"]["envVars"],
            json!(["JAVA_TOOL_OPTIONS=-Xmx1g"])
        );
        assert_eq!(
            result["config"]["builds"]["maven"]["command"],
            "mvn -q package"
        );
        assert_eq!(
            result["config"]["builds"]["gradle"]["command"],
            "gradle build"
        );

        // the KV blob holds java's language segment + only its own build id
        let blob = load_sdk_blob(&path, "test").await.unwrap();
        let langs = blob["languages"].as_object().unwrap();
        assert_eq!(langs.len(), 1, "other language segments must not appear");
        assert_eq!(langs["java"]["command"], "java17");
        assert_eq!(
            langs["java"]["envVars"],
            json!({ "JAVA_TOOL_OPTIONS": "-Xmx1g" })
        );
        let builds = blob["builds"].as_object().unwrap();
        assert_eq!(builds.len(), 1, "non-owned build ids must be ignored");
        assert_eq!(builds["maven"]["command"], "mvn -q package");
        assert!(!builds.contains_key("cargo"));

        // rust's plugin still sees defaults for its own runtime + build type
        let rust =
            BuiltinLanguagePlugin::new(entry_for("rust"), Arc::new(SdkRegistry::new()), path);
        let result = rust.rpc_request("config/get", json!({})).await.unwrap();
        assert_eq!(result["config"]["command"], "cargo run");
        assert_eq!(
            result["config"]["builds"]["cargo"]["command"],
            "cargo build"
        );
    }

    #[tokio::test]
    async fn config_set_rejects_non_object() {
        let (_dir, path) = temp_db();
        init_db(&path).await;
        let python =
            BuiltinLanguagePlugin::new(entry_for("python"), Arc::new(SdkRegistry::new()), path);
        let err = python
            .rpc_request("config/set", json!({ "config": "nope" }))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("expects a JSON object"), "{err}");
    }

    #[tokio::test]
    async fn unknown_config_method_is_rejected() {
        let python = BuiltinLanguagePlugin::new(
            entry_for("python"),
            Arc::new(SdkRegistry::new()),
            Arc::from("unused"),
        );
        let err = python
            .rpc_request("tools/call", json!({}))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("not a valid config method"),
            "{err}"
        );
    }
}
