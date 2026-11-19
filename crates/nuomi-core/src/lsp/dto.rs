//! Semantic DTOs for hover/navigation results (ADR-0032 R2).
//!
//! LSP wire shapes are normalized here so IPC consumers never see unions:
//! hover's `MarkedString | MarkedString[] | MarkupContent` collapses to a
//! `Vec<String>` of Markdown blocks, definition's
//! `Location | Location[] | LocationLink[] | null` to a flat location list,
//! and documentSymbol's two wire shapes (hierarchical DocumentSymbol vs flat
//! SymbolInformation) to one tree type. `source`/`precision` annotate every
//! result with the provider that produced it (the mux fills these).

use serde::Serialize;
use serde_json::Value;

/// Whether a provider's results are exact (LSP, SCIP) or approximate
/// (tree-sitter, text search). UI renders an "approximate" badge for the latter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Precision {
    Precise,
    SearchBased,
}

impl Precision {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Precise => "precise",
            Self::SearchBased => "searchBased",
        }
    }
}

/// 0-based line/UTF-16 position (the fixed UTF-16 position encoding).
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PositionDto {
    pub line: u32,
    pub character: u32,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RangeDto {
    pub start: PositionDto,
    pub end: PositionDto,
}

/// Hover with contents normalized to Markdown blocks (design §7.4):
/// signature code block first, then docs — the frontend renders the list as-is.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HoverDto {
    pub source: String,
    pub precision: Precision,
    pub contents: Vec<String>,
    pub range: Option<RangeDto>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocationDto {
    pub uri: String,
    pub range: RangeDto,
    /// `LocationLink.originSelectionRange` — drives the Ctrl/Cmd hover
    /// underline for the jump origin (absent for plain Locations).
    pub origin_selection_range: Option<RangeDto>,
}

/// Hierarchical document symbol (flat `SymbolInformation` responses are
/// converted into single-node trees, children empty).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DocSymbolDto {
    pub name: String,
    /// LSP SymbolKind number (frontend maps to Monaco glyph).
    pub kind: i64,
    pub range: RangeDto,
    pub selection_range: RangeDto,
    pub detail: Option<String>,
    pub children: Vec<DocSymbolDto>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WsSymbolDto {
    pub name: String,
    pub kind: i64,
    pub location: LocationDto,
    pub container_name: Option<String>,
}

/// Navigation result wrapper: who produced it and how exact it is.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NavResult<T> {
    pub source: String,
    pub precision: Precision,
    pub items: Vec<T>,
}

impl<T> NavResult<T> {
    pub fn new(source: &str, precision: Precision, items: Vec<T>) -> Self {
        Self {
            source: source.to_string(),
            precision,
            items,
        }
    }
}

// ---------- LSP wire parsing ----------

fn parse_position(value: &Value) -> Option<PositionDto> {
    let obj = value.as_object()?;
    let line = obj.get("line")?.as_u64()? as u32;
    let character = obj.get("character")?.as_u64()? as u32;
    Some(PositionDto { line, character })
}

fn parse_range(value: &Value) -> Option<RangeDto> {
    let obj = value.as_object()?;
    Some(RangeDto {
        start: parse_position(obj.get("start")?)?,
        end: parse_position(obj.get("end")?)?,
    })
}

fn parse_location(value: &Value) -> Option<LocationDto> {
    let obj = value.as_object()?;
    let uri = obj.get("uri")?.as_str()?.to_string();
    let range = parse_range(obj.get("range")?)?;
    Some(LocationDto {
        uri,
        range,
        origin_selection_range: None,
    })
}

fn parse_location_link(value: &Value) -> Option<LocationDto> {
    // LSP LocationLink: target* fields; `targetRange` is what the UI jumps to.
    let obj = value.as_object()?;
    let uri = obj.get("targetUri")?.as_str()?.to_string();
    let range = parse_range(obj.get("targetRange")?)?;
    let origin = obj.get("originSelectionRange").and_then(parse_range);
    Some(LocationDto {
        uri,
        range,
        origin_selection_range: origin,
    })
}

/// Normalize a location-bearing LSP response (`Location`, `Location[]`,
/// `LocationLink[]`, mixed arrays, `null`) into a flat list.
pub fn parse_locations(value: &Value) -> Vec<LocationDto> {
    match value {
        Value::Null => Vec::new(),
        Value::Array(items) => items.iter().filter_map(parse_location_entry).collect(),
        other => parse_location_entry(other).into_iter().collect(),
    }
}

fn parse_location_entry(value: &Value) -> Option<LocationDto> {
    if value.get("targetUri").is_some() {
        parse_location_link(value)
    } else {
        parse_location(value)
    }
}

/// Normalize hover contents to Markdown blocks:
/// - `string` → as-is (treated as Markdown)
/// - `{language, value}` (MarkedString) → fenced code block
/// - `{kind: "markdown"|"plaintext", value}` (MarkupContent) → as-is / fenced
/// - any array → concatenation in order
fn marked_string_to_markdown(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Object(obj) => {
            if let Some(lang) = obj.get("language").and_then(Value::as_str) {
                let code = obj.get("value").and_then(Value::as_str).unwrap_or("");
                Some(format!("```{lang}\n{code}\n```"))
            } else {
                let content = obj.get("value").and_then(Value::as_str)?;
                let kind = obj
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("markdown");
                if kind == "plaintext" {
                    Some(format!("```\n{content}\n```"))
                } else {
                    Some(content.to_string())
                }
            }
        }
        _ => None,
    }
}

/// Parse an LSP `textDocument/hover` response into a HoverDto.
/// Returns None for `null` / shape-less responses.
pub fn parse_hover(value: &Value, source: &str, precision: Precision) -> Option<HoverDto> {
    let obj = value.as_object()?;
    let contents_raw = obj.get("contents")?;
    let mut contents = Vec::new();
    match contents_raw {
        Value::Array(items) => {
            for item in items {
                if let Some(block) = marked_string_to_markdown(item) {
                    contents.push(block);
                }
            }
        }
        other => {
            if let Some(block) = marked_string_to_markdown(other) {
                contents.push(block);
            }
        }
    }
    if contents.is_empty() {
        return None;
    }
    let range = obj.get("range").and_then(parse_range);
    Some(HoverDto {
        source: source.to_string(),
        precision,
        contents,
        range,
    })
}

fn parse_doc_symbol_node(value: &Value) -> Option<DocSymbolDto> {
    let obj = value.as_object()?;
    let name = obj.get("name")?.as_str()?.to_string();
    let kind = obj.get("kind").and_then(Value::as_i64).unwrap_or(0);
    if let Some(location) = obj.get("location") {
        // Flat SymbolInformation shape → single-node tree.
        let location = parse_location(location)?;
        return Some(DocSymbolDto {
            name,
            kind,
            range: location.range.clone(),
            selection_range: location.range,
            detail: obj
                .get("containerName")
                .and_then(Value::as_str)
                .map(String::from),
            children: Vec::new(),
        });
    }
    let range = parse_range(obj.get("range")?)?;
    let selection_range = obj
        .get("selectionRange")
        .and_then(parse_range)
        .unwrap_or_else(|| range.clone());
    let children = obj
        .get("children")
        .and_then(Value::as_array)
        .map(|kids| kids.iter().filter_map(parse_doc_symbol_node).collect())
        .unwrap_or_default();
    Some(DocSymbolDto {
        name,
        kind,
        range,
        selection_range,
        detail: obj.get("detail").and_then(Value::as_str).map(String::from),
        children,
    })
}

/// Parse `textDocument/documentSymbol`: hierarchical DocumentSymbol[] or flat
/// SymbolInformation[] — both normalize to the tree shape.
pub fn parse_doc_symbols(value: &Value) -> Vec<DocSymbolDto> {
    match value {
        Value::Array(items) => items.iter().filter_map(parse_doc_symbol_node).collect(),
        _ => Vec::new(),
    }
}

fn parse_ws_symbol(value: &Value) -> Option<WsSymbolDto> {
    let obj = value.as_object()?;
    let name = obj.get("name")?.as_str()?.to_string();
    let kind = obj.get("kind").and_then(Value::as_i64).unwrap_or(0);
    let location = parse_location(obj.get("location")?)?;
    Some(WsSymbolDto {
        name,
        kind,
        location,
        container_name: obj
            .get("containerName")
            .and_then(Value::as_str)
            .map(String::from),
    })
}

/// One callable item in a call hierarchy (LSP CallHierarchyItem).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CallHierarchyItemDto {
    pub name: String,
    pub kind: i64,
    pub detail: Option<String>,
    pub uri: String,
    pub range: RangeDto,
    pub selection_range: RangeDto,
}

/// `callHierarchy/incomingCalls` entry: a caller item + the call sites inside
/// it (the caller's `selectionRange` is where the caller itself is defined).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IncomingCallDto {
    pub item: CallHierarchyItemDto,
    pub from_ranges: Vec<RangeDto>,
}

/// `callHierarchy/outgoingCalls` entry: a callee item + the call sites in the
/// prepared item.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OutgoingCallDto {
    pub item: CallHierarchyItemDto,
    pub from_ranges: Vec<RangeDto>,
}

fn parse_call_hierarchy_item(value: &Value) -> Option<CallHierarchyItemDto> {
    let obj = value.as_object()?;
    let name = obj.get("name")?.as_str()?.to_string();
    let kind = obj.get("kind").and_then(Value::as_i64).unwrap_or(0);
    let uri = obj.get("uri")?.as_str()?.to_string();
    Some(CallHierarchyItemDto {
        name,
        kind,
        detail: obj.get("detail").and_then(Value::as_str).map(String::from),
        uri,
        range: parse_range(obj.get("range")?)?,
        selection_range: match obj.get("selectionRange").and_then(parse_range) {
            Some(r) => r,
            None => parse_range(obj.get("range")?)?,
        },
    })
}

fn parse_call_direction(
    value: &Value,
    field: &str,
) -> Option<(CallHierarchyItemDto, Vec<RangeDto>)> {
    let obj = value.as_object()?;
    let item = parse_call_hierarchy_item(obj.get(field)?)?;
    let from_ranges = obj
        .get("fromRanges")
        .and_then(Value::as_array)
        .map(|rs| rs.iter().filter_map(parse_range).collect())
        .unwrap_or_default();
    Some((item, from_ranges))
}

/// Parse `textDocument/prepareCallHierarchy` (item[] or null).
pub fn parse_call_hierarchy_items(value: &Value) -> Vec<CallHierarchyItemDto> {
    match value {
        Value::Array(items) => items.iter().filter_map(parse_call_hierarchy_item).collect(),
        _ => Vec::new(),
    }
}

/// Parse `callHierarchy/incomingCalls` (entry[] or null).
pub fn parse_incoming_calls(value: &Value) -> Vec<IncomingCallDto> {
    match value {
        Value::Array(items) => items
            .iter()
            .filter_map(|v| {
                parse_call_direction(v, "from")
                    .map(|(item, from_ranges)| IncomingCallDto { item, from_ranges })
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Parse `callHierarchy/outgoingCalls` (entry[] or null).
pub fn parse_outgoing_calls(value: &Value) -> Vec<OutgoingCallDto> {
    match value {
        Value::Array(items) => items
            .iter()
            .filter_map(|v| {
                parse_call_direction(v, "to")
                    .map(|(item, from_ranges)| OutgoingCallDto { item, from_ranges })
            })
            .collect(),
        _ => Vec::new(),
    }
}

// --- Type hierarchy (ADR-0032 R4-12) ------------------------------------------
//
// LSP TypeHierarchyItem is wire-identical to CallHierarchyItem (same fields,
// same camelCase) — the DTO reuses the Call shape as a type alias so the
// parse functions and provider signatures stay symmetric without duplication.

/// One type item in a type hierarchy (LSP TypeHierarchyItem — wire-identical
/// to CallHierarchyItem).
pub type TypeHierarchyItemDto = CallHierarchyItemDto;

/// Parse `textDocument/prepareTypeHierarchy` (item[] or null).
pub fn parse_type_hierarchy_items(value: &Value) -> Vec<TypeHierarchyItemDto> {
    parse_call_hierarchy_items(value)
}

/// Parse `typeHierarchy/supertypes` (item[] or null — the LSP direction
/// responses are flat item lists, unlike call hierarchy's wrapped entries).
pub fn parse_supertypes(value: &Value) -> Vec<TypeHierarchyItemDto> {
    match value {
        Value::Array(items) => items.iter().filter_map(parse_call_hierarchy_item).collect(),
        _ => Vec::new(),
    }
}

/// Parse `typeHierarchy/subtypes` (item[] or null).
pub fn parse_subtypes(value: &Value) -> Vec<TypeHierarchyItemDto> {
    parse_supertypes(value)
}

/// Parse `workspace/symbol` responses (SymbolInformation[]).
pub fn parse_workspace_symbols(value: &Value) -> Vec<WsSymbolDto> {
    match value {
        Value::Array(items) => items.iter().filter_map(parse_ws_symbol).collect(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SRC: &str = "lsp";
    const P: Precision = Precision::Precise;

    #[test]
    fn hover_string_content() {
        let v = json!({"contents": "plain doc"});
        let h = parse_hover(&v, SRC, P).unwrap();
        assert_eq!(h.contents, vec!["plain doc"]);
        assert_eq!(h.source, "lsp");
        assert_eq!(h.precision, Precision::Precise);
        assert!(h.range.is_none());
    }

    #[test]
    fn hover_marked_string_array_with_language() {
        let v = json!({
            "contents": [
                {"language": "rust", "value": "fn foo()"},
                "doc text"
            ],
            "range": {"start": {"line": 1, "character": 2}, "end": {"line": 1, "character": 5}}
        });
        let h = parse_hover(&v, SRC, P).unwrap();
        assert_eq!(h.contents, vec!["```rust\nfn foo()\n```", "doc text"]);
        let r = h.range.unwrap();
        assert_eq!(r.start.line, 1);
        assert_eq!(r.end.character, 5);
    }

    #[test]
    fn hover_markup_content_plaintext_fenced() {
        let v = json!({"contents": {"kind": "plaintext", "value": "line1\nline2"}});
        let h = parse_hover(&v, SRC, P).unwrap();
        assert_eq!(h.contents, vec!["```\nline1\nline2\n```"]);
    }

    #[test]
    fn hover_markup_content_markdown_as_is() {
        let v = json!({"contents": {"kind": "markdown", "value": "**bold**"}});
        let h = parse_hover(&v, SRC, P).unwrap();
        assert_eq!(h.contents, vec!["**bold**"]);
    }

    #[test]
    fn hover_null_and_empty_are_none() {
        assert!(parse_hover(&Value::Null, SRC, P).is_none());
        assert!(parse_hover(&json!({"contents": []}), SRC, P).is_none());
    }

    #[test]
    fn locations_single_array_and_null() {
        let loc = json!({"uri": "file:///C:/a.rs", "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}}});
        let single = parse_locations(&loc);
        assert_eq!(single.len(), 1);
        let arr = parse_locations(&json!([loc.clone(), loc.clone()]));
        assert_eq!(arr.len(), 2);
        assert!(parse_locations(&Value::Null).is_empty());
    }

    #[test]
    fn locations_link_shape_maps_target_fields() {
        let link = json!({
            "originSelectionRange": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 3}},
            "targetUri": "file:///C:/b.rs",
            "targetRange": {"start": {"line": 7, "character": 4}, "end": {"line": 7, "character": 10}},
            "targetSelectionRange": {"start": {"line": 7, "character": 4}, "end": {"line": 7, "character": 7}}
        });
        let locs = parse_locations(&json!([link]));
        let l = &locs[0];
        assert_eq!(l.uri, "file:///C:/b.rs");
        assert_eq!(l.range.start.line, 7);
        let origin = l.origin_selection_range.as_ref().unwrap();
        assert_eq!(origin.end.character, 3);
    }

    #[test]
    fn doc_symbols_hierarchical_tree() {
        let v = json!([{
            "name": "mod a",
            "kind": 2,
            "range": {"start": {"line": 0, "character": 0}, "end": {"line": 10, "character": 0}},
            "selectionRange": {"start": {"line": 0, "character": 4}, "end": {"line": 0, "character": 5}},
            "children": [{
                "name": "fn b",
                "kind": 12,
                "range": {"start": {"line": 2, "character": 0}, "end": {"line": 3, "character": 0}},
                "selectionRange": {"start": {"line": 2, "character": 3}, "end": {"line": 2, "character": 4}}
            }]
        }]);
        let syms = parse_doc_symbols(&v);
        assert_eq!(syms.len(), 1);
        assert_eq!(syms[0].name, "mod a");
        assert_eq!(syms[0].children.len(), 1);
        assert_eq!(syms[0].children[0].kind, 12);
        assert_eq!(syms[0].selection_range.start.character, 4);
    }

    #[test]
    fn doc_symbols_flat_symbol_information_to_tree() {
        let v = json!([{
            "name": "fn c",
            "kind": 12,
            "location": {"uri": "file:///C:/a.rs", "range": {"start": {"line": 3, "character": 0}, "end": {"line": 4, "character": 0}}},
            "containerName": "mod a"
        }]);
        let syms = parse_doc_symbols(&v);
        assert_eq!(syms.len(), 1);
        assert_eq!(syms[0].name, "fn c");
        assert!(syms[0].children.is_empty());
        assert_eq!(syms[0].detail.as_deref(), Some("mod a"));
        assert_eq!(syms[0].range.start.line, 3);
    }

    #[test]
    fn workspace_symbols_parse() {
        let v = json!([{
            "name": "Foo",
            "kind": 5,
            "location": {"uri": "file:///C:/a.rs", "range": {"start": {"line": 0, "character": 0}, "end": {"line": 1, "character": 0}}},
            "containerName": "mod"
        }]);
        let syms = parse_workspace_symbols(&v);
        assert_eq!(syms.len(), 1);
        assert_eq!(syms[0].name, "Foo");
        assert_eq!(syms[0].container_name.as_deref(), Some("mod"));
        assert!(parse_workspace_symbols(&Value::Null).is_empty());
    }

    #[test]
    fn precision_camel_case_serialization() {
        let result = NavResult::new("lsp", Precision::Precise, vec![1u32]);
        let s = serde_json::to_string(&result).unwrap();
        assert!(s.contains("\"precision\":\"precise\""));
        assert!(s.contains("\"source\":\"lsp\""));
        let approx = NavResult::new("treesitter", Precision::SearchBased, vec![1u32]);
        let s = serde_json::to_string(&approx).unwrap();
        assert!(s.contains("\"precision\":\"searchBased\""));
    }
}
