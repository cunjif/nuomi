//! Declarative LSP server registry (ADR-0032 R4-a).
//!
//! Mason-style mapping embedded at compile time from `lsp-registry.toml` —
//! replacing the hardcoded `defaults.rs` table. The registry drives three
//! consumers:
//! - the default tier of config discovery (user > autodetected > detect >
//!   registry default, unchanged precedence);
//! - the stack picker (`super::stack`), which may override the typescript
//!   default (TS7 `tsgo` vs TS6 classic server);
//! - the installer (R4-c), which reads the same `install` entries.

use std::sync::LazyLock;

use serde::Deserialize;

use super::types::{LspLanguageId, LspServerConfig};

const REGISTRY_TOML: &str = include_str!("lsp-registry.toml");

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RegistryInstall {
    pub source: String,
    #[serde(default)]
    pub package: Option<String>,
    #[serde(default)]
    pub repo: Option<String>,
    /// SHA-256 of the downloaded asset (github-release, optional — declared
    /// when the install is version-pinned; latest-tag installs skip it).
    #[serde(default)]
    pub sha256: Option<String>,
    /// Asset name glob for releases whose assets don't embed the rust host
    /// triple (e.g. eclipse.jdt.ls ships `jdt-language-server-*.tar.gz`).
    /// When absent, the installer falls back to host-triple matching.
    #[serde(default)]
    pub asset_glob: Option<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct ServerToml {
    languages: Vec<String>,
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    requires_runtime: Option<String>,
    #[serde(default)]
    install: Option<RegistryInstall>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RegistryServer {
    pub id: String,
    pub languages: Vec<String>,
    pub command: String,
    pub args: Vec<String>,
    pub requires_runtime: Option<String>,
    pub install: Option<RegistryInstall>,
}

impl RegistryServer {
    fn into_config(self, language: LspLanguageId) -> LspServerConfig {
        LspServerConfig::new(language.as_str().to_string(), self.command)
            .with_args(self.args)
            .with_enabled(true)
    }
}

/// Offline SCIP indexer declaration for a language (ADR-0032 R4-4).
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RegistryIndexer {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// Workspace-relative output path the indexer writes (loaded after run).
    pub output: String,
}

#[derive(Debug, Deserialize)]
struct RegistryToml {
    language_defaults: std::collections::HashMap<String, String>,
    servers: std::collections::HashMap<String, ServerToml>,
    #[serde(default)]
    indexers: std::collections::HashMap<String, RegistryIndexer>,
}

#[derive(Debug)]
pub struct Registry {
    defaults: std::collections::HashMap<String, String>,
    servers: std::collections::HashMap<String, RegistryServer>,
    indexers: std::collections::HashMap<String, RegistryIndexer>,
    /// Registry-sorted default configs (stable order for status listings).
    default_configs: Vec<LspServerConfig>,
}

static REGISTRY: LazyLock<Registry> = LazyLock::new(|| {
    Registry::parse(REGISTRY_TOML).expect("embedded lsp-registry.toml must parse")
});

impl Registry {
    fn parse(toml_str: &str) -> Result<Self, String> {
        let raw: RegistryToml =
            toml::from_str(toml_str).map_err(|e| format!("registry toml invalid: {e}"))?;
        let mut servers: std::collections::HashMap<String, RegistryServer> =
            std::collections::HashMap::new();
        for (id, s) in raw.servers {
            servers.insert(
                id.clone(),
                RegistryServer {
                    id,
                    languages: s.languages,
                    command: s.command,
                    args: s.args,
                    requires_runtime: s.requires_runtime,
                    install: s.install,
                },
            );
        }
        // Every language default must point at a declared server.
        for (lang, id) in &raw.language_defaults {
            if !servers.contains_key(id) {
                return Err(format!(
                    "language_defaults.{lang} references unknown server `{id}`"
                ));
            }
        }
        // Build default configs sorted by language for stable listings.
        let mut default_configs: Vec<(String, LspServerConfig)> = Vec::new();
        for (lang, id) in &raw.language_defaults {
            let server = &servers[id];
            let cfg = server.clone().into_config(LspLanguageId::new(lang.clone()));
            default_configs.push((lang.clone(), cfg));
        }
        default_configs.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(Self {
            defaults: raw.language_defaults,
            servers,
            indexers: raw.indexers,
            default_configs: default_configs.into_iter().map(|(_, cfg)| cfg).collect(),
        })
    }

    pub fn get() -> &'static Registry {
        &REGISTRY
    }

    /// The declared default server id for a language.
    pub fn default_server_id(&self, language: &LspLanguageId) -> Option<&str> {
        self.defaults.get(language.as_str()).map(String::as_str)
    }

    /// Registry entry by id (installer / stack picker lookups).
    pub fn server(&self, id: &str) -> Option<&RegistryServer> {
        self.servers.get(id)
    }

    /// The default-tier LspServerConfig for a language.
    pub fn default_config(&self, language: &LspLanguageId) -> Option<LspServerConfig> {
        let id = self.default_server_id(language)?;
        let server = self.servers.get(id)?;
        Some(server.clone().into_config(language.clone()))
    }

    /// All language defaults in registry order (known-languages listings).
    pub fn all_default_configs(&self) -> Vec<LspServerConfig> {
        self.default_configs.clone()
    }

    /// Offline indexer declaration for a language (None = no SCIP indexer).
    pub fn indexer(&self, language: &LspLanguageId) -> Option<&RegistryIndexer> {
        self.indexers.get(language.as_str())
    }

    /// Every language the registry has a default for.
    pub fn known_languages(&self) -> Vec<String> {
        let mut langs: Vec<String> = self.defaults.keys().cloned().collect();
        langs.sort();
        langs
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_embeds_and_parses() {
        let r = Registry::get();
        assert_eq!(r.known_languages().len(), 11);
        assert!(r.server("typescript-language-server").is_some());
        assert!(r.server("tsgo").is_some());
        assert!(r.server("nonexistent").is_none());
    }

    #[test]
    fn python_default_is_basedpyright() {
        let r = Registry::get();
        assert_eq!(
            r.default_server_id(&LspLanguageId::new("python")),
            Some("basedpyright")
        );
        let cfg = r.default_config(&LspLanguageId::new("python")).unwrap();
        assert_eq!(cfg.command, "basedpyright-langserver");
        assert_eq!(cfg.args, vec!["--stdio"]);
        assert_eq!(cfg.language.as_str(), "python");
    }

    #[test]
    fn html_css_json_defaults_point_at_langservers() {
        let r = Registry::get();
        let html = r.default_config(&LspLanguageId::new("html")).unwrap();
        assert_eq!(html.command, "vscode-html-language-server");
        let css = r.default_config(&LspLanguageId::new("css")).unwrap();
        assert_eq!(css.command, "vscode-css-language-server");
        let json = r.default_config(&LspLanguageId::new("json")).unwrap();
        assert_eq!(json.command, "vscode-json-language-server");
    }

    #[test]
    fn cpp_maps_to_clangd_and_java_needs_jdk() {
        let r = Registry::get();
        let cpp = r.default_config(&LspLanguageId::new("cpp")).unwrap();
        assert_eq!(cpp.command, "clangd");
        let jdtls = r.server("jdtls").unwrap();
        assert_eq!(jdtls.requires_runtime.as_deref(), Some("jdk"));
        let install = jdtls
            .install
            .as_ref()
            .expect("jdtls github-release install");
        assert_eq!(install.source, "github-release");
        assert_eq!(
            install.repo.as_deref(),
            Some("redhat-developer/vscode-java")
        );
        assert_eq!(install.asset_glob.as_deref(), Some("java-*.vsix"));
    }

    #[test]
    fn tsgo_is_not_a_language_default() {
        let r = Registry::get();
        assert_eq!(
            r.default_server_id(&LspLanguageId::new("typescript")),
            Some("typescript-language-server")
        );
        assert!(
            r.server("tsgo").is_some(),
            "tsgo reachable for the stack picker"
        );
    }

    #[test]
    fn all_default_configs_covers_every_declared_language() {
        let r = Registry::get();
        let all = r.all_default_configs();
        assert_eq!(all.len(), r.known_languages().len());
        // Sorted by language id for stable UI listings.
        let langs: Vec<String> = all
            .iter()
            .map(|c| c.language.as_str().to_string())
            .collect();
        let mut sorted = langs.clone();
        sorted.sort();
        assert_eq!(langs, sorted);
    }

    #[test]
    fn indexers_declared_for_four_languages() {
        let r = Registry::get();
        for lang in ["typescript", "python", "rust", "go"] {
            let indexer = r.indexer(&LspLanguageId::new(lang)).expect(lang);
            assert_eq!(indexer.output, "index.scip");
            assert!(!indexer.command.is_empty());
        }
        assert!(r.indexer(&LspLanguageId::new("java")).is_none());
    }

    #[test]
    fn unknown_language_has_no_default() {
        let r = Registry::get();
        assert!(r.default_config(&LspLanguageId::new("brainfuck")).is_none());
    }

    #[test]
    fn parse_rejects_defaults_pointing_at_unknown_servers() {
        let toml = r#"
[language_defaults]
python = "ghost"

[servers.pyright]
languages = ["python"]
command = "pyright-langserver"
"#;
        assert!(Registry::parse(toml).is_err());
    }

    #[test]
    fn parse_rejects_unknown_fields() {
        let toml = r#"
[language_defaults]
python = "p"

[servers.p]
languages = ["python"]
command = "x"
bogus_field = 1
"#;
        assert!(Registry::parse(toml).is_err());
    }

    #[test]
    fn install_metadata_survives_parse() {
        let r = Registry::get();
        let ra = r.server("rust-analyzer").unwrap();
        let install = ra.install.as_ref().unwrap();
        assert_eq!(install.source, "github-release");
        assert_eq!(install.repo.as_deref(), Some("rust-lang/rust-analyzer"));
        let based = r.server("basedpyright").unwrap();
        assert_eq!(based.install.as_ref().unwrap().source, "pypi");
    }
}
