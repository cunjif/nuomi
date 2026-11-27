//! Builtin SDK plugin: contributes the 9 built-in language runtime configs,
//! 7 build configs, and 11 LSP detection strategies to the `SdkRegistry`
//! (ADR-0035).
//!
//! This is the Plugin trait implementation that replaces the hardcoded
//! `sdkConfigs.ts` frontend constants and `detector.rs` match dispatch with
//! a Cordis-style plugin contribution — the same pattern as LoopEngine,
//! SystemPrompt, Memory, MCP, and Hooks.

use std::sync::Arc;

use async_trait::async_trait;

use crate::harness::{Context, HarnessError, Plugin};
use crate::lsp::types::LspServerConfig;
use crate::sdk::{
    BuildConfig, BuildType, LanguageDetector, LspContribution, RuntimeConfig, SdkEntry,
    SdkRegistry, SdkSource,
};

/// The built-in SDK plugin: registers all default language runtime configs,
/// build configs, and LSP detection strategies into the `SdkRegistry`.
pub struct BuiltinSdkPlugin {
    registry: Arc<SdkRegistry>,
}

impl BuiltinSdkPlugin {
    pub fn new(registry: Arc<SdkRegistry>) -> Self {
        Self { registry }
    }
}

impl Default for BuiltinSdkPlugin {
    fn default() -> Self {
        Self::new(Arc::new(SdkRegistry::new()))
    }
}

#[async_trait]
impl Plugin for BuiltinSdkPlugin {
    fn id(&self) -> &str {
        "sdk-builtin"
    }

    async fn init(&self, ctx: &Context) -> Result<(), HarnessError> {
        ctx.register_service("sdk", "sdk", self.registry.clone())
            .await?;

        self.register_language_entries().await;
        self.register_build_types().await;
        self.register_detectors().await;

        Ok(())
    }
}

impl BuiltinSdkPlugin {
    async fn register_language_entries(&self) {
        let entries = builtin_entries();
        for entry in entries {
            self.registry.register_entry(entry).await;
        }
    }

    async fn register_build_types(&self) {
        for build in builtin_build_types() {
            self.registry.register_build(build).await;
        }
    }

    async fn register_detectors(&self) {
        let detectors = builtin_detectors();
        for detector in detectors {
            self.registry.register_detector(detector).await;
        }
    }
}

/// Build all built-in SDK entries (9 languages + 7 build types).
fn builtin_entries() -> Vec<SdkEntry> {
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
            build: Some(BuildConfig {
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
            build: Some(BuildConfig {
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
            build: Some(BuildConfig {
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
            build: Some(BuildConfig {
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
            build: Some(BuildConfig {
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
fn builtin_build_types() -> Vec<BuildType> {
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

/// Build all built-in LSP detectors. Each wraps the existing `detect_*`
/// logic from `detector.rs` as a `LanguageDetector` trait implementation.
fn builtin_detectors() -> Vec<Arc<dyn LanguageDetector>> {
    vec![
        Arc::new(JavaDetector),
        Arc::new(PythonDetector),
        Arc::new(TypescriptDetector("typescript")),
        Arc::new(TypescriptDetector("javascript")),
        Arc::new(HtmlDetector),
        Arc::new(CssDetector),
        Arc::new(JsonDetector),
        Arc::new(GoDetector),
        Arc::new(RustDetector),
        Arc::new(ClangdDetector("c")),
        Arc::new(ClangdDetector("cpp")),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn builtin_plugin_registers_all_entries() {
        let registry = Arc::new(SdkRegistry::new());
        let plugin = BuiltinSdkPlugin::new(Arc::clone(&registry));
        let ctx = Context::default();
        plugin.init(&ctx).await.unwrap();

        assert_eq!(registry.entry_count().await, 12); // 9 runtime + 3 LSP-only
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
    }

    #[tokio::test]
    async fn builtin_plugin_registers_all_detectors() {
        let registry = Arc::new(SdkRegistry::new());
        let plugin = BuiltinSdkPlugin::new(Arc::clone(&registry));
        let ctx = Context::default();
        plugin.init(&ctx).await.unwrap();

        assert_eq!(registry.detector_count().await, 11);
    }

    #[tokio::test]
    async fn builtin_plugin_registers_service_in_context() {
        let registry = Arc::new(SdkRegistry::new());
        let plugin = BuiltinSdkPlugin::new(Arc::clone(&registry));
        let ctx = Context::default();
        plugin.init(&ctx).await.unwrap();

        let resolved = ctx.service::<SdkRegistry>("sdk").await;
        assert!(resolved.is_some());
    }

    #[tokio::test]
    async fn python_entry_has_runtime_and_lsp() {
        let registry = Arc::new(SdkRegistry::new());
        let plugin = BuiltinSdkPlugin::new(Arc::clone(&registry));
        let ctx = Context::default();
        plugin.init(&ctx).await.unwrap();

        let entry = registry.entry("python").await.unwrap();
        assert!(entry.runtime.is_some());
        assert!(entry.lsp.is_some());
        assert_eq!(entry.runtime.unwrap().command, "python");
        assert_eq!(entry.lsp.unwrap().server_command, "basedpyright-langserver");
    }

    #[tokio::test]
    async fn html_entry_is_lsp_only() {
        let registry = Arc::new(SdkRegistry::new());
        let plugin = BuiltinSdkPlugin::new(Arc::clone(&registry));
        let ctx = Context::default();
        plugin.init(&ctx).await.unwrap();

        let entry = registry.entry("html").await.unwrap();
        assert!(entry.runtime.is_none());
        assert!(entry.lsp.is_some());
    }

    #[tokio::test]
    async fn builtin_plugin_registers_build_types() {
        let registry = Arc::new(SdkRegistry::new());
        let plugin = BuiltinSdkPlugin::new(Arc::clone(&registry));
        let ctx = Context::default();
        plugin.init(&ctx).await.unwrap();

        assert_eq!(registry.build_count().await, 7);
        let ids: Vec<String> = registry
            .all_builds()
            .await
            .into_iter()
            .map(|b| b.id)
            .collect();
        assert_eq!(
            ids,
            vec!["cargo", "cmake", "go", "gradle", "make", "maven", "node"]
        );
        let cargo = registry.build("cargo").await.unwrap();
        assert_eq!(cargo.manifest_file, "Cargo.toml");
        assert_eq!(cargo.command, "cargo build");
        assert_eq!(cargo.output_dir.as_deref(), Some("target/debug"));
    }
}
