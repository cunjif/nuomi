/**
 * LSP status fast-fail cache, shared by the editor bridge (provider
 * stand-down) and the global install-event listener (post-install refresh).
 * Extracted from lsp-bridge so app-level code can feed the cache without
 * pulling the monaco-editor dependency into the main bundle.
 */

const lspStatusCache = new Map<string, string>();

/**
 * Feeds the provider fast-fail cache from the status poll (also imported by
 * tests to stage a known status without a live Tauri runtime).
 */
export function updateLspStatusCache(entries: Record<string, string>): void {
  for (const [language, status] of Object.entries(entries)) {
    lspStatusCache.set(language, status);
  }
}

/** True when the LS is known to be unusable — providers return undefined immediately. */
export function lspBlocked(language: string): boolean {
  const status = lspStatusCache.get(language);
  return status === "failed" || status === "disabled";
}

/** Latest cached status for `language` (undefined = poll has not covered it). */
export function lspCachedStatus(language: string): string | undefined {
  return lspStatusCache.get(language);
}

/**
 * True once the language server reports ready. Builtin regex/index providers
 * stand down at that point: Monaco merges every provider's hover/definition
 * result, so leaving the heuristics on mixes duplicate or misplaced answers
 * into the server's authoritative ones.
 */
export function lspReady(language: string): boolean {
  return lspStatusCache.get(language) === "ready";
}
