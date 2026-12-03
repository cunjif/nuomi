/**
 * Monaco language ids with LSP wiring. Lives at lib level (no monaco
 * dependency) so shell chrome (editor status bar) can branch on it without
 * importing the editor bridge; lsp-bridge re-exports for its consumers.
 *
 * ADR-0037: the authoritative set comes from the SDK plugin registry at
 * runtime (`languageRegistry`); the static list is a cold-start / headless
 * fallback only. Use `isLspLanguage` instead of array membership, and
 * `useLspLanguages` in components that must re-render when the registry
 * snapshot lands.
 */
import { useSyncExternalStore } from "react";
import {
  getLanguageRegistryVersion,
  getLspLanguages,
  subscribeLanguageRegistry,
} from "./languageRegistry";

export {
  LSP_LANGUAGES,
  applySdkLanguageEntries,
  getLspLanguages,
  isLspLanguage,
  languageForExtension,
  resetLanguageRegistryForTest,
} from "./languageRegistry";

/** Reactive LSP language set (re-renders when the SDK snapshot is applied). */
export function useLspLanguages(): readonly string[] {
  return useSyncExternalStore(subscribeLanguageRegistry, getLspLanguages, getLspLanguages);
}

/** Reactive registry version (editor remount key / extension remap). */
export function useLanguageRegistryVersion(): number {
  return useSyncExternalStore(
    subscribeLanguageRegistry,
    getLanguageRegistryVersion,
    getLanguageRegistryVersion,
  );
}
