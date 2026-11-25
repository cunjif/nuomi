//! tree-sitter fallback provider plumbing (ADR-0032 R4-5).
//!
//! Six built-in grammars (TS/JS via one crate, Python, Rust, Go, Java) power
//! two approximate capabilities that need no running server and no index:
//! - a file outline (document symbols) for languages where neither LSP nor a
//!   SCIP index is available,
//! - a same-file "go to definition" (find the named definition covering the
//!   cursor's identifier, then locate the same name's definition span).
//!
//! Everything here is `precision: searchBased` by construction — tree-sitter
//! has no scope analysis — and the mux consumers treat it as the last rung of
//! the fallback ladder. Queries are deliberately small per-language captures
//! (classes/functions/methods), not the full tags.scm ecosystems.

use std::collections::HashMap;
use std::sync::LazyLock;

use tree_sitter::{Language, Parser, Query, QueryCursor, StreamingIterator as _, Tree};

use super::dto::{DocSymbolDto, HoverDto, LocationDto, Precision, RangeDto, WsSymbolDto};

/// A supported grammar binding: language constructor + the outline query.
struct Grammar {
    language: Language,
    outline_query: &'static str,
}

/// Capture-name → LSP SymbolKind number (frontend maps to glyphs).
fn kind_of(capture: &str) -> i64 {
    match capture {
        "fn" => 12,        // function
        "method" => 6,     // method
        "class" => 5,      // class
        "struct" => 23,    // struct
        "interface" => 11, // interface
        "enum" => 10,      // enum
        _ => 1,            // file placeholder for unexpected captures
    }
}

const RUST_QUERY: &str = r#"
(function_item name: (identifier) @fn)
(struct_item name: (type_identifier) @struct)
(enum_item name: (type_identifier) @enum)
(impl_item type: (type_identifier) @class)
(trait_item name: (type_identifier) @interface)
"#;

const PYTHON_QUERY: &str = r#"
(function_definition name: (identifier) @fn)
(class_definition name: (identifier) @class)
"#;

const TYPESCRIPT_QUERY: &str = r#"
(function_declaration name: (identifier) @fn)
(method_definition name: (property_identifier) @method)
(class_declaration name: (type_identifier) @class)
(lexical_declaration (variable_declarator name: (identifier) @fn value: (arrow_function)))
"#;

const GO_QUERY: &str = r#"
(function_declaration name: (identifier) @fn)
(method_declaration name: (field_identifier) @method)
(type_declaration (type_spec name: (type_identifier) @struct type: (struct_type)))
(type_declaration (type_spec name: (type_identifier) @interface type: (interface_type)))
"#;

const JAVA_QUERY: &str = r#"
(method_declaration name: (identifier) @method)
(class_declaration name: (identifier) @class)
(interface_declaration name: (identifier) @interface)
(enum_declaration name: (identifier) @enum)
"#;

/// Lazy grammar table: language id → compiled query. Queries compile once;
/// parsers are cheap to build per call (a parse is milliseconds).
static GRAMMARS: LazyLock<HashMap<&'static str, Grammar>> = LazyLock::new(|| {
    let mut m: HashMap<&'static str, Grammar> = HashMap::new();
    fn put(
        m: &mut HashMap<&'static str, Grammar>,
        lang: &'static str,
        lang_fn: impl Into<Language>,
        q: &'static str,
    ) {
        let language: Language = lang_fn.into();
        match Query::new(&language, q) {
            Ok(_) => {
                m.insert(
                    lang,
                    Grammar {
                        language,
                        outline_query: q,
                    },
                );
            }
            Err(e) => {
                // A broken query must not take down the provider — the
                // language simply gets no tree-sitter fallback.
                tracing::warn!(target: "nuomi::lsp::treesitter", "query compile failed for {lang}: {e}");
            }
        }
    }
    let mut put = |lang, lang_fn, q| put(&mut m, lang, lang_fn, q);
    put(
        "typescript",
        tree_sitter_typescript::LANGUAGE_TYPESCRIPT,
        TYPESCRIPT_QUERY,
    );
    put(
        "javascript",
        tree_sitter_typescript::LANGUAGE_TYPESCRIPT,
        TYPESCRIPT_QUERY,
    );
    put("python", tree_sitter_python::LANGUAGE, PYTHON_QUERY);
    put("rust", tree_sitter_rust::LANGUAGE, RUST_QUERY);
    put("go", tree_sitter_go::LANGUAGE, GO_QUERY);
    put("java", tree_sitter_java::LANGUAGE, JAVA_QUERY);
    m
});

/// Languages with a tree-sitter fallback grammar.
pub fn supported_languages() -> Vec<&'static str> {
    let mut langs: Vec<&'static str> = GRAMMARS.keys().copied().collect();
    langs.sort_unstable();
    langs
}

fn parse(language: &str, source: &str) -> Option<Tree> {
    let grammar = GRAMMARS.get(language)?;
    let mut parser = Parser::new();
    parser.set_language(&grammar.language).ok()?;
    parser.parse(source, None)
}

fn point_to_pos(p: tree_sitter::Point) -> super::dto::PositionDto {
    super::dto::PositionDto {
        line: p.row as u32,
        character: p.column as u32,
    }
}

/// Extract the outline (flat symbol list) for a source string. Positions are
/// tree-sitter byte columns — ASCII-accurate, approximate for wide characters,
/// which the `searchBased` precision annotation already covers.
pub fn outline(language: &str, source: &str) -> Vec<DocSymbolDto> {
    let Some(grammar) = GRAMMARS.get(language) else {
        return Vec::new();
    };
    let Some(tree) = parse(language, source) else {
        return Vec::new();
    };
    let Ok(query) = Query::new(&grammar.language, grammar.outline_query) else {
        return Vec::new();
    };
    let mut cursor = QueryCursor::new();
    let names = query.capture_names();
    let mut out = Vec::new();
    let mut matches = cursor.matches(&query, tree.root_node(), source.as_bytes());
    while let Some(m) = matches.next() {
        for cap in m.captures {
            let Some(name) = names.get(cap.index as usize) else {
                continue;
            };
            if *name == "kind" {
                continue;
            }
            let node = cap.node;
            let label = node.utf8_text(source.as_bytes()).unwrap_or("").to_string();
            if label.is_empty() {
                continue;
            }
            let parent = node.parent();
            out.push(DocSymbolDto {
                name: label,
                kind: kind_of(name),
                range: RangeDto {
                    start: point_to_pos(
                        parent
                            .map(|p| p.start_position())
                            .unwrap_or(node.start_position()),
                    ),
                    end: point_to_pos(
                        parent
                            .map(|p| p.end_position())
                            .unwrap_or(node.end_position()),
                    ),
                },
                selection_range: RangeDto {
                    start: point_to_pos(node.start_position()),
                    end: point_to_pos(node.end_position()),
                },
                detail: None,
                children: Vec::new(),
            });
        }
    }
    out.sort_by_key(|s| (s.range.start.line, s.range.start.character));
    out
}

/// Same-file approximate definition: return the span of the definition whose
/// name covers or best matches the identifier at the cursor. Two-step: find
/// the identifier text at the cursor (a capture whose name-node covers the
/// position, else the word under the cursor), then locate the same-text
/// definition capture.
pub fn definition_in_file(
    language: &str,
    source: &str,
    line: u32,
    character: u32,
) -> Option<RangeDto> {
    let symbols = outline(language, source);
    // The identifier text under the cursor: any symbol whose selectionRange
    // covers the position, else fall back to the raw word scan.
    let mut ident: Option<String> = None;
    for sym in &symbols {
        let sel = &sym.selection_range;
        let covers = (line, character) >= (sel.start.line, sel.start.character)
            && (line, character) <= (sel.end.line, sel.end.character);
        if covers {
            ident = Some(sym.name.clone());
            break;
        }
    }
    let ident = ident.or_else(|| word_at(source, line, character))?;

    // First same-name definition *after* the cursor, then any (wraps to top).
    let after = symbols.iter().find(|s| {
        s.name == ident && (s.range.start.line, s.range.start.character) >= (line, character)
    });
    let any = symbols.iter().find(|s| s.name == ident);
    after.or(any).map(|s| s.selection_range.clone())
}

/// Byte-column word scan fallback (ASCII words; approximate by contract).
fn word_at(source: &str, line: u32, character: u32) -> Option<String> {
    let line_text = source.lines().nth(line as usize)?;
    let bytes = line_text.as_bytes();
    let mut col = character as usize;
    if col >= bytes.len() {
        col = bytes.len().saturating_sub(1);
    }
    if !bytes
        .get(col)
        .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
    {
        return None;
    }
    let start = bytes[..col]
        .iter()
        .rposition(|b| !(b.is_ascii_alphanumeric() || *b == b'_'))
        .map(|i| i + 1)
        .unwrap_or(0);
    let end = bytes[col..]
        .iter()
        .position(|b| !(b.is_ascii_alphanumeric() || *b == b'_'))
        .map(|i| col + i)
        .unwrap_or(bytes.len());
    Some(line_text[start..end].to_string())
}

// --- LanguageProvider integration (ADR-0032 R4-5c) ----------------------------

use std::sync::Arc;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use super::provider::{LanguageProvider, NavRequest, WsSymbolRequest};
use super::LspError;

/// The tree-sitter fallback provider for one language. Holds the manager's
/// DocStore so symbol extraction reads the synchronized text mirror (queries
/// arrive with the seq already applied — the shell guarantees it before the
/// provider runs).
pub struct TreeSitterProvider {
    language: String,
    docs: Arc<tokio::sync::Mutex<super::docstore::DocStore>>,
}

impl TreeSitterProvider {
    /// Per-language provider; cheap to build (two string/arc clones).
    pub fn new(language: &str, docs: Arc<tokio::sync::Mutex<super::docstore::DocStore>>) -> Self {
        Self {
            language: language.to_string(),
            docs,
        }
    }

    async fn source(&self, uri: &str) -> Option<String> {
        self.docs.lock().await.text(uri)
    }
}

#[async_trait]
impl LanguageProvider for TreeSitterProvider {
    fn id(&self) -> &str {
        "treesitter"
    }

    fn priority(&self) -> i32 {
        // The bottom rung: below SCIP (150) and LSP (100). First non-empty /
        // union / main-source strategies only reach it when nothing better.
        50
    }

    fn precision(&self) -> Precision {
        Precision::SearchBased
    }

    fn supports(&self) -> bool {
        GRAMMARS.contains_key(self.language.as_str())
    }

    async fn hover(
        &self,
        _req: &NavRequest,
        _token: &CancellationToken,
    ) -> Result<Option<HoverDto>, LspError> {
        // No hover content — LSP/index answer.
        Ok(None)
    }

    async fn definition(
        &self,
        req: &NavRequest,
        _token: &CancellationToken,
    ) -> Result<Vec<LocationDto>, LspError> {
        let Some(source) = self.source(&req.uri).await else {
            return Ok(Vec::new());
        };
        Ok(self
            .definition_in_file(&source, req.line, req.character)
            .into_iter()
            .map(|range| LocationDto {
                uri: req.uri.clone(),
                range,
                origin_selection_range: None,
            })
            .collect())
    }

    async fn type_definition(
        &self,
        _req: &NavRequest,
        _token: &CancellationToken,
    ) -> Result<Vec<LocationDto>, LspError> {
        Ok(Vec::new())
    }

    async fn declaration(
        &self,
        _req: &NavRequest,
        _token: &CancellationToken,
    ) -> Result<Vec<LocationDto>, LspError> {
        Ok(Vec::new())
    }

    async fn implementation(
        &self,
        _req: &NavRequest,
        _token: &CancellationToken,
    ) -> Result<Vec<LocationDto>, LspError> {
        Ok(Vec::new())
    }

    async fn references(
        &self,
        _req: &NavRequest,
        _token: &CancellationToken,
    ) -> Result<Vec<LocationDto>, LspError> {
        // Same-file reference extraction needs scope analysis tree-sitter
        // does not have — grep-based references (local index) cover it.
        Ok(Vec::new())
    }

    async fn document_symbols(
        &self,
        req: &NavRequest,
        _token: &CancellationToken,
    ) -> Result<Vec<DocSymbolDto>, LspError> {
        let Some(source) = self.source(&req.uri).await else {
            return Ok(Vec::new());
        };
        Ok(outline(&self.language, &source))
    }

    async fn workspace_symbols(
        &self,
        _req: &WsSymbolRequest,
        _token: &CancellationToken,
    ) -> Result<Vec<WsSymbolDto>, LspError> {
        Ok(Vec::new())
    }

    async fn prepare_call_hierarchy(
        &self,
        _req: &super::provider::NavRequest,
        _token: &tokio_util::sync::CancellationToken,
    ) -> Result<Vec<super::dto::CallHierarchyItemDto>, LspError> {
        Ok(Vec::new())
    }

    async fn incoming_calls(
        &self,
        _item: &super::dto::CallHierarchyItemDto,
        _token: &tokio_util::sync::CancellationToken,
    ) -> Result<Vec<super::dto::IncomingCallDto>, LspError> {
        Ok(Vec::new())
    }

    async fn outgoing_calls(
        &self,
        _item: &super::dto::CallHierarchyItemDto,
        _token: &tokio_util::sync::CancellationToken,
    ) -> Result<Vec<super::dto::OutgoingCallDto>, LspError> {
        Ok(Vec::new())
    }

    async fn prepare_type_hierarchy(
        &self,
        _req: &super::provider::NavRequest,
        _token: &tokio_util::sync::CancellationToken,
    ) -> Result<Vec<super::dto::TypeHierarchyItemDto>, LspError> {
        Ok(Vec::new())
    }

    async fn supertypes(
        &self,
        _item: &super::dto::TypeHierarchyItemDto,
        _token: &tokio_util::sync::CancellationToken,
    ) -> Result<Vec<super::dto::TypeHierarchyItemDto>, LspError> {
        Ok(Vec::new())
    }

    async fn subtypes(
        &self,
        _item: &super::dto::TypeHierarchyItemDto,
        _token: &tokio_util::sync::CancellationToken,
    ) -> Result<Vec<super::dto::TypeHierarchyItemDto>, LspError> {
        Ok(Vec::new())
    }
}

impl TreeSitterProvider {
    /// Same-file definition as a DTO range (split out for unit testing).
    fn definition_in_file(&self, source: &str, line: u32, character: u32) -> Option<RangeDto> {
        definition_in_file(&self.language, source, line, character)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn six_languages_supported() {
        let langs = supported_languages();
        for lang in ["typescript", "javascript", "python", "rust", "go", "java"] {
            assert!(langs.contains(&lang), "{lang} missing");
        }
        assert_eq!(langs.len(), 6);
    }

    #[test]
    fn rust_outline_captures_kinds() {
        let src =
            "struct Foo {\n    a: u32,\n}\n\nfn bar(x: u32) -> u32 {\n    x\n}\n\ntrait T {}\n";
        let syms = outline("rust", src);
        let names: Vec<(&str, i64)> = syms.iter().map(|s| (s.name.as_str(), s.kind)).collect();
        assert!(names.contains(&("Foo", 23)), "struct Foo: {names:?}");
        assert!(names.contains(&("bar", 12)), "fn bar: {names:?}");
        assert!(names.contains(&("T", 11)), "trait T: {names:?}");
        // First symbol starts at line 0.
        assert_eq!(syms.first().unwrap().range.start.line, 0);
    }

    #[test]
    fn python_outline_captures_class_and_function() {
        let src = "class Greeter:\n    def greet(self):\n        pass\n\ndef main():\n    pass\n";
        let syms = outline("python", src);
        let names: Vec<(&str, i64)> = syms.iter().map(|s| (s.name.as_str(), s.kind)).collect();
        assert!(names.contains(&("Greeter", 5)));
        assert!(names.contains(&("greet", 12)));
        assert!(names.contains(&("main", 12)));
    }

    #[test]
    fn typescript_outline_captures_method_and_class() {
        let src = "class A {\n  run(): void {}\n}\n\nfunction top() {}\nconst fn = () => 1;\n";
        let syms = outline("typescript", src);
        let names: Vec<(&str, i64)> = syms.iter().map(|s| (s.name.as_str(), s.kind)).collect();
        assert!(names.contains(&("A", 5)));
        assert!(names.contains(&("run", 6)));
        assert!(names.contains(&("top", 12)));
        assert!(names.contains(&("fn", 12)), "arrow fn: {names:?}");
    }

    #[test]
    fn java_outline_captures_class_and_method() {
        let src = "class Main {\n  void run() {}\n}\n\ninterface I {}\n";
        let syms = outline("java", src);
        let names: Vec<(&str, i64)> = syms.iter().map(|s| (s.name.as_str(), s.kind)).collect();
        assert!(names.contains(&("Main", 5)));
        assert!(names.contains(&("run", 6)));
        assert!(names.contains(&("I", 11)));
    }

    #[test]
    fn go_outline_captures_function_and_struct() {
        let src = "package m\n\nfunc Run() {}\n\ntype S struct {}\n\ntype I interface {}\n";
        let syms = outline("go", src);
        let names: Vec<(&str, i64)> = syms.iter().map(|s| (s.name.as_str(), s.kind)).collect();
        assert!(names.contains(&("Run", 12)));
        assert!(names.contains(&("S", 23)));
        assert!(names.contains(&("I", 11)));
    }

    #[test]
    fn unsupported_language_returns_empty() {
        assert!(outline("brainfuck", "++++").is_empty());
        assert!(definition_in_file("brainfuck", "++++", 0, 0).is_none());
    }

    #[test]
    fn definition_in_file_finds_same_name() {
        let src = "fn first() {}\n\nfn main() {\n    second();\n}\n\nfn second() {}\n";
        // Cursor on `second` call (line 3): definition lands on line 6.
        let def = definition_in_file("rust", src, 3, 5).unwrap();
        assert_eq!(def.start.line, 6);
        // Cursor on the definition itself → stays there (after-or-any).
        let def = definition_in_file("rust", src, 0, 4).unwrap();
        assert_eq!(def.start.line, 0);
    }

    #[test]
    fn definition_falls_back_to_word_scan() {
        // The call site is not a definition capture — ident comes from the
        // word scan, then resolves to the same-name definition above.
        let src = "fn compute() {}\n\ncompute();\n";
        let def = definition_in_file("rust", src, 2, 2).unwrap();
        assert_eq!(def.start.line, 0);
        // A keyword under the cursor scans to "fn" — no definition named "fn"
        // exists, so None (not a panic).
        assert!(definition_in_file("rust", "fn compute() {}\n", 0, 0).is_none());
    }
}
