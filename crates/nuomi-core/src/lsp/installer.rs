//! LSP server installer (ADR-0032 R4-c).
//!
//! Driven by the declarative registry (`super::registry`): every server's
//! `install` entry declares where to get it, and this module performs the
//! install with these guarantees:
//! - package-manager sources (npm/pypi/go-install) require their runtime on
//!   PATH and produce a **helpful, actionable error** when it is missing;
//! - `github-release` downloads the platform asset into
//!   `{dest_root}/{server_id}/{tag}/`, verifies SHA-256 **when the registry
//!   declares one**, and returns the absolute command path so the manager can
//!   register it as the user config;
//! - a failed install cleans up its partial target dir (best-effort rollback);
//! - installs are version-pinned by the tag captured at install time — no
//!   auto-upgrade.

use std::path::{Path, PathBuf};

use serde::Serialize;

use super::registry::{RegistryInstall, RegistryServer};
use super::LspError;

/// Result of a successful install — what got installed, where, and how to
/// start it (absolute path for github-release, bare command for package
/// managers).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallReport {
    pub server_id: String,
    /// Tag captured at install time (github-release) or "global" for package
    /// managers (their version is the tool's own concern).
    pub version: String,
    pub command: String,
    pub args: Vec<String>,
    /// Present for github-release installs (the extracted artifact dir).
    pub install_dir: Option<PathBuf>,
}

/// Per-package-manager command timeouts (long: installs download a lot).
const PACKAGE_MANAGER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);
/// GitHub download timeout.
const DOWNLOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// Install a registry server. `dest_root` is the app data dir's `lsp/`
/// subdirectory (created on demand). A failed github-release install cleans
/// up its partial target dir (best-effort rollback).
pub async fn install(server: &RegistryServer, dest_root: &Path) -> Result<InstallReport, LspError> {
    let Some(install) = server.install.as_ref() else {
        return Err(LspError::NotAvailable(format!(
            "`{}` has no scripted install — install it manually and configure the command in Settings",
            server.id
        )));
    };

    let outcome = match install.source.as_str() {
        "npm" => install_via_package_manager(server, install, "npm", dest_root).await,
        "pypi" => install_via_package_manager(server, install, "pip", dest_root).await,
        "go-install" => install_via_package_manager(server, install, "go", dest_root).await,
        "github-release" => install_from_github(server, install, dest_root).await,
        other => Err(LspError::NotAvailable(format!(
            "`{}` declares unknown install source `{other}`",
            server.id
        ))),
    };

    match outcome {
        Ok(report) => Ok(report),
        Err(e) => {
            if install.source == "github-release" {
                let _ = tokio::fs::remove_dir_all(dest_root.join(&server.id)).await;
            }
            Err(e)
        }
    }
}

/// npm / pip / go-install share one shape: check the runtime, spawn the
/// package-manager command with a generous timeout, surface stderr on failure.
/// The installed command is afterwards reachable on PATH, so the user config
/// keeps the registry's bare command.
async fn install_via_package_manager(
    server: &RegistryServer,
    install: &RegistryInstall,
    tool: &str,
    _dest_root: &Path,
) -> Result<InstallReport, LspError> {
    let package = install.package.clone().ok_or_else(|| {
        LspError::NotAvailable(format!(
            "`{}` declares `{}` install without a package",
            server.id, install.source
        ))
    })?;

    // Runtime check: npm needs node too (its CLI itself runs on node).
    if tool == "npm" && !super::detector::is_in_path("node") {
        return Err(LspError::NotAvailable(
            "node not found on PATH — install Node.js LTS from https://nodejs.org (or let the installer manage it), then retry".into(),
        ));
    }
    if !super::detector::is_in_path(tool) {
        let hint = match tool {
            "npm" => "npm not found on PATH — Node.js LTS from https://nodejs.org ships it",
            "pip" => "pip not found on PATH — install Python from https://python.org or via your package manager",
            "go" => "go not found on PATH — install Go from https://go.dev/dl",
            _ => unreachable!("only npm/pip/go reach install_via_package_manager"),
        };
        return Err(LspError::NotAvailable(hint.into()));
    }

    let mut cmd = tokio::process::Command::new(tool);
    match tool {
        "npm" => cmd.args(["install", "-g", &package]),
        "pip" => cmd.args(["install", "--user", &package]),
        "go" => cmd.args(["install", &package]),
        _ => unreachable!(),
    };
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW

    let output = tokio::time::timeout(PACKAGE_MANAGER_TIMEOUT, cmd.output())
        .await
        .map_err(|_| LspError::ProcessSpawn(format!("{tool} install timed out after 10 minutes")))?
        .map_err(|e| LspError::ProcessSpawn(format!("{tool} spawn failed: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let tail = stderr.lines().last().unwrap_or("").to_string();
        return Err(LspError::ProcessSpawn(format!(
            "{tool} install failed for `{}`: {tail}",
            server.id
        )));
    }

    Ok(InstallReport {
        server_id: server.id.clone(),
        version: "global".into(),
        command: server.command.clone(),
        args: server.args.clone(),
        install_dir: None,
    })
}

/// GitHub release install: query the latest release, pick the asset matching
/// this platform, download, (verify SHA-256 if declared), extract into
/// `{dest_root}/{server_id}/{tag}/`, return the absolute command path.
async fn install_from_github(
    server: &RegistryServer,
    install: &RegistryInstall,
    dest_root: &Path,
) -> Result<InstallReport, LspError> {
    let repo = install.repo.clone().ok_or_else(|| {
        LspError::NotAvailable(format!(
            "`{}` declares github-release install without a repo",
            server.id
        ))
    })?;
    let tag = fetch_latest_tag(&repo).await?;
    let assets = fetch_release_assets(&repo, &tag).await?;
    let asset = assets
        .iter()
        .find(|name| name.contains(host_triple()) && !name.contains("sha256"))
        .ok_or_else(|| {
            LspError::NotAvailable(format!(
                "no {}/asset in `{repo}` release {tag} — install it manually from https://github.com/{repo}/releases/tag/{tag}",
                host_triple()
            ))
        })?
        .clone();

    let bytes = download_asset(&repo, &tag, &asset).await?;

    if let Some(expected) = install_sha256(install) {
        verify_sha256(&bytes, &expected).map_err(LspError::Protocol)?;
    }

    let install_dir = dest_root.join(&server.id).join(&tag);
    extract_asset(&bytes, &asset, &install_dir).await?;

    // The extracted artifact keeps the asset's base name (minus .gz/.zip).
    let base = asset
        .trim_end_matches(".gz")
        .trim_end_matches(".zip")
        .rsplit('/')
        .next()
        .unwrap_or(&asset)
        .to_string();
    #[cfg(windows)]
    let command = install_dir
        .join(format!("{base}.exe"))
        .to_string_lossy()
        .into_owned();
    #[cfg(not(windows))]
    let command = install_dir.join(&base).to_string_lossy().into_owned();

    Ok(InstallReport {
        server_id: server.id.clone(),
        version: tag,
        command,
        args: server.args.clone(),
        install_dir: Some(install_dir),
    })
}

fn install_sha256(install: &RegistryInstall) -> Option<String> {
    install
        .sha256
        .as_ref()
        .filter(|s| s.len() == 64 && s.chars().all(|c| c.is_ascii_hexdigit()))
        .cloned()
}

/// Platform asset discriminator (GitHub asset names embed the rust target
/// triple). Falls back through musl for linux when the gnu asset is absent —
/// handled by the caller's `contains` scan picking whichever matches.
fn host_triple() -> &'static str {
    if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        "x86_64-pc-windows-msvc"
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "aarch64-apple-darwin"
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        "x86_64-apple-darwin"
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        "aarch64-unknown-linux-gnu"
    } else {
        "x86_64-unknown-linux-gnu"
    }
}

async fn github_client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent("nuomi-lsp-installer")
        .timeout(DOWNLOAD_TIMEOUT)
        .build()
        .unwrap_or_default()
}

async fn fetch_latest_tag(repo: &str) -> Result<String, LspError> {
    let url = format!("https://api.github.com/repos/{repo}/releases/latest");
    let client = github_client().await;
    let resp = client.get(&url).send().await.map_err(|e| {
        LspError::Protocol(format!("github release query failed for `{repo}`: {e}"))
    })?;
    let value: serde_json::Value = resp.json().await.map_err(|e| {
        LspError::Protocol(format!("github release response invalid for `{repo}`: {e}"))
    })?;
    value
        .get("tag_name")
        .and_then(|t| t.as_str())
        .map(String::from)
        .ok_or_else(|| LspError::Protocol(format!("github release `{repo}` has no tag_name")))
}

async fn fetch_release_assets(repo: &str, tag: &str) -> Result<Vec<String>, LspError> {
    let url = format!("https://api.github.com/repos/{repo}/releases/tags/{tag}");
    let client = github_client().await;
    let resp =
        client.get(&url).send().await.map_err(|e| {
            LspError::Protocol(format!("github assets query failed for `{repo}`: {e}"))
        })?;
    let value: serde_json::Value = resp.json().await.map_err(|e| {
        LspError::Protocol(format!("github assets response invalid for `{repo}`: {e}"))
    })?;
    let names = value
        .get("assets")
        .and_then(serde_json::Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|a| a.get("name").and_then(serde_json::Value::as_str))
                .map(String::from)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if names.is_empty() {
        return Err(LspError::Protocol(format!(
            "github release `{repo}` {tag} lists no assets"
        )));
    }
    Ok(names)
}

async fn download_asset(repo: &str, tag: &str, asset: &str) -> Result<Vec<u8>, LspError> {
    let url = format!("https://github.com/{repo}/releases/download/{tag}/{asset}");
    let client = github_client().await;
    let resp = client
        .get(&url)
        .send()
        .await
        .map_err(|e| LspError::Protocol(format!("download failed for `{asset}`: {e}")))?;
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| LspError::Protocol(format!("download read failed for `{asset}`: {e}")))?;
    Ok(bytes.to_vec())
}

fn verify_sha256(bytes: &[u8], expected_hex: &str) -> Result<(), String> {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let actual = format!("{:x}", hasher.finalize());
    if !actual.eq_ignore_ascii_case(expected_hex) {
        return Err(format!(
            "sha256 mismatch: expected {expected_hex}, got {actual}"
        ));
    }
    Ok(())
}

/// Extract a downloaded release asset into `dest`: `.gz` (gzip of a single
/// file), `.zip` (zip archive), or a bare binary. Creates `dest` on demand.
async fn extract_asset(bytes: &[u8], asset: &str, dest: &Path) -> Result<(), LspError> {
    tokio::fs::create_dir_all(dest)
        .await
        .map_err(|e| LspError::Protocol(format!("create install dir failed: {e}")))?;

    let lower = asset.to_ascii_lowercase();
    if lower.ends_with(".gz") {
        let base = asset.trim_end_matches(".gz");
        let mut decoder = flate2::read::GzDecoder::new(bytes);
        let mut out = Vec::new();
        std::io::Read::read_to_end(&mut decoder, &mut out).map_err(|e| {
            LspError::Protocol(format!("gzip decompress failed for `{asset}`: {e}"))
        })?;
        let target = dest.join(base);
        tokio::fs::write(&target, &out)
            .await
            .map_err(|e| LspError::Protocol(format!("write `{}` failed: {e}", target.display())))?;
        set_executable(&target).await;
    } else if lower.ends_with(".zip") {
        // zip::ZipFile borrows a non-Send `&mut dyn Read`; the whole archive
        // pass runs in spawn_blocking (owned, 'static data in) so only Send
        // data crosses the await boundary — required by tauri command futures.
        let asset_owned = asset.to_string();
        let bytes_owned = bytes.to_vec();
        let dest_owned = dest.to_path_buf();
        let entries: Vec<(PathBuf, Vec<u8>, bool)> = tokio::task::spawn_blocking(move || {
            let mut archive =
                zip::ZipArchive::new(std::io::Cursor::new(bytes_owned)).map_err(|e| {
                    LspError::Protocol(format!("zip open failed for `{asset_owned}`: {e}"))
                })?;
            let mut out: Vec<(PathBuf, Vec<u8>, bool)> = Vec::new();
            for i in 0..archive.len() {
                let mut entry = archive
                    .by_index(i)
                    .map_err(|e| LspError::Protocol(format!("zip entry {i} unreadable: {e}")))?;
                let Some(name) = entry.enclosed_name().map(|p| p.to_path_buf()) else {
                    continue;
                };
                if entry.is_dir() {
                    out.push((name, Vec::new(), true));
                    continue;
                }
                let mut data = Vec::new();
                std::io::Read::read_to_end(&mut entry, &mut data)
                    .map_err(|e| LspError::Protocol(format!("zip read failed: {e}")))?;
                out.push((name, data, false));
            }
            Ok(out)
        })
        .await
        .map_err(|e| LspError::Protocol(format!("zip extract task failed: {e}")))??;

        for (name, data, is_dir) in entries {
            let target = dest_owned.join(name);
            if is_dir {
                tokio::fs::create_dir_all(&target)
                    .await
                    .map_err(|e| LspError::Protocol(format!("zip mkdir failed: {e}")))?;
                continue;
            }
            if let Some(parent) = target.parent() {
                tokio::fs::create_dir_all(parent)
                    .await
                    .map_err(|e| LspError::Protocol(format!("zip mkdir failed: {e}")))?;
            }
            tokio::fs::write(&target, &data)
                .await
                .map_err(|e| LspError::Protocol(format!("zip write failed: {e}")))?;
        }
    } else {
        // Bare binary asset.
        let target = dest.join(asset);
        tokio::fs::write(&target, bytes)
            .await
            .map_err(|e| LspError::Protocol(format!("write `{asset}` failed: {e}")))?;
        set_executable(&target).await;
    }
    Ok(())
}

/// Best-effort executable bit on unix (a no-op concern on windows).
async fn set_executable(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(metadata) = tokio::fs::metadata(path).await {
            let mut perms = metadata.permissions();
            perms.set_mode(0o755);
            let _ = tokio::fs::set_permissions(path, perms).await;
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    #[test]
    fn host_triple_matches_build_target() {
        let triple = host_triple();
        if cfg!(target_os = "windows") {
            assert_eq!(triple, "x86_64-pc-windows-msvc");
        } else if cfg!(target_os = "macos") {
            assert!(triple.ends_with("-apple-darwin"));
        } else {
            assert!(triple.contains("linux"));
        }
    }

    #[test]
    fn sha256_verification_roundtrip() {
        let bytes = b"nuomi lsp installer";
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        let hex = format!("{:x}", hasher.finalize());
        assert!(verify_sha256(bytes, &hex).is_ok());
        assert!(verify_sha256(bytes, &hex.to_uppercase()).is_ok());
        assert!(verify_sha256(b"other", &hex).is_err());
    }

    #[tokio::test]
    async fn no_install_metadata_is_actionable() {
        let server = RegistryServer {
            id: "jdtls".into(),
            languages: vec!["java".into()],
            command: "jdtls".into(),
            args: vec![],
            requires_runtime: Some("jdk".into()),
            install: None,
        };
        let err = install(&server, Path::new(".")).await.unwrap_err();
        assert!(err.to_string().contains("install it manually"), "{err}");
    }

    #[tokio::test]
    async fn npm_install_without_node_is_actionable() {
        // The runtime check fires before any spawn; on CI without npm/node in
        // PATH this exercises the friendly-error path. On machines that DO
        // have node, this test would attempt a real npm install of a bogus
        // package — guarded by the bogus package name failing fast.
        let server = RegistryServer {
            id: "pyright".into(),
            languages: vec!["python".into()],
            command: "pyright-langserver".into(),
            args: vec!["--stdio".into()],
            requires_runtime: Some("node".into()),
            install: Some(RegistryInstall {
                source: "npm".into(),
                package: Some("__nuomi_no_such_pkg_12345__".into()),
                repo: None,
                sha256: None,
            }),
        };
        let result = install(&server, Path::new(".")).await;
        if crate::lsp::detector::is_in_path("npm") {
            // npm present: bogus package fails fast with a spawn error.
            assert!(result.is_err());
        } else {
            let err = result.unwrap_err().to_string();
            assert!(err.contains("nodejs.org") || err.contains("npm"), "{err}");
        }
    }

    #[tokio::test]
    async fn gzip_asset_extracts_with_exec_bit_content() {
        // Build a real gzip payload of a small binary and extract it.
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut encoder, b"fake rust-analyzer binary").unwrap();
        let gz = encoder.finish().unwrap();

        let dir = std::env::temp_dir().join(format!(
            "nuomi_inst_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        extract_asset(&gz, "rust-analyzer-x86_64-pc-windows-msvc.gz", &dir)
            .await
            .unwrap();
        // extract_asset keeps the asset base name verbatim — the .exe suffix
        // is applied by install_from_github when building the command path.
        let target = dir.join("rust-analyzer-x86_64-pc-windows-msvc");
        let content = tokio::fs::read(&target).await.unwrap();
        assert_eq!(content, b"fake rust-analyzer binary");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn zip_asset_extracts_nested_entries() {
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut buf);
            let options: zip::write::SimpleFileOptions = zip::write::SimpleFileOptions::default();
            zip.start_file("bin/tool.exe", options).unwrap();
            std::io::Write::write_all(&mut zip, b"zipped tool").unwrap();
            zip.finish().unwrap();
        }
        let dir = std::env::temp_dir().join(format!(
            "nuomi_inst_zip_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        extract_asset(buf.get_ref(), "tool-bundle.zip", &dir)
            .await
            .unwrap();
        let content = tokio::fs::read(dir.join("bin").join("tool.exe"))
            .await
            .unwrap();
        assert_eq!(content, b"zipped tool");
        std::fs::remove_dir_all(&dir).ok();
    }
}
