/**
 * Runtime language registry: the single source of truth for which languages
 * the editor knows about and which of them have an LSP server.
 *
 * ADR-0037 made language support plugin-based (one built-in plugin per
 * language + sideloaded contributions). The editor used to hardcode both the
 * Monaco extension map and the LSP language list, so plugin-contributed
 * languages never reached the editor. This module is filled from
 * `sdkListConfigs()` once the kernel is ready; the static tables below remain
 * only as a cold-start / headless fallback.
 *
 * Pure (no IPC / React) so extension resolution stays trivially testable.
 */

/** Cold-start fallback LSP languages (matches the built-in language plugins). */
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
] as const;

export interface SdkLanguageEntryLike {
  language: string;
  fileExtensions: readonly string[];
  lsp: object | null;
}

let dynamicLspLanguages: string[] | null = null;
let dynamicExtensions: Record<string, string> = {};
let version = 0;
const listeners = new Set<() => void>();

function normalizeExtension(extension: string): string {
  return extension.trim().replace(/^\./, "").toLowerCase();
}

function notify(): void {
  version += 1;
  for (const listener of listeners) listener();
}

/**
 * Applies the SDK registry snapshot: language → file extensions and the set
 * of languages with an LSP contribution. Empty input keeps the fallback set
 * (headless CLI / test doubles return an empty registry).
 */
export function applySdkLanguageEntries(entries: readonly SdkLanguageEntryLike[]): void {
  const extensions: Record<string, string> = {};
  const lsp: string[] = [];
  for (const entry of entries) {
    if (entry.lsp != null) lsp.push(entry.language);
    for (const raw of entry.fileExtensions ?? []) {
      const extension = normalizeExtension(raw);
      if (extension !== "") extensions[extension] = entry.language;
    }
  }
  dynamicExtensions = extensions;
  dynamicLspLanguages = [...new Set([...LSP_LANGUAGES, ...lsp])];
  notify();
}

/** Monaco language id for a file extension from the plugin registry, if any. */
export function languageForExtension(extension: string): string | null {
  return dynamicExtensions[extension.toLowerCase()] ?? null;
}

/** All languages the editor treats as LSP-backed (registry first, fallback). */
export function getLspLanguages(): readonly string[] {
  return dynamicLspLanguages ?? LSP_LANGUAGES;
}

/** True when `language` has an LSP server in the SDK registry (or fallback). */
export function isLspLanguage(language: string): boolean {
  return getLspLanguages().includes(language);
}

/** Registry version — bumps whenever the SDK snapshot is applied. */
export function getLanguageRegistryVersion(): number {
  return version;
}

/** Subscribe to registry updates (useSyncExternalStore source). */
export function subscribeLanguageRegistry(listener: () => void): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

/** Test-only: restore the cold-start fallback and drop dynamic extensions. */
export function resetLanguageRegistryForTest(): void {
  dynamicLspLanguages = null;
  dynamicExtensions = {};
  version = 0;
  listeners.clear();
}
