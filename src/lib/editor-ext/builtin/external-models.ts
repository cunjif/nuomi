/**
 * LRU cache of Monaco models for external library documents (P0 library
 * navigation). A definition result pointing at site-packages / GOROOT /
 * cargo registry is outside the workspace; Monaco's peek widget needs a model
 * for that URI before it can render anything, and the read-only tab reuses the
 * same model instead of creating a second one.
 *
 * The cache is bounded (MAX_MODELS). Models attached to a live editor are
 * never evicted; a tab that stays open keeps its model until it closes. Tab
 * models use `keepCurrentModel` so React unmounts do not dispose what the
 * cache still references — eviction is the only owner of disposal.
 */
import type * as Monaco from "monaco-editor";
import { ipc } from "../../ipc/client";
import { languageForPath } from "../../../features/shell/editorLanguage";
import {
  isSchemeUri,
  lspFileUri,
  registerExternalModelPath,
  unregisterExternalModelPath,
} from "./lsp-uri";

const MAX_MODELS = 8;

interface CacheEntry {
  model: Monaco.editor.ITextModel;
  /** Real filesystem path (for registry cleanup + diagnostics). */
  path: string;
}

const models = new Map<string, CacheEntry>();

/**
 * Monaco normalizes URIs (e.g. encodes `?=` in a jdt query); jdtls expects
 * the exact URI string it produced. Definition results are remembered here so
 * the opener can send the original form back to the server.
 */
const virtualUriAliases = new Map<string, string>();

/** Monaco-normalized URI → the raw URI the language server produced. */
export function originalVirtualUri(monacoUri: string): string {
  return virtualUriAliases.get(monacoUri) ?? monacoUri;
}

/** Test-only: forget virtual URI aliases. */
export function resetVirtualUriAliasesForTest(): void {
  virtualUriAliases.clear();
}

function isInUse(monaco: typeof Monaco, model: Monaco.editor.ITextModel): boolean {
  const getEditors = monaco.editor.getEditors;
  if (typeof getEditors !== "function") return false;
  try {
    return getEditors.call(monaco.editor).some((editor) => editor.getModel() === model);
  } catch {
    return false;
  }
}

function evict(monaco: typeof Monaco): void {
  while (models.size > MAX_MODELS) {
    let victimKey: string | null = null;
    for (const [key, entry] of models) {
      if (!isInUse(monaco, entry.model)) {
        victimKey = key;
        break;
      }
    }
    if (victimKey === null) return; // every model is attached — retry next open
    const victim = models.get(victimKey);
    models.delete(victimKey);
    if (victim !== undefined) {
      unregisterExternalModelPath(victim.path);
      victim.model.dispose();
    }
  }
}

/** True when the model URI was normalized through `lspFileUri`. */
function canonicalFileUri(monaco: typeof Monaco, uri: string): { uri: string; fsPath: string } | null {
  if (!/^file:/i.test(uri)) return null;
  try {
    const fsPath = monaco.Uri.parse(uri).fsPath;
    // Fake monaco namespaces in tests return the raw URI as fsPath; only a
    // drive-letter or POSIX-absolute path is a real filesystem target.
    if (!/^[A-Za-z]:[\\/]/.test(fsPath) && !fsPath.startsWith("/")) return null;
    return { uri: lspFileUri(fsPath), fsPath };
  } catch {
    return null;
  }
}

/**
 * Ensures a Monaco model exists for every external `file:` location. Failures
 * (binary / oversized / unreadable) are silent: peek then shows an empty
 * editor, exactly as before — navigation itself is unaffected.
 */
export async function preloadExternalModels(
  monaco: typeof Monaco,
  uris: readonly string[],
): Promise<void> {
  for (const raw of uris) {
    const target = canonicalFileUri(monaco, raw);
    if (target === null) continue;
    if (models.has(target.uri)) {
      const entry = models.get(target.uri);
      if (entry !== undefined && !entry.model.isDisposed()) {
        models.delete(target.uri);
        models.set(target.uri, entry); // touch
        continue;
      }
      models.delete(target.uri); // stale disposed entry — rebuild below
    }
    let existing: Monaco.editor.ITextModel | null = null;
    try {
      existing = typeof monaco.editor.getModel === "function"
        ? monaco.editor.getModel(monaco.Uri.parse(target.uri))
        : null;
    } catch {
      existing = null;
    }
    if (existing !== null) {
      adoptExternalModel(monaco, existing, target.fsPath);
      continue;
    }
    try {
      const content = await ipc.readExternalFile(target.fsPath);
      registerExternalModelPath(target.fsPath);
      const model = monaco.editor.createModel(
        content,
        languageForPath(target.fsPath),
        monaco.Uri.parse(target.uri),
      );
      models.set(target.uri, { model, path: target.fsPath });
      evict(monaco);
    } catch {
      // Unreadable external target — leave peek/model creation to the opener.
    }
  }
}

/**
 * Adds a tab-created model to the cache (the read-only tab uses
 * `keepCurrentModel`, so the cache must own its disposal).
 */
export function adoptExternalModel(
  monaco: typeof Monaco,
  model: Monaco.editor.ITextModel,
  absPath: string,
): void {
  if (model.isDisposed()) return;
  // Canonical key (matches preload / peek lookups): go through Monaco's
  // fsPath so the drive-letter case matches nav-result canonicalization.
  // Virtual documents (jdt:// …) are keyed by their own scheme — rebasing
  // them onto file:// would make peek and the read-only tab disagree.
  const fsPath = model.uri.fsPath;
  const uri =
    model.uri.scheme !== "file"
      ? model.uri.toString()
      : /^[A-Za-z]:[\\/]/.test(fsPath) || fsPath.startsWith("/")
        ? lspFileUri(fsPath)
        : model.uri.toString();
  if (models.has(uri)) {
    const entry = models.get(uri);
    if (entry !== undefined) {
      models.delete(uri);
      models.set(uri, entry);
    }
  } else {
    models.set(uri, { model, path: absPath });
  }
  if (!isSchemeUri(absPath)) registerExternalModelPath(absPath);
  evict(monaco);
}

/**
 * Loads server-defined virtual documents (jdtls `jdt://` class sources) into
 * Monaco models so peek can render them. The content comes from the Java
 * server's `java/classFileContents` request — there is no file on disk.
 */
export async function preloadVirtualModels(
  monaco: typeof Monaco,
  uris: readonly string[],
  language: string,
  rootUri: string,
): Promise<void> {
  for (const uri of uris.slice(0, 5)) {
    let parsed: Monaco.Uri;
    try {
      parsed = monaco.Uri.parse(uri);
    } catch {
      continue;
    }
    const key = parsed.toString();
    virtualUriAliases.set(key, uri);
    if (models.has(key)) continue;
    let existing: Monaco.editor.ITextModel | null = null;
    try {
      existing = typeof monaco.editor.getModel === "function"
        ? monaco.editor.getModel(parsed)
        : null;
    } catch {
      existing = null;
    }
    if (existing !== null) {
      adoptExternalModel(monaco, existing, uri);
      continue;
    }
    try {
      const content = await ipc.lspClassFileContents(language, rootUri, uri);
      const model = monaco.editor.createModel(content, language, parsed);
      models.set(key, { model, path: uri });
      evict(monaco);
    } catch {
      // Server refused / not a class-file document — peek simply stays empty.
    }
  }
}

/** Test-only: dispose every cached model and clear the registry markers. */
export function resetExternalModelsForTest(): void {
  virtualUriAliases.clear();
  for (const entry of models.values()) {
    unregisterExternalModelPath(entry.path);
    if (!entry.model.isDisposed()) entry.model.dispose();
  }
  models.clear();
}
