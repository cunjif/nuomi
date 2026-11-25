//! LanguageProvider trait + LSP implementation (ADR-0032 R2/R4-3).
//!
//! Every capability source (LSP server, SCIP index, tree-sitter, WASM plugin)
//! implements this trait; the mux (`super::mux`) composes them per request
//! type. The LSP implementation wraps an existing `LspClient` and normalizes
//! the raw JSON-RPC responses into the semantic DTOs (`super::dto`).
//!
//! All methods take a `CancellationToken` (ADR-0032 R4-3): cancelling mid-
//! request aborts the in-flight JSON-RPC call **and** notifies the server via
//! `$/cancelRequest`, so server-side computation stops too.

use std::sync::Arc;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use super::client::LspClient;
use super::dto::{
    parse_call_hierarchy_items, parse_doc_symbols, parse_hover, parse_incoming_calls,
    parse_locations, parse_outgoing_calls, parse_subtypes, parse_supertypes,
    parse_type_hierarchy_items, parse_workspace_symbols, CallHierarchyItemDto, DocSymbolDto,
    HoverDto, IncomingCallDto, LocationDto, OutgoingCallDto, Precision, TypeHierarchyItemDto,
    WsSymbolDto,
};
use super::LspError;

/// One navigation query, position-encoded (0-based line / UTF-16 character).
#[derive(Debug, Clone)]
pub struct NavRequest {
    pub uri: String,
    pub line: u32,
    pub character: u32,
}

/// Workspace-level query (no position).
#[derive(Debug, Clone)]
pub struct WsSymbolRequest {
    pub query: String,
}

/// A source of language intelligence for one request type family.
#[async_trait]
pub trait LanguageProvider: Send + Sync {
    /// Stable provider id (goes into result `source` annotations).
    fn id(&self) -> &str;

    /// Higher wins for "first non-empty result" strategies (definition & co).
    fn priority(&self) -> i32;

    fn precision(&self) -> Precision;

    /// `false` lets the mux skip this provider entirely (e.g. LSP not ready,
    /// SCIP index stale). Cheap and synchronous.
    fn supports(&self) -> bool;

    async fn hover(
        &self,
        req: &NavRequest,
        token: &CancellationToken,
    ) -> Result<Option<HoverDto>, LspError>;
    async fn definition(
        &self,
        req: &NavRequest,
        token: &CancellationToken,
    ) -> Result<Vec<LocationDto>, LspError>;
    async fn declaration(
        &self,
        req: &NavRequest,
        token: &CancellationToken,
    ) -> Result<Vec<LocationDto>, LspError>;
    async fn type_definition(
        &self,
        req: &NavRequest,
        token: &CancellationToken,
    ) -> Result<Vec<LocationDto>, LspError>;
    async fn implementation(
        &self,
        req: &NavRequest,
        token: &CancellationToken,
    ) -> Result<Vec<LocationDto>, LspError>;
    async fn references(
        &self,
        req: &NavRequest,
        token: &CancellationToken,
    ) -> Result<Vec<LocationDto>, LspError>;
    async fn document_symbols(
        &self,
        req: &NavRequest,
        token: &CancellationToken,
    ) -> Result<Vec<DocSymbolDto>, LspError>;
    async fn workspace_symbols(
        &self,
        req: &WsSymbolRequest,
        token: &CancellationToken,
    ) -> Result<Vec<WsSymbolDto>, LspError>;

    /// Call hierarchy (ADR-0032 R4-10): the callable item(s) at the cursor.
    async fn prepare_call_hierarchy(
        &self,
        req: &NavRequest,
        token: &CancellationToken,
    ) -> Result<Vec<CallHierarchyItemDto>, LspError>;

    /// Callers of the prepared item.
    async fn incoming_calls(
        &self,
        item: &CallHierarchyItemDto,
        token: &CancellationToken,
    ) -> Result<Vec<IncomingCallDto>, LspError>;

    /// Callees of the prepared item.
    async fn outgoing_calls(
        &self,
        item: &CallHierarchyItemDto,
        token: &CancellationToken,
    ) -> Result<Vec<OutgoingCallDto>, LspError>;

    /// Type hierarchy (ADR-0032 R4-12): the type item(s) at the cursor.
    async fn prepare_type_hierarchy(
        &self,
        req: &NavRequest,
        token: &CancellationToken,
    ) -> Result<Vec<TypeHierarchyItemDto>, LspError>;

    /// Parents of the prepared type item.
    async fn supertypes(
        &self,
        item: &TypeHierarchyItemDto,
        token: &CancellationToken,
    ) -> Result<Vec<TypeHierarchyItemDto>, LspError>;

    /// Children of the prepared type item.
    async fn subtypes(
        &self,
        item: &TypeHierarchyItemDto,
        token: &CancellationToken,
    ) -> Result<Vec<TypeHierarchyItemDto>, LspError>;
}

/// The LSP-backed provider: one running server process.
pub struct LspProvider {
    client: Arc<LspClient>,
}

impl LspProvider {
    pub fn new(client: Arc<LspClient>) -> Self {
        Self { client }
    }
}

#[async_trait]
impl LanguageProvider for LspProvider {
    fn id(&self) -> &str {
        "lsp"
    }

    fn priority(&self) -> i32 {
        // Exact live server beats indexes and static approximations.
        100
    }

    fn precision(&self) -> Precision {
        Precision::Precise
    }

    fn supports(&self) -> bool {
        self.client.is_initialized()
    }

    async fn hover(
        &self,
        req: &NavRequest,
        token: &CancellationToken,
    ) -> Result<Option<HoverDto>, LspError> {
        let raw = self
            .client
            .hover(&req.uri, req.line, req.character, token)
            .await?;
        Ok(parse_hover(&raw, self.id(), self.precision()))
    }

    async fn definition(
        &self,
        req: &NavRequest,
        token: &CancellationToken,
    ) -> Result<Vec<LocationDto>, LspError> {
        let raw = self
            .client
            .definition(&req.uri, req.line, req.character, token)
            .await?;
        Ok(parse_locations(&raw))
    }

    async fn declaration(
        &self,
        req: &NavRequest,
        token: &CancellationToken,
    ) -> Result<Vec<LocationDto>, LspError> {
        let raw = self
            .client
            .declaration(&req.uri, req.line, req.character, token)
            .await?;
        Ok(parse_locations(&raw))
    }

    async fn type_definition(
        &self,
        req: &NavRequest,
        token: &CancellationToken,
    ) -> Result<Vec<LocationDto>, LspError> {
        let raw = self
            .client
            .type_definition(&req.uri, req.line, req.character, token)
            .await?;
        Ok(parse_locations(&raw))
    }

    async fn implementation(
        &self,
        req: &NavRequest,
        token: &CancellationToken,
    ) -> Result<Vec<LocationDto>, LspError> {
        let raw = self
            .client
            .implementation(&req.uri, req.line, req.character, token)
            .await?;
        Ok(parse_locations(&raw))
    }

    async fn references(
        &self,
        req: &NavRequest,
        token: &CancellationToken,
    ) -> Result<Vec<LocationDto>, LspError> {
        let raw = self
            .client
            .references(&req.uri, req.line, req.character, token)
            .await?;
        Ok(parse_locations(&raw))
    }

    async fn document_symbols(
        &self,
        req: &NavRequest,
        token: &CancellationToken,
    ) -> Result<Vec<DocSymbolDto>, LspError> {
        let raw = self.client.document_symbols(&req.uri, token).await?;
        Ok(parse_doc_symbols(&raw))
    }

    async fn workspace_symbols(
        &self,
        req: &WsSymbolRequest,
        token: &CancellationToken,
    ) -> Result<Vec<WsSymbolDto>, LspError> {
        let raw = self.client.workspace_symbol(&req.query, token).await?;
        Ok(parse_workspace_symbols(&raw))
    }

    async fn prepare_call_hierarchy(
        &self,
        req: &NavRequest,
        token: &CancellationToken,
    ) -> Result<Vec<CallHierarchyItemDto>, LspError> {
        let raw = self
            .client
            .prepare_call_hierarchy(&req.uri, req.line, req.character, token)
            .await?;
        Ok(parse_call_hierarchy_items(&raw))
    }

    async fn incoming_calls(
        &self,
        item: &CallHierarchyItemDto,
        token: &CancellationToken,
    ) -> Result<Vec<IncomingCallDto>, LspError> {
        // Item round-trips as its own wire shape (same field names).
        let item_json = serde_json::to_value(item)
            .map_err(|e| LspError::Protocol(format!("item serialize: {e}")))?;
        let raw = self.client.incoming_calls(&item_json, token).await?;
        Ok(parse_incoming_calls(&raw))
    }

    async fn outgoing_calls(
        &self,
        item: &CallHierarchyItemDto,
        token: &CancellationToken,
    ) -> Result<Vec<OutgoingCallDto>, LspError> {
        let item_json = serde_json::to_value(item)
            .map_err(|e| LspError::Protocol(format!("item serialize: {e}")))?;
        let raw = self.client.outgoing_calls(&item_json, token).await?;
        Ok(parse_outgoing_calls(&raw))
    }

    async fn prepare_type_hierarchy(
        &self,
        req: &NavRequest,
        token: &CancellationToken,
    ) -> Result<Vec<TypeHierarchyItemDto>, LspError> {
        let raw = self
            .client
            .prepare_type_hierarchy(&req.uri, req.line, req.character, token)
            .await?;
        Ok(parse_type_hierarchy_items(&raw))
    }

    async fn supertypes(
        &self,
        item: &TypeHierarchyItemDto,
        token: &CancellationToken,
    ) -> Result<Vec<TypeHierarchyItemDto>, LspError> {
        // TypeHierarchyItem is wire-identical to CallHierarchyItem — the DTO
        // serializes straight back to the server's expected shape.
        let item_json = serde_json::to_value(item)
            .map_err(|e| LspError::Protocol(format!("item serialize: {e}")))?;
        let raw = self.client.supertypes(&item_json, token).await?;
        Ok(parse_supertypes(&raw))
    }

    async fn subtypes(
        &self,
        item: &TypeHierarchyItemDto,
        token: &CancellationToken,
    ) -> Result<Vec<TypeHierarchyItemDto>, LspError> {
        let item_json = serde_json::to_value(item)
            .map_err(|e| LspError::Protocol(format!("item serialize: {e}")))?;
        let raw = self.client.subtypes(&item_json, token).await?;
        Ok(parse_subtypes(&raw))
    }
}
