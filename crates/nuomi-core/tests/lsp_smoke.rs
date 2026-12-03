//! Real language server smoke tests (ADR-0032 R4 close-out: the 157 unit
//! tests had never touched a live server).
//!
//! Skipped by default (`--ignored`); run explicitly:
//! ```text
//! cargo test --test lsp_smoke -- --ignored --nocapture
//! ```
//!
//! Per language (whichever the detector finds on PATH): detect → spawn →
//! initialize against a minimal fixture project → didOpen → hover and
//! document symbols asserted non-empty → shutdown. Missing servers degrade
//! to a printed skip notice, never a failure.

use std::path::{Path, PathBuf};
use std::time::Duration;

use nuomi_core::lsp::types::LspLanguageId;
use nuomi_core::lsp::{detector, LspClient};
use tokio_util::sync::CancellationToken;

/// Servers commonly present on developer machines; used only for the skip
/// notice so the operator knows which languages could have run.
const CANDIDATES: [(&str, &str); 6] = [
    ("rust", "rust-analyzer"),
    ("go", "gopls"),
    ("python", "basedpyright-langserver"),
    ("typescript", "typescript-language-server"),
    ("java", "jdtls"),
    ("cpp", "clangd"),
];

fn smoke_available(language: &str) -> bool {
    detector::detect_config(&LspLanguageId::new(language)).is_some()
}

fn print_skip_banner() {
    println!("\n=== LSP smoke coverage on this machine ===");
    for (lang, cmd) in CANDIDATES {
        let marker = if smoke_available(lang) {
            "✓ will run"
        } else {
            "✗ absent"
        };
        println!("  {lang:<12} ({cmd:<32}) {marker}");
    }
    println!("===========================================\n");
}

/// Minimal rust fixture: Cargo.toml + src/main.rs with a callable `compute`.
fn rust_fixture(root: &Path) -> PathBuf {
    let src = root.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"smoke\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    let main_rs = "fn compute(x: u32) -> u32 {\n    x * 2\n}\n\nfn main() {\n    let v = compute(21);\n    println!(\"{v}\");\n}\n";
    std::fs::write(src.join("main.rs"), main_rs).unwrap();
    src.join("main.rs")
}

/// Minimal go fixture: go.mod + main.go with a callable `compute`.
fn go_fixture(root: &Path) -> PathBuf {
    std::fs::create_dir_all(root).unwrap();
    std::fs::write(root.join("go.mod"), "module smoke\n\ngo 1.21\n").unwrap();
    let main_go = "package main\n\nimport \"fmt\"\n\nfunc compute(x int) int {\n\treturn x * 2\n}\n\nfunc main() {\n\tfmt.Println(compute(21))\n}\n";
    std::fs::write(root.join("main.go"), main_go).unwrap();
    root.join("main.go")
}

struct SmokeOutcome {
    hover_nonempty: bool,
    hover_preview: String,
    symbols: Vec<String>,
}

/// Shared protocol flow: spawn → initialize → didOpen → hover → symbols.
/// The `hover_pos` is (line, character) on the `compute` definition; hover is
/// expected to mention it. Definition is queried soft (indexing latency is
/// server-specific) and its result is only printed.
async fn run_flow(
    language: &str,
    root: &Path,
    doc_path: &Path,
    hover_pos: (u32, u32),
) -> Result<SmokeOutcome, String> {
    let lang = LspLanguageId::new(language);
    let config =
        detector::detect_config(&lang).ok_or_else(|| format!("no {language} server on PATH"))?;
    println!("[{language}] server: {} {:?}", config.command, config.args);

    let client = LspClient::spawn(config)
        .await
        .map_err(|e| format!("spawn failed: {e}"))?;

    let root_uri = nuomi_core::lsp::uri::path_to_uri(root).map_err(|e| format!("root uri: {e}"))?;
    let token = CancellationToken::new();
    client
        .initialize(&root_uri, &serde_json::json!({}), &[])
        .await
        .map_err(|e| format!("initialize failed: {e}"))?;
    println!("[{language}] initialized");

    let doc_uri =
        nuomi_core::lsp::uri::path_to_uri(doc_path).map_err(|e| format!("doc uri: {e}"))?;
    let text = std::fs::read_to_string(doc_path).map_err(|e| format!("fixture read: {e}"))?;
    client
        .did_open(&doc_uri, language, 1, &text)
        .await
        .map_err(|e| format!("didOpen failed: {e}"))?;
    println!("[{language}] didOpen ok ({} bytes)", text.len());

    // Live servers index asynchronously; allow a bounded settle window before
    // the first semantic query.
    tokio::time::sleep(Duration::from_millis(1500)).await;

    let hover = client
        .hover(&doc_uri, hover_pos.0, hover_pos.1, &token)
        .await
        .map_err(|e| format!("hover failed: {e}"))?;
    let hover_nonempty = hover
        .as_object()
        .map(|h| h.contains_key("contents"))
        .unwrap_or(false);
    let hover_preview = hover.to_string();
    println!(
        "[{language}] hover: {} ({} bytes)",
        if hover_nonempty { "non-empty" } else { "EMPTY" },
        hover_preview.len()
    );

    let symbols = client
        .document_symbols(&doc_uri, &token)
        .await
        .map_err(|e| format!("documentSymbol failed: {e}"))?;
    let names = flatten_symbol_names(&symbols);
    println!("[{language}] documentSymbol: {:?}", names);

    let definition = client
        .definition(&doc_uri, hover_pos.0 + 4, hover_pos.1, &token)
        .await;
    match definition {
        Ok(v) => println!("[{language}] definition (soft): {v}"),
        Err(e) => println!("[{language}] definition (soft) failed: {e}"),
    }

    let _ = client.shutdown().await;

    Ok(SmokeOutcome {
        hover_nonempty,
        hover_preview,
        symbols: names,
    })
}

/// Recursively collect symbol names from either wire shape (DocumentSymbol
/// tree or flat SymbolInformation with location).
fn flatten_symbol_names(symbols: &serde_json::Value) -> Vec<String> {
    let mut out = Vec::new();
    fn walk(v: &serde_json::Value, out: &mut Vec<String>) {
        if let Some(name) = v.get("name").and_then(|n| n.as_str()) {
            out.push(name.to_string());
        }
        if let Some(children) = v.get("children").and_then(|c| c.as_array()) {
            for c in children {
                walk(c, out);
            }
        }
    }
    if let Some(arr) = symbols.as_array() {
        for s in arr {
            walk(s, &mut out);
        }
    }
    out
}

/// Java fixture: a class that references the JDK type `java.util.List`.
fn java_fixture(root: &Path) -> PathBuf {
    std::fs::create_dir_all(root).unwrap();
    let src = "import java.util.List;\n\npublic class Mini {\n    public int size(List<String> xs) {\n        return xs.size();\n    }\n}\n";
    let path = root.join("Mini.java");
    std::fs::write(&path, src).unwrap();
    path
}

fn temp_fixture_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "nuomi_lsp_smoke_{tag}_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
#[ignore = "requires rust-analyzer on PATH; run with -- --ignored"]
async fn smoke_rust_analyzer() {
    print_skip_banner();
    if !smoke_available("rust") {
        println!("rust-analyzer not on PATH — skipping (see banner)");
        return;
    }
    let root = temp_fixture_root("rust");
    let doc = rust_fixture(&root);
    let outcome = run_flow("rust", &root, &doc, (0, 4))
        .await
        .expect("rust smoke flow");
    assert!(
        outcome.hover_nonempty,
        "rust-analyzer hover on `compute` returned empty: {}",
        outcome.hover_preview
    );
    assert!(
        outcome.symbols.iter().any(|n| n.contains("compute")),
        "documentSymbol should list `compute`: {:?}",
        outcome.symbols
    );
    std::fs::remove_dir_all(&root).ok();
}

/// A3-2 probe: multi-root behavior - initialize with workspaceFolders =
/// [alpha, beta], then didOpen a file under beta (non-first root) and check
/// hover quality. Answers whether the server serves files outside its first
/// root when workspaceFolders is declared. The probe hand-rolls a minimal
/// initialize so it stays a pure server-behaviour test (independent of the
/// client's capability payload).
#[tokio::test]
#[ignore = "requires rust-analyzer on PATH; run with -- --ignored"]
async fn probe_multi_root_workspace_folders() {
    let root = temp_fixture_root("multiroot");
    let src = root.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]
name = \"smoke\"
version = \"0.1.0\"
edition = \"2021\"
",
    )
    .unwrap();
    // beta = a sibling dir OUTSIDE the first root.
    let beta_root = temp_fixture_root("multiroot-beta");
    std::fs::write(
        beta_root.join("beta.rs"),
        "pub fn beta_fn() -> u32 {
    7
}
",
    )
    .unwrap();
    std::fs::write(
        src.join("main.rs"),
        "fn compute(x: u32) -> u32 {
    x * 2
}

fn main() {
    let v = compute(21);
    println!(\"{v}\");
}
",
    )
    .unwrap();

    let lang = LspLanguageId::new("rust");
    let Some(config) = detector::detect_config(&lang) else {
        println!("rust-analyzer not on PATH - skipping probe");
        std::fs::remove_dir_all(&root).ok();
        std::fs::remove_dir_all(&beta_root).ok();
        return;
    };
    let client = LspClient::spawn(config).await.expect("spawn");
    let alpha_uri = nuomi_core::lsp::uri::path_to_uri(&root).unwrap();
    let beta_uri = nuomi_core::lsp::uri::path_to_uri(&beta_root).unwrap();

    // Hand-rolled initialize with BOTH folders declared.
    let params = serde_json::json!({
        "processId": std::process::id(),
        "rootUri": alpha_uri,
        "workspaceFolders": [
            { "uri": alpha_uri, "name": "alpha" },
            { "uri": beta_uri, "name": "beta" },
        ],
        "capabilities": {
            "textDocument": { "hover": { "contentFormat": ["markdown", "plaintext"] } },
        },
    });
    let token = tokio_util::sync::CancellationToken::new();
    client
        .request("initialize", params)
        .await
        .expect("multi-root initialize");
    client
        .notify("initialized", serde_json::json!({}))
        .await
        .unwrap();

    // didOpen the beta file (outside the first root).
    let beta_doc_uri = format!("{beta_uri}/beta.rs");
    let beta_text = std::fs::read_to_string(beta_root.join("beta.rs")).unwrap();
    client
        .did_open(&beta_doc_uri, "rust", 1, &beta_text)
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_millis(1500)).await;
    let hover = client
        .hover(&beta_doc_uri, 0, 7, &token)
        .await
        .expect("hover on beta file");
    let hover_str = hover.to_string();
    println!("[multi-root probe] hover on beta file: {hover_str}");
    let served = hover_str.contains("beta_fn");
    println!(
        "[multi-root probe] verdict: server {} serve files outside the first root when workspaceFolders declared both",
        if served { "DOES" } else { "does NOT reliably" },
    );

    let _ = client.shutdown().await;
    std::fs::remove_dir_all(&root).ok();
    std::fs::remove_dir_all(&beta_root).ok();
    let _ = token;
}

#[tokio::test]
#[ignore = "requires gopls on PATH; run with -- --ignored"]
async fn smoke_gopls() {
    print_skip_banner();
    if !smoke_available("go") {
        println!("gopls not on PATH — skipping (see banner)");
        return;
    }
    let root = temp_fixture_root("go");
    let doc = go_fixture(&root);
    let outcome = run_flow("go", &root, &doc, (5, 5))
        .await
        .expect("go smoke flow");
    assert!(
        outcome.hover_nonempty,
        "gopls hover on `compute` returned empty: {}",
        outcome.hover_preview
    );
    assert!(
        outcome.symbols.iter().any(|n| n.contains("compute")),
        "documentSymbol should list `compute`: {:?}",
        outcome.symbols
    );
    std::fs::remove_dir_all(&root).ok();
}

/// Java: definition into a JDK class must return a `jdt://` virtual document
/// and `java/classFileContents` must yield its source. This is the exact
/// chain the editor uses for third-party library navigation: without
/// `extendedClientCapabilities.classFileContentsSupport` jdtls suppresses
/// these locations, and without the content request the URI is unopenable.
#[tokio::test]
#[ignore = "requires jdtls + a JDK; run with -- --ignored"]
async fn smoke_java_class_file_contents() {
    print_skip_banner();
    if !smoke_available("java") {
        println!("jdtls not available — skipping (see banner)");
        return;
    }
    let root = temp_fixture_root("java");
    let doc = java_fixture(&root);
    let lang = LspLanguageId::new("java");
    let config = detector::detect_config(&lang).expect("jdtls config");
    let client = LspClient::spawn(config).await.expect("spawn jdtls");
    let root_uri = nuomi_core::lsp::uri::path_to_uri(&root).unwrap();
    let options = nuomi_core::lsp::manager::builtin_initialization_options("java");
    client
        .initialize(&root_uri, &options, &[])
        .await
        .expect("initialize jdtls");
    let doc_uri = nuomi_core::lsp::uri::path_to_uri(&doc).unwrap();
    let text = std::fs::read_to_string(&doc).unwrap();
    client.did_open(&doc_uri, "java", 1, &text).await.unwrap();
    // jdtls creates the invisible project + classpath asynchronously.
    tokio::time::sleep(Duration::from_secs(10)).await;

    let token = CancellationToken::new();
    let definition = client
        .definition(&doc_uri, 3, 21, &token)
        .await
        .expect("java definition");
    println!("[java] definition: {definition}");
    let uri = definition
        .as_array()
        .and_then(|a| a.first())
        .and_then(|loc| loc.get("uri").or_else(|| loc.get("targetUri")))
        .and_then(|u| u.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| panic!("no definition location for java.util.List: {definition}"));
    assert!(
        uri.starts_with("jdt://"),
        "expected a jdt:// virtual document, got {uri}"
    );

    let content = client
        .request("java/classFileContents", serde_json::json!({ "uri": uri }))
        .await
        .expect("java/classFileContents");
    let source = content.as_str().unwrap_or_default();
    assert!(
        source.contains("interface List"),
        "classFileContents should return the JDK source, got: {}",
        &source[..source.len().min(200)]
    );
    println!("[java] classFileContents ok ({} bytes)", source.len());

    let _ = client.shutdown().await;
    std::fs::remove_dir_all(&root).ok();
}
