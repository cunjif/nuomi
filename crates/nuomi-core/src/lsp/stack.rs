//! TypeScript stack picker (ADR-0032 R4-b).
//!
//! Chooses between the TS6 classic server (`typescript-language-server`) and
//! the TS7 native one (`tsgo lsp --stdio`) based on the workspace:
//! - `typescript` >= 7 in package.json dependencies,
//! - no Vue/Svelte/Astro/Angular markers (their tooling still requires the
//!   TS6 ecosystem — the hybrid vue-ls bridge is a later milestone),
//! - no `compilerOptions.plugins` in tsconfig.json (custom plugins likewise
//!   run inside the classic server),
//! - and `tsgo` actually present on PATH (else gracefully fall back).
//!
//! Any other workspace — or any detection failure — stays on TS6, which is
//! the registry's default; this function only ever *overrides upward*.

use std::path::Path;

use super::types::{LspLanguageId, LspServerConfig};
use super::{detector, registry};

const TS7_MARKER_PACKAGES: [&str; 4] = ["vue", "svelte", "@astrojs/compiler", "@angular/core"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TsStack {
    Ts7Native,
    Ts6Classic,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StackDecision {
    pub stack: TsStack,
    /// Why this stack was picked (surfaced in settings/logs for debugging).
    pub reason: &'static str,
}

/// Entry point used by the manager for `typescript`/`javascript`: returns the
/// overridden config when the TS7 stack applies, `None` to fall through to the
/// registry default.
pub async fn override_config(
    language: &LspLanguageId,
    root_path: Option<&Path>,
) -> Option<LspServerConfig> {
    if !matches!(language.as_str(), "typescript" | "javascript") {
        return None;
    }
    let root = root_path?;
    let decision = decide(root, detector::is_in_path).await;
    if decision.stack != TsStack::Ts7Native {
        return None;
    }
    let server = registry::Registry::get().server("tsgo")?;
    Some(
        LspServerConfig::new(language.as_str().to_string(), server.command.clone())
            .with_args(server.args.clone())
            .with_enabled(true),
    )
}

/// Full decision logic (kept separate for testability with an injected PATH
/// probe). Reads `package.json` + `tsconfig.json` from the workspace root.
pub async fn decide(root: &Path, tsgo_probe: fn(&str) -> bool) -> StackDecision {
    let package_json = match read_json(root.join("package.json")).await {
        Some(v) => v,
        None => {
            return StackDecision {
                stack: TsStack::Ts6Classic,
                reason: "no package.json",
            }
        }
    };

    let ts_version = typescript_version(&package_json);
    if !matches!(ts_version, Some(v) if v >= 7) {
        return StackDecision {
            stack: TsStack::Ts6Classic,
            reason: match ts_version {
                Some(_) => "typescript < 7",
                None => "typescript not in package.json",
            },
        };
    }

    let has_marker = TS7_MARKER_PACKAGES
        .iter()
        .any(|pkg| dependency_present(&package_json, pkg));
    if has_marker {
        return StackDecision {
            stack: TsStack::Ts6Classic,
            reason: "framework marker package present",
        };
    }

    if !tsconfig_plugins_empty(root).await {
        return StackDecision {
            stack: TsStack::Ts6Classic,
            reason: "tsconfig compilerOptions.plugins present",
        };
    }

    if !tsgo_probe("tsgo") {
        return StackDecision {
            stack: TsStack::Ts6Classic,
            reason: "tsgo not on PATH",
        };
    }

    StackDecision {
        stack: TsStack::Ts7Native,
        reason: "typescript 7 workspace",
    }
}

/// Best-effort JSON read (missing/invalid file → None).
async fn read_json(path: std::path::PathBuf) -> Option<serde_json::Value> {
    let content = tokio::fs::read_to_string(path).await.ok()?;
    serde_json::from_str(&content).ok()
}

/// TypeScript major version from package.json dependencies/devDependencies,
/// tolerating ranges: "7", "7.x", "^7.0.0", "~7.1.2", ">=7".
fn typescript_version(package_json: &serde_json::Value) -> Option<u64> {
    for section in ["devDependencies", "dependencies"] {
        if let Some(deps) = package_json
            .get(section)
            .and_then(serde_json::Value::as_object)
        {
            if let Some(spec) = deps.get("typescript").and_then(serde_json::Value::as_str) {
                let digits: String = spec
                    .chars()
                    .skip_while(|c| matches!(*c, '^' | '~' | '>' | '<' | '=' | 'v' | ' '))
                    .take_while(|c| c.is_ascii_digit())
                    .collect();
                return digits.parse().ok();
            }
        }
    }
    None
}

fn dependency_present(package_json: &serde_json::Value, pkg: &str) -> bool {
    ["devDependencies", "dependencies"].iter().any(|section| {
        package_json
            .get(section)
            .and_then(serde_json::Value::as_object)
            .is_some_and(|deps| deps.contains_key(pkg))
    })
}

/// `compilerOptions.plugins` present and non-empty in the root tsconfig.json.
/// (Extends chains are not followed — a workspace overriding plugins in a
/// base config keeps the classic stack, which is the safe direction.)
async fn tsconfig_plugins_empty(root: &Path) -> bool {
    let Some(tsconfig) = read_json(root.join("tsconfig.json")).await else {
        return true;
    };
    let plugins = tsconfig
        .get("compilerOptions")
        .and_then(|c| c.get("plugins"))
        .and_then(serde_json::Value::as_array);
    plugins.is_none_or(|p| p.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe_found(cmd: &str) -> bool {
        cmd == "tsgo"
    }

    fn probe_missing(_cmd: &str) -> bool {
        false
    }

    async fn decide_in_dir(files: &[(&str, &str)]) -> StackDecision {
        let dir = std::env::temp_dir().join(format!(
            "nuomi_stack_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        for (name, content) in files {
            std::fs::write(dir.join(name), content).unwrap();
        }
        let d = decide(&dir, probe_found).await;
        std::fs::remove_dir_all(&dir).ok();
        d
    }

    #[tokio::test]
    async fn no_package_json_stays_classic() {
        let dir = std::env::temp_dir().join("nuomi_stack_empty_marker");
        std::fs::create_dir_all(&dir).unwrap();
        let d = decide(&dir, probe_found).await;
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(d.stack, TsStack::Ts6Classic);
        assert_eq!(d.reason, "no package.json");
    }

    #[tokio::test]
    async fn typescript_6_stays_classic() {
        let d = decide_in_dir(&[(
            "package.json",
            r#"{"devDependencies": {"typescript": "^5.6.0"}}"#,
        )])
        .await;
        assert_eq!(d.stack, TsStack::Ts6Classic);
        assert_eq!(d.reason, "typescript < 7");
    }

    #[tokio::test]
    async fn typescript_7_without_tsgo_falls_back() {
        let dir = std::env::temp_dir().join(format!(
            "nuomi_stack_notsgo_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("package.json"),
            r#"{"dependencies": {"typescript": "7.0.1"}}"#,
        )
        .unwrap();
        let d = decide(&dir, probe_missing).await;
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(d.stack, TsStack::Ts6Classic);
        assert_eq!(d.reason, "tsgo not on PATH");
    }

    #[tokio::test]
    async fn typescript_7_clean_workspace_goes_native() {
        let d = decide_in_dir(&[
            (
                "package.json",
                r#"{"devDependencies": {"typescript": "^7.1.0"}}"#,
            ),
            ("tsconfig.json", r#"{"compilerOptions": {"strict": true}}"#),
        ])
        .await;
        assert_eq!(d.stack, TsStack::Ts7Native);
    }

    #[tokio::test]
    async fn vue_marker_forces_classic() {
        let d = decide_in_dir(&[(
            "package.json",
            r#"{"dependencies": {"typescript": "7.x", "vue": "^3.5.0"}}"#,
        )])
        .await;
        assert_eq!(d.stack, TsStack::Ts6Classic);
        assert_eq!(d.reason, "framework marker package present");
    }

    #[tokio::test]
    async fn tsconfig_plugins_force_classic() {
        let d = decide_in_dir(&[
            (
                "package.json",
                r#"{"devDependencies": {"typescript": "7.0.0"}}"#,
            ),
            (
                "tsconfig.json",
                r#"{"compilerOptions": {"plugins": [{"name": "ts-graphql-plugin"}]}}"#,
            ),
        ])
        .await;
        assert_eq!(d.stack, TsStack::Ts6Classic);
    }

    #[tokio::test]
    async fn version_range_prefixes_parse() {
        let d = decide_in_dir(&[(
            "package.json",
            r#"{"devDependencies": {"typescript": ">=7.2.3"}}"#,
        )])
        .await;
        assert_eq!(d.stack, TsStack::Ts7Native);
    }

    #[test]
    fn override_config_ignores_non_ts_languages() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let none =
                override_config(&LspLanguageId::new("python"), Some(Path::new("C:/ws"))).await;
            assert!(none.is_none());
            let no_root = override_config(&LspLanguageId::new("typescript"), None).await;
            assert!(no_root.is_none());
        });
    }
}
