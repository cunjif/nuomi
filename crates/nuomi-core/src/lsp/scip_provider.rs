//! SCIP-backed LanguageProvider (ADR-0032 R4-4).
//!
//! Wraps a parsed `ScipIndex` to serve exact definition/reference/implementation
//! lookups while the LSP server is still booting (cold-start window) or for
//! files the live server cannot see. Freshness is per-file (mtime+size
//! snapshot, see `super::scip_index`) — a touched file degrades to "no answer"
//! rather than a stale one.
//!
//! SCIP provides no hover content and no document symbol tree — those return
//! empty so the mux falls through to LSP/regex (`document_symbols_main`
//! main-source semantics and hover's empty-marker handling make this free).

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use super::dto::{DocSymbolDto, HoverDto, LocationDto, Precision, WsSymbolDto};
use super::provider::{LanguageProvider, NavRequest, WsSymbolRequest};
use super::scip_index::ScipIndex;
use super::LspError;

/// One SCIP provider per workspace root (the index is root-relative).
pub struct ScipProvider {
    index: Arc<ScipIndex>,
    root: PathBuf,
}

impl ScipProvider {
    pub fn new(index: Arc<ScipIndex>, root: PathBuf) -> Self {
        Self { index, root }
    }

    fn to_locations(&self, locs: Vec<super::scip_index::ScipLoc>) -> Vec<LocationDto> {
        locs.into_iter()
            .map(|loc| LocationDto {
                uri: super::uri::path_to_uri(&self.root.join(&loc.relative_path))
                    .unwrap_or_else(|_| format!("file:///{}", loc.relative_path)),
                range: super::dto::RangeDto {
                    start: super::dto::PositionDto {
                        line: loc.start_line,
                        character: loc.start_char,
                    },
                    end: super::dto::PositionDto {
                        line: loc.start_line,
                        character: loc.start_char,
                    },
                },
                origin_selection_range: None,
            })
            .collect()
    }
}

#[async_trait]
impl LanguageProvider for ScipProvider {
    fn id(&self) -> &str {
        "scip"
    }

    fn priority(&self) -> i32 {
        // Above LSP (100): when both answer, the offline index's exact,
        // freshness-gated locations win; LSP still covers hover/symbols that
        // SCIP does not provide.
        150
    }

    fn precision(&self) -> Precision {
        Precision::Precise
    }

    fn supports(&self) -> bool {
        true
    }

    async fn hover(
        &self,
        _req: &NavRequest,
        _token: &CancellationToken,
    ) -> Result<Option<HoverDto>, LspError> {
        // SCIP carries no hover content; let LSP/regex answer.
        Ok(None)
    }

    async fn definition(
        &self,
        req: &NavRequest,
        _token: &CancellationToken,
    ) -> Result<Vec<LocationDto>, LspError> {
        let Some(relative) = self.relative_of(&req.uri) else {
            return Ok(Vec::new());
        };
        let Some(occ) = self
            .index
            .locate(&self.root, &relative, req.line, req.character)
        else {
            return Ok(Vec::new());
        };
        let symbol = occ.symbol.clone();
        Ok(self.to_locations(
            self.index
                .definition(&self.root, &symbol)
                .into_iter()
                .collect(),
        ))
    }

    async fn type_definition(
        &self,
        _req: &NavRequest,
        _token: &CancellationToken,
    ) -> Result<Vec<LocationDto>, LspError> {
        // SCIP's relationship model does not carry type-definition edges in
        // the common indexer output; let LSP answer.
        Ok(Vec::new())
    }

    async fn declaration(
        &self,
        _req: &NavRequest,
        _token: &CancellationToken,
    ) -> Result<Vec<LocationDto>, LspError> {
        // SCIP does not distinguish declaration from definition in its
        // relationship model; let LSP answer.
        Ok(Vec::new())
    }

    async fn implementation(
        &self,
        req: &NavRequest,
        _token: &CancellationToken,
    ) -> Result<Vec<LocationDto>, LspError> {
        let Some(relative) = self.relative_of(&req.uri) else {
            return Ok(Vec::new());
        };
        let Some(occ) = self
            .index
            .locate(&self.root, &relative, req.line, req.character)
        else {
            return Ok(Vec::new());
        };
        let symbol = occ.symbol.clone();
        Ok(self.to_locations(self.index.implementations(&self.root, &symbol)))
    }

    async fn references(
        &self,
        req: &NavRequest,
        _token: &CancellationToken,
    ) -> Result<Vec<LocationDto>, LspError> {
        let Some(relative) = self.relative_of(&req.uri) else {
            return Ok(Vec::new());
        };
        let Some(occ) = self
            .index
            .locate(&self.root, &relative, req.line, req.character)
        else {
            return Ok(Vec::new());
        };
        let symbol = occ.symbol.clone();
        Ok(self.to_locations(self.index.references(&self.root, &symbol)))
    }

    async fn document_symbols(
        &self,
        _req: &NavRequest,
        _token: &CancellationToken,
    ) -> Result<Vec<DocSymbolDto>, LspError> {
        // Occurrence-derived pseudo-trees are noisier than LSP/regex trees.
        Ok(Vec::new())
    }

    async fn workspace_symbols(
        &self,
        _req: &WsSymbolRequest,
        _token: &CancellationToken,
    ) -> Result<Vec<WsSymbolDto>, LspError> {
        // Scoped out for v1 (QuickOpen already has the LSP/regex path).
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

impl ScipProvider {
    /// Workspace-relative path for a URI, or None when the URI is outside the
    /// indexed root (freshness map is keyed by relative paths).
    fn relative_of(&self, uri: &str) -> Option<String> {
        let path = super::uri::uri_to_path(uri).ok()?;
        let stripped = path.strip_prefix(&self.root).ok()?;
        Some(stripped.to_string_lossy().replace('\\', "/"))
    }
}
