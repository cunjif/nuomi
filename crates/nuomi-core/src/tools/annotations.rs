//! Tool annotations (ADR-0045): policy inputs, never permissions.

use serde::{Deserialize, Serialize};

/// Where an annotation set came from. `Undeclared` is the migration state for
/// tools that still only implement `def()`; strict mode rejects it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnnotationSource {
    Declared,
    McpHints,
    McpDefault,
    Undeclared,
}

/// Scheduling / approval metadata attached to a tool.
///
/// These values drive the executor (parallel vs serial), the policy engine
/// (approval needed?) and the result budget. They are **not** a security
/// boundary: the authorization gate and the sandbox enforce the boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolAnnotations {
    pub read_only: bool,
    pub destructive: bool,
    pub idempotent: bool,
    pub open_world: bool,
    #[serde(default)]
    pub requires_approval: Option<bool>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub max_output_chars: Option<usize>,
    pub source: AnnotationSource,
}

impl ToolAnnotations {
    /// First-party declaration (Q8): every field is explicit on purpose.
    pub fn declared(
        read_only: bool,
        destructive: bool,
        idempotent: bool,
        open_world: bool,
    ) -> Self {
        Self {
            read_only,
            destructive,
            idempotent,
            open_world,
            requires_approval: None,
            timeout_ms: None,
            max_output_chars: None,
            source: AnnotationSource::Declared,
        }
    }

    /// MCP default when a server omits hints (Q8). Conservative: anything
    /// unknown is treated as potentially destructive and outbound.
    pub fn mcp_default() -> Self {
        Self {
            read_only: false,
            destructive: true,
            idempotent: false,
            open_world: true,
            requires_approval: None,
            timeout_ms: None,
            max_output_chars: None,
            source: AnnotationSource::McpDefault,
        }
    }

    /// Migration placeholder for tools that have not declared anything yet.
    pub fn undeclared() -> Self {
        Self {
            source: AnnotationSource::Undeclared,
            ..Self::mcp_default()
        }
    }

    pub fn with_timeout(mut self, ms: u64) -> Self {
        self.timeout_ms = Some(ms);
        self
    }

    pub fn with_max_output_chars(mut self, chars: usize) -> Self {
        self.max_output_chars = Some(chars);
        self
    }

    /// Approval is required unless explicitly overridden: destructive or
    /// open-world tools ask the user; read-only local tools do not.
    pub fn needs_approval(&self) -> bool {
        self.requires_approval
            .unwrap_or(self.destructive || self.open_world)
    }

    /// Only read-only, non-destructive tools may run concurrently.
    pub fn parallelizable(&self) -> bool {
        self.read_only && !self.destructive
    }
}

impl Default for ToolAnnotations {
    fn default() -> Self {
        Self::undeclared()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declared_values_are_kept() {
        let a = ToolAnnotations::declared(true, false, true, false).with_timeout(5_000);
        assert_eq!(a.source, AnnotationSource::Declared);
        assert_eq!(a.timeout_ms, Some(5_000));
        assert!(a.parallelizable());
        assert!(!a.needs_approval());
    }

    #[test]
    fn destructive_or_open_world_needs_approval() {
        assert!(ToolAnnotations::declared(false, true, false, false).needs_approval());
        assert!(ToolAnnotations::declared(true, false, true, true).needs_approval());
        assert!(!ToolAnnotations::declared(true, false, true, false).needs_approval());
    }

    #[test]
    fn explicit_override_wins_over_derived_policy() {
        let mut a = ToolAnnotations::declared(false, true, false, false);
        a.requires_approval = Some(false);
        assert!(!a.needs_approval());
        let mut b = ToolAnnotations::declared(true, false, true, false);
        b.requires_approval = Some(true);
        assert!(b.needs_approval());
    }

    #[test]
    fn mcp_default_is_conservative() {
        let a = ToolAnnotations::mcp_default();
        assert_eq!(a.source, AnnotationSource::McpDefault);
        assert!(!a.read_only);
        assert!(a.destructive);
        assert!(!a.idempotent);
        assert!(a.open_world);
        assert!(a.needs_approval());
        assert!(!a.parallelizable());
    }

    #[test]
    fn write_tools_never_run_in_parallel() {
        assert!(!ToolAnnotations::declared(false, true, false, false).parallelizable());
        assert!(!ToolAnnotations::declared(false, false, true, false).parallelizable());
    }
}
