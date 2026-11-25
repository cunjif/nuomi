//! Provider multiplexer (ADR-0032 R2, design doc §4).
//!
//! Composes the registered `LanguageProvider`s per request type:
//! - hover: ask every supporting provider, merge results (dedup contents),
//!   higher priority first — a single slow provider cannot starve the others
//! - definition/typeDefinition/implementation: take the first non-empty result
//!   in priority order (exact sources beat approximations)
//! - references / workspace symbols: union, dedup by uri+range
//! - documentSymbol: highest-priority provider wins; fall through to the next
//!   one only when it yields nothing (main-source semantics)
//!
//! v1 ships with the `LspProvider` only, but the composition semantics are
//! final — SCIP / tree-sitter providers plug in during R4 with zero mux churn.

use std::collections::HashSet;
use std::sync::Arc;

use super::dto::{DocSymbolDto, HoverDto, LocationDto, NavResult, Precision, WsSymbolDto};
use super::provider::{LanguageProvider, NavRequest, WsSymbolRequest};
use super::LspError;
use tokio_util::sync::CancellationToken;

/// Providers ordered by priority descending (stable within equal priority).
fn sorted(providers: &[Arc<dyn LanguageProvider>]) -> Vec<Arc<dyn LanguageProvider>> {
    let mut list: Vec<Arc<dyn LanguageProvider>> = providers.to_vec();
    list.sort_by_key(|p| std::cmp::Reverse(p.priority()));
    list
}

fn supporting(list: &[Arc<dyn LanguageProvider>]) -> Vec<&Arc<dyn LanguageProvider>> {
    list.iter().filter(|p| p.supports()).collect()
}

fn location_key(loc: &LocationDto) -> (String, u32, u32, u32, u32) {
    (
        loc.uri.clone(),
        loc.range.start.line,
        loc.range.start.character,
        loc.range.end.line,
        loc.range.end.character,
    )
}

/// Merge hover results from all providers: dedup identical content blocks,
/// keep provider order (priority descending), annotate each result with its
/// source. Returns one DTO per provider that answered — the frontend groups
/// them by `source`.
pub async fn hover_all(
    providers: &[Arc<dyn LanguageProvider>],
    req: &NavRequest,
    token: &CancellationToken,
) -> Vec<HoverDto> {
    let list = sorted(providers);
    let mut futs = Vec::new();
    for p in supporting(&list) {
        let p = Arc::clone(p);
        let req = req.clone();
        let token = token.clone();
        futs.push(tokio::spawn(async move {
            (
                Arc::clone(&p) as Arc<dyn LanguageProvider>,
                p.hover(&req, &token).await,
            )
        }));
    }
    let mut out = Vec::new();
    for fut in futs {
        match fut.await {
            Ok((p, Ok(Some(hover)))) => {
                let mut hover = hover;
                // Dedup identical content blocks within one provider's answer
                // (servers occasionally repeat signature + doc).
                let mut seen: HashSet<String> = HashSet::new();
                hover.contents.retain(|c| seen.insert(c.clone()));
                hover.source = p.id().to_string();
                hover.precision = p.precision();
                out.push(hover);
            }
            Ok((p, Ok(None))) => {
                // Provider answered with nothing — surface an empty marker so
                // the UI can group "lsp: no hover" vs "index: guess" cleanly.
                out.push(HoverDto {
                    source: p.id().to_string(),
                    precision: p.precision(),
                    contents: Vec::new(),
                    range: None,
                });
            }
            Ok((_, Err(e))) => {
                tracing::debug!(target: "nuomi::lsp::mux", "hover provider error: {e}");
            }
            Err(join_err) => {
                tracing::debug!(target: "nuomi::lsp::mux", "hover task panicked: {join_err}");
            }
        }
    }
    out
}

/// First non-empty result in priority order.
pub async fn first_non_empty_locations(
    providers: &[Arc<dyn LanguageProvider>],
    req: &NavRequest,
    kind: LocationKind,
    token: &CancellationToken,
) -> Result<Option<NavResult<LocationDto>>, LspError> {
    let list = sorted(providers);
    for p in supporting(&list) {
        let result = match kind {
            LocationKind::Definition => p.definition(req, token).await,
            LocationKind::Declaration => p.declaration(req, token).await,
            LocationKind::TypeDefinition => p.type_definition(req, token).await,
            LocationKind::Implementation => p.implementation(req, token).await,
        };
        match result {
            Ok(items) if !items.is_empty() => {
                return Ok(Some(NavResult::new(p.id(), p.precision(), items)));
            }
            Ok(_) => continue,
            Err(e) => {
                tracing::debug!(target: "nuomi::lsp::mux", "{kind:?} provider {} failed: {e}", p.id());
            }
        }
    }
    Ok(None)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocationKind {
    Definition,
    Declaration,
    TypeDefinition,
    Implementation,
}

/// Union of references across providers, deduped by uri+range, exact sources
/// first.
pub async fn references_union(
    providers: &[Arc<dyn LanguageProvider>],
    req: &NavRequest,
    token: &CancellationToken,
) -> NavResult<LocationDto> {
    let list = sorted(providers);
    let mut items: Vec<LocationDto> = Vec::new();
    let mut seen: HashSet<(String, u32, u32, u32, u32)> = HashSet::new();
    let mut primary = ("lsp", Precision::Precise);
    let mut first = true;
    for p in supporting(&list) {
        match p.references(req, token).await {
            Ok(batch) => {
                if first {
                    primary = (p.id(), p.precision());
                    first = false;
                }
                for loc in batch {
                    let key = location_key(&loc);
                    if seen.insert(key) {
                        items.push(loc);
                    }
                }
            }
            Err(e) => {
                tracing::debug!(target: "nuomi::lsp::mux", "references provider {} failed: {e}", p.id());
            }
        }
    }
    NavResult::new(primary.0, primary.1, items)
}

/// Streaming references (ADR-0032 R4-3e): each provider's result is pushed
/// as its own batch (priority order) with cross-batch dedup, so a slow
/// provider never delays an earlier one's results on the wire. Returns the
/// total number of deduped locations emitted.
pub async fn references_streaming(
    providers: &[Arc<dyn LanguageProvider>],
    req: &NavRequest,
    token: &CancellationToken,
    mut on_batch: impl FnMut(&str, Precision, Vec<LocationDto>) + Send,
) -> usize {
    let list = sorted(providers);
    let mut seen: HashSet<(String, u32, u32, u32, u32)> = HashSet::new();
    let mut total = 0usize;
    for p in supporting(&list) {
        if token.is_cancelled() {
            break;
        }
        match p.references(req, token).await {
            Ok(batch) => {
                let fresh: Vec<LocationDto> = batch
                    .into_iter()
                    .filter(|loc| seen.insert(location_key(loc)))
                    .collect();
                if !fresh.is_empty() {
                    total += fresh.len();
                    on_batch(p.id(), p.precision(), fresh);
                }
            }
            Err(e) => {
                tracing::debug!(target: "nuomi::lsp::mux", "references provider {} failed: {e}", p.id());
            }
        }
    }
    total
}

/// Union of workspace symbols across providers, deduped by name+uri+range.
pub async fn workspace_symbols_union(
    providers: &[Arc<dyn LanguageProvider>],
    req: &WsSymbolRequest,
    token: &CancellationToken,
) -> NavResult<WsSymbolDto> {
    let list = sorted(providers);
    let mut items: Vec<WsSymbolDto> = Vec::new();
    let mut seen: HashSet<(String, String, u32, u32)> = HashSet::new();
    let mut primary = ("lsp", Precision::Precise);
    let mut first = true;
    for p in supporting(&list) {
        match p.workspace_symbols(req, token).await {
            Ok(batch) => {
                if first {
                    primary = (p.id(), p.precision());
                    first = false;
                }
                for sym in batch {
                    let key = (
                        sym.name.clone(),
                        sym.location.uri.clone(),
                        sym.location.range.start.line,
                        sym.location.range.start.character,
                    );
                    if seen.insert(key) {
                        items.push(sym);
                    }
                }
            }
            Err(e) => {
                tracing::debug!(target: "nuomi::lsp::mux", "workspace symbols provider {} failed: {e}", p.id());
            }
        }
    }
    NavResult::new(primary.0, primary.1, items)
}

/// Main-source semantics: highest-priority supporting provider wins; fall
/// through to the next one only when it yields an empty list.
pub async fn document_symbols_main(
    providers: &[Arc<dyn LanguageProvider>],
    req: &NavRequest,
    token: &CancellationToken,
) -> NavResult<DocSymbolDto> {
    let list = sorted(providers);
    for p in supporting(&list) {
        match p.document_symbols(req, token).await {
            Ok(items) if !items.is_empty() => {
                return NavResult::new(p.id(), p.precision(), items);
            }
            Ok(_) => continue,
            Err(e) => {
                tracing::debug!(target: "nuomi::lsp::mux", "document symbols provider {} failed: {e}", p.id());
            }
        }
    }
    NavResult::new("lsp", Precision::Precise, Vec::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio_util::sync::CancellationToken;

    /// Fake provider with configurable answers; records call counts.
    struct FakeProvider {
        id: String,
        priority: i32,
        precision: Precision,
        ready: bool,
        hover: Option<Vec<String>>,
        locations: Vec<LocationDto>,
        symbols: Vec<DocSymbolDto>,
        ws_symbols: Vec<WsSymbolDto>,
        hover_calls: AtomicUsize,
    }

    impl FakeProvider {
        fn loc(uri: &str, line: u32) -> LocationDto {
            LocationDto {
                uri: uri.to_string(),
                range: super::super::dto::RangeDto {
                    start: super::super::dto::PositionDto { line, character: 0 },
                    end: super::super::dto::PositionDto { line, character: 3 },
                },
                origin_selection_range: None,
            }
        }
    }

    #[async_trait]
    impl LanguageProvider for FakeProvider {
        fn id(&self) -> &str {
            &self.id
        }
        fn priority(&self) -> i32 {
            self.priority
        }
        fn precision(&self) -> Precision {
            self.precision
        }
        fn supports(&self) -> bool {
            self.ready
        }
        async fn hover(
            &self,
            _req: &NavRequest,
            _token: &CancellationToken,
        ) -> Result<Option<HoverDto>, LspError> {
            self.hover_calls.fetch_add(1, Ordering::Relaxed);
            Ok(self.hover.clone().map(|contents| HoverDto {
                source: self.id.clone(),
                precision: self.precision,
                contents,
                range: None,
            }))
        }
        async fn definition(
            &self,
            _req: &NavRequest,
            _token: &CancellationToken,
        ) -> Result<Vec<LocationDto>, LspError> {
            Ok(self.locations.clone())
        }
        async fn declaration(
            &self,
            _req: &NavRequest,
            _token: &CancellationToken,
        ) -> Result<Vec<LocationDto>, LspError> {
            Ok(self.locations.clone())
        }
        async fn type_definition(
            &self,
            _req: &NavRequest,
            _token: &CancellationToken,
        ) -> Result<Vec<LocationDto>, LspError> {
            Ok(self.locations.clone())
        }
        async fn implementation(
            &self,
            _req: &NavRequest,
            _token: &CancellationToken,
        ) -> Result<Vec<LocationDto>, LspError> {
            Ok(self.locations.clone())
        }
        async fn references(
            &self,
            _req: &NavRequest,
            _token: &CancellationToken,
        ) -> Result<Vec<LocationDto>, LspError> {
            Ok(self.locations.clone())
        }
        async fn document_symbols(
            &self,
            _req: &NavRequest,
            _token: &CancellationToken,
        ) -> Result<Vec<DocSymbolDto>, LspError> {
            Ok(self.symbols.clone())
        }
        async fn workspace_symbols(
            &self,
            _req: &WsSymbolRequest,
            _token: &CancellationToken,
        ) -> Result<Vec<WsSymbolDto>, LspError> {
            Ok(self.ws_symbols.clone())
        }

        async fn prepare_call_hierarchy(
            &self,
            _req: &NavRequest,
            _token: &CancellationToken,
        ) -> Result<Vec<super::super::dto::CallHierarchyItemDto>, LspError> {
            Ok(Vec::new())
        }

        async fn incoming_calls(
            &self,
            _item: &super::super::dto::CallHierarchyItemDto,
            _token: &CancellationToken,
        ) -> Result<Vec<super::super::dto::IncomingCallDto>, LspError> {
            Ok(Vec::new())
        }

        async fn outgoing_calls(
            &self,
            _item: &super::super::dto::CallHierarchyItemDto,
            _token: &CancellationToken,
        ) -> Result<Vec<super::super::dto::OutgoingCallDto>, LspError> {
            Ok(Vec::new())
        }

        async fn prepare_type_hierarchy(
            &self,
            _req: &NavRequest,
            _token: &CancellationToken,
        ) -> Result<Vec<super::super::dto::TypeHierarchyItemDto>, LspError> {
            Ok(Vec::new())
        }

        async fn supertypes(
            &self,
            _item: &super::super::dto::TypeHierarchyItemDto,
            _token: &CancellationToken,
        ) -> Result<Vec<super::super::dto::TypeHierarchyItemDto>, LspError> {
            Ok(Vec::new())
        }

        async fn subtypes(
            &self,
            _item: &super::super::dto::TypeHierarchyItemDto,
            _token: &CancellationToken,
        ) -> Result<Vec<super::super::dto::TypeHierarchyItemDto>, LspError> {
            Ok(Vec::new())
        }
    }

    fn provider(id: &str, priority: i32, locations: Vec<LocationDto>) -> Arc<dyn LanguageProvider> {
        Arc::new(FakeProvider {
            id: id.to_string(),
            priority,
            precision: Precision::Precise,
            ready: true,
            hover: None,
            locations,
            symbols: Vec::new(),
            ws_symbols: Vec::new(),
            hover_calls: AtomicUsize::new(0),
        })
    }

    fn req() -> NavRequest {
        NavRequest {
            uri: "file:///C:/a.rs".into(),
            line: 0,
            character: 0,
        }
    }

    #[tokio::test]
    async fn definition_takes_first_non_empty_by_priority() {
        // High-priority provider is empty; the mux falls through to the low one.
        let high = provider("scip", 200, Vec::new());
        let low = provider("lsp", 100, vec![FakeProvider::loc("file:///C:/b.rs", 1)]);
        let result = first_non_empty_locations(
            &[low, high],
            &req(),
            LocationKind::Definition,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        let result = result.expect("should fall through to lsp");
        assert_eq!(result.source, "lsp");
        assert_eq!(result.items.len(), 1);
    }

    #[tokio::test]
    async fn definition_high_priority_wins_when_non_empty() {
        let high = provider("scip", 200, vec![FakeProvider::loc("file:///C:/idx.rs", 5)]);
        let low = provider("lsp", 100, vec![FakeProvider::loc("file:///C:/b.rs", 1)]);
        let result = first_non_empty_locations(
            &[low, high],
            &req(),
            LocationKind::Definition,
            &CancellationToken::new(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(result.source, "scip");
        assert_eq!(result.items[0].uri, "file:///C:/idx.rs");
    }

    #[tokio::test]
    async fn hover_merges_all_and_dedups_contents() {
        let a = Arc::new(FakeProvider {
            id: "lsp".into(),
            priority: 100,
            precision: Precision::Precise,
            ready: true,
            hover: Some(vec!["doc".into(), "doc".into()]),
            locations: Vec::new(),
            symbols: Vec::new(),
            ws_symbols: Vec::new(),
            hover_calls: AtomicUsize::new(0),
        });
        let b = Arc::new(FakeProvider {
            id: "treesitter".into(),
            priority: 50,
            precision: Precision::SearchBased,
            ready: true,
            hover: Some(vec!["guess".into()]),
            locations: Vec::new(),
            symbols: Vec::new(),
            ws_symbols: Vec::new(),
            hover_calls: AtomicUsize::new(0),
        });
        let out = hover_all(&[a, b], &req(), &CancellationToken::new()).await;
        assert_eq!(out.len(), 2);
        // Priority order: lsp first.
        assert_eq!(out[0].source, "lsp");
        assert_eq!(out[0].contents, vec!["doc"]); // dedup within provider
        assert_eq!(out[1].source, "treesitter");
        assert_eq!(out[1].precision, Precision::SearchBased);
    }

    #[tokio::test]
    async fn references_union_dedups_by_uri_range() {
        let a = provider(
            "lsp",
            100,
            vec![
                FakeProvider::loc("file:///C:/x.rs", 1),
                FakeProvider::loc("file:///C:/y.rs", 2),
            ],
        );
        let b = provider("scip", 200, vec![FakeProvider::loc("file:///C:/x.rs", 1)]);
        let result = references_union(&[a, b], &req(), &CancellationToken::new()).await;
        // x.rs duplicated across providers → deduped; primary = highest
        // priority provider that answered (scip).
        assert_eq!(result.source, "scip");
        assert_eq!(result.items.len(), 2);
    }

    #[tokio::test]
    async fn document_symbols_falls_through_on_empty_main() {
        let empty_main = provider("vue-ls", 200, Vec::new());
        let fallback = Arc::new(FakeProvider {
            id: "lsp".into(),
            priority: 100,
            precision: Precision::Precise,
            ready: true,
            hover: None,
            locations: Vec::new(),
            symbols: vec![DocSymbolDto {
                name: "fn a".into(),
                kind: 12,
                range: super::super::dto::RangeDto {
                    start: super::super::dto::PositionDto {
                        line: 0,
                        character: 0,
                    },
                    end: super::super::dto::PositionDto {
                        line: 1,
                        character: 0,
                    },
                },
                selection_range: super::super::dto::RangeDto {
                    start: super::super::dto::PositionDto {
                        line: 0,
                        character: 0,
                    },
                    end: super::super::dto::PositionDto {
                        line: 0,
                        character: 4,
                    },
                },
                detail: None,
                children: Vec::new(),
            }],
            ws_symbols: Vec::new(),
            hover_calls: AtomicUsize::new(0),
        });
        let result =
            document_symbols_main(&[fallback, empty_main], &req(), &CancellationToken::new()).await;
        assert_eq!(result.source, "lsp");
        assert_eq!(result.items.len(), 1);
    }

    #[tokio::test]
    async fn unsupported_providers_are_skipped() {
        let not_ready = Arc::new(FakeProvider {
            id: "lsp".into(),
            priority: 100,
            precision: Precision::Precise,
            ready: false,
            hover: Some(vec!["x".into()]),
            locations: vec![FakeProvider::loc("file:///C:/never.rs", 0)],
            symbols: Vec::new(),
            ws_symbols: Vec::new(),
            hover_calls: AtomicUsize::new(0),
        });
        let result = first_non_empty_locations(
            &[not_ready],
            &req(),
            LocationKind::Definition,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(result.is_none(), "unsupported provider must be skipped");
    }

    #[tokio::test]
    async fn workspace_symbols_union_dedups() {
        let mk = |uri: &str| WsSymbolDto {
            name: "Foo".into(),
            kind: 5,
            location: FakeProvider::loc(uri, 0),
            container_name: None,
        };
        let a = Arc::new(FakeProvider {
            id: "lsp".into(),
            priority: 100,
            precision: Precision::Precise,
            ready: true,
            hover: None,
            locations: Vec::new(),
            symbols: Vec::new(),
            ws_symbols: vec![mk("file:///C:/a.rs")],
            hover_calls: AtomicUsize::new(0),
        });
        let b = Arc::new(FakeProvider {
            id: "index".into(),
            priority: 50,
            precision: Precision::SearchBased,
            ready: true,
            hover: None,
            locations: Vec::new(),
            symbols: Vec::new(),
            ws_symbols: vec![mk("file:///C:/a.rs"), mk("file:///C:/b.rs")],
            hover_calls: AtomicUsize::new(0),
        });
        let result = workspace_symbols_union(
            &[a, b],
            &WsSymbolRequest {
                query: "Foo".into(),
            },
            &CancellationToken::new(),
        )
        .await;
        assert_eq!(result.items.len(), 2, "dup a.rs entry deduped");
        assert_eq!(result.source, "lsp");
    }

    #[tokio::test]
    async fn references_streaming_pushes_per_provider_batches_with_dedup() {
        let high = provider("scip", 200, vec![FakeProvider::loc("file:///C:/idx.rs", 5)]);
        let low = Arc::new(FakeProvider {
            id: "lsp".into(),
            priority: 100,
            precision: Precision::Precise,
            ready: true,
            hover: None,
            locations: vec![
                FakeProvider::loc("file:///C:/idx.rs", 5), // dup across providers
                FakeProvider::loc("file:///C:/b.rs", 1),
            ],
            symbols: Vec::new(),
            ws_symbols: Vec::new(),
            hover_calls: AtomicUsize::new(0),
        });
        let mut batches: Vec<(String, Vec<String>)> = Vec::new();
        let total = references_streaming(
            &[low, high],
            &req(),
            &CancellationToken::new(),
            |source, _precision, items| {
                batches.push((
                    source.to_string(),
                    items.iter().map(|l| l.uri.clone()).collect(),
                ));
            },
        )
        .await;
        // Priority order: scip's batch lands first despite being listed second.
        assert_eq!(batches.len(), 2);
        assert_eq!(batches[0].0, "scip");
        assert_eq!(batches[1].0, "lsp");
        assert_eq!(total, 2, "cross-batch dup (idx.rs) counted once");
        assert!(batches
            .iter()
            .all(|(_, uris)| uris.iter().all(|u| u != "file:///C:/idx.rs")
                || batches[0].1.contains(&"file:///C:/idx.rs".to_string())));
    }

    #[test]
    fn parse_locations_link_shape_still_works_via_dto() {
        // Guards the mux↔dto seam: LocationLink arrays flow through parse_locations.
        let link = json!({
            "targetUri": "file:///C:/b.rs",
            "targetRange": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}}
        });
        let items = super::super::dto::parse_locations(&json!([link]));
        assert_eq!(items.len(), 1);
    }
}
