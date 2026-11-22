/**
 * Monaco language ids with LSP wiring. Lives at lib level (no monaco
 * dependency) so shell chrome (editor status bar) can branch on it without
 * importing the editor bridge; lsp-bridge re-exports for its consumers.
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
