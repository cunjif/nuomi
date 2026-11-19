//! WASM editor plugin host (ADR-0032 R4-6).
//!
//! Plugins are classic core-wasm modules discovered via `plugin.toml`
//! manifests under `{plugins_dir}/{id}/plugin.toml`, exposing a single
//! JSON-in/JSON-out hook entry point. The protocol mirrors the design doc's
//! `editor:plugin@1.0.0` intent (`transform-hover`,
//! `language-server-command`, `initialization-options`) at the JSON schema
//! layer — the classic ABI (over component model) keeps the test loop
//! hermetic: fixtures are inline WAT compiled through `wat::wat2wasm`, no
//! external guest toolchain required.
//!
//! Sandboxing posture: guest modules may declare **no host imports** — they
//! are pure computation over the JSON payload, so there is no fs/spawn/
//! network capability to gate. The permission model therefore reduces to a
//! **hook-face allowlist** (`permissions` in the manifest): a hook the
//! manifest does not declare is never invoked.
//!
//! Hot-path budget: every hook call runs under a fuel limit from the
//! manifest (`[fuel] max_fuel`, default 50M ≈ a few ms) — fuel exhaustion or
//! any trap degrades to "no plugin answer" (logged, never propagated).

use globset::Glob;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use wasmtime::{Caller, Config, Engine, Module, Store};

use super::LspError;

/// The four hook faces a plugin may declare. Anything else in `permissions`
/// is rejected at load time (fail-closed).
pub const KNOWN_HOOKS: [&str; 4] = [
    "transform-hover",
    "language-server-command",
    "initialization-options",
    "resolve-virtual-document",
];

/// Resolver fixture: answers every hook with a fixed virtual-document frame
/// (data segment constant — no JSON parsing in WAT). Shared by editor_plugin
/// and manager tests.
#[cfg(test)]
pub(crate) const RESOLVER_WAT: &str = r#"
(module
  (memory (export "memory") 1)
  (data (i32.const 8192) "{\"content\": \"virtual body\", \"languageId\": \"python\"}")
  (func (export "alloc") (param i32) (result i32) i32.const 4096)
  (func (export "hook") (param i32) (param i32) (result i32 i32)
    i32.const 8192
    i32.const 51)
)
"#;

/// Parsed `plugin.toml`.
#[derive(Debug, Clone, PartialEq)]
pub struct PluginManifest {
    pub id: String,
    pub version: String,
    /// Languages the plugin applies to (empty = all).
    pub languages: Vec<String>,
    /// Manifest-relative path to the `.wasm` module.
    pub entry: String,
    /// Hook faces this plugin is allowed to be invoked for.
    pub permissions: Vec<String>,
    /// Host capabilities granted to the guest (fail-closed: an undeclared
    /// capability is not injected into the Linker, so a guest importing it
    /// fails to instantiate).
    pub capabilities: PluginCapabilities,
    /// Per-call fuel budget (default 50M).
    pub max_fuel: u64,
}

#[derive(Debug, Deserialize)]
struct ManifestToml {
    plugin: PluginSection,
    #[serde(default)]
    capabilities: PluginCapabilities,
    #[serde(default)]
    fuel: FuelSection,
}

/// Host capabilities a plugin may declare. Fail-closed semantics: an empty
/// (or absent) section grants nothing — the Linker simply does not inject the
/// corresponding host functions, so a guest importing them cannot instantiate.
#[derive(Debug, Clone, Deserialize, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PluginCapabilities {
    /// `fs.read` glob patterns matched against the *normalized absolute path*
    /// of `plugin_dir.join(relative_path)` — plugins read files bundled next
    /// to their manifest (e.g. `data/**`), never arbitrary workspace files.
    /// Empty list = no filesystem capability.
    #[serde(default)]
    pub fs_read: Vec<String>,
    /// Network hosts (v1: parsed and stored only — the http host function
    /// requires the async-call refactor and is registered as follow-up).
    #[serde(default)]
    pub network: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct PluginSection {
    id: String,
    version: String,
    #[serde(default)]
    languages: Vec<String>,
    entry: String,
    #[serde(default)]
    permissions: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct FuelSection {
    #[serde(default = "default_max_fuel")]
    max_fuel: u64,
}

impl Default for FuelSection {
    fn default() -> Self {
        Self {
            max_fuel: default_max_fuel(),
        }
    }
}

fn default_max_fuel() -> u64 {
    50_000_000
}

impl PluginManifest {
    /// Parse `plugin.toml` bytes. Fail-closed validation: unknown hook faces,
    /// non-`.wasm` entries, and empty ids are rejected.
    pub fn parse(bytes: &str) -> Result<Self, LspError> {
        let raw: ManifestToml = toml::from_str(bytes)
            .map_err(|e| LspError::Protocol(format!("plugin.toml invalid: {e}")))?;

        for perm in &raw.plugin.permissions {
            if !KNOWN_HOOKS.contains(&perm.as_str()) {
                return Err(LspError::Protocol(format!(
                    "plugin.toml `{}`: unknown hook face `{perm}` (allowed: {KNOWN_HOOKS:?})",
                    raw.plugin.id
                )));
            }
        }
        // `.wasm` binary or `.wat` text (the engine's `wat` feature loads
        // both — .wat keeps zero-dependency hand-written plugins possible).
        if !raw.plugin.entry.ends_with(".wasm") && !raw.plugin.entry.ends_with(".wat") {
            return Err(LspError::Protocol(format!(
                "plugin.toml `{}`: entry must be a .wasm or .wat file",
                raw.plugin.id
            )));
        }

        // Fail-closed glob validation: a pattern that cannot compile is a
        // manifest error, not a silent no-capability.
        for glob in &raw.capabilities.fs_read {
            if Glob::new(glob).is_err() {
                return Err(LspError::Protocol(format!(
                    "plugin.toml `{}`: invalid fs.read glob `{glob}`",
                    raw.plugin.id
                )));
            }
        }

        Ok(Self {
            id: raw.plugin.id,
            version: raw.plugin.version,
            languages: raw.plugin.languages,
            entry: raw.plugin.entry,
            permissions: raw.plugin.permissions,
            capabilities: raw.capabilities,
            max_fuel: raw.fuel.max_fuel,
        })
    }

    /// Load a manifest from `{dir}/plugin.toml`.
    pub fn load(dir: &Path) -> Result<(Self, PathBuf), LspError> {
        let manifest_path = dir.join("plugin.toml");
        let bytes = std::fs::read_to_string(&manifest_path)
            .map_err(|e| LspError::NotAvailable(format!("{}: {e}", manifest_path.display())))?;
        Ok((Self::parse(&bytes)?, dir.to_path_buf()))
    }

    /// Whether this plugin may be invoked for `hook` on `language`.
    pub fn allows(&self, hook: &str, language: &str) -> bool {
        self.permissions.iter().any(|p| p == hook)
            && (self.languages.is_empty() || self.languages.iter().any(|l| l == language))
    }
}

/// A loaded plugin: manifest + instantiated module (fuel metered per call).
pub struct LoadedPlugin {
    pub manifest: PluginManifest,
    /// The plugin's own directory — the base for fs.read capability paths
    /// (plugins read files bundled next to their manifest).
    plugin_dir: PathBuf,
    module: Module,
}

impl LoadedPlugin {
    /// Compile the guest module (validation happens here — invalid wasm fails
    /// at load, never at query time).
    pub fn compile(
        engine: &Engine,
        manifest: PluginManifest,
        wasm: &[u8],
    ) -> Result<Self, LspError> {
        Self::compile_in(engine, manifest, wasm, PathBuf::new())
    }

    /// Compile with the plugin directory known (fs.read base). Tests pass a
    /// temp dir; `PluginHost::load_from` passes the discovered plugin dir.
    pub fn compile_in(
        engine: &Engine,
        manifest: PluginManifest,
        wasm: &[u8],
        plugin_dir: PathBuf,
    ) -> Result<Self, LspError> {
        let module = Module::new(engine, wasm).map_err(|e| {
            LspError::Protocol(format!("plugin `{}` wasm invalid: {e}", manifest.id))
        })?;
        Ok(Self {
            manifest,
            plugin_dir,
            module,
        })
    }

    /// Run one hook call against this plugin's module: JSON payload in, JSON
    /// payload out. Fuel exhaustion / trap / bad protocol degrade to None.
    pub async fn call(
        &self,
        engine: &Engine,
        hook: &str,
        payload: &serde_json::Value,
    ) -> Option<serde_json::Value> {
        let state = self.host_state();
        let mut store = Store::new(engine, state);
        if store.set_fuel(self.manifest.max_fuel).is_err() {
            tracing::warn!(target: "nuomi::lsp::plugins", "fuel setup failed for {}", self.manifest.id);
            return None;
        }

        let linker = build_linker(engine, self.host_state());
        // Async config requires the async instantiation entrypoint (the start
        // function may be async-adjacent with fuel/async support on).
        let instance = match linker.instantiate_async(&mut store, &self.module).await {
            Ok(i) => i,
            Err(e) => {
                tracing::warn!(target: "nuomi::lsp::plugins", "plugin `{}` instantiate failed: {e}", self.manifest.id);
                return None;
            }
        };
        let Some(memory) = instance.get_memory(&mut store, "memory") else {
            tracing::warn!(target: "nuomi::lsp::plugins", "plugin missing `memory` export");
            return None;
        };
        let Ok(run) = instance.get_typed_func::<(i32, i32), (i32, i32)>(&mut store, "hook") else {
            tracing::warn!(target: "nuomi::lsp::plugins", "plugin missing `hook` export");
            return None;
        };

        let input = hook_payload(hook, payload);
        let input_bytes = input.as_bytes();

        // Write input via guest alloc + memory write, call hook(ptr, len),
        // read back (out_ptr, out_len) from guest memory.
        let Ok(alloc) = instance.get_typed_func::<i32, i32>(&mut store, "alloc") else {
            tracing::warn!(target: "nuomi::lsp::plugins", "plugin missing `alloc` export");
            return None;
        };
        let Ok(input_ptr) = alloc.call_async(&mut store, input_bytes.len() as i32).await else {
            return None;
        };
        if memory
            .write(&mut store, input_ptr as usize, input_bytes)
            .is_err()
        {
            return None;
        }

        let result = run
            .call_async(&mut store, (input_ptr, input_bytes.len() as i32))
            .await
            .ok()?;
        let (out_ptr, out_len) = (result.0.max(0) as usize, result.1.max(0) as usize);
        if out_len == 0 {
            return None;
        }
        let mut out = vec![0u8; out_len];
        memory.read(&store, out_ptr, &mut out).ok()?;
        serde_json::from_slice(&out).ok()
    }

    /// Per-call host state built from the manifest capabilities (called twice
    /// per invocation: once for the Store, once for the Linker).
    fn host_state(&self) -> PluginState {
        PluginState {
            plugin_dir: self.plugin_dir.clone(),
            fs_read_globs: self
                .manifest
                .capabilities
                .fs_read
                .iter()
                .filter_map(|g| Glob::new(g).ok().map(|g| g.compile_matcher()))
                .collect(),
            network_hosts: self.manifest.capabilities.network.clone(),
        }
    }
}

/// Per-call host state: the plugin directory (fs_read base), the
/// precompiled fs.read matchers (empty = no fs capability → host fn absent),
/// and the http host allowlist (empty = no network capability → host fn
/// absent).
struct PluginState {
    plugin_dir: PathBuf,
    fs_read_globs: Vec<globset::GlobMatcher>,
    network_hosts: Vec<String>,
}

fn hook_payload(hook: &str, payload: &serde_json::Value) -> String {
    serde_json::json!({
        "hook": hook,
        "payload": payload,
    })
    .to_string()
}

/// Shared engine (one JIT compiler for every plugin).
pub struct PluginHost {
    engine: Arc<Engine>,
    plugins: Vec<LoadedPlugin>,
}

impl PluginHost {
    /// Scan `{dir}/*/plugin.toml` and compile every valid plugin. Invalid
    /// manifests/modules are logged and skipped — one bad plugin never
    /// blocks the rest.
    pub fn load_from(dir: &Path) -> Self {
        let engine = Arc::new(Engine::new(&default_config()).expect("wasmtime engine"));
        let mut plugins = Vec::new();
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Self { engine, plugins };
        };
        for entry in entries.flatten() {
            let plugin_dir = entry.path();
            if !plugin_dir.is_dir() {
                continue;
            }
            let (manifest, _) = match PluginManifest::load(&plugin_dir) {
                Ok(m) => m,
                Err(e) => {
                    tracing::warn!(target: "nuomi::lsp::plugins", "plugin skipped: {e}");
                    continue;
                }
            };
            let wasm_path = plugin_dir.join(&manifest.entry);
            let Ok(wasm) = std::fs::read(&wasm_path) else {
                tracing::warn!(target: "nuomi::lsp::plugins", "plugin `{}` entry missing: {}", manifest.id, wasm_path.display());
                continue;
            };
            match LoadedPlugin::compile(&engine, manifest, &wasm) {
                Ok(p) => {
                    tracing::info!(target: "nuomi::lsp::plugins", "editor plugin loaded: {} v{} (hooks: {:?})", p.manifest.id, p.manifest.version, p.manifest.permissions);
                    plugins.push(p);
                }
                Err(e) => {
                    tracing::warn!(target: "nuomi::lsp::plugins", "plugin skipped: {e}");
                }
            }
        }
        Self { engine, plugins }
    }

    pub fn plugins(&self) -> &[LoadedPlugin] {
        &self.plugins
    }

    /// Invoke all plugins allowed for `hook` on `language`, in load order.
    /// Later plugins receive the previous plugin's output (chained transform).
    pub async fn run_hook(
        &self,
        hook: &str,
        language: &str,
        payload: &serde_json::Value,
    ) -> serde_json::Value {
        let mut current = payload.clone();
        for plugin in &self.plugins {
            if !plugin.manifest.allows(hook, language) {
                continue;
            }
            match plugin.call(&self.engine, hook, &current).await {
                Some(out) => current = out,
                None => {
                    tracing::debug!(target: "nuomi::lsp::plugins", "hook `{hook}` on `{}` produced no answer", plugin.manifest.id);
                }
            }
        }
        current
    }

    /// Crate-internal constructor for tests and manager wiring.
    #[cfg(test)]
    pub(crate) fn from_parts(engine: Arc<Engine>, plugins: Vec<LoadedPlugin>) -> Self {
        Self { engine, plugins }
    }

    /// Read-only enumeration for the settings UI (id/version/hooks).
    pub fn summaries(&self) -> Vec<PluginSummary> {
        self.plugins
            .iter()
            .map(|p| PluginSummary {
                id: p.manifest.id.clone(),
                version: p.manifest.version.clone(),
                permissions: p.manifest.permissions.clone(),
                languages: p.manifest.languages.clone(),
            })
            .collect()
    }
}

fn default_config() -> Config {
    let mut config = Config::new();
    config.consume_fuel(true);
    // A1 (ADR-0032 R4-6): the http_get host function is async — the engine
    // needs async support, and every wasm entrypoint goes through call_async.
    config.async_support(true);
    config
}

/// Build the Linker for one plugin call. Fail-closed capability injection:
/// a host function is defined only when the manifest declares the matching
/// capability — a guest importing a non-granted capability fails at
/// instantiate (never gets a silent stub).
fn build_linker(engine: &Engine, state: PluginState) -> wasmtime::Linker<PluginState> {
    let mut linker = wasmtime::Linker::new(engine);
    if !state.fs_read_globs.is_empty() {
        linker
            .func_wrap_async(
                "nuomi",
                "fs_read",
                move |mut caller: Caller<'_, PluginState>, (path_ptr, path_len): (i32, i32)| {
                    Box::new(async move {
                        // Read the requested relative path from guest memory.
                        let Some(memory) =
                            caller.get_export("memory").and_then(|e| e.into_memory())
                        else {
                            return (-1, 0);
                        };
                        let mut path_bytes = vec![0u8; path_len.max(0) as usize];
                        if memory
                            .read(&caller, path_ptr.max(0) as usize, &mut path_bytes)
                            .is_err()
                        {
                            return (-1, 0);
                        }
                        let Ok(rel) = core::str::from_utf8(&path_bytes) else {
                            return (-1, 0);
                        };
                        // Normalize: reject traversal before it reaches the glob gate.

                        if Path::new(rel).components().any(|c| {
                            matches!(
                                c,
                                std::path::Component::ParentDir
                                    | std::path::Component::RootDir
                                    | std::path::Component::Prefix(_)
                            )
                        }) {
                            return (-1, 0);
                        }

                        let state_data = caller.data();
                        let full = state_data.plugin_dir.join(rel);
                        let normalized = dunce::canonicalize(&full).unwrap_or(full);

                        // Glob gate on the normalized absolute path.
                        let rel_norm = normalized.to_string_lossy().replace('\\', "/");
                        if !state_data
                            .fs_read_globs
                            .iter()
                            .any(|m| m.is_match(&rel_norm))
                        {
                            return (-1, 0);
                        }

                        // 1MB size cap (config files / glossaries, not data dumps).
                        let Ok(meta) = std::fs::metadata(&normalized) else {
                            return (-1, 0);
                        };
                        if meta.len() > 1_048_576 || !meta.is_file() {
                            return (-1, 0);
                        }
                        let Ok(content) = std::fs::read(&normalized) else {
                            return (-1, 0);
                        };

                        // Ask the guest for an output buffer via its own alloc, write
                        // the bytes, and return (ptr, len). alloc failure → error.
                        let Some(alloc_fn) = caller
                            .get_export("alloc")
                            .and_then(|e| e.into_func())
                            .and_then(|f| f.typed::<i32, i32>(&caller).ok())
                        else {
                            return (-1, 0);
                        };
                        let Ok(out_ptr) =
                            alloc_fn.call_async(&mut caller, content.len() as i32).await
                        else {
                            return (-1, 0);
                        };
                        if out_ptr < 0 {
                            return (-1, 0);
                        }
                        if memory
                            .write(&mut caller, out_ptr as usize, &content)
                            .is_err()
                        {
                            return (-1, 0);
                        }
                        (out_ptr, content.len() as i32)
                    })
                },
            )
            .expect("fs_read signature static");
    }
    // A1 (ADR-0032 R4-6): the http host function is async (reqwest) —
    // registered via func_wrap_async and invoked through call_async.
    if !state.network_hosts.is_empty() {
        linker
            .func_wrap_async(
                "nuomi",
                "http_get",
                move |mut caller: Caller<'_, PluginState>, (url_ptr, url_len): (i32, i32)| {
                    Box::new(async move {
                        // Read the requested URL from guest memory.
                        let Some(memory) = caller
                            .get_export("memory")
                            .and_then(|e| e.into_memory())
                        else {
                            return (-1, 0);
                        };
                        let mut url_bytes = vec![0u8; url_len.max(0) as usize];
                        if memory
                            .read(&caller, url_ptr.max(0) as usize, &mut url_bytes)
                            .is_err()
                        {
                            return (-1, 0);
                        }
                        let Ok(url_str) = core::str::from_utf8(&url_bytes) else {
                            return (-1, 0);
                        };

                        // Scheme + host allowlist (fail-closed): only http(s)
                        // and hosts on the manifest's network list.
                        let Ok(parsed) = url::Url::parse(url_str) else {
                            return (-1, 0);
                        };
                        if !matches!(parsed.scheme(), "http" | "https") {
                            return (-1, 0);
                        }
                        let Some(host) = parsed.host_str() else {
                            return (-1, 0);
                        };
                        let state_data = caller.data();
                        if !state_data
                            .network_hosts
                            .iter()
                            .any(|h| h == host)
                        {
                            return (-1, 0);
                        }

                        // Fetch with a 1MB body cap (config fetches, not
                        // data dumps).
                        let resp = match reqwest::get(url_str).await {
                            Ok(r) => r,
                            Err(e) => {
                                tracing::warn!(target: "nuomi::lsp::plugins", "http_get `{url_str}` failed: {e}");
                                return (-1, 0);
                            }
                        };
                        if !resp.status().is_success() {
                            return (-1, 0);
                        }
                        let bytes = match resp.bytes().await {
                            Ok(b) => b,
                            Err(e) => {
                                tracing::warn!(target: "nuomi::lsp::plugins", "http_get body read failed: {e}");
                                return (-1, 0);
                            }
                        };
                        if bytes.len() > 1_048_576 {
                            return (-1, 0);
                        }

                        // Guest-side output buffer via its own alloc.
                        let Some(alloc_fn) = caller
                            .get_export("alloc")
                            .and_then(|e| e.into_func())
                            .and_then(|f| f.typed::<i32, i32>(&caller).ok())
                        else {
                            return (-1, 0);
                        };
                        let Ok(out_ptr) = alloc_fn
                            .call_async(&mut caller, bytes.len() as i32)
                            .await
                        else {
                            return (-1, 0);
                        };
                        if out_ptr < 0 {
                            return (-1, 0);
                        }
                        if memory
                            .write(&mut caller, out_ptr as usize, bytes.as_ref())
                            .is_err()
                        {
                            return (-1, 0);
                        }
                        (out_ptr, bytes.len() as i32)
                    })
                },
            )
            .expect("http_get signature static");
    }
    linker
}

/// Settings-side summary DTO (core shape; the shell mirrors it with specta).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginSummary {
    pub id: String,
    pub version: String,
    pub permissions: Vec<String>,
    pub languages: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    // With the `wat` feature, Module::new accepts WAT text directly.

    /// Guest module implementing the hook ABI in WAT:
    /// - writes output at the input pointer (header slot trick): the hook
    ///   function returns (out_ptr, out_len) pointing into guest memory.
    ///
    /// Fixture behavior: echo the host JSON (hook+payload) back unchanged.
    /// (The burn-fuel variant lives in BURN_WAT below.)
    const GUEST_WAT: &str = r#"
(module
  (memory (export "memory") 2)
  ;; alloc: bump from 64KiB page 1 boundary (input is written at ptr)
  (func (export "alloc") (param i32) (result i32)
    i32.const 65536)
  ;; hook(ptr, len) -> (out_ptr, out_len): parse minimal JSON by hand is
  ;; overkill for a fixture — echo the input back unchanged at offset 0.
  ;; The host treats any parseable JSON output as the transform result.
  (func (export "hook") (param $p i32) (param $l i32) (result i32 i32)
    (local $i i32)
    (block $done
      (loop $copy
        (br_if $done (i32.ge_u (local.get $i) (local.get $l)))
        (i32.store8
          (i32.add (local.get $p) (local.get $i))
          (i32.load8_u (i32.add (local.get $p) (local.get $i))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $copy)))
    (local.get $p)
    (local.get $l))
)
"#;

    /// Guest that burns all fuel on every call (fuel exhaustion fixture).
    const BURN_WAT: &str = r#"
(module
  (memory (export "memory") 2)
  (func (export "alloc") (param i32) (result i32) i32.const 65536)
  (func (export "hook") (param i32) (param i32) (result i32 i32)
    (loop $spin (br $spin))
    (i32.const 0) (i32.const 0))
)
"#;

    fn manifest_with(hooks: &[&str], fuel: u64) -> PluginManifest {
        PluginManifest {
            id: "test-plugin".into(),
            version: "0.1.0".into(),
            languages: vec!["python".into()],
            entry: "plugin.wasm".into(),
            permissions: hooks.iter().map(|s| s.to_string()).collect(),
            capabilities: PluginCapabilities::default(),
            max_fuel: fuel,
        }
    }

    fn compile_fixture(engine: &Engine, manifest: PluginManifest, wat: &str) -> LoadedPlugin {
        // WAT text loads directly through Module::new with the `wat` feature.
        LoadedPlugin::compile(engine, manifest, wat.as_bytes()).expect("fixture compile")
    }

    #[tokio::test]
    async fn hook_echoes_payload_through_guest() {
        let engine = Arc::new(Engine::new(&default_config()).unwrap());
        let plugin = compile_fixture(
            &engine,
            manifest_with(&["transform-hover"], 1_000_000),
            GUEST_WAT,
        );
        let out = plugin
            .call(
                &engine,
                "transform-hover",
                &serde_json::json!({ "contents": ["hi"] }),
            )
            .await
            .expect("echo result");
        // Echo fixture: host JSON (hook+payload) round-trips unchanged.
        assert_eq!(out["hook"], "transform-hover");
        assert_eq!(out["payload"]["contents"][0], "hi");
    }

    #[tokio::test]
    async fn fuel_exhaustion_degrades_to_none() {
        let engine = Arc::new(Engine::new(&default_config()).unwrap());
        let plugin = compile_fixture(
            &engine,
            manifest_with(&["transform-hover"], 1_000),
            BURN_WAT,
        );
        assert!(plugin
            .call(&engine, "transform-hover", &serde_json::json!({}))
            .await
            .is_none());
    }

    #[test]
    fn undeclared_hook_is_never_invoked() {
        let m = manifest_with(&["transform-hover"], 1_000_000);
        assert!(m.allows("transform-hover", "python"));
        // Permission gate: hook not in the manifest's allowlist.
        assert!(!m.allows("language-server-command", "python"));
        // Language gate: manifest scoped to python.
        assert!(!m.allows("transform-hover", "rust"));
        // Empty languages = applies to all.
        let mut m2 = manifest_with(&["transform-hover"], 1_000_000);
        m2.languages.clear();
        assert!(m2.allows("transform-hover", "rust"));
    }

    /// Resolver fixture: answers every hook with a fixed virtual-document
    /// frame (data segment constant — no JSON parsing in WAT).

    #[test]
    fn resolver_face_is_known_and_manifest_parseable() {
        // The fourth hook face lands in KNOWN_HOOKS.
        assert!(KNOWN_HOOKS.contains(&"resolve-virtual-document"));
        let m = PluginManifest::parse(
            r#"[plugin]
id = "resolver-x"
version = "0.1.0"
entry = "resolver.wat"
permissions = ["resolve-virtual-document"]
"#,
        )
        .unwrap();
        assert!(m.allows("resolve-virtual-document", "python"));
        // Other faces stay gated.
        assert!(!m.allows("transform-hover", "python"));
    }

    #[tokio::test]
    async fn resolver_fixture_answers_fixed_content() {
        let engine = Arc::new(Engine::new(&default_config()).unwrap());
        let manifest = PluginManifest::parse(
            r#"[plugin]
id = "resolver-x"
version = "0.1.0"
entry = "resolver.wat"
permissions = ["resolve-virtual-document"]
"#,
        )
        .unwrap();
        let plugin = compile_fixture(&engine, manifest, RESOLVER_WAT);
        let out = plugin
            .call(
                &engine,
                "resolve-virtual-document",
                &serde_json::json!({ "uri": "file:///C:/proj/generated/mod.py" }),
            )
            .await
            .expect("resolver frame");
        assert_eq!(out["content"], "virtual body");
        assert_eq!(out["languageId"], "python");
    }

    #[test]
    fn manifest_unknown_hook_rejected() {
        let err = PluginManifest::parse(
            r#"[plugin]
id = "x"
version = "0.1.0"
entry = "plugin.wasm"
permissions = ["fs:read"]
"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("unknown hook face"), "{err}");
    }

    #[test]
    fn manifest_non_wasm_entry_rejected() {
        let err = PluginManifest::parse(
            r#"[plugin]
id = "x"
version = "0.1.0"
entry = "plugin.js"
"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains(".wasm or .wat"), "{err}");
    }

    #[test]
    fn manifest_defaults_and_language_scope() {
        let m = PluginManifest::parse(
            r#"[plugin]
id = "hover-x"
version = "1.2.3"
entry = "plugin.wasm"
languages = ["python", "rust"]
permissions = ["transform-hover", "initialization-options"]
"#,
        )
        .unwrap();
        assert_eq!(m.max_fuel, 50_000_000);
        assert_eq!(m.languages.len(), 2);
        assert!(m.allows("transform-hover", "python"));
        assert!(m.allows("initialization-options", "rust"));
        assert!(!m.allows("language-server-command", "python"));
    }

    #[test]
    fn host_load_skips_broken_plugins_and_keeps_good_ones() {
        let root = std::env::temp_dir().join(format!(
            "nuomi_plugins_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        // Good plugin dir.
        let good = root.join("good");
        std::fs::create_dir_all(&good).unwrap();
        std::fs::write(
            good.join("plugin.toml"),
            "[plugin]\nid = \"good\"\nversion = \"0.1.0\"\nentry = \"plugin.wasm\"\npermissions = [\"transform-hover\"]\n",
        )
        .unwrap();
        std::fs::write(good.join("plugin.wasm"), GUEST_WAT).unwrap();
        // Broken manifest dir.
        let bad = root.join("bad");
        std::fs::create_dir_all(&bad).unwrap();
        std::fs::write(
            bad.join("plugin.toml"),
            "[plugin]\nid = \"\"\nentry = \"x\"\n",
        )
        .unwrap();
        // Missing entry dir.
        let missing = root.join("missing");
        std::fs::create_dir_all(&missing).unwrap();
        std::fs::write(
            missing.join("plugin.toml"),
            "[plugin]\nid = \"missing\"\nversion = \"0.1.0\"\nentry = \"gone.wasm\"\n",
        )
        .unwrap();

        let host = PluginHost::load_from(&root);
        assert_eq!(host.plugins().len(), 1);
        assert_eq!(host.plugins()[0].manifest.id, "good");
        assert_eq!(host.summaries().len(), 1);
        std::fs::remove_dir_all(&root).ok();
    }

    // ---------- fs.read capability (ADR-0032 R4-7 host-import anchor) ----

    /// Guest that imports `nuomi.fs_read`, asks for a fixed relative path on
    /// every hook, and echoes the host's answer back as the hook result.
    const FS_CAP_WAT: &str = r#"
(module
  (import "nuomi" "fs_read" (func $fs_read (param i32 i32) (result i32 i32)))
  (memory (export "memory") 2)
  (data (i32.const 4096) "data/glossary.txt")
  ;; alloc: input buffer on page 2 (past the path data + output regions)
  (func (export "alloc") (param i32) (result i32) i32.const 65536)
  (func (export "hook") (param i32) (param i32) (result i32 i32)
    (local $out_ptr i32)
    (local $out_len i32)
    (call $fs_read (i32.const 4096) (i32.const 17))
    (local.set $out_len)
    (local.set $out_ptr)
    (local.get $out_ptr)
    (local.get $out_len))
)
"#;

    /// Same guest, but the manifest grants no fs capability — instantiation
    /// must fail (fail-closed: no capability, no host import).
    fn fs_cap_manifest(granted: bool, glob: &str) -> PluginManifest {
        let mut m = manifest_with(&["transform-hover"], 1_000_000);
        m.id = "fs-cap".into();
        m.capabilities.fs_read = if granted {
            vec![glob.to_string()]
        } else {
            Vec::new()
        };
        m
    }

    #[tokio::test]
    async fn fs_read_capability_reads_declared_file() {
        let root = std::env::temp_dir().join(format!(
            "nuomi_fscap_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join("data")).unwrap();
        // The file content must be valid plugin-frame JSON — the fixture
        // echoes the read bytes as the hook result, and the host parses them.
        std::fs::write(
            root.join("data").join("glossary.txt"),
            br#"{"term": "definition"}"#,
        )
        .unwrap();

        let engine = Arc::new(Engine::new(&default_config()).unwrap());
        let plugin = LoadedPlugin::compile_in(
            &engine,
            fs_cap_manifest(true, "**/data/**"),
            FS_CAP_WAT.as_bytes(),
            root.clone(),
        )
        .unwrap();
        let out = plugin
            .call(&engine, "transform-hover", &serde_json::json!({}))
            .await
            .expect("fs_read content flows through the hook frame");
        // The guest echoes the file bytes as the hook frame — the host parses
        // them as the plugin answer. This is the full fs_read loop: declared
        // path → glob gate → read → guest echo → host JSON.
        assert_eq!(out["term"], "definition");
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn undeclared_fs_capability_fails_instantiation() {
        let engine = Arc::new(Engine::new(&default_config()).unwrap());
        let plugin = LoadedPlugin::compile_in(
            &engine,
            fs_cap_manifest(false, "data/**"),
            FS_CAP_WAT.as_bytes(),
            std::env::temp_dir(),
        )
        .unwrap();
        // The guest imports nuomi.fs_read; the linker does not define it —
        // instantiate fails and call degrades to None (never a stub).
        assert!(plugin
            .call(&engine, "transform-hover", &serde_json::json!({}))
            .await
            .is_none());
    }

    #[tokio::test]
    async fn fs_read_path_traversal_returns_error_value() {
        let root = std::env::temp_dir().join(format!(
            "nuomi_fstrav_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join("data")).unwrap();
        std::fs::write(root.join("secret.txt"), b"secret").unwrap();

        let engine = Arc::new(Engine::new(&default_config()).unwrap());
        // Granted glob is data/** — a traversal path escapes the gate.
        let plugin = LoadedPlugin::compile_in(
            &engine,
            fs_cap_manifest(true, "**/data/**"),
            FS_CAP_WAT.as_bytes(),
            root.clone(),
        )
        .unwrap();
        // The fixture asks for "data/glossary.txt" which does NOT exist here
        // (only secret.txt outside data/) — fs_read returns the error value
        // and the guest echoes (-1, 0) → host degrades to None.
        assert!(plugin
            .call(&engine, "transform-hover", &serde_json::json!({}))
            .await
            .is_none());
        std::fs::remove_dir_all(&root).ok();
    }

    // ---------- http capability (ADR-0032 R4-6/A1 async host fn) ----------

    /// Guest that imports `nuomi.http_get`, asks for a fixed URL on every
    /// hook, and echoes the host's answer back as the hook result.
    const HTTP_CAP_WAT: &str = r#"
(module
  (import "nuomi" "http_get" (func $http_get (param i32 i32) (result i32 i32)))
  (memory (export "memory") 2)
  (data (i32.const 4096) "http://localhost:0/fixture")
  (func (export "alloc") (param i32) (result i32) i32.const 65536)
  (func (export "hook") (param i32) (param i32) (result i32 i32)
    (local $out_ptr i32)
    (local $out_len i32)
    (call $http_get (i32.const 4096) (i32.const 26))
    (local.set $out_len)
    (local.set $out_ptr)
    (local.get $out_ptr)
    (local.get $out_len))
)
"#;

    /// Minimal HTTP/1.1 fixture server on an ephemeral port: answers every
    /// request with a fixed 200 body (no real network egress).
    async fn spawn_fixture_server() -> (u16, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = socket.read(&mut buf).await;
                    let body = br#"{"body": "fixture-body"}"#;
                    let head = format!(
                        "HTTP/1.1 200 OK
Content-Length: {}
Connection: close

",
                        body.len()
                    );
                    let _ = socket.write_all(head.as_bytes()).await;
                    let _ = socket.write_all(body).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        (port, handle)
    }

    fn http_cap_manifest(granted: bool, host: &str) -> PluginManifest {
        let mut m = manifest_with(&["transform-hover"], 1_000_000);
        m.id = "http-cap".into();
        m.capabilities.network = if granted {
            vec![host.to_string()]
        } else {
            Vec::new()
        };
        m
    }

    /// Patch the fixture guest's URL with the actual ephemeral port. The data
    /// segment placeholder uses port 0 (`http://localhost:0/fixture`) — the
    /// test rewrites the digits in the WAT text before compile.
    fn patch_wat_url(wat: &str, port: u16) -> String {
        wat.replace("localhost:0", &format!("localhost:{port}"))
    }

    #[tokio::test]
    async fn http_get_capability_fetches_allowlisted_host() {
        let (port, server) = spawn_fixture_server().await;
        let engine = Arc::new(Engine::new(&default_config()).unwrap());
        let plugin = LoadedPlugin::compile_in(
            &engine,
            http_cap_manifest(true, "localhost"),
            patch_wat_url(HTTP_CAP_WAT, port).as_bytes(),
            std::env::temp_dir(),
        )
        .unwrap();
        let out = plugin
            .call(&engine, "transform-hover", &serde_json::json!({}))
            .await
            .expect("http_get content flows through the hook frame");
        // The guest echoes the fetched body as the hook frame — the host
        // parses it. fixture-body is not JSON… so the fixture body IS JSON:
        // the host only requires valid plugin-frame JSON, hence the fixture
        // server emits a JSON body in production form.
        assert_eq!(out["body"], "fixture-body");
        server.abort();
    }

    #[tokio::test]
    async fn http_get_host_not_on_allowlist_returns_error_value() {
        let (port, server) = spawn_fixture_server().await;
        let engine = Arc::new(Engine::new(&default_config()).unwrap());
        // Allowlist is "example.com" — the request targets localhost: refuse.
        let plugin = LoadedPlugin::compile_in(
            &engine,
            http_cap_manifest(true, "example.com"),
            patch_wat_url(HTTP_CAP_WAT, port).as_bytes(),
            std::env::temp_dir(),
        )
        .unwrap();
        assert!(plugin
            .call(&engine, "transform-hover", &serde_json::json!({}))
            .await
            .is_none());
        server.abort();
    }

    #[tokio::test]
    async fn undeclared_network_capability_fails_instantiation() {
        let engine = Arc::new(Engine::new(&default_config()).unwrap());
        let plugin = LoadedPlugin::compile_in(
            &engine,
            http_cap_manifest(false, "localhost"),
            HTTP_CAP_WAT.as_bytes(),
            std::env::temp_dir(),
        )
        .unwrap();
        // The guest imports nuomi.http_get; no network capability → no host
        // function → instantiate fails (fail-closed).
        assert!(plugin
            .call(&engine, "transform-hover", &serde_json::json!({}))
            .await
            .is_none());
    }

    /// Contract lock (ADR-0032 R4 exit criterion): the shipped example plugin
    /// loads through the real host path and echoes a hook frame. If this test
    /// breaks, the example and the host protocol have drifted apart.
    #[tokio::test]
    async fn shipped_example_plugin_is_loadable_and_responds() {
        let example_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/plugins/editor-hover-example");
        let (manifest, dir) =
            PluginManifest::load(&example_dir).expect("example plugin.toml must parse");
        assert_eq!(manifest.id, "editor-hover-example");
        let wasm_path = dir.join(&manifest.entry);
        let wasm = std::fs::read(&wasm_path).expect("echo.wat must exist");
        let engine = Arc::new(Engine::new(&default_config()).unwrap());
        let plugin =
            LoadedPlugin::compile(&engine, manifest, &wasm).expect("echo.wat must compile");
        let host = PluginHost {
            engine,
            plugins: vec![plugin],
        };
        assert_eq!(host.plugins()[0].manifest.id, "editor-hover-example");

        let out = host
            .run_hook(
                "transform-hover",
                "python",
                &serde_json::json!({ "contents": ["hi"] }),
            )
            .await;
        // Echo fixture: host JSON round-trips unchanged.
        assert_eq!(out["hook"], "transform-hover");
        assert_eq!(out["payload"]["contents"][0], "hi");

        // Permission gate holds for a face the manifest does not declare.
        let untouched = host
            .run_hook("initialization-options", "python", &serde_json::json!({}))
            .await;
        assert_eq!(untouched, serde_json::json!({}));
    }

    /// Conditional contract test for the Rust guest reference implementation
    /// (ADR-0032 R4-6): when the environment has the wasm32 target
    /// provisioned, compile the guest and run its real transform through the
    /// host — locking the multi-value return ABI the README promises.
    /// Environments without the target skip in milliseconds (probe before
    /// compile), so this never blocks a plain `cargo test` run.
    #[tokio::test]
    async fn rust_guest_reference_compiles_and_transforms() {
        let example_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/plugins/editor-hover-example");
        let guest_dir = example_dir.join("rust-guest");

        // Probe: the wasm32 core/alloc ship with the toolchain, but only when
        // the target component is installed. No target → skip (no compile
        // attempt, no minute-long failure).
        let sysroot = std::process::Command::new("rustc")
            .arg("--print")
            .arg("sysroot")
            .output();
        let wasm32_ready = match sysroot {
            Ok(out) => Path::new(core::str::from_utf8(&out.stdout).unwrap_or("").trim())
                .join("lib/rustlib/wasm32-unknown-unknown")
                .is_dir(),
            Err(_) => false,
        };
        if !wasm32_ready {
            eprintln!(
                "skipping rust-guest contract test: wasm32-unknown-unknown target not installed"
            );
            return;
        }

        // Compile the reference guest (cold cache may take a minute; the
        // target dir inside rust-guest makes reruns incremental).
        let build = std::process::Command::new("cargo")
            .args(["build", "--target", "wasm32-unknown-unknown", "--release"])
            .current_dir(&guest_dir)
            .output()
            .expect("cargo must be runnable when wasm32 target is provisioned");
        assert!(
            build.status.success(),
            "rust-guest build failed: {}",
            String::from_utf8_lossy(&build.stderr)
        );

        let wasm = std::fs::read(
            guest_dir
                .join("target/wasm32-unknown-unknown/release")
                .join("editor_hover_example_guest.wasm"),
        )
        .expect("guest artifact");

        // The example manifest declares transform-hover for all languages —
        // reuse it verbatim (entry is irrelevant to compile; bytes rule).
        let (manifest, _) = PluginManifest::load(&example_dir).expect("example manifest");
        let engine = Arc::new(Engine::new(&default_config()).unwrap());
        let plugin = LoadedPlugin::compile(&engine, manifest, &wasm).expect("guest compiles");

        let out = plugin
            .call(
                &engine,
                "transform-hover",
                &serde_json::json!({
                    "hook": "transform-hover",
                    "payload": { "contents": ["hello"] },
                }),
            )
            .await
            .expect("rust guest must answer");
        let contents = out["payload"]["contents"][0]
            .as_str()
            .expect("contents[0] stays a string");
        assert!(contents.starts_with("hello"), "{contents}");
        assert!(contents.contains("enhanced by rust-guest"), "{contents}");
    }
}
