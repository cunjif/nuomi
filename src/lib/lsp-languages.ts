/**
 * Monaco language ids with LSP wiring. Lives at lib level (no monaco
 * dependency) so shell chrome (editor status bar) can branch on it without
 * importing the editor bridge; lsp-bridge re-exports for its consumers.
 *
 * ADR-0035: This list is the fallback when the SdkRegistry IPC data is not
 * yet loaded. The dynamic list is sourced from `sdkEntriesToLspLanguages`
 * in `sdkConfigs.ts`.
 */
export const LSP_LANGUAGES = [
  "typescript",
  "javascript",
  "rust",
  "python",
  "java",
  "go",
  "c",
  "cpp",
  "html",
  "css",
  "json",
];
