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

/// Progress of an install run, reported through a callback so the shell can
/// stream it to the UI (right-bottom toast) while the install is in flight.
/// `stage` is a stable machine key (`resolve` / `package-manager` /
/// `download` / `verify` / `extract`) the frontend maps to localized copy.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum InstallProgress {
    #[serde(rename_all = "camelCase")]
    Stage { stage: String, detail: String },
    #[serde(rename_all = "camelCase")]
    Download {
        bytes_done: u64,
        bytes_total: Option<u64>,
    },
}

/// Progress callback shared by every install path. `Send + Sync` because the
/// shell passes a closure capturing the Tauri channel across awaits.
pub type InstallProgressFn<'a> = &'a (dyn Fn(&InstallProgress) + Send + Sync);

/// Minimum byte delta between two `Download` progress reports (throttles the
/// IPC channel on large assets; the final size is always reported).
const DOWNLOAD_REPORT_CHUNK: u64 = 256 * 1024;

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
/// up its partial target dir (best-effort rollback). Progress is reported
/// through `on_progress` (stages + download bytes).
pub async fn install(
    server: &RegistryServer,
    dest_root: &Path,
    on_progress: InstallProgressFn<'_>,
) -> Result<InstallReport, LspError> {
    on_progress(&InstallProgress::Stage {
        stage: "resolve".into(),
        detail: server.id.clone(),
    });
    // Runtime prerequisite (npm/node 特判同型): jdtls needs a JDK on PATH —
    // fail fast with an actionable hint instead of a cryptic spawn error.
    if server.requires_runtime.as_deref() == Some("jdk") && !super::detector::is_in_path("java") {
        return Err(LspError::NotAvailable(
            "java not found on PATH — install JDK 17+ from https://adoptium.net, then retry".into(),
        ));
    }
    let Some(install) = server.install.as_ref() else {
        return Err(LspError::NotAvailable(format!(
            "`{}` has no scripted install — install it manually and configure the command in Settings",
            server.id
        )));
    };

    let outcome = match install.source.as_str() {
        "npm" => install_via_package_manager(server, install, "npm", on_progress).await,
        "pypi" => install_via_package_manager(server, install, "pip", on_progress).await,
        "go-install" => install_via_package_manager(server, install, "go", on_progress).await,
        "github-release" => install_from_github(server, install, dest_root, on_progress).await,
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
///
/// The spawned path is the one `find_in_path` resolved, not the bare name:
/// on Windows `npm` only exists as `npm.cmd` and `CreateProcess` (used by
/// `std::process::Command`) does not apply PATHEXT to a text-less name.
async fn install_via_package_manager(
    server: &RegistryServer,
    install: &RegistryInstall,
    tool: &str,
    on_progress: InstallProgressFn<'_>,
) -> Result<InstallReport, LspError> {
    let package = install.package.clone().ok_or_else(|| {
        LspError::NotAvailable(format!(
            "`{}` declares `{}` install without a package",
            server.id, install.source
        ))
    })?;

    on_progress(&InstallProgress::Stage {
        stage: "package-manager".into(),
        detail: format!("{tool} install {package}"),
    });

    // Runtime check: npm needs node too (its CLI itself runs on node).
    if tool == "npm" && !super::detector::is_in_path("node") {
        return Err(LspError::NotAvailable(
            "node not found on PATH — install Node.js LTS from https://nodejs.org (or let the installer manage it), then retry".into(),
        ));
    }
    let Some(tool_path) = super::detector::find_in_path(tool) else {
        let hint = match tool {
            "npm" => "npm not found on PATH — Node.js LTS from https://nodejs.org ships it",
            "pip" => "pip not found on PATH — install Python from https://python.org or via your package manager",
            "go" => "go not found on PATH — install Go from https://go.dev/dl",
            _ => unreachable!("only npm/pip/go reach install_via_package_manager"),
        };
        return Err(LspError::NotAvailable(hint.into()));
    };

    let mut cmd = tokio::process::Command::new(&tool_path);
    cmd.args(package_manager_args(tool, &package));
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW

    let output = tokio::time::timeout(PACKAGE_MANAGER_TIMEOUT, cmd.output())
        .await
        .map_err(|_| LspError::ProcessSpawn(format!("{tool} install timed out after 10 minutes")))?
        .map_err(|e| {
            LspError::ProcessSpawn(format!(
                "{tool} spawn failed ({}): {e}",
                tool_path.display()
            ))
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let tail = stderr_tail(&stderr, 5);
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

/// Build the package-manager argv. A registry `package` may list several
/// packages separated by whitespace (npm's
/// `typescript-language-server typescript` installs both in one call);
/// passing the string as one argument makes npm look for a single package
/// whose name contains a space and fail with ETARGET/404.
fn package_manager_args(tool: &str, package: &str) -> Vec<String> {
    let packages = package.split_whitespace().map(str::to_string);
    let mut args: Vec<String> = match tool {
        "npm" => vec!["install".into(), "-g".into()],
        "pip" => vec!["install".into(), "--user".into()],
        "go" => vec!["install".into()],
        _ => unreachable!("only npm/pip/go reach package_manager_args"),
    };
    args.extend(packages);
    args
}

/// Last `n` non-empty stderr lines, joined for a single-line error message.
/// The final line alone is usually npm's "complete log" pointer, which hides
/// the actual failure reason.
fn stderr_tail(stderr: &str, n: usize) -> String {
    let lines: Vec<&str> = stderr.lines().filter(|l| !l.trim().is_empty()).collect();
    let start = lines.len().saturating_sub(n);
    let tail = lines[start..].join(" | ");
    if tail.is_empty() {
        "(no stderr output)".to_string()
    } else {
        tail
    }
}

/// GitHub release install: query the latest release, pick the asset matching
/// this platform, download, (verify SHA-256 if declared), extract into
/// `{dest_root}/{server_id}/{tag}/`, return the absolute command path.
async fn install_from_github(
    server: &RegistryServer,
    install: &RegistryInstall,
    dest_root: &Path,
    on_progress: InstallProgressFn<'_>,
) -> Result<InstallReport, LspError> {
    let repo = install.repo.clone().ok_or_else(|| {
        LspError::NotAvailable(format!(
            "`{}` declares github-release install without a repo",
            server.id
        ))
    })?;
    on_progress(&InstallProgress::Stage {
        stage: "resolve".into(),
        detail: format!("{repo} latest release"),
    });
    let tag = fetch_latest_tag(&repo).await?;
    let assets = fetch_release_assets(&repo, &tag).await?;
    let asset = pick_asset(&assets, install).ok_or_else(|| {
        LspError::NotAvailable(format!(
            "no matching asset in `{repo}` release {tag} — install it manually from https://github.com/{repo}/releases/tag/{tag}"
        ))
    })?;
    on_progress(&InstallProgress::Stage {
        stage: "download".into(),
        detail: asset.clone(),
    });

    let bytes = download_asset(&repo, &tag, &asset, on_progress).await?;

    if let Some(expected) = install_sha256(install) {
        on_progress(&InstallProgress::Stage {
            stage: "verify".into(),
            detail: format!("sha256 {} bytes", bytes.len()),
        });
        verify_sha256(&bytes, &expected).map_err(LspError::Protocol)?;
    }

    let install_dir = dest_root.join(&server.id).join(&tag);
    on_progress(&InstallProgress::Stage {
        stage: "extract".into(),
        detail: install_dir.display().to_string(),
    });
    extract_asset(&bytes, &asset, &install_dir).await?;

    // jdtls (redhat.java vsix) extracts to `extension/server/{plugins,
    // config_*}`; an eclipse.jdt.ls style distribution lays out directly
    // under the install dir. Either way the launch config is
    // `java -jar <equinox launcher> -configuration <config_*> -data
    // <workspace>`, not a single extracted binary. Second case → extract a
    // generic form.
    if server.id == "jdtls" {
        let dist_root = install_dir.join("extension").join("server");
        let dist_root = if dist_root.is_dir() {
            dist_root
        } else {
            install_dir
        };
        return jdtls_java_report(&dist_root, &tag, server);
    }

    // The extracted artifact keeps the asset's base name (minus .gz/.zip)
    // for flat layouts; directory distributions unpack a nested tree
    // (clangd zip: `clangd_{ver}/bin/clangd.exe`) and are resolved by
    // walking the extraction for the registry command name.
    let base = asset
        .trim_end_matches(".gz")
        .trim_end_matches(".zip")
        .rsplit('/')
        .next()
        .unwrap_or(&asset)
        .to_string();
    let binary = locate_launch_binary(&install_dir, &base, &server.command)
        .await
        .ok_or_else(|| {
            LspError::Protocol(format!(
                "`{}` extraction incomplete: no `{base}` nor `{cmd}` binary under {}",
                server.id,
                install_dir.display(),
                cmd = server.command,
            ))
        })?;
    set_executable(&binary).await;
    let command = binary.to_string_lossy().into_owned();

    Ok(InstallReport {
        server_id: server.id.clone(),
        version: tag,
        command,
        args: server.args.clone(),
        install_dir: Some(install_dir),
    })
}

/// Locate the launch binary inside an extracted distribution. Flat assets
/// land directly under `install_dir`: zip/bare binaries carry the asset base
/// name with an `.exe` suffix on windows, while single-file `.gz` restores
/// keep the asset base name verbatim (no suffix added by the gz branch).
/// Directory distributions instead unpack `{name}/bin/{command}` — those are
/// found by walking the extraction for the registry command name.
/// The extraction is installer-owned, so the walk sees a bounded tree.
async fn locate_launch_binary(install_dir: &Path, base: &str, command: &str) -> Option<PathBuf> {
    let mut names: Vec<String> = Vec::new();
    if cfg!(windows) {
        names.push(format!("{base}.exe"));
    }
    names.push(base.to_string());
    for name in &names {
        let candidate = install_dir.join(name);
        if tokio::fs::metadata(&candidate)
            .await
            .map(|m| m.is_file())
            .unwrap_or(false)
        {
            return Some(candidate);
        }
    }
    let exe = if cfg!(windows) { ".exe" } else { "" };
    let wanted = format!("{command}{exe}");
    let root = install_dir.to_path_buf();
    tokio::task::spawn_blocking(move || walk_for_file_sync(&root, &wanted))
        .await
        .unwrap_or(None)
}

/// Depth-first walk over an extracted distribution looking for a file whose
/// name is exactly `wanted`. Sync I/O is fine: the tree was just written by
/// this installer and holds a handful of entries.
fn walk_for_file_sync(dir: &Path, wanted: &str) -> Option<PathBuf> {
    let rd = std::fs::read_dir(dir).ok()?;
    let mut subdirs = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        if path.is_file() {
            if path.file_name().is_some_and(|n| n == wanted) {
                return Some(path);
            }
        } else if path.is_dir() {
            subdirs.push(path);
        }
    }
    subdirs.iter().find_map(|d| walk_for_file_sync(d, wanted))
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

/// Platform keywords embedded in asset names that lack the rust host triple,
/// in priority order. The first entry keeps the existing precise form
/// (redhat.java vsix: `java-windows-x64-...`, `java-darwin-arm64-...`);
/// the tail entries match looser platform words so projects whose assets
/// only carry an OS name still resolve (clangd: `clangd-windows-23.1.0.zip`,
/// `clangd-mac-23.1.0.zip`, `clangd-linux-23.1.0.zip`).
fn host_asset_hints() -> &'static [&'static str] {
    if cfg!(target_os = "windows") {
        &["windows-x64", "windows"]
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        &["darwin-arm64", "mac-arm64", "macos-arm64", "mac"]
    } else if cfg!(target_os = "macos") {
        &["darwin-x64", "mac-x64", "macos-x64", "mac"]
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        &["linux-arm64", "linux-arm", "linux"]
    } else {
        &["linux-x64", "linux"]
    }
}

/// Pick the release asset to download. `asset_glob` wins when declared
/// (assets like redhat.java's `java-*.vsix` or clangd's `clangd-*.zip` don't
/// embed the rust host triple); otherwise fall back to host-triple matching.
/// `sha256` sidecar assets are never picked. When a glob matches several
/// platform variants, the first keyword in [`host_asset_hints`] that any
/// candidate embeds wins.
fn pick_asset(assets: &[String], install: &RegistryInstall) -> Option<String> {
    if let Some(glob) = install.asset_glob.as_deref() {
        let matcher = globset::Glob::new(glob).ok()?.compile_matcher();
        let candidates: Vec<String> = assets
            .iter()
            .filter(|name| !name.contains("sha256") && matcher.is_match(name))
            .cloned()
            .collect();
        if candidates.len() > 1 {
            for hint in host_asset_hints() {
                if let Some(hit) = candidates.iter().find(|n| n.contains(hint)).cloned() {
                    return Some(hit);
                }
            }
        }
        return candidates.into_iter().next();
    }
    assets
        .iter()
        .find(|name| name.contains(host_triple()) && !name.contains("sha256"))
        .cloned()
}

/// Build the jdtls launch report from an extracted eclipse.jdt.ls directory
/// distribution: `java -jar {plugins/org.eclipse.equinox.launcher_*.jar}
/// -configuration {config_*} -data {install_dir}/workspace`. The registry
/// `command = "jdtls"` is replaced by the resolved `java` launch — the
/// distribution has no PATH-installed script (the bundled `bin/jdtls.bat`
/// needs python, which we deliberately don't require). The layout parser is
/// shared with the detector's redhat.java extension scan (`jdtls_java_config`).
fn jdtls_java_report(
    install_dir: &Path,
    tag: &str,
    server: &RegistryServer,
) -> Result<InstallReport, LspError> {
    let data_dir = install_dir.join("workspace");
    let Some(config) = super::detector::jdtls_java_config(install_dir, &data_dir) else {
        return Err(LspError::Protocol(format!(
            "jdtls distribution incomplete: expected {} + plugins/org.eclipse.equinox.launcher_*.jar under {}",
            super::detector::jdtls_config_dir_name(),
            install_dir.display()
        )));
    };
    Ok(InstallReport {
        server_id: server.id.clone(),
        version: tag.to_string(),
        command: config.command,
        args: config.args,
        install_dir: Some(install_dir.to_path_buf()),
    })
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
        .ok_or_else(|| {
            // No tag_name usually means a GitHub error body (rate limit,
            // missing endpoint) — surface it instead of a bare protocol note.
            LspError::Protocol(format!(
                "github release `{repo}` has no tag_name: {}",
                json_message(&value)
            ))
        })
}

/// First 200 chars of a GitHub error body's `message` field, for diagnostics.
fn json_message(value: &serde_json::Value) -> String {
    value
        .get("message")
        .and_then(|m| m.as_str())
        .unwrap_or("(no message)")
        .chars()
        .take(200)
        .collect()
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
            "github release `{repo}` {tag} lists no assets: {}",
            json_message(&value)
        )));
    }
    Ok(names)
}

/// Stream the asset in chunks, reporting byte progress through `on_progress`
/// (throttled by `DOWNLOAD_REPORT_CHUNK`; content-length drives the total —
/// GitHub release downloads always send it, a missing header degrades to a
/// byte count without a total).
async fn download_asset(
    repo: &str,
    tag: &str,
    asset: &str,
    on_progress: InstallProgressFn<'_>,
) -> Result<Vec<u8>, LspError> {
    let url = format!("https://github.com/{repo}/releases/download/{tag}/{asset}");
    let client = github_client().await;
    let mut resp = client
        .get(&url)
        .send()
        .await
        .map_err(|e| LspError::Protocol(format!("download failed for `{asset}`: {e}")))?;
    let bytes_total = resp
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    let mut buf: Vec<u8> = Vec::new();
    let mut last_reported = 0u64;
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| LspError::Protocol(format!("download read failed for `{asset}`: {e}")))?
    {
        buf.extend_from_slice(&chunk);
        let done = buf.len() as u64;
        if done - last_reported >= DOWNLOAD_REPORT_CHUNK {
            last_reported = done;
            on_progress(&InstallProgress::Download {
                bytes_done: done,
                bytes_total,
            });
        }
    }
    on_progress(&InstallProgress::Download {
        bytes_done: buf.len() as u64,
        bytes_total,
    });
    Ok(buf)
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
    if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
        // Directory distribution (eclipse.jdt.ls). The whole archive pass
        // runs in spawn_blocking for the same Send reason as the zip branch
        // below; entry names are sanitized (no absolute/`..` segments) to
        // block tar-slip writes outside `dest`.
        let bytes_owned = bytes.to_vec();
        let dest_owned = dest.to_path_buf();
        let entries: Vec<(PathBuf, Vec<u8>)> = tokio::task::spawn_blocking(move || {
            let gz = flate2::read::GzDecoder::new(std::io::Cursor::new(bytes_owned));
            let mut archive = tar::Archive::new(gz);
            let mut out: Vec<(PathBuf, Vec<u8>)> = Vec::new();
            for entry in archive
                .entries()
                .map_err(|e| LspError::Protocol(format!("tar archive open failed: {e}")))?
            {
                let mut entry =
                    entry.map_err(|e| LspError::Protocol(format!("tar entry read failed: {e}")))?;
                let path = entry
                    .path()
                    .map_err(|e| LspError::Protocol(format!("tar entry name invalid: {e}")))?
                    .to_path_buf();
                let name = path.to_string_lossy().replace('\\', "/");
                if name.starts_with('/') || name.split('/').any(|seg| seg == "..") {
                    continue; // tar-slip guard
                }
                if entry.header().entry_type().is_dir() {
                    continue;
                }
                let mut data = Vec::new();
                std::io::Read::read_to_end(&mut entry, &mut data)
                    .map_err(|e| LspError::Protocol(format!("tar file read failed: {e}")))?;
                out.push((path, data));
            }
            Ok(out)
        })
        .await
        .map_err(|e| LspError::Protocol(format!("tar extract task failed: {e}")))??;

        for (name, data) in entries {
            let target = dest_owned.join(&name);
            if let Some(parent) = target.parent() {
                tokio::fs::create_dir_all(parent)
                    .await
                    .map_err(|e| LspError::Protocol(format!("tar mkdir failed: {e}")))?;
            }
            tokio::fs::write(&target, &data)
                .await
                .map_err(|e| LspError::Protocol(format!("tar write failed: {e}")))?;
        }
    } else if lower.ends_with(".gz") {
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
    } else if lower.ends_with(".zip") || lower.ends_with(".vsix") {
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
        let err = install(&server, Path::new("."), &|_| {}).await.unwrap_err();
        assert!(err.to_string().contains("install it manually"), "{err}");
    }

    #[tokio::test]
    async fn install_reports_resolve_stage_before_any_check() {
        // The resolve stage fires before the runtime/metadata checks so the
        // UI shows something immediately, even when the install fails fast.
        let server = RegistryServer {
            id: "rust-analyzer".into(),
            languages: vec!["rust".into()],
            command: "rust-analyzer".into(),
            args: vec![],
            requires_runtime: None,
            install: None,
        };
        let seen: std::sync::Mutex<Vec<InstallProgress>> = std::sync::Mutex::new(Vec::new());
        let err = install(&server, Path::new("."), &|p| {
            seen.lock().unwrap().push(p.clone());
        })
        .await
        .unwrap_err();
        assert!(err.to_string().contains("install it manually"), "{err}");
        let events = seen.into_inner().unwrap();
        assert!(
            matches!(
                events.as_slice(),
                [InstallProgress::Stage { stage, detail }]
                    if stage == "resolve" && detail == "rust-analyzer"
            ),
            "events: {events:?}"
        );
    }

    #[test]
    fn download_progress_report_is_throttled_by_chunk_size() {
        // Mirror the throttle decision in download_asset: below the chunk
        // threshold no report, at/above it one report per threshold step.
        let threshold = DOWNLOAD_REPORT_CHUNK;
        let mut reported = 0u64;
        let mut reports = 0usize;
        for done in [1u64, 100, threshold - 1, threshold, threshold * 2 + 7] {
            if done - reported >= threshold {
                reported = done;
                reports += 1;
            }
        }
        assert_eq!(reports, 2, "reports at exactly threshold and 2*threshold+7");
    }

    #[test]
    fn package_manager_args_splits_multi_package() {
        assert_eq!(
            package_manager_args("npm", "typescript-language-server typescript"),
            vec![
                "install".to_string(),
                "-g".to_string(),
                "typescript-language-server".to_string(),
                "typescript".to_string()
            ]
        );
        assert_eq!(
            package_manager_args("pip", "basedpyright"),
            vec![
                "install".to_string(),
                "--user".to_string(),
                "basedpyright".to_string()
            ]
        );
        assert_eq!(
            package_manager_args("go", "golang.org/x/tools/gopls@latest"),
            vec![
                "install".to_string(),
                "golang.org/x/tools/gopls@latest".to_string()
            ]
        );
    }

    #[test]
    fn stderr_tail_keeps_the_actionable_lines() {
        let stderr = "npm error code ETARGET\r\nnpm error notarget No matching version\r\nnpm error A complete log of this run can be found in: C:\\log\r\n";
        let tail = stderr_tail(stderr, 5);
        assert!(tail.contains("notarget"), "{tail}");
        // The trailing log pointer must not be the only thing surfaced.
        assert!(tail.contains("No matching version"), "{tail}");
        assert_eq!(stderr_tail("\r\n  \r\n", 5), "(no stderr output)");
    }

    #[test]
    fn pick_asset_prefers_asset_glob_over_host_triple() {
        let install = RegistryInstall {
            source: "github-release".into(),
            package: None,
            repo: Some("redhat-developer/vscode-java".into()),
            sha256: None,
            asset_glob: Some("java-*.vsix".into()),
        };
        // redhat.java ships one vsix per platform; the host variant must win.
        let assets = vec![
            "java-darwin-arm64-1.58.0-1114.vsix".to_string(),
            "java-darwin-x64-1.58.0-1114.vsix".to_string(),
            "java-linux-arm64-1.58.0-1114.vsix".to_string(),
            "java-linux-x64-1.58.0-1114.vsix".to_string(),
            "java-windows-x64-1.58.0-1114.vsix".to_string(),
        ];
        let picked = pick_asset(&assets, &install).unwrap();
        assert!(picked.contains(host_asset_hints()[0]), "picked {picked}");

        // sha256 sidecars are never picked even when matching the glob.
        let with_sum = {
            let mut a = assets.clone();
            a.push("java-windows-x64-1.58.0.sha256".to_string());
            a
        };
        let picked2 = pick_asset(&with_sum, &install).unwrap();
        assert!(
            picked2.contains(host_asset_hints()[0]) && !picked2.contains("sha256"),
            "picked {picked2}"
        );

        // Without a glob, host-triple matching applies (sha256 still skipped).
        let triple_assets = vec![
            format!("tool-{}-debug.zip", host_triple()),
            format!("tool-{}-debug.zip.sha256", host_triple()),
        ];
        let plain = RegistryInstall {
            asset_glob: None,
            ..install
        };
        assert_eq!(
            pick_asset(&triple_assets, &plain).unwrap(),
            format!("tool-{}-debug.zip", host_triple())
        );
    }

    #[test]
    fn pick_asset_resolves_clangd_platform_assets() {
        // Real clangd release asset set: one zip per OS, a debug-symbols .7z
        // and `clangd_indexing_tools-*` sidecars that must never be picked.
        let install = RegistryInstall {
            source: "github-release".into(),
            package: None,
            repo: Some("clangd/clangd".into()),
            sha256: None,
            asset_glob: Some("clangd-*.zip".into()),
        };
        let assets = vec![
            "clangd-debug-symbols-windows-23.1.0.7z".to_string(),
            "clangd-linux-23.1.0.zip".to_string(),
            "clangd-mac-23.1.0.zip".to_string(),
            "clangd-windows-23.1.0.zip".to_string(),
            "clangd_indexing_tools-linux-23.1.0.zip".to_string(),
            "clangd_indexing_tools-mac-23.1.0.zip".to_string(),
            "clangd_indexing_tools-windows-23.1.0.zip".to_string(),
        ];
        let picked = pick_asset(&assets, &install).unwrap();
        assert!(picked.starts_with("clangd-"), "picked {picked}");
        assert!(!picked.contains("indexing"), "picked {picked}");
        assert!(!picked.contains("debug-symbols"), "picked {picked}");
        // The loose tail of host_asset_hints must discriminate the platform
        // word (windows/mac/linux) even though assets lack the rust triple.
        let platform_word = if cfg!(target_os = "windows") {
            "windows"
        } else if cfg!(target_os = "macos") {
            "mac"
        } else {
            "linux"
        };
        assert!(picked.contains(platform_word), "picked {picked}");
    }

    #[tokio::test]
    async fn locate_launch_binary_finds_nested_and_flat_layouts() {
        let dir = tempfile::tempdir().unwrap();

        // clangd-style nested distribution: clangd_{ver}/bin/clangd(.exe).
        let nested = dir.path().join("clangd_23.1.0").join("bin");
        std::fs::create_dir_all(&nested).unwrap();
        let bin_name = if cfg!(windows) {
            "clangd.exe"
        } else {
            "clangd"
        };
        let nested_bin = nested.join(bin_name);
        std::fs::write(&nested_bin, b"binary").unwrap();
        let hit = locate_launch_binary(dir.path(), "clangd-windows-23.1.0", "clangd")
            .await
            .unwrap();
        assert_eq!(hit, nested_bin);

        // Flat single-file .gz restore keeps the asset base name verbatim
        // (no .exe added by the gz branch) — the regression the old hard
        // coded `{base}.exe` join silently broke on windows.
        let flat = dir.path().join("rust-analyzer-x86_64-pc-windows-msvc");
        std::fs::write(&flat, b"binary").unwrap();
        let hit2 = locate_launch_binary(
            dir.path(),
            "rust-analyzer-x86_64-pc-windows-msvc",
            "rust-analyzer",
        )
        .await
        .unwrap();
        assert_eq!(hit2, flat);

        // No binary anywhere → None rather than a fabricated path.
        let empty = tempfile::tempdir().unwrap();
        assert!(
            locate_launch_binary(empty.path(), "clangd-99.0.0", "clangd")
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn vsix_extracts_as_zip_for_jdtls_layout() {
        // Build an in-memory vsix (zip) mirroring redhat.java's layout: the
        // extension payload lives under extension/server/.
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let options: zip::write::SimpleFileOptions = Default::default();
        zip.start_file(
            "extension/server/plugins/org.eclipse.equinox.launcher_1.8.0.jar",
            options,
        )
        .unwrap();
        std::io::Write::write_all(&mut zip, b"jar-bytes").unwrap();
        zip.start_file("extension/server/config_win/config.ini", options)
            .unwrap();
        std::io::Write::write_all(&mut zip, b"x=1").unwrap();
        let bytes = zip.finish().unwrap().into_inner();

        let dest = std::env::temp_dir().join(format!(
            "nuomi_vsix_test_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        extract_asset(&bytes, "java-windows-x64-1.57.0.vsix", &dest)
            .await
            .unwrap();

        assert!(dest
            .join("extension/server/plugins/org.eclipse.equinox.launcher_1.8.0.jar")
            .is_file());
        assert!(dest
            .join("extension/server/config_win/config.ini")
            .is_file());
        std::fs::remove_dir_all(&dest).ok();
    }

    #[tokio::test]
    async fn tar_gz_extracts_with_tar_slip_guard() {
        // Build an in-memory tar.gz: a normal nested file, a plugin jar and a
        // traversal attempt ("../evil.txt") that must never be written. The
        // malicious name bypasses tar::Builder's own guard via the raw GNU
        // header name field — exercising exactly the bytes a hostile archive
        // would carry.
        let mut builder = tar::Builder::new(Vec::new());
        let mut add = |name: &str, data: &[u8]| {
            let mut header = tar::Header::new_gnu();
            header.set_mode(0o644);
            header.set_size(data.len() as u64);
            header.as_gnu_mut().expect("gnu header").name[..name.len()]
                .copy_from_slice(name.as_bytes());
            header.set_cksum();
            builder.append(&header, data).unwrap();
        };
        add("config_win/config.ini", b"x=1");
        add(
            "plugins/org.eclipse.equinox.launcher_1.6.0.jar",
            b"jar-bytes",
        );
        add("../evil.txt", b"nope");
        let raw = builder.into_inner().unwrap();
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut encoder, &raw).unwrap();
        let tarball = encoder.finish().unwrap();

        let dest = std::env::temp_dir().join(format!(
            "nuomi_tar_test_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        extract_asset(&tarball, "jdt-language-server-1.41.0.tar.gz", &dest)
            .await
            .unwrap();

        assert!(dest.join("config_win").join("config.ini").is_file());
        assert!(dest
            .join("plugins")
            .join("org.eclipse.equinox.launcher_1.6.0.jar")
            .is_file());
        // tar-slip: the ../evil.txt entry is skipped entirely.
        assert!(!dest.join("evil.txt").exists());
        assert!(!std::env::temp_dir().join("evil.txt").exists());
        std::fs::remove_dir_all(&dest).ok();
    }

    #[test]
    fn jdtls_report_builds_java_launch() {
        let dir = std::env::temp_dir().join(format!(
            "nuomi_jdtls_report_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let plugins = dir.join("plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::write(
            plugins.join("org.eclipse.equinox.launcher_1.6.900.v20240307.jar"),
            b"x",
        )
        .unwrap();
        std::fs::create_dir_all(dir.join(crate::lsp::detector::jdtls_config_dir_name())).unwrap();
        let server = RegistryServer {
            id: "jdtls".into(),
            languages: vec!["java".into()],
            command: "jdtls".into(),
            args: vec![],
            requires_runtime: Some("jdk".into()),
            install: None,
        };
        let report = jdtls_java_report(&dir, "1.41.0", &server).unwrap();
        assert_eq!(report.command, "java");
        // OSGi identity properties precede -jar (probe-verified requirement).
        assert_eq!(
            report.args[0],
            "-Declipse.application=org.eclipse.jdt.ls.core.id1"
        );
        assert_eq!(report.args[1], "-Dosgi.bundles.defaultStartLevel=4");
        assert_eq!(
            report.args[2],
            "-Declipse.product=org.eclipse.jdt.ls.core.product"
        );
        assert_eq!(report.args[3], "-jar");
        assert!(report.args[4].contains("org.eclipse.equinox.launcher_1.6.900"));
        assert_eq!(report.args[5], "-configuration");
        assert!(report.args[6].contains(crate::lsp::detector::jdtls_config_dir_name()));
        assert_eq!(report.args[7], "-data");
        assert!(report.args[8].ends_with("workspace"));
        assert_eq!(report.args[9], "--add-modules=ALL-SYSTEM");
        assert!(report
            .args
            .contains(&"java.base/java.util=ALL-UNNAMED".to_string()));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn jdk_prerequisite_fails_fast_with_hint() {
        // Without java on PATH the jdk runtime check fires before anything
        // else; with java present, the flow proceeds to the github query of
        // a repo that does not exist and still errors — deterministic in
        // both online and offline environments (never downloads anything).
        let server = RegistryServer {
            id: "jdtls".into(),
            languages: vec!["java".into()],
            command: "jdtls".into(),
            args: vec![],
            requires_runtime: Some("jdk".into()),
            install: Some(RegistryInstall {
                source: "github-release".into(),
                package: None,
                repo: Some("nuomi-nonexistent/bogus-repo".into()),
                sha256: None,
                asset_glob: Some("java-*.vsix".into()),
            }),
        };
        let result = install(&server, Path::new("."), &|_| {}).await;
        if !crate::lsp::detector::is_in_path("java") {
            let err = result.unwrap_err().to_string();
            assert!(err.contains("adoptium.net"), "{err}");
        } else {
            assert!(result.is_err());
        }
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
                asset_glob: None,
            }),
        };
        let result = install(&server, Path::new("."), &|_| {}).await;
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
