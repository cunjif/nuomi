//! LSP auto-detection: PATH probing + SDK inference (ADR-0028).
//!
//! Implements the third tier of the discovery strategy — when no user config
//! and no persisted auto-detected config exist, probe PATH and well-known SDK
//! installation locations to find an available Language Server automatically.
//!
//! Detection is best-effort and side-effect-free: it returns `None` when no
//! candidate is found, letting the caller fall back to the hardcoded default
//! (which will fail at spawn time if the command truly doesn't exist).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::types::{LspLanguageId, LspServerConfig};
use crate::adapters::spawn_candidates;
use crate::sdk::SdkRegistry;

/// Detect an LSP config for the given language by probing PATH and SDK
/// installation locations. Returns the first match or `None`.
///
/// When a `SdkRegistry` is available (plugged-in mode, ADR-0035), detection
/// delegates to the registered `LanguageDetector` for the language. When no
/// registry is available (legacy/tests), the hardcoded match dispatch is used
/// as fallback.
///
/// Order per language (ADR-0028 §1):
/// - java: `jdtls` → `jdt-language-server` → vscode-java extension scan
/// - python: `basedpyright-langserver` → `pyright-langserver` → `pylsp` → `ruff-lsp` → `VIRTUAL_ENV`/`CONDA_PREFIX` bin dir inference
/// - typescript/javascript: `typescript-language-server`
/// - html/css/json: `vscode-{html,css,json}-language-server` (langservers-extracted)
/// - go: `gopls` → `bingo` → `GOBIN`/`GOPATH/bin`/`GOROOT/bin` inference
/// - rust: `rust-analyzer`
/// - c/cpp: `clangd` → `ccls`
pub async fn detect_config_with_registry(
    registry: Option<&Arc<SdkRegistry>>,
    language: &LspLanguageId,
) -> Option<LspServerConfig> {
    if let Some(registry) = registry {
        if let Some(cfg) = registry.detect(language).await {
            return Some(cfg);
        }
        // Registry miss (language only present in the TOML registry): fall
        // through to the builtin dispatch rather than reporting "no server".
    }
    detect_config_legacy(language)
}

/// Legacy hardcoded match dispatch — used when no `SdkRegistry` is available
/// (tests, headless CLI without plugin kernel).
pub fn detect_config_legacy(language: &LspLanguageId) -> Option<LspServerConfig> {
    match language.as_str() {
        "java" => detect_java(),
        "python" => detect_python(),
        "typescript" => detect_typescript("typescript"),
        "javascript" => detect_typescript("javascript"),
        "html" => detect_langserver("html", "vscode-html-language-server"),
        "css" => detect_langserver("css", "vscode-css-language-server"),
        "json" => detect_langserver("json", "vscode-json-language-server"),
        "go" => detect_go(),
        "rust" => detect_rust(),
        "c" => detect_clangd("c"),
        "cpp" => detect_clangd("cpp"),
        _ => None,
    }
}

/// Synchronous detect_config — delegates to the legacy match dispatch.
/// Kept for backward compatibility with callers that don't have a registry.
pub fn detect_config(language: &LspLanguageId) -> Option<LspServerConfig> {
    detect_config_legacy(language)
}

/// Single-command detector for the langservers-extracted family (all speak
/// `--stdio`).
pub(crate) fn detect_langserver(language: &str, command: &str) -> Option<LspServerConfig> {
    if is_in_path(command) {
        return Some(LspServerConfig::new(language, command).with_args(vec!["--stdio".into()]));
    }
    None
}

/// Returns true if `command` is found on PATH.
///
/// On Windows, tries PATHEXT variants (`.cmd`, `.bat`, `.exe`, `.com`) via
/// [`spawn_candidates`]. Only checks file existence — does not execute the
/// command, so it is cheap and safe to call.
pub fn is_in_path(command: &str) -> bool {
    find_in_path(command).is_some()
}

/// Resolves `command` to its full path on PATH if found, else `None`.
pub fn find_in_path(command: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        for candidate in spawn_candidates(command) {
            let full = dir.join(&candidate);
            if full.is_file() {
                return Some(full);
            }
        }
    }
    None
}

// ---------- per-language detectors ----------

pub(crate) fn detect_java() -> Option<LspServerConfig> {
    for cmd in ["jdtls", "jdt-language-server"] {
        if is_in_path(cmd) {
            return Some(LspServerConfig::new("java", cmd));
        }
    }
    // redhat.java extension: java-direct launch (python-free), gated on a
    // resolvable `java` — without a JDK nothing here can run anyway.
    if is_in_path("java") {
        if let Some(config) = find_vscode_jdtls() {
            return Some(config);
        }
    }
    None
}

pub(crate) fn detect_python() -> Option<LspServerConfig> {
    // Tier 1: PATH. basedpyright first (ADR-0032 R4-a: registry default), then
    // the legacy candidates.
    for cmd in [
        "basedpyright-langserver",
        "pyright-langserver",
        "pylsp",
        "ruff-lsp",
    ] {
        if is_in_path(cmd) {
            return Some(python_config(cmd));
        }
    }
    // Tier 2: venv / conda inference — probe VIRTUAL_ENV then CONDA_PREFIX.
    // On Windows the bin dir is `Scripts/`, on Unix `bin/`.
    for env_var in ["VIRTUAL_ENV", "CONDA_PREFIX"] {
        if let Some(env_root) = std::env::var_os(env_var) {
            let bin_dir = if cfg!(windows) {
                PathBuf::from(&env_root).join("Scripts")
            } else {
                PathBuf::from(&env_root).join("bin")
            };
            if let Some((bare, full)) = find_python_ls_in_dir(&bin_dir) {
                return Some(python_config_with_path(bare, &full));
            }
        }
    }
    None
}

/// Build a Python LspServerConfig for a bare command name found on PATH.
/// basedpyright and pyright both speak `--stdio`.
fn python_config(cmd: &str) -> LspServerConfig {
    let args = if matches!(cmd, "pyright-langserver" | "basedpyright-langserver") {
        vec!["--stdio".to_string()]
    } else {
        Vec::new()
    };
    LspServerConfig::new("python", cmd).with_args(args)
}

/// Build a Python LspServerConfig for a command resolved to an absolute path
/// inside a venv/conda env. The bare name is kept for arg decisions only.
fn python_config_with_path(bare_name: &str, full_path: &std::path::Path) -> LspServerConfig {
    let args = if matches!(bare_name, "pyright-langserver" | "basedpyright-langserver") {
        vec!["--stdio".to_string()]
    } else {
        Vec::new()
    };
    LspServerConfig::new("python", full_path.to_string_lossy().into_owned()).with_args(args)
}

/// Probe a venv/conda bin dir for any Python LS executable. Returns the bare
/// command name (e.g. "pyright-langserver") and the resolved full path of the
/// first match, respecting the same candidate priority as PATH detection.
fn find_python_ls_in_dir(bin_dir: &std::path::Path) -> Option<(&'static str, PathBuf)> {
    for cmd in [
        "basedpyright-langserver",
        "pyright-langserver",
        "pylsp",
        "ruff-lsp",
    ] {
        for candidate in spawn_candidates(cmd) {
            let full = bin_dir.join(&candidate);
            if full.is_file() {
                return Some((cmd, full));
            }
        }
    }
    None
}

pub(crate) fn detect_typescript(language: &str) -> Option<LspServerConfig> {
    if is_in_path("typescript-language-server") {
        return Some(
            LspServerConfig::new(language, "typescript-language-server")
                .with_args(vec!["--stdio".into()]),
        );
    }
    None
}

pub(crate) fn detect_go() -> Option<LspServerConfig> {
    // Tier 1: PATH.
    if is_in_path("gopls") {
        return Some(go_config("gopls", "gopls"));
    }
    if is_in_path("bingo") {
        return Some(go_config("bingo", "bingo"));
    }
    // Tier 2: SDK inference — probe GOBIN, GOPATH/bin, GOROOT/bin in that order.
    if let Some(bare) = find_go_ls_in_sdk() {
        let full = resolve_go_sdk_path(bare);
        return Some(go_config(bare, &full.to_string_lossy()));
    }
    None
}

/// Build a Go LspServerConfig. `bare` is the canonical command name used to
/// decide args; `command` is what actually gets spawned (bare name for PATH
/// hits, absolute path for SDK inference hits).
fn go_config(bare: &str, command: &str) -> LspServerConfig {
    let args = if bare == "gopls" {
        vec!["serve".to_string()]
    } else {
        Vec::new()
    };
    LspServerConfig::new("go", command).with_args(args)
}

/// Probe Go SDK installation locations for gopls/bingo. Returns the bare name
/// of the first match. Order: GOBIN → GOPATH/bin (each entry) → GOROOT/bin.
fn find_go_ls_in_sdk() -> Option<&'static str> {
    for dir in go_sdk_candidate_dirs() {
        for cmd in ["gopls", "bingo"] {
            for candidate in spawn_candidates(cmd) {
                if dir.join(&candidate).is_file() {
                    return Some(cmd);
                }
            }
        }
    }
    None
}

/// Resolve the absolute path of a Go LS binary found via SDK inference.
/// Re-scans the candidate dirs in the same order as `find_go_ls_in_sdk`.
fn resolve_go_sdk_path(bare: &str) -> PathBuf {
    for dir in go_sdk_candidate_dirs() {
        for candidate in spawn_candidates(bare) {
            let full = dir.join(&candidate);
            if full.is_file() {
                return full;
            }
        }
    }
    PathBuf::from(bare)
}

/// Collect Go SDK bin candidate directories from environment variables.
/// Order: GOBIN → GOPATH/bin (each entry) → GOROOT/bin.
fn go_sdk_candidate_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(gobin) = std::env::var_os("GOBIN") {
        dirs.push(PathBuf::from(gobin));
    }
    if let Some(gopath) = std::env::var_os("GOPATH") {
        for p in std::env::split_paths(&gopath) {
            dirs.push(p.join("bin"));
        }
    }
    if let Some(goroot) = std::env::var_os("GOROOT") {
        dirs.push(PathBuf::from(goroot).join("bin"));
    }
    dirs
}

pub(crate) fn detect_rust() -> Option<LspServerConfig> {
    if is_in_path("rust-analyzer") {
        return Some(LspServerConfig::new("rust", "rust-analyzer"));
    }
    None
}

pub(crate) fn detect_clangd(language: &str) -> Option<LspServerConfig> {
    if is_in_path("clangd") {
        return Some(LspServerConfig::new(language, "clangd"));
    }
    if is_in_path("ccls") {
        return Some(LspServerConfig::new(language, "ccls"));
    }
    None
}

// ---------- vscode-java extension scan ----------

/// Scans `~/.vscode/extensions/redhat.java-*/server/` for an eclipse.jdt.ls
/// distribution and builds a **java-direct launch config** for it:
/// `java -jar {plugins/org.eclipse.equinox.launcher_*.jar} -configuration
/// {config_*} -data {temp}/nuomi-jdtls-ws`. The bundled `bin/jdtls.bat`
/// launcher needs python, which we deliberately don't require — every
/// extension version ships the equinox launcher jar + config dirs.
///
/// The caller (`detect_java`) gates this behind `java` being on PATH.
/// Returns `None` when no redhat.java extension (or usable layout) exists.
fn find_vscode_jdtls() -> Option<LspServerConfig> {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    let ext_dir = PathBuf::from(home).join(".vscode").join("extensions");
    let entries = std::fs::read_dir(&ext_dir).ok()?;

    let mut server_dirs: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("redhat.java-"))
        .map(|e| e.path().join("server"))
        .filter(|p| p.is_dir())
        .collect();
    // Sort for deterministic selection (newest version first by dir name).
    server_dirs.sort();
    server_dirs.reverse();

    for server_dir in server_dirs {
        if let Some(config) = jdtls_java_config(&server_dir, &default_jdtls_data_dir()) {
            return Some(config);
        }
    }
    None
}

/// Stable jdtls `-data` workspace directory (per-language server singleton;
/// contents are caches, safe to lose).
fn default_jdtls_data_dir() -> PathBuf {
    std::env::temp_dir().join("nuomi-jdtls-ws")
}

/// eclipse.jdt.ls's per-platform config directory (sibling of plugins/).
pub(crate) fn jdtls_config_dir_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "config_win"
    } else if cfg!(target_os = "macos") {
        if cfg!(target_arch = "aarch64") {
            "config_mac_arm"
        } else {
            "config_mac"
        }
    } else {
        "config_linux"
    }
}

/// java-direct launch config from an eclipse.jdt.ls server layout (the
/// shape shipped by both the redhat.java extension and the github-release
/// distribution). Shared by the extension scan and the installer report.
pub(crate) fn jdtls_java_config(server_dir: &Path, data_dir: &Path) -> Option<LspServerConfig> {
    let launcher = std::fs::read_dir(server_dir.join("plugins"))
        .ok()
        .and_then(|entries| {
            let mut jars: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                        n.starts_with("org.eclipse.equinox.launcher_") && n.ends_with(".jar")
                    })
                })
                .collect();
            jars.sort();
            jars.into_iter().next()
        })?;
    let config_dir = server_dir.join(jdtls_config_dir_name());
    if !config_dir.is_dir() {
        return None;
    }
    // eclipse.jdt.ls's official manual-launch shape: the three JVM system
    // properties MUST precede `-jar` (OSGi identity — without them the
    // process starts and immediately exits, probe-verified), and the module
    // opens follow as program arguments.
    Some(LspServerConfig::new("java", "java").with_args(vec![
        "-Declipse.application=org.eclipse.jdt.ls.core.id1".into(),
        "-Dosgi.bundles.defaultStartLevel=4".into(),
        "-Declipse.product=org.eclipse.jdt.ls.core.product".into(),
        "-jar".into(),
        launcher.to_string_lossy().into_owned(),
        "-configuration".into(),
        config_dir.to_string_lossy().into_owned(),
        "-data".into(),
        data_dir.to_string_lossy().into_owned(),
        "--add-modules=ALL-SYSTEM".into(),
        "--add-opens".into(),
        "java.base/java.util=ALL-UNNAMED".into(),
        "--add-opens".into(),
        "java.base/java.lang=ALL-UNNAMED".into(),
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_config_unknown_language_returns_none() {
        assert!(detect_config(&LspLanguageId::new("brainfuck")).is_none());
    }

    #[test]
    fn is_in_path_returns_bool() {
        // Every OS has some command on PATH; we just verify it returns a bool
        // without panicking. The actual result depends on the test environment.
        let _ = is_in_path("definitely_not_a_real_command_xyz");
        let _ = is_in_path("ls");
    }

    #[test]
    fn find_in_path_none_for_nonexistent() {
        assert!(find_in_path("definitely_not_a_real_command_xyz").is_none());
    }

    #[cfg(windows)]
    #[test]
    fn find_in_path_never_returns_extensionless_shell_shims() {
        // npm ships both `npm` (POSIX shell script) and `npm.cmd` in the same
        // directory. Returning the extensionless file makes CreateProcess fail
        // with ERROR_BAD_EXE_FORMAT (os error 193) — the installer regression.
        if let Some(path) = find_in_path("npm") {
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            assert!(
                matches!(ext.as_str(), "exe" | "cmd" | "bat" | "com"),
                "resolved npm to a non-launcher: {}",
                path.display()
            );
        }
    }

    #[test]
    fn detect_java_falls_back_to_none_when_nothing_found() {
        // When neither jdtls, jdt-language-server, nor vscode-java is present,
        // detect_java returns None. We can't guarantee the test env lacks
        // these, so we only verify it doesn't panic.
        let _ = detect_java();
    }

    #[test]
    fn detect_python_does_not_panic() {
        let result = detect_python();
        if let Some(cfg) = result {
            assert_eq!(cfg.language.as_str(), "python");
            assert!(!cfg.command.is_empty());
        }
    }

    #[test]
    fn detect_typescript_uses_stdio_arg() {
        let result = detect_typescript("typescript");
        if let Some(cfg) = result {
            assert_eq!(cfg.language.as_str(), "typescript");
            assert_eq!(cfg.command, "typescript-language-server");
            assert_eq!(cfg.args, vec!["--stdio"]);
        }
    }

    #[test]
    fn detect_go_uses_serve_arg_for_gopls() {
        // Only check args structure if gopls is actually found.
        if is_in_path("gopls") {
            let cfg = detect_go().expect("gopls detected");
            assert_eq!(cfg.command, "gopls");
            assert_eq!(cfg.args, vec!["serve"]);
        }
    }

    // ---------- Python venv/conda inference ----------

    #[test]
    fn find_python_ls_in_dir_finds_pyright() {
        let tmp = std::env::temp_dir().join("nuomi_lsp_test_py_venv_pyright");
        let bin_dir = if cfg!(windows) {
            tmp.join("Scripts")
        } else {
            tmp.join("bin")
        };
        std::fs::create_dir_all(&bin_dir).unwrap();
        let script_name = if cfg!(windows) {
            "pyright-langserver.exe"
        } else {
            "pyright-langserver"
        };
        std::fs::write(bin_dir.join(script_name), "#!/bin/sh\n").unwrap();

        let found = find_python_ls_in_dir(&bin_dir);
        std::fs::remove_dir_all(&tmp).ok();
        assert_eq!(found.map(|(bare, _)| bare), Some("pyright-langserver"));
    }

    #[test]
    fn find_python_ls_in_dir_returns_none_when_empty() {
        let tmp = std::env::temp_dir().join("nuomi_lsp_test_py_venv_empty");
        std::fs::create_dir_all(&tmp).unwrap();
        assert_eq!(find_python_ls_in_dir(&tmp), None);
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn find_python_ls_in_dir_respects_priority() {
        // When both pyright-langserver and pylsp exist, pyright wins.
        let tmp = std::env::temp_dir().join("nuomi_lsp_test_py_venv_prio");
        std::fs::create_dir_all(&tmp).unwrap();
        let ext = if cfg!(windows) { ".exe" } else { "" };
        std::fs::write(tmp.join(format!("pyright-langserver{ext}")), "#!/bin/sh\n").unwrap();
        std::fs::write(tmp.join(format!("pylsp{ext}")), "#!/bin/sh\n").unwrap();

        let found = find_python_ls_in_dir(&tmp);
        std::fs::remove_dir_all(&tmp).ok();
        assert_eq!(found.map(|(bare, _)| bare), Some("pyright-langserver"));
    }

    #[test]
    fn detect_python_venv_inference_when_path_lacks_ls() {
        // End-to-end: when PATH has no Python LS but VIRTUAL_ENV points to a
        // venv containing one, detect_python should return a config whose
        // command is the absolute path inside the venv.
        if is_in_path("pyright-langserver") || is_in_path("pylsp") || is_in_path("ruff-lsp") {
            return; // PATH already has a LS; venv inference not reachable.
        }
        let tmp = std::env::temp_dir().join("nuomi_lsp_test_py_venv_e2e");
        let bin_dir = if cfg!(windows) {
            tmp.join("Scripts")
        } else {
            tmp.join("bin")
        };
        std::fs::create_dir_all(&bin_dir).unwrap();
        let script_name = if cfg!(windows) {
            "pyright-langserver.exe"
        } else {
            "pyright-langserver"
        };
        let script_path = bin_dir.join(script_name);
        std::fs::write(&script_path, "#!/bin/sh\n").unwrap();

        let old = std::env::var_os("VIRTUAL_ENV");
        std::env::set_var("VIRTUAL_ENV", &tmp);
        let cfg = detect_python();
        match old {
            Some(v) => std::env::set_var("VIRTUAL_ENV", v),
            None => std::env::remove_var("VIRTUAL_ENV"),
        }
        std::fs::remove_dir_all(&tmp).ok();

        let cfg = cfg.expect("venv inference should find pyright");
        assert_eq!(cfg.language.as_str(), "python");
        assert_eq!(cfg.args, vec!["--stdio"]);
        // command must be the absolute path to the venv script, not the bare name.
        assert!(
            cfg.command.ends_with(script_name),
            "expected command to end with {script_name}, got {}",
            cfg.command
        );
    }

    // ---------- Go SDK inference ----------

    #[test]
    fn go_sdk_candidate_dirs_includes_gobin_gopath_goroot() {
        let tmp = std::env::temp_dir().join("nuomi_lsp_test_go_dirs");
        let gobin = tmp.join("gobin");
        let gopath = tmp.join("gopath");
        let goroot = tmp.join("goroot");
        std::fs::create_dir_all(&gobin).unwrap();
        std::fs::create_dir_all(&gopath).unwrap();
        std::fs::create_dir_all(&goroot).unwrap();

        let old_gobin = std::env::var_os("GOBIN");
        let old_gopath = std::env::var_os("GOPATH");
        let old_goroot = std::env::var_os("GOROOT");
        std::env::set_var("GOBIN", &gobin);
        std::env::set_var("GOPATH", &gopath);
        std::env::set_var("GOROOT", &goroot);

        let dirs = go_sdk_candidate_dirs();

        match old_gobin {
            Some(v) => std::env::set_var("GOBIN", v),
            None => std::env::remove_var("GOBIN"),
        }
        match old_gopath {
            Some(v) => std::env::set_var("GOPATH", v),
            None => std::env::remove_var("GOPATH"),
        }
        match old_goroot {
            Some(v) => std::env::set_var("GOROOT", v),
            None => std::env::remove_var("GOROOT"),
        }
        std::fs::remove_dir_all(&tmp).ok();

        // GOBIN first, then GOPATH/bin, then GOROOT/bin.
        assert_eq!(dirs.len(), 3, "expected 3 candidate dirs, got {dirs:?}");
        assert_eq!(dirs[0], gobin, "GOBIN should be first");
        assert_eq!(dirs[1], gopath.join("bin"), "GOPATH/bin should be second");
        assert_eq!(dirs[2], goroot.join("bin"), "GOROOT/bin should be third");
    }

    #[test]
    fn go_sdk_candidate_dirs_empty_when_no_env() {
        let old_gobin = std::env::var_os("GOBIN");
        let old_gopath = std::env::var_os("GOPATH");
        let old_goroot = std::env::var_os("GOROOT");
        std::env::remove_var("GOBIN");
        std::env::remove_var("GOPATH");
        std::env::remove_var("GOROOT");

        let dirs = go_sdk_candidate_dirs();

        match old_gobin {
            Some(v) => std::env::set_var("GOBIN", v),
            None => std::env::remove_var("GOBIN"),
        }
        match old_gopath {
            Some(v) => std::env::set_var("GOPATH", v),
            None => std::env::remove_var("GOPATH"),
        }
        match old_goroot {
            Some(v) => std::env::set_var("GOROOT", v),
            None => std::env::remove_var("GOROOT"),
        }
        assert!(dirs.is_empty(), "expected no candidate dirs, got {dirs:?}");
    }

    #[test]
    fn detect_go_sdk_inference_when_path_lacks_gopls() {
        // End-to-end: when PATH has no gopls/bingo but GOBIN points to a dir
        // containing gopls, detect_go should return a config whose command is
        // the absolute path inside GOBIN.
        if is_in_path("gopls") || is_in_path("bingo") {
            return; // PATH already has a Go LS; SDK inference not reachable.
        }
        let tmp = std::env::temp_dir().join("nuomi_lsp_test_go_gobin_e2e");
        std::fs::create_dir_all(&tmp).unwrap();
        let script_name = if cfg!(windows) { "gopls.exe" } else { "gopls" };
        let script_path = tmp.join(script_name);
        std::fs::write(&script_path, "#!/bin/sh\n").unwrap();

        let old = std::env::var_os("GOBIN");
        std::env::set_var("GOBIN", &tmp);
        let cfg = detect_go();
        match old {
            Some(v) => std::env::set_var("GOBIN", v),
            None => std::env::remove_var("GOBIN"),
        }
        std::fs::remove_dir_all(&tmp).ok();

        let cfg = cfg.expect("GOBIN inference should find gopls");
        assert_eq!(cfg.language.as_str(), "go");
        assert_eq!(cfg.args, vec!["serve"]);
        assert!(
            cfg.command.ends_with(script_name),
            "expected command to end with {script_name}, got {}",
            cfg.command
        );
    }

    #[test]
    fn detect_rust_returns_rust_analyzer_when_in_path() {
        if is_in_path("rust-analyzer") {
            let cfg = detect_rust().expect("rust-analyzer detected");
            assert_eq!(cfg.command, "rust-analyzer");
            assert!(cfg.args.is_empty());
        }
    }

    #[test]
    fn detect_clangd_preserves_language_field() {
        if is_in_path("clangd") {
            let c_cfg = detect_clangd("c").expect("clangd detected for c");
            assert_eq!(c_cfg.language.as_str(), "c");
            let cpp_cfg = detect_clangd("cpp").expect("clangd detected for cpp");
            assert_eq!(cpp_cfg.language.as_str(), "cpp");
        }
    }

    #[test]
    fn find_vscode_jdtls_returns_none_when_no_extensions_dir() {
        // Point HOME to a temp dir with no .vscode/extensions.
        let tmp = std::env::temp_dir().join("nuomi_lsp_test_no_vscode");
        let old_home = std::env::var_os("HOME");
        std::fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("HOME", &tmp);
        let result = find_vscode_jdtls();
        // Restore
        match old_home {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        assert!(result.is_none());
    }

    #[test]
    fn find_vscode_jdtls_finds_script_in_redhat_dir() {
        let tmp = std::env::temp_dir().join("nuomi_lsp_test_vscode_jdtls");
        let ext_dir = tmp.join(".vscode").join("extensions");
        let server_dir = ext_dir.join("redhat.java-1.0.0").join("server");
        let plugins = server_dir.join("plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        let jar = plugins.join("org.eclipse.equinox.launcher_1.6.0.jar");
        std::fs::write(&jar, b"fake jar").unwrap();
        std::fs::create_dir_all(server_dir.join(jdtls_config_dir_name())).unwrap();

        let old_home = std::env::var_os("HOME");
        std::env::set_var("HOME", &tmp);
        let result = find_vscode_jdtls();
        match old_home {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        std::fs::remove_dir_all(&tmp).ok();

        let config = result.expect("found jdtls via redhat.java extension");
        assert_eq!(config.command, "java");
        assert!(
            config
                .args
                .iter()
                .any(|a| a.ends_with(".jar") && a.contains("equinox.launcher")),
            "{:?}",
            config.args
        );
        assert!(config.args.contains(&"-configuration".to_string()));
        assert!(config
            .args
            .iter()
            .any(|a| a.contains(jdtls_config_dir_name())));
    }

    #[test]
    fn find_vscode_jdtls_picks_newest_version() {
        let tmp = std::env::temp_dir().join("nuomi_lsp_test_vscode_jdtls_multi");
        let ext_dir = tmp.join(".vscode").join("extensions");

        for ver in ["1.0.0", "1.2.0", "1.1.0"] {
            let server_dir = ext_dir.join(format!("redhat.java-{ver}")).join("server");
            let plugins = server_dir.join("plugins");
            std::fs::create_dir_all(&plugins).unwrap();
            std::fs::write(plugins.join("org.eclipse.equinox.launcher_1.6.0.jar"), b"x").unwrap();
            std::fs::create_dir_all(server_dir.join(jdtls_config_dir_name())).unwrap();
        }

        let old_home = std::env::var_os("HOME");
        std::env::set_var("HOME", &tmp);
        let result = find_vscode_jdtls();
        match old_home {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        std::fs::remove_dir_all(&tmp).ok();

        let found = result.expect("found jdtls");
        let jar_arg = found
            .args
            .iter()
            .find(|a| a.ends_with(".jar"))
            .expect("launcher jar in args");
        assert!(
            jar_arg.contains("redhat.java-1.2.0"),
            "expected newest version, got {jar_arg}"
        );
    }
}
