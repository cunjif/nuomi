/**
 * Builtin LSP bridge extension: connects Monaco editor providers to Language
 * Server Protocol backends running in the Rust kernel (ADR-0027).
 *
 * Registers CompletionItemProvider, SignatureHelpProvider, HoverProvider,
 * DefinitionProvider, ReferenceProvider, DocumentSymbolProvider,
 * DocumentFormattingEditProvider for each LSP-supported language. Provider
 * calls go through IPC to the Rust LspManager → LspClient → LS process. When
 * LSP is unavailable (LS not installed, startup failure, timeout), providers
 * return empty/null results and Monaco falls back to the regex+index builtin
 * providers (hover-docs, codebase-index, outline-symbols).
 *
 * ADR-0031 navigation parity:
 * - DocumentSymbolProvider feeds Monaco's Ctrl+Shift+O quick outline (LSP
 *   tree first, regex outline fallback when the LSP result is empty).
 * - A global editor opener maps `file://` locations returned by
 *   Definition/Reference providers onto the workspace-index jump plumbing
 *   (uiStore.openFile + pendingJump), making Ctrl+Click / peek jumps work
 *   across files — Monaco standalone has no built-in workspace opener.
 * - Requests fail fast when the LS is known to be failed/disabled (status
 *   cache fed by the status indicator's poll) instead of waiting out the
 *   timeout.
 *
 * File sync (didOpen/didChange/didClose) is wired through registerEditorReady:
 * each editor instance gets its own sync lifecycle on mount/dispose.
 *
 * Diagnostics (L5): an overlay component listens for `lsp://textDocument/publishDiagnostics`
 * Tauri events and converts them to Monaco markers via `monaco.editor.setModelMarkers`.
 */
import type { ReactNode } from "react";
import { useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { create } from "zustand";
import type * as Monaco from "monaco-editor";
import type { EditorExtContext } from "../types";
import { ipc } from "../../../lib/ipc/client";
import {
  lspBlocked,
  lspCachedStatus,
  lspReady,
  updateLspStatusCache,
} from "../../../lib/lsp-status-cache";
import type { JsonValue } from "../../ipc/bindings.gen";
import {
  getWorkspaceIndex,
  requestOpenExternalFile,
  requestOpenSymbol,
  requestOpenVirtualFile,
  updateFileIndex,
} from "../indexer/workspace-index";
import { useToastStore } from "../../../lib/store/toastStore";
import { useUiStore } from "../../../lib/store/uiStore";
import { toast } from "../../../lib/store/toastStore";
import { i18n } from "../../../i18n";import { useClickOutside } from "../../../components/ui/useClickOutside";
import { extractSymbols } from "./outline-symbols";
import {
  absoluteDocUri,
  isExternalModelPath,
  lspFileUri,
  modelUriFsPath,
  modelUriRelativePath,
} from "./lsp-uri";
import {
  originalVirtualUri,
  preloadExternalModels,
  preloadVirtualModels,
} from "./external-models";

export const EXT_ID = "builtin.lsp-bridge";

/** Monaco language ids with LSP wiring (also drives the Alt+F1 references
 * panel and the MonacoTab outline LSP preference, ADR-0032 R3). Definition
 * lives at lib level so shell chrome can branch on it without importing this
 * module (and its monaco dependency). */
export { LSP_LANGUAGES, isLspLanguage } from "../../../lib/lsp-languages";
import { LSP_LANGUAGES, isLspLanguage } from "../../../lib/lsp-languages";

// Timeout tiers (ADR-0031): completion stays tight (typing latency), hover /
// signature / formatting get a mid budget, cross-file navigation gets the
// largest one (LS cold indexes make first definition lookups slow).
const COMPLETION_TIMEOUT_MS = 500;
const REQUEST_TIMEOUT_MS = 2000;
const NAVIGATION_TIMEOUT_MS = 3000;

// --- status cache (fast-fail when the LS is known dead/disabled) ---------------
// Implementation lives in lib/lsp-status-cache.ts (shared with the app-level
// install-event listener); re-exported here for the editor-bridge consumers.

export { lspBlocked, lspReady, updateLspStatusCache };

interface LspRange {
  start: { line: number; character: number };
  end: { line: number; character: number };
}

interface LspLocation {
  uri: string;
  range: LspRange;
}

interface WorkspaceRootInfo {
  workspaceId: string;
  directoryId: string;
  absPath: string;
  isActive: boolean;
}

interface WorkspaceRootsSnapshot {
  active: string;
  roots: WorkspaceRootInfo[];
}

export interface DocLocation {
  root: string;
  rootUri: string;
  docUri: string;
}

/** Work directories change only on focus/add; a short TTL avoids an IPC per request. */
const ROOTS_TTL_MS = 3000;
let rootsCache: { at: number; promise: Promise<WorkspaceRootsSnapshot> } | null = null;

/**
 * All mounted work directories of the open workspace (ADR-0021 multi-root).
 * LSP document URIs must be resolved against the file's real root — a file
 * opened from Jimi while nuomi is focused otherwise gets a URI under nuomi,
 * which servers treat as a different/phantom document.
 */
async function getWorkspaceRoots(): Promise<WorkspaceRootsSnapshot> {
  if (rootsCache !== null && Date.now() - rootsCache.at < ROOTS_TTL_MS) {
    return rootsCache.promise;
  }
  const promise = (async (): Promise<WorkspaceRootsSnapshot> => {
    try {
      const view = await ipc.workspaceGetOpen();
      const dirs: WorkspaceRootInfo[] = (view?.directories ?? [])
        .filter((d) => d.mounted && d.available && d.absPath !== "")
        .map((d) => ({
          workspaceId: view?.id ?? "",
          directoryId: d.id,
          absPath: d.absPath,
          isActive: d.isActive,
        }));
      const activeDir = dirs.find((d) => d.isActive);
      const active = activeDir?.absPath ?? (await getWorkspaceRoot());
      const ordered = active === ""
        ? dirs
        : [
            ...dirs.filter((d) => d.absPath === active),
            ...dirs.filter((d) => d.absPath !== active),
          ];
      return { active, roots: ordered };
    } catch {
      const active = await getWorkspaceRoot();
      return {
        active,
        roots: active === ""
          ? []
          : [{ workspaceId: "", directoryId: "", absPath: active, isActive: true }],
      };
    }
  })();
  rootsCache = { at: Date.now(), promise };
  return promise;
}

const DOC_LOCATION_TTL_MS = 5000;
const docLocationCache = new Map<string, { at: number; value: DocLocation }>();

function cacheDocLocation(modelUri: string, value: DocLocation): DocLocation {
  docLocationCache.set(modelUri, { at: Date.now(), value });
  if (docLocationCache.size > 200) {
    const oldest = [...docLocationCache.entries()].sort((a, b) => a[1].at - b[1].at)[0];
    if (oldest !== undefined) docLocationCache.delete(oldest[0]);
  }
  return value;
}

/**
 * Resolves a Monaco model URI to its real root + absolute doc URI. Tries the
 * active root first, then every other mounted work directory; the file's
 * existence decides (probeSourcePath). External library docs pass through.
 */
export async function resolveDocUri(modelUri: string): Promise<DocLocation | null> {
  const { active, roots } = await getWorkspaceRoots();
  if (active === "") return null;
  const fsPath = modelUriFsPath(modelUri);
  if (fsPath !== null && isExternalModelPath(fsPath)) {
    return { root: active, rootUri: lspFileUri(active), docUri: modelUri };
  }
  const relative = modelUriRelativePath(modelUri);
  if (relative === null || relative === "") {
    return { root: active, rootUri: lspFileUri(active), docUri: modelUri };
  }
  if (/^[A-Za-z]:[\\/]/.test(relative)) {
    return { root: active, rootUri: lspFileUri(active), docUri: modelUri };
  }
  const cached = docLocationCache.get(modelUri);
  if (cached !== undefined && Date.now() - cached.at < DOC_LOCATION_TTL_MS) return cached.value;

  const candidates = [active, ...roots.map((r) => r.absPath).filter((p) => p !== active)];
  for (const root of candidates) {
    const abs = root.replace(/[\\/]+$/, "") + "/" + relative;
    try {
      const probe = await ipc.probeSourcePath(abs);
      if (probe.kind === "workspace_file" && probe.available) {
        return cacheDocLocation(modelUri, {
          root,
          rootUri: lspFileUri(root),
          docUri: lspFileUri(abs),
        });
      }
    } catch {
      // Probe failure: try the next work directory.
    }
  }
  return cacheDocLocation(modelUri, {
    root: active,
    rootUri: lspFileUri(active),
    docUri: absoluteDocUri(active, modelUri),
  });
}

/** All mounted work-directory roots, active first (multi-root consumers). */
export async function getWorkspaceRootPaths(): Promise<string[]> {
  const { active, roots } = await getWorkspaceRoots();
  return [active, ...roots.map((r) => r.absPath).filter((p) => p !== active)].filter(
    (p) => p !== "",
  );
}

/** Test-only: drop the workspace-root / doc-location caches. */
export function resetLspDocResolutionForTest(): void {
  rootsCache = null;
  docLocationCache.clear();
}

/** Per-request LSP context: the file's real root + absolute document URI. */
export async function resolveDocContext(
  model: Monaco.editor.ITextModel,
): Promise<DocLocation | null> {
  return resolveDocUri(model.uri.toString());
}

export function withTimeout<T>(promise: Promise<T>, ms: number): Promise<T | null> {
  return Promise.race([
    promise.catch(() => null),
    new Promise<null>((resolve) => setTimeout(() => resolve(null), ms)),
  ]);
}

function lspRangeToMonaco(monaco: typeof Monaco, range: LspRange): Monaco.IRange {
  return new monaco.Range(
    range.start.line + 1,
    range.start.character + 1,
    range.end.line + 1,
    range.end.character + 1,
  );
}

/**
 * Canonical Monaco URI for a nav target: file URIs are rebuilt through the
 * shared encoder so the opener, the peek model cache and the read-only tab
 * all key the same model (servers vary in drive-case / escaping).
 */
function monacoUriFor(monaco: typeof Monaco, uri: string): Monaco.Uri {
  if (!/^file:/i.test(uri)) return monaco.Uri.parse(uri);
  try {
    const fsPath = monaco.Uri.parse(uri).fsPath;
    if (/^[A-Za-z]:[\\/]/.test(fsPath) || fsPath.startsWith("/")) {
      return monaco.Uri.parse(lspFileUri(fsPath));
    }
  } catch {
    // Malformed model URI — fall through to the wire form.
  }
  return monaco.Uri.parse(uri);
}

/** NavResult items → Monaco locations (LocationLink shape keeps
 * originSelectionRange so the Ctrl/Cmd hover underline still works). */
function navLocationsToMonaco(
  monaco: typeof Monaco,
  items: Array<{ uri: string; range: LspRange; originSelectionRange?: LspRange | null }>,
): Monaco.languages.LocationLink[] {
  return items.map((loc) => ({
    uri: monacoUriFor(monaco, loc.uri),
    range: lspRangeToMonaco(monaco, loc.range),
    ...(loc.originSelectionRange !== undefined && loc.originSelectionRange !== null
      ? { originSelectionRange: lspRangeToMonaco(monaco, loc.originSelectionRange) }
      : {}),
  }));
}

/** Preload peek models for targets outside the workspace (best-effort). */
async function preloadExternalNavModels(
  monaco: typeof Monaco,
  items: ReadonlyArray<{ uri: string }>,
  language: string,
  rootUri: string,
): Promise<void> {
  const { active, roots } = await getWorkspaceRoots();
  if (active === "") return;
  const external: string[] = [];
  const virtual: string[] = [];
  for (const item of items.slice(0, 5)) {
    // jdtls answers with jdt:// virtual documents for JDK / jar classes; the
    // content only exists through the server, not on disk.
    if (/^jdt:/i.test(item.uri)) {
      virtual.push(item.uri);
      continue;
    }
    if (!/^file:/i.test(item.uri)) continue;
    try {
      const fsPath = monaco.Uri.parse(item.uri).fsPath;
      // A target under ANY mounted work directory is a workspace file, not an
      // external library — only truly out-of-workspace paths get the read-only
      // external model preload.
      const inWorkspace = roots.some(
        (root) => lspUriToRelativePath(fsPath, root.absPath) !== null,
      );
      if (!inWorkspace) external.push(item.uri);
    } catch {
      // Skip malformed URIs.
    }
  }
  if (external.length > 0) await preloadExternalModels(monaco, external);
  if (virtual.length > 0) await preloadVirtualModels(monaco, virtual, language, rootUri);
}

function safeRange(raw: unknown): LspRange | null {
  if (typeof raw !== "object" || raw === null) return null;
  const r = raw as Record<string, unknown>;
  const start = r.start;
  const end = r.end;
  if (typeof start !== "object" || typeof end !== "object" || start === null || end === null) return null;
  const s = start as Record<string, unknown>;
  const e = end as Record<string, unknown>;
  if (typeof s.line !== "number" || typeof s.character !== "number") return null;
  if (typeof e.line !== "number" || typeof e.character !== "number") return null;
  return { start: { line: s.line, character: s.character }, end: { line: e.line, character: e.character } };
}

function safeLocation(raw: unknown): LspLocation | null {
  if (typeof raw !== "object" || raw === null) return null;
  const loc = raw as Record<string, unknown>;
  if (typeof loc.uri !== "string") return null;
  const range = safeRange(loc.range);
  if (range === null) return null;
  return { uri: loc.uri, range };
}

function safeLocations(raw: unknown): LspLocation[] {
  if (Array.isArray(raw)) {
    const result: LspLocation[] = [];
    for (const item of raw) {
      const loc = safeLocation(item);
      if (loc !== null) result.push(loc);
    }
    return result;
  }
  const single = safeLocation(raw);
  return single !== null ? [single] : [];
}

async function getWorkspaceRoot(): Promise<string> {
  try {
    const ws = await ipc.getWorkspace();
    return ws.root ?? "";
  } catch {
    return "";
  }
}

function makeCompletionProvider(monaco: typeof Monaco, language: string): Monaco.languages.CompletionItemProvider {
  return {
    triggerCharacters: [".", ":", "<", ">", "(", "["],
    async provideCompletionItems(model, position, _ctx, token): Promise<Monaco.languages.CompletionList | undefined> {
      const ctx = await resolveDocContext(model);
      if (ctx === null) return undefined;
      const id = nextReqId();
      token.onCancellationRequested(() => cancelRequest(id));
      const result = await withTimeout(
        ipc.lspCompletion(language, ctx.rootUri, ctx.docUri, {
          id,
          seq: seqOfDoc(model.uri.toString()),
          line: position.lineNumber - 1,
          character: position.column - 1,
        }),
        COMPLETION_TIMEOUT_MS,
      );
      if (result === null) {
        cancelRequest(id);
        return undefined;
      }
      const items = Array.isArray(result) ? result : (result as Record<string, unknown>)?.items;
      if (!Array.isArray(items)) return undefined;
      const word = model.getWordUntilPosition(position);
      const range = new monaco.Range(
        position.lineNumber,
        word.startColumn,
        position.lineNumber,
        word.endColumn,
      );
      const suggestions: Monaco.languages.CompletionItem[] = [];
      for (const item of items) {
        const it = item as Record<string, unknown>;
        const label = it.label as string | undefined;
        if (label === undefined) continue;
        const kindNum = typeof it.kind === "number" ? it.kind : 0;
        const kind = (kindNum > 0 && kindNum <= 25 ? kindNum : 0) as Monaco.languages.CompletionItemKind;
        suggestions.push({
          label,
          kind,
          detail: typeof it.detail === "string" ? it.detail : undefined,
          documentation: typeof it.documentation === "string" ? it.documentation : undefined,
          insertText: typeof it.insertText === "string" ? it.insertText : label,
          insertTextRules:
            typeof it.insertTextFormat === "number" && it.insertTextFormat === 2
              ? monaco.languages.CompletionItemInsertTextRule.InsertAsSnippet
              : 0,
          range,
        });
      }
      return { suggestions };
    },
  };
}

function makeSignatureHelpProvider(language: string): Monaco.languages.SignatureHelpProvider {
  return {
    signatureHelpTriggerCharacters: ["(", ","],
    async provideSignatureHelp(model, position, token): Promise<Monaco.languages.SignatureHelpResult | undefined> {
      if (lspBlocked(language)) return undefined;
      const ctx = await resolveDocContext(model);
      if (ctx === null) return undefined;
      const id = nextReqId();
      token.onCancellationRequested(() => cancelRequest(id));
      const result = await withTimeout(
        ipc.lspSignatureHelp(language, ctx.rootUri, ctx.docUri, {
          id,
          seq: seqOfDoc(model.uri.toString()),
          line: position.lineNumber - 1,
          character: position.column - 1,
        }),
        REQUEST_TIMEOUT_MS,
      );
      if (result === null || typeof result !== "object") {
        cancelRequest(id);
        return undefined;
      }
      const sigHelp = result as Record<string, unknown>;
      const signatures = sigHelp.signatures;
      if (!Array.isArray(signatures)) return undefined;
      const monacoSignatures: Monaco.languages.SignatureInformation[] = [];
      for (const sig of signatures) {
        const s = sig as Record<string, unknown>;
        const label = s.label as string | undefined;
        if (label === undefined) continue;
        const params = Array.isArray(s.parameters) ? s.parameters : [];
        const monacoParams: Monaco.languages.ParameterInformation[] = params.map((p) => {
          const pr = p as Record<string, unknown>;
          return {
            label: typeof pr.label === "string" ? pr.label : "",
            documentation: typeof pr.documentation === "string" ? pr.documentation : undefined,
          };
        });
        monacoSignatures.push({
          label,
          parameters: monacoParams,
          documentation: typeof s.documentation === "string" ? s.documentation : undefined,
        });
      }
      return {
        value: {
          signatures: monacoSignatures,
          activeSignature: typeof sigHelp.activeSignature === "number" ? sigHelp.activeSignature : 0,
          activeParameter: typeof sigHelp.activeParameter === "number" ? sigHelp.activeParameter : 0,
        },
        dispose() {},
      };
    },
  };
}

function makeHoverProvider(language: string): Monaco.languages.HoverProvider {
  return {
    async provideHover(model, position, token): Promise<Monaco.languages.Hover | undefined> {
      if (lspBlocked(language)) return undefined;
      const ctx = await resolveDocContext(model);
      if (ctx === null) return undefined;
      const id = nextReqId();
      token.onCancellationRequested(() => cancelRequest(id));
      const result = await withTimeout(
        ipc.lspHover(language, ctx.rootUri, ctx.docUri, {
          id,
          seq: seqOfDoc(model.uri.toString()),
          line: position.lineNumber - 1,
          character: position.column - 1,
        }),
        REQUEST_TIMEOUT_MS,
      );
      if (result === null) {
        cancelRequest(id);
        return undefined;
      }
      // Mux output: one HoverDto per answering provider (priority order).
      // Pick the first one with content; sources are annotated in `source`.
      const hover = result.find((h) => h.contents.length > 0);
      if (hover === undefined) return undefined;
      const monacoContents: Monaco.IMarkdownString[] = hover.contents.map((value) => ({ value }));
      let range: Monaco.IRange | undefined;
      const r = hover.range;
      if (r !== undefined && r !== null) {
        range = {
          startLineNumber: r.start.line + 1,
          startColumn: r.start.character + 1,
          endLineNumber: r.end.line + 1,
          endColumn: r.end.character + 1,
        };
      }
      return { contents: monacoContents, range };
    },
  };
}

export function makeDefinitionProvider(monaco: typeof Monaco, language: string): Monaco.languages.DefinitionProvider {
  return {
    async provideDefinition(model, position, token): Promise<Monaco.languages.Definition | undefined> {
      if (lspBlocked(language)) return undefined;
      const ctx = await resolveDocContext(model);
      if (ctx === null) return undefined;
      const id = nextReqId();
      token.onCancellationRequested(() => cancelRequest(id));
      const result = await withTimeout(
        ipc.lspDefinition(language, ctx.rootUri, ctx.docUri, {
          id,
          seq: seqOfDoc(model.uri.toString()),
          line: position.lineNumber - 1,
          character: position.column - 1,
        }),
        NAVIGATION_TIMEOUT_MS,
      );
      if (result === null) {
        cancelRequest(id);
        return undefined;
      }
      if (result.items.length > 0) {
        await preloadExternalNavModels(monaco, result.items, language, ctx.rootUri);
        return navLocationsToMonaco(monaco, result.items);
      }
      // Ctrl+Click smart fallback: when definition returns empty (e.g. on an
      // interface method), try implementation — mirrors VSCode behavior where
      // Ctrl+Click on an interface jumps to the concrete implementation.
      if (token.isCancellationRequested) return undefined;
      const implId = nextReqId();
      token.onCancellationRequested(() => cancelRequest(implId));
      const implResult = await withTimeout(
        ipc.lspImplementation(language, ctx.rootUri, ctx.docUri, {
          id: implId,
          seq: seqOfDoc(model.uri.toString()),
          line: position.lineNumber - 1,
          character: position.column - 1,
        }),
        NAVIGATION_TIMEOUT_MS,
      );
      if (implResult === null) {
        cancelRequest(implId);
        return undefined;
      }
      if (implResult.items.length === 0) return undefined;
      await preloadExternalNavModels(monaco, implResult.items, language, ctx.rootUri);
      return navLocationsToMonaco(monaco, implResult.items);
    },
  };
}

function makeReferenceProvider(monaco: typeof Monaco, language: string): Monaco.languages.ReferenceProvider {
  return {
    async provideReferences(model, position, _ctx, token): Promise<Monaco.languages.Location[] | undefined> {
      if (lspBlocked(language)) return undefined;
      const ctx = await resolveDocContext(model);
      if (ctx === null) return undefined;
      const id = nextReqId();
      token.onCancellationRequested(() => cancelRequest(id));
      const result = await withTimeout(
        ipc.lspReferences(language, ctx.rootUri, ctx.docUri, {
          id,
          seq: seqOfDoc(model.uri.toString()),
          line: position.lineNumber - 1,
          character: position.column - 1,
        }),
        NAVIGATION_TIMEOUT_MS,
      );
      if (result === null) {
        cancelRequest(id);
        return undefined;
      }
      if (result.items.length === 0) return undefined;
      return navLocationsToMonaco(monaco, result.items);
    },
  };
}

function makeFormattingProvider(monaco: typeof Monaco, language: string): Monaco.languages.DocumentFormattingEditProvider {
  return {
    async provideDocumentFormattingEdits(model, _opts, token): Promise<Monaco.languages.TextEdit[] | undefined> {
      if (lspBlocked(language)) return undefined;
      const ctx = await resolveDocContext(model);
      if (ctx === null) return undefined;
      const id = nextReqId();
      token.onCancellationRequested(() => cancelRequest(id));
      const result = await withTimeout(
        ipc.lspFormatting(language, ctx.rootUri, ctx.docUri, {
          id,
          seq: seqOfDoc(model.uri.toString()),
        }),
        REQUEST_TIMEOUT_MS,
      );
      if (result === null || !Array.isArray(result)) {
        cancelRequest(id);
        return undefined;
      }
      const edits: Monaco.languages.TextEdit[] = [];
      for (const item of result) {
        const e = item as Record<string, unknown>;
        const range = safeRange(e.range);
        if (range === null) continue;
        edits.push({
          range: lspRangeToMonaco(monaco, range),
          text: typeof e.newText === "string" ? e.newText : "",
        });
      }
      return edits;
    },
  };
}

// --- document symbols (ADR-0031: Ctrl+Shift+O quick outline) -------------------

/**
 * LSP SymbolKind (1-based) → Monaco SymbolKind (0-based). The enumerations
 * are order-aligned (File=1/0 … TypeParameter=26/25), so the mapping is an
 * offset; out-of-range values degrade to File.
 */
function lspSymbolKindToMonaco(kind: number): Monaco.languages.SymbolKind {
  return (kind >= 1 && kind <= 26 ? kind - 1 : 0) as Monaco.languages.SymbolKind;
}

function lspRangeToIRange(range: LspRange): Monaco.IRange {
  return {
    startLineNumber: range.start.line + 1,
    startColumn: range.start.character + 1,
    endLineNumber: range.end.line + 1,
    endColumn: range.end.character + 1,
  };
}

/**
 * LSP → Monaco document symbols. Accepts both response shapes a language
 * server may send: the hierarchical DocumentSymbol[] (with children) and
 * the flat SymbolInformation[] (with location). Malformed entries are
 * dropped; a SymbolInformation becomes a flat top-level symbol.
 */
export function lspDocumentSymbolsToMonaco(raw: unknown[]): Monaco.languages.DocumentSymbol[] {
  const convert = (item: unknown, depth: number): Monaco.languages.DocumentSymbol | null => {
    if (depth > 16 || typeof item !== "object" || item === null) return null;
    const s = item as Record<string, unknown>;
    if (typeof s.name !== "string") return null;
    if (s.selectionRange !== undefined) {
      const range = safeRange(s.range);
      const sel = safeRange(s.selectionRange);
      if (range === null || sel === null) return null;
      const children: Monaco.languages.DocumentSymbol[] = [];
      if (Array.isArray(s.children)) {
        for (const child of s.children) {
          const c = convert(child, depth + 1);
          if (c !== null) children.push(c);
        }
      }
      return {
        name: s.name,
        detail: typeof s.detail === "string" ? s.detail : "",
        kind: lspSymbolKindToMonaco(typeof s.kind === "number" ? s.kind : 0),
        range: lspRangeToIRange(range),
        selectionRange: lspRangeToIRange(sel),
        tags: [],
        children,
      };
    }
    // SymbolInformation: range lives inside location; containerName ignored
    // (Monaco's DocumentSymbol has no container field — flat top-level).
    const loc = s.location;
    if (typeof loc !== "object" || loc === null) return null;
    const range = safeRange((loc as Record<string, unknown>).range);
    if (range === null) return null;
    return {
      name: s.name,
      detail: "",
      kind: lspSymbolKindToMonaco(typeof s.kind === "number" ? s.kind : 0),
      range: lspRangeToIRange(range),
      selectionRange: lspRangeToIRange(range),
      tags: [],
      children: [],
    };
  };
  const result: Monaco.languages.DocumentSymbol[] = [];
  for (const item of raw) {
    const s = convert(item, 0);
    if (s !== null) result.push(s);
  }
  return result;
}

/** Regex outline fallback so Ctrl+Shift+O never goes silent when the LSP has none. */
function regexSymbolsToMonaco(model: Monaco.editor.ITextModel): Monaco.languages.DocumentSymbol[] {
  const symbols = extractSymbols(model.getLanguageId(), model.getValue());
  return symbols.map((s) => ({
    name: s.name,
    detail: "",
    kind: 0 as Monaco.languages.SymbolKind, // File = neutral glyph for regex guesses
    range: {
      startLineNumber: s.range.start.line + 1,
      startColumn: s.range.start.character + 1,
      endLineNumber: s.range.end.line + 1,
      endColumn: s.range.end.character + 1,
    },
    selectionRange: {
      startLineNumber: s.selectionRange.start.line + 1,
      startColumn: s.selectionRange.start.character + 1,
      endLineNumber: s.selectionRange.end.line + 1,
      endColumn: s.selectionRange.end.character + 1,
    },
    tags: [],
    children: [],
  }));
}

export function makeDocumentSymbolProvider(language: string): Monaco.languages.DocumentSymbolProvider {
  return {
    async provideDocumentSymbols(model, token): Promise<Monaco.languages.DocumentSymbol[] | undefined> {
      if (lspBlocked(language)) return regexSymbolsToMonaco(model);
      const ctx = await resolveDocContext(model);
      if (ctx === null) return regexSymbolsToMonaco(model);
      const id = nextReqId();
      token.onCancellationRequested(() => cancelRequest(id));
      const result = await withTimeout(
        ipc.lspDocumentSymbols(language, ctx.rootUri, ctx.docUri, {
          id,
          seq: seqOfDoc(model.uri.toString()),
        }),
        NAVIGATION_TIMEOUT_MS,
      );
      if (result === null) {
        cancelRequest(id);
        return regexSymbolsToMonaco(model);
      }
      // NavResult items keep the hierarchical DocumentSymbol JSON shape, so
      // the existing tree mapper consumes them unchanged.
      const mapped = lspDocumentSymbolsToMonaco(result.items);
      return mapped.length > 0 ? mapped : regexSymbolsToMonaco(model);
    },
  };
}

// --- cross-file opener (ADR-0031: Ctrl+Click / peek jumps across files) --------

/**
 * Maps a `file://` fsPath onto a workspace-relative path, or null when it
 * lies outside `root` (Windows-cases-insensitive prefix match). Shared by
 * the editor opener and the QuickOpen workspace-symbol mode.
 */
export function lspUriToRelativePath(fsPath: string, root: string): string | null {
  if (root === "") return null;
  const normRoot = root.replaceAll("\\", "/").replace(/\/+$/, "");
  const normFile = fsPath.replaceAll("\\", "/");
  if (!normFile.toLowerCase().startsWith(`${normRoot.toLowerCase()}/`)) return null;
  return normFile.slice(normRoot.length + 1);
}

/**
 * Maps a `file://` location emitted by the Definition/Reference providers
 * onto the workspace-index jump plumbing. Monaco standalone has no
 * workspace/file-system opener, so without this a Ctrl+Click on a location
 * in another (not-yet-open) file silently does nothing. Returns false for
 * anything outside the current workspace root so other openers still run.
 */
/**
 * Opens an absolute path as a workspace file, locating the real work directory
 * first (ADR-0021 multi-root). Returns false when the path is outside every
 * mounted directory (caller decides whether to open it externally).
 */
export async function openWorkspaceLocation(fsPath: string, line0: number): Promise<boolean> {
  const { active, roots } = await getWorkspaceRoots();
  const candidates = roots.length > 0
    ? roots
    : active === ""
      ? []
      : [{ workspaceId: "", directoryId: "", absPath: active, isActive: true }];
  for (const root of candidates) {
    const relative = lspUriToRelativePath(fsPath, root.absPath);
    if (relative === null) continue;
    if (!root.isActive && root.workspaceId !== "" && root.directoryId !== "") {
      await ipc.workspaceFocusDirectory(root.workspaceId, root.directoryId).catch(() => {});
    }
    requestOpenSymbol(relative, line0);
    return true;
  }
  return false;
}

/**
 * Tab title for a server-defined virtual document:
 * - source attachment: `…/List.java?=…` → List.java
 * - class file: `…%3Cjava.util%28List.class` → List.java (decompiled/source
 *   view, so the .java extension is both accurate and what drives the
 *   Monaco language/tokenizer choice)
 */
function virtualDocName(uri: string): string {
  const pathPart = uri.split("?")[0] ?? uri;
  const last = pathPart.split("/").pop() ?? "source";
  let decoded = last;
  try {
    decoded = decodeURIComponent(last);
  } catch {
    // Keep the raw segment — a malformed escape is still better than nothing.
  }
  const classMatch = /([^<>(/]+)\.class$/.exec(decoded);
  if (classMatch !== null) return `${classMatch[1]}.java`;
  return decoded;
}

async function openLspLocation(
  source: Monaco.editor.ICodeEditor | null,
  resource: { scheme: string; fsPath: string; toString(): string },
  selection: unknown,
): Promise<boolean> {
  const sel = selection as { startLineNumber?: number; lineNumber?: number } | undefined;
  const line = (typeof sel?.startLineNumber === "number" ? sel.startLineNumber : undefined)
    ?? (typeof sel?.lineNumber === "number" ? sel.lineNumber : undefined)
    ?? 1;
  if (resource.scheme !== "file") {
    // Server-defined virtual document (jdtls class-file contents). Fetch the
    // source text over the LSP bridge, then open it in the read-only tab.
    const sourceModel = source?.getModel() ?? null;
    const language = sourceModel?.getLanguageId() ?? "";
    if (sourceModel === null || !isLspLanguage(language)) return false;
    const ctx = await resolveDocContext(sourceModel);
    if (ctx === null) return false;
    // Monaco normalizes the URI (e.g. encodes the query's `=`); the server
    // must receive the exact form it produced.
    const uri = originalVirtualUri(resource.toString());
    try {
      const content = await ipc.lspClassFileContents(language, ctx.rootUri, uri);
      await requestOpenVirtualFile(uri, virtualDocName(uri), content, line - 1, language);
      return true;
    } catch {
      return false;
    }
  }
  if (await openWorkspaceLocation(resource.fsPath, line - 1)) return true;
  // Outside every workspace: SDK standard library / third-party dependency
  // source. Open it in a read-only library tab (nested jumps reuse the tab)
  // and keep the jump history. The source language also drives highlighting
  // for extension-less library files.
  const sourceLanguage = source?.getModel()?.getLanguageId() ?? "";
  await requestOpenExternalFile(
    resource.fsPath,
    line - 1,
    sourceLanguage === "" ? undefined : sourceLanguage,
  );
  return true;
}

let openerRegistered = false;

/** Test-only: forget the one-shot opener registration. */
export function resetLspEditorOpenerForTest(): void {
  openerRegistered = false;
}

/** Registers the global editor opener once per Monaco kernel (idempotent). */
export function ensureLspEditorOpener(monaco: typeof Monaco): void {
  if (openerRegistered) return;
  openerRegistered = true;
  monaco.editor.registerEditorOpener({
    openCodeEditor: (source, resource, selectionOrPosition) =>
      openLspLocation(source, resource, selectionOrPosition),
  });
}

// --- rename (ADR-0031 M2: LSP rename with a self-drawn apply pipeline) ----------

/**
 * LSP `WorkspaceEdit` → per-file edits. Accepts both wire shapes servers
 * send: `changes` ({uri: TextEdit[]}) and `documentChanges`
 * ([{textDocument: {uri}, edits}]). Malformed entries are dropped.
 */
export function parseWorkspaceEdit(raw: unknown): Array<{ uri: string; edits: Array<{ range: LspRange; newText: string }> }> {
  if (typeof raw !== "object" || raw === null) return [];
  const we = raw as Record<string, unknown>;
  const result: Array<{ uri: string; edits: Array<{ range: LspRange; newText: string }> }> = [];
  const pushEdits = (uri: unknown, edits: unknown): void => {
    if (typeof uri !== "string" || !Array.isArray(edits)) return;
    const parsed: Array<{ range: LspRange; newText: string }> = [];
    for (const e of edits) {
      if (typeof e !== "object" || e === null) continue;
      const er = e as Record<string, unknown>;
      const range = safeRange(er.range);
      if (range === null) continue;
      parsed.push({ range, newText: typeof er.newText === "string" ? er.newText : "" });
    }
    if (parsed.length > 0) result.push({ uri, edits: parsed });
  };
  if (typeof we.changes === "object" && we.changes !== null) {
    for (const [uri, edits] of Object.entries(we.changes as Record<string, unknown>)) {
      pushEdits(uri, edits);
    }
  }
  if (Array.isArray(we.documentChanges)) {
    for (const dc of we.documentChanges) {
      if (typeof dc !== "object" || dc === null) continue;
      const d = dc as Record<string, unknown>;
      if (d.kind !== undefined && d.kind !== "edit") continue; // create/rename/delete unsupported
      const td = d.textDocument;
      if (typeof td === "object" && td !== null) {
        pushEdits((td as Record<string, unknown>).uri, d.edits);
      }
    }
  }
  return result;
}

/**
 * Applies LSP TextEdits to file content. Edits are applied from the end of
 * the document backwards so earlier ranges never shift. Line/character are
 * 0-based LSP positions; CRLF content works because offsets are computed
 * on the raw string.
 */
export function applyLspTextEdits(
  content: string,
  edits: Array<{ range: LspRange; newText: string }>,
): string {
  const lines = content.split("\n");
  const lineStarts: number[] = [0];
  for (let i = 0; i < lines.length; i += 1) {
    lineStarts.push((lineStarts[i] ?? 0) + (lines[i]?.length ?? 0) + 1);
  }
  const posToOffset = (line: number, character: number): number => {
    const l = Math.min(Math.max(line, 0), lines.length - 1);
    return (lineStarts[l] ?? 0) + Math.min(Math.max(character, 0), lines[l]?.length ?? 0);
  };
  const sorted = [...edits].sort((a, b) => {
    const sa = posToOffset(a.range.start.line, a.range.start.character);
    const sb = posToOffset(b.range.start.line, b.range.start.character);
    return sb - sa || posToOffset(b.range.end.line, b.range.end.character) - posToOffset(a.range.end.line, a.range.end.character);
  });
  let out = content;
  for (const e of sorted) {
    const start = posToOffset(e.range.start.line, e.range.start.character);
    const end = posToOffset(e.range.end.line, e.range.end.character);
    out = out.slice(0, start) + e.newText + out.slice(Math.max(start, end));
  }
  return out;
}

const DID_CHANGE_DEBOUNCE_MS = 200;

// --- per-document sync sequence (ADR-0032 R1) --------------------------------
//
// Tauri IPC gives no ordering guarantee between concurrent invokes, so every
// document carries a frontend-owned monotonically increasing `seq` (one bump
// per *sent* sync message — never Monaco's versionId). Queries stamp the seq
// they depend on; the Rust DocStore applies changes strictly in seq order and
// makes queries wait until their seq is applied (ContentModified on timeout).

const docSeqByUri = new Map<string, number>();

/** Absolute LSP doc URI → Monaco model URI. Diagnostics arrive keyed by the
 * absolute URI we sent the server, while models are workspace-relative. */
const docModelUriByAbs = new Map<string, string>();

/** Test-only: clears the absolute→model diagnostic mapping. */
export function resetDocModelRegistry(): void {
  docModelUriByAbs.clear();
}

// VS-3 (ADR-0034 后续): LSP install offer — one toast per language per app
// session when the server is not running and not user-disabled. The install
// action reuses the registry installer (R4-c) and refreshes detect state.
const sessionOffered = new Set<string>();

/** Resets the sequence on open (didOpen is always seq 1). */
export function resetDocSeq(uri: string): void {
  docSeqByUri.set(uri, 1);
}

/** Bumps and returns the seq for the next didChange message. */
export function bumpDocSeq(uri: string): number {
  const next = (docSeqByUri.get(uri) ?? 1) + 1;
  docSeqByUri.set(uri, next);
  return next;
}

/** The seq the frontend has last sent for `uri` (1 = just opened). */
export function seqOfDoc(uri: string): number {
  return docSeqByUri.get(uri) ?? 1;
}

/** Drops the state on close. */
export function releaseDocSeq(uri: string): void {
  docSeqByUri.delete(uri);
}

// --- request ids & cancellation ----------------------------------------------

let reqIdCounter = 0;

/** Frontend-generated request id for `lsp_cancel` (ADR-0032 R1). */
export function nextReqId(): number {
  reqIdCounter += 1;
  return reqIdCounter;
}

/** Monaco `IModelContentChange` → LSP `contentChanges` entry (UTF-16, 0-based). */
export function monacoChangesToLsp(
  changes: readonly Monaco.editor.IModelContentChange[],
): Array<{ range?: [number, number, number, number] | null; text: string }> {
  return changes.map((c) => ({
    range: [
      c.range.startLineNumber - 1,
      c.range.startColumn - 1,
      c.range.endLineNumber - 1,
      c.range.endColumn - 1,
    ],
    text: c.text,
  }));
}

/** Fire-and-forget cancel (safe outside a live Tauri runtime). */
function cancelRequest(id: number): void {
  void ipc.lspCancel(id).catch(() => {});
}

/**
 * VS-3 (对标 VSCode 的"打开文件时提示安装语言服务器"): when a file of an
 * LSP-backed language is opened and its server cannot be spawned, offer a
 * one-click install reusing the registry installer (R4-c). One offer per
 * language per app session; installing refreshes the detect state so the
 * lazy-start picks the server up on the next open.
 *
 * The offer is driven by an explicit spawn failure, never by a status value:
 * "not_started" is the normal state before the lazy server is asked to start
 * (the status poll may not even have covered the language yet), so treating
 * it as "not installed" prompted install dialogs for servers already in
 * place. Only lsp.process_spawn — the command was not found / could not be
 * executed — qualifies, and plugin languages additionally need a declared
 * install source.
 */
/** Test-only: clears the per-session offer memory (same pattern as
 * resetIpcCommands). */
export function resetInstallOffers(): void {
  sessionOffered.clear();
}

export async function maybeOfferLspInstall(language: string, failure?: unknown): Promise<void> {
  if (!isLspLanguage(language) || sessionOffered.has(language)) return;
  // No failure = nothing tried yet (lazy start) — never read "not started" as
  // "not installed". Only the caller that just saw a failed didOpen may ask.
  if (failure === undefined) return;
  if (lspCachedStatus(language) === "disabled") return; // user disabled — never nag
  // A spawn failure is the only failure an install can fix (missing binary /
  // unusable command). Initialize / transport / crash failures are not.
  const code = (failure as { code?: unknown }).code;
  if (code !== "lsp.process_spawn") return;
  sessionOffered.add(language);
  if (!(await lspServerInstallable(language))) return;
  const { t } = i18n;
  useToastStore.getState().push("info", t("editor.nav.lspOffer", { language }), {
    action: {
      label: t("editor.nav.lspOfferInstall"),
      onClick: () => {
        void installFromOffer(language);
      },
    },
    durationMs: 12000,
  });
}

/**
 * True when the language has an installer: built-in registry servers all carry
 * an install spec, plugin languages only when their contribution declares one.
 * Without this guard a spawn failure in a hand-configured language would offer
 * an install that the backend can only refuse.
 */
async function lspServerInstallable(language: string): Promise<boolean> {
  if ((LSP_LANGUAGES as readonly string[]).includes(language)) return true;
  try {
    const entries = await ipc.sdkListConfigs();
    const entry = entries.find((e) => e.language === language);
    return entry?.lsp != null && entry.lsp.installSource != null;
  } catch {
    return false;
  }
}

/** Install action for the offer toast: fires the backend install and returns.
 * Progress and the final outcome are owned by the app-level install-event
 * listener (lib/lsp-install-events.ts) — a page switch or WebView reload
 * during a long download no longer orphans the progress display, and the
 * post-install redetect runs backend-side regardless of what the UI does. */
async function installFromOffer(language: string): Promise<void> {
  try {
    await ipc.lspInstall(language);
  } catch {
    // Outcome toast arrives via the global lsp://install done event (also
    // covers invoke-level failures); nothing to do here.
  }
}

/**
 * Token types that never denote a navigable symbol: comments, string
 * contents, keywords, numbers and punctuation must keep the text cursor even
 * while Ctrl/Cmd is held.
 */
const NON_NAVIGATION_TOKEN = /^(comment|string|regexp|keyword|number|delimiter|operator|whitespace|metatag|tag|attribute)\b/;

/** True when a Monaco token type may denote a symbol a definition can target. */
export function isNavigationTokenType(type: string): boolean {
  return !NON_NAVIGATION_TOKEN.test(type);
}

/** Monaco token type at the position (null outside any token). */
function tokenTypeAt(
  monaco: typeof Monaco,
  model: Monaco.editor.ITextModel,
  position: Monaco.Position,
): string | null {
  // The standalone API has no model.getLineTokens; tokenize the line instead
  // (only while Ctrl/Cmd is held, so the per-line cost stays negligible).
  let tokens: ReturnType<typeof monaco.editor.tokenize>[number] = [];
  try {
    tokens =
      monaco.editor.tokenize(
        model.getLineContent(position.lineNumber),
        model.getLanguageId(),
      )[0] ?? [];
  } catch {
    // No tokenizer for this language (plugin-contributed language without a
    // Monarch grammar): treat the word as a symbol rather than blocking.
    return null;
  }
  const offset = position.column - 1;
  for (let i = 0; i < tokens.length; i += 1) {
    const token = tokens[i];
    if (token === undefined) break;
    const next = tokens[i + 1]?.offset ?? Number.MAX_SAFE_INTEGER;
    if (offset >= token.offset && offset < next) return token.type;
  }
  return null;
}

/**
 * Ctrl/Cmd-hover hand cursor, applied optimistically. Monaco's own
 * goto-definition decoration only appears after the whole definition
 * round-trip (IPC + language server) resolves; with an out-of-process server
 * that delay is long enough that users click while the pointer is still an
 * I-beam. This marks plausible targets as clickable as soon as the modifier
 * is held: the server is ready, or the offline index already knows the word.
 * Comments / strings / keywords stay text cursors, and a non-candidate word
 * clears the decoration immediately.
 */
function bindNavigationCursor(
  monaco: typeof Monaco,
  editor: Monaco.editor.IStandaloneCodeEditor,
): void {
  const model = editor.getModel();
  if (model === null) return;
  if (!isLspLanguage(model.getLanguageId())) return;

  const decorations = editor.createDecorationsCollection();
  let lastPosition: Monaco.Position | null = null;
  let currentKey: string | null = null;

  const clear = (): void => {
    if (currentKey === null) return;
    decorations.clear();
    currentKey = null;
  };

  const update = (withModifier: boolean): void => {
    const activeModel = editor.getModel();
    if (activeModel === null || lastPosition === null || !withModifier) {
      clear();
      return;
    }
    const position = lastPosition;
    const languageId = activeModel.getLanguageId();
    if (!isLspLanguage(languageId) || lspBlocked(languageId)) {
      clear();
      return;
    }
    const word = activeModel.getWordAtPosition(position);
    if (
      word === null ||
      !isNavigationTokenType(tokenTypeAt(monaco, activeModel, position) ?? "")
    ) {
      clear();
      return;
    }
    const plausible =
      lspReady(languageId) ||
      (getWorkspaceIndex().data?.definitions.get(word.word)?.length ?? 0) > 0;
    if (!plausible) {
      clear();
      return;
    }
    const key = position.lineNumber + ":" + word.startColumn + ":" + word.endColumn;
    if (key === currentKey) return;
    currentKey = key;
    decorations.set([
      {
        range: new monaco.Range(
          position.lineNumber,
          word.startColumn,
          position.lineNumber,
          word.endColumn,
        ),
        options: {
          inlineClassName: "nuomi-ctrl-nav-cursor",
        },
      },
    ]);
  };

  editor.onMouseMove((e) => {
    lastPosition = e.target.position;
    update(e.event.ctrlKey || e.event.metaKey);
  });
  editor.onKeyDown((e) => {
    if (e.keyCode === monaco.KeyCode.Ctrl || e.keyCode === monaco.KeyCode.Meta) {
      update(true);
    }
  });
  editor.onKeyUp((e) => {
    if (e.keyCode === monaco.KeyCode.Ctrl || e.keyCode === monaco.KeyCode.Meta) {
      clear();
    }
  });
  editor.onDidScrollChange(clear);
  editor.onDidChangeModel(clear);
  editor.onDidDispose(clear);
}

/**
 * Per-editor file-sync binding. Re-binding (LSP bridge re-enabled, editor
 * extension version bump) must dispose the previous listeners first —
 * otherwise every edit would send duplicate didChange batches and the old
 * document would never be closed.
 */
const fileSyncDisposers = new WeakMap<Monaco.editor.IStandaloneCodeEditor, () => void>();

/** Navigation-cursor listeners are input-level; bind once per editor. */
const navCursorBound = new WeakSet<Monaco.editor.IStandaloneCodeEditor>();

function bindFileSync(monaco: typeof Monaco, editor: Monaco.editor.IStandaloneCodeEditor): void {
  const model = editor.getModel();
  if (model === null) return;
  // Server-defined virtual documents (jdt://) are read-only snapshots fetched
  // on demand; they are not documents the server opened, so didOpen/didChange
  // would only confuse it.
  if (model.uri.scheme !== "file") return;
  const language = model.getLanguageId();
  if (!isLspLanguage(language)) return;
  // Dynamic (plugin-contributed) languages are wired the first time an
  // editor of that language mounts; static fallback languages are seeded the
  // same way, so provider availability never depends on activation order.
  ensureLspLanguageWired(monaco, language);
  if (!navCursorBound.has(editor)) {
    navCursorBound.add(editor);
    bindNavigationCursor(monaco, editor);
  }
  // Drop the previous binding (if any) before wiring a new one.
  fileSyncDisposers.get(editor)?.();

  let rootUri = "";
  let docUri = "";
  let disposed = false;
  let debounceTimer: ReturnType<typeof setTimeout> | undefined;
  let pendingChanges: Array<{ range?: [number, number, number, number] | null; text: string }> = [];

  const closeDoc = (): void => {
    if (disposed) return;
    disposed = true;
    if (debounceTimer !== undefined) clearTimeout(debounceTimer);
    if (docUri === "") return;
    const modelUri = model.uri.toString();
    docModelUriByAbs.delete(docUri);
    releaseDocSeq(modelUri);
    void ipc.lspDidClose(language, rootUri, docUri).catch(() => {});
  };

  void resolveDocContext(model).then((ctx) => {
    if (disposed || ctx === null) return;
    rootUri = ctx.rootUri;
    docUri = ctx.docUri;
    const modelUri = model.uri.toString();
    docModelUriByAbs.set(docUri, modelUri);
    resetDocSeq(modelUri);
    // A freshly opened/rebound document invalidates markers left behind by a
    // previous server session (install swap, restart, failed spawn). The
    // current server republishes the authoritative list.
    monaco.editor.setModelMarkers(model, "lsp", []);
    void ipc
      .lspDidOpen(
        language,
        rootUri,
        docUri,
        language,
        seqOfDoc(modelUri),
        model.getValue(),
      )
      .then(() => {
        // The server started; remember it so no later tab can nag about it.
        sessionOffered.add(language);
      })
      .catch((error: unknown) => {
        // Silent failures here used to look like a permanently "not_started"
        // badge; surface the reason to the console for diagnosis.
        console.warn(`[lsp] didOpen failed for ${language} (${docUri}):`, error);
        // VS-3: a spawn failure is the only case an install offer can fix.
        void maybeOfferLspInstall(language, error);
      });
  });

  const disposables: Monaco.IDisposable[] = [
    editor.onDidChangeModelContent((e) => {
      if (docUri === "") return;
      // Same-tick edits share one doc version: append in event order (Monaco
      // lists changes within one event backwards; LSP applies sequentially,
      // which is exactly the wire semantics for an ordered array).
      pendingChanges.push(...monacoChangesToLsp(e.changes));
      if (debounceTimer !== undefined) clearTimeout(debounceTimer);
      debounceTimer = setTimeout(() => {
        debounceTimer = undefined;
        if (disposed || docUri === "" || pendingChanges.length === 0) return;
        const modelUri = model.uri.toString();
        const seq = bumpDocSeq(modelUri);
        const batch = pendingChanges;
        pendingChanges = [];
        void ipc.lspDidChange(language, rootUri, docUri, seq, batch).catch(() => {});
      }, DID_CHANGE_DEBOUNCE_MS);
    }),
    editor.onDidDispose(closeDoc),
  ];
  fileSyncDisposers.set(editor, () => {
    for (const disposable of disposables) disposable.dispose();
    fileSyncDisposers.delete(editor);
    closeDoc();
  });
}

/**
 * Drops LSP-owned markers from a model. The bridge is the only authority for
 * editor diagnostics (ADR-0041); once it is switched off, its red squiggles
 * must not linger on the model as if the file were still being checked.
 */
export function clearLspMarkers(monaco: typeof Monaco, model: Monaco.editor.ITextModel): void {
  monaco.editor.setModelMarkers(model, "lsp", []);
}

/**
 * Forwarded by the save pipeline (MonacoTab Ctrl+S) after a successful write:
 * LSP servers key things like formatting/diagnostics off didSave.
 */
export function notifyDocSaved(language: string, modelUri: string, text: string): void {
  if (!isLspLanguage(language)) return;
  void resolveDocUri(modelUri).then((ctx) => {
    if (ctx === null) return;
    void ipc.lspDidSave(language, ctx.rootUri, ctx.docUri, text).catch(() => {});
  });
}

// --- rename flow (prepare → inline panel → workspace edit apply) ----------------

interface RenameContext {
  modelUri: string;
  /** Absolute document URI (what the server knows the document by). */
  docUri: string;
  language: string;
  root: string;
  line: number;
  character: number;
}

interface RenamePanelState {
  open: boolean;
  oldName: string;
  ctx: RenameContext | null;
  close: () => void;
  begin: (start: RenameContext & { oldName: string }) => void;
}

export const useRenamePanelStore = create<RenamePanelState>((set) => ({
  open: false,
  oldName: "",
  ctx: null,
  close: () => set({ open: false, ctx: null }),
  begin: ({ oldName, modelUri, docUri, language, root, line, character }) =>
    set({
      open: true,
      oldName,
      ctx: { modelUri, docUri, language, root, line, character },
    }),
}));

/** F2 entry: validate with prepareRename, then open the inline rename panel. */
export async function startRename(editor: Monaco.editor.IStandaloneCodeEditor): Promise<void> {
  const model = editor.getModel();
  if (model === null) return;
  const language = model.getLanguageId();
  const position = editor.getPosition();
  if (position === null) return;
  const ctx = await resolveDocContext(model);
  if (!isLspLanguage(language) || ctx === null || lspBlocked(language)) {
    toast.error(i18n.t("editor.rename.unavailable"));
    return;
  }
  const prepareId = nextReqId();
  const modelUri = model.uri.toString();
  const prepare = await withTimeout(
    ipc.lspPrepareRename(language, ctx.rootUri, ctx.docUri, {
      id: prepareId,
      seq: seqOfDoc(modelUri),
      line: position.lineNumber - 1,
      character: position.column - 1,
    }),
    NAVIGATION_TIMEOUT_MS,
  );
  if (prepare === null || typeof prepare !== "object") {
    cancelRequest(prepareId);
    toast.error(i18n.t("editor.rename.unavailable"));
    return;
  }
  const p = prepare as Record<string, unknown>;
  const range = safeRange(p.range !== undefined ? p.range : prepare);
  if (range === null) {
    toast.error(i18n.t("editor.rename.unavailable"));
    return;
  }
  const oldName =
    typeof p.placeholder === "string" && p.placeholder !== ""
      ? p.placeholder
      : model.getValueInRange({
          startLineNumber: range.start.line + 1,
          startColumn: range.start.character + 1,
          endLineNumber: range.end.line + 1,
          endColumn: range.end.character + 1,
        });
  useRenamePanelStore.getState().begin({
    oldName,
    modelUri,
    docUri: ctx.docUri,
    language,
    root: ctx.root,
    line: position.lineNumber - 1,
    character: position.column - 1,
  });
}

/** Applies the LSP WorkspaceEdit: open models first, disk round-trip for the rest. */
async function confirmRename(monaco: typeof Monaco, newName: string): Promise<void> {
  const { ctx, close } = useRenamePanelStore.getState();
  if (ctx === null) return;
  close();
  const { modelUri, docUri, language, root, line, character } = ctx;
  const renameId = nextReqId();
  const result = await withTimeout(
    ipc.lspRename(language, lspFileUri(root), docUri, {
      id: renameId,
      seq: seqOfDoc(modelUri),
      line,
      character,
      newName,
    }),
    NAVIGATION_TIMEOUT_MS * 2,
  );
  if (result === null) cancelRequest(renameId);
  const changes = parseWorkspaceEdit(result);
  if (changes.length === 0) {
    toast.error(i18n.t("editor.rename.failed"));
    return;
  }
  let applied = 0;
  const failed: string[] = [];
  for (const file of changes) {
    const uri = monaco.Uri.parse(file.uri);
    const model = monaco.editor.getModel(uri);
    if (model !== null) {
      const edits = [...file.edits]
        .sort((a, b) => {
          const sa = a.range.start.line * 1000 + a.range.start.character;
          const sb = b.range.start.line * 1000 + b.range.start.character;
          return sb - sa;
        })
        .map((e) => ({ range: lspRangeToIRange(e.range), text: e.newText }));
      model.pushEditOperations([], edits, () => []);
      applied += 1;
      continue;
    }
    const relative = lspUriToRelativePath(uri.fsPath, root);
    const workspaceId = useUiStore.getState().activeWorkspaceId;
    if (relative === null || workspaceId === null) {
      failed.push(uri.fsPath);
      continue;
    }
    try {
      const content = await ipc.readFile(relative, workspaceId);
      const next = applyLspTextEdits(content, file.edits);
      await ipc.writeFile(relative, next, workspaceId);
      updateFileIndex(relative, next);
      applied += 1;
    } catch {
      failed.push(relative);
    }
  }
  if (failed.length > 0) {
    toast.error(`${i18n.t("editor.rename.failed")}: ${failed.join(", ")}`);
  } else {
    toast.success(`${i18n.t("editor.rename.applied", { count: applied })} · ${newName}`);
  }
}

/** Inline rename input (VSCode-style floating widget at the editor top). */
function LspRenamePanel(): ReactNode {
  const { t } = useTranslation();
  const open = useRenamePanelStore((s) => s.open);
  const oldName = useRenamePanelStore((s) => s.oldName);
  const close = useRenamePanelStore((s) => s.close);
  const [value, setValue] = useState(oldName);
  const inputRef = useRef<HTMLInputElement | null>(null);
  const rootRef = useRef<HTMLDivElement>(null);
  useClickOutside([rootRef], { enabled: open, onOutside: close });

  useEffect(() => {
    if (!open) return;
    setValue(oldName);
    requestAnimationFrame(() => {
      inputRef.current?.focus();
      inputRef.current?.select();
    });
  }, [open, oldName]);

  const confirm = async (): Promise<void> => {
    const monaco = await import("monaco-editor");
    const name = value.trim();
    if (name === "" || name === oldName) {
      close();
      return;
    }
    close();
    await confirmRename(monaco, name);
  };

  if (!open) return null;
  return (
    <div
      ref={rootRef}
      role="dialog"
      aria-label={t("editor.rename.menuLabel")}
      className="absolute left-1/2 top-2 z-30 -translate-x-1/2"
    >
      <input
        ref={inputRef}
        data-testid="lsp-rename-input"
        value={value}
        onChange={(e) => setValue(e.target.value)}
        onKeyDown={(e) => {
          if (e.key === "Enter") {
            e.preventDefault();
            void confirm();
          } else if (e.key === "Escape") {
            e.preventDefault();
            close();
          }
        }}
        className="w-72 rounded border border-ink-muted/40 bg-surface-raised px-2 py-1 font-mono text-xs text-ink shadow-lg outline-none focus-visible:ring-2 focus-visible:ring-ink-accent"
      />
    </div>
  );
}

// --- typeDefinition / implementation / codeAction (ADR-0031 M3) -----------------

export function makeTypeDefinitionProvider(monaco: typeof Monaco, language: string): Monaco.languages.TypeDefinitionProvider {
  return {
    async provideTypeDefinition(model, position, token): Promise<Monaco.languages.Definition | undefined> {
      if (lspBlocked(language)) return undefined;
      const ctx = await resolveDocContext(model);
      if (ctx === null) return undefined;
      const id = nextReqId();
      token.onCancellationRequested(() => cancelRequest(id));
      const result = await withTimeout(
        ipc.lspTypeDefinition(language, ctx.rootUri, ctx.docUri, {
          id,
          seq: seqOfDoc(model.uri.toString()),
          line: position.lineNumber - 1,
          character: position.column - 1,
        }),
        NAVIGATION_TIMEOUT_MS,
      );
      if (result === null) {
        cancelRequest(id);
        return undefined;
      }
      const locations = safeLocations(result);
      if (locations.length === 0) return undefined;
      await preloadExternalNavModels(monaco, locations, language, ctx.rootUri);
      return locations.map((loc) => ({
        uri: monacoUriFor(monaco, loc.uri),
        range: lspRangeToMonaco(monaco, loc.range),
      }));
    },
  };
}

export function makeImplementationProvider(monaco: typeof Monaco, language: string): Monaco.languages.ImplementationProvider {
  return {
    async provideImplementation(model, position, token): Promise<Monaco.languages.Definition | undefined> {
      if (lspBlocked(language)) return undefined;
      const ctx = await resolveDocContext(model);
      if (ctx === null) return undefined;
      const id = nextReqId();
      token.onCancellationRequested(() => cancelRequest(id));
      const result = await withTimeout(
        ipc.lspImplementation(language, ctx.rootUri, ctx.docUri, {
          id,
          seq: seqOfDoc(model.uri.toString()),
          line: position.lineNumber - 1,
          character: position.column - 1,
        }),
        NAVIGATION_TIMEOUT_MS,
      );
      if (result === null) {
        cancelRequest(id);
        return undefined;
      }
      const locations = safeLocations(result);
      if (locations.length === 0) return undefined;
      await preloadExternalNavModels(monaco, locations, language, ctx.rootUri);
      return locations.map((loc) => ({
        uri: monacoUriFor(monaco, loc.uri),
        range: lspRangeToMonaco(monaco, loc.range),
      }));
    },
  };
}

export function makeDeclarationProvider(monaco: typeof Monaco, language: string): Monaco.languages.DeclarationProvider {
  return {
    async provideDeclaration(model, position, token): Promise<Monaco.languages.Definition | undefined> {
      if (lspBlocked(language)) return undefined;
      const ctx = await resolveDocContext(model);
      if (ctx === null) return undefined;
      const id = nextReqId();
      token.onCancellationRequested(() => cancelRequest(id));
      const result = await withTimeout(
        ipc.lspDeclaration(language, ctx.rootUri, ctx.docUri, {
          id,
          seq: seqOfDoc(model.uri.toString()),
          line: position.lineNumber - 1,
          character: position.column - 1,
        }),
        NAVIGATION_TIMEOUT_MS,
      );
      if (result === null) {
        cancelRequest(id);
        return undefined;
      }
      const locations = safeLocations(result.items);
      if (locations.length === 0) return undefined;
      await preloadExternalNavModels(monaco, locations, language, ctx.rootUri);
      return locations.map((loc) => ({
        uri: monacoUriFor(monaco, loc.uri),
        range: lspRangeToMonaco(monaco, loc.range),
      }));
    },
  };
}

/** Monaco marker severity → LSP diagnostic severity (8/4/2/1 → 1/2/3/4). */
function markerSeverityToLsp(severity: Monaco.MarkerSeverity): number {
  if (severity >= 8) return 1;
  if (severity >= 4) return 2;
  if (severity >= 2) return 3;
  return 4;
}

/** Monaco markers → LSP diagnostics for the codeAction request context. */
function markersToLspDiagnostics(markers: Monaco.editor.IMarker[]): JsonValue[] {
  return markers.map((m) => ({
    range: {
      start: { line: m.startLineNumber - 1, character: m.startColumn - 1 },
      end: { line: m.endLineNumber - 1, character: m.endColumn - 1 },
    },
    message: m.message,
    severity: markerSeverityToLsp(m.severity),
    ...(m.source !== undefined ? { source: m.source } : {}),
    ...(m.code !== undefined ? { code: String(m.code) } : {}),
  }));
}

/**
 * LSP CodeAction[] → Monaco CodeAction[]. Only edit-bearing actions map
 * (command-only actions are skipped — LSP command execution is out of
 * scope); the WorkspaceEdit uses the same dual-shape parser as rename. The
 * converted edits keep every file: Monaco applies open models natively, and
 * quick fixes are single-file in practice.
 */
export function lspCodeActionsToMonaco(
  raw: unknown[],
  uriFactory: (uri: string) => Monaco.Uri,
): Monaco.languages.CodeAction[] {
  const result: Monaco.languages.CodeAction[] = [];
  for (const item of raw) {
    if (typeof item !== "object" || item === null) continue;
    const ca = item as Record<string, unknown>;
    if (typeof ca.title !== "string") continue;
    if (typeof ca.command === "string" || typeof ca.command === "object") continue; // command-only
    if (ca.edit === undefined || typeof ca.edit !== "object" || ca.edit === null) continue;
    const files = parseWorkspaceEdit(ca.edit);
    if (files.length === 0) continue;
    const edits: Monaco.languages.IWorkspaceTextEdit[] = [];
    for (const file of files) {
      for (const e of file.edits) {
        edits.push({
          resource: uriFactory(file.uri),
          // versionId omitted: the standalone bulk edit service only checks
          // it when a number is provided — omitting avoids stale-model errors.
          versionId: undefined,
          textEdit: { range: lspRangeToIRange(e.range), text: e.newText },
        });
      }
    }
    result.push({
      title: ca.title,
      kind: typeof ca.kind === "string" ? ca.kind : undefined,
      diagnostics: [],
      edit: { edits },
    });
  }
  return result;
}

export function makeCodeActionProvider(monaco: typeof Monaco, language: string): Monaco.languages.CodeActionProvider {
  return {
    async provideCodeActions(model, range, _ctx, token): Promise<Monaco.languages.CodeActionList | undefined> {
      if (lspBlocked(language)) return undefined;
      const ctx = await resolveDocContext(model);
      if (ctx === null) return undefined;
      const markers = monaco.editor.getModelMarkers({ resource: model.uri });
      const diagnostics = markersToLspDiagnostics(markers);
      const id = nextReqId();
      token.onCancellationRequested(() => cancelRequest(id));
      const result = await withTimeout(
        ipc.lspCodeAction(language, ctx.rootUri, ctx.docUri, {
          id,
          seq: seqOfDoc(model.uri.toString()),
          line: range.startLineNumber - 1,
          character: range.startColumn - 1,
          diagnostics,
        }),
        REQUEST_TIMEOUT_MS,
      );
      if (result === null || !Array.isArray(result)) {
        cancelRequest(id);
        return undefined;
      }
      const actions = lspCodeActionsToMonaco(result, (u) => monaco.Uri.parse(u));
      return actions.length > 0 ? { actions, dispose() {} } : undefined;
    },
  };
}

const DIAGNOSTIC_SEVERITY_ERROR = 8;
const DIAGNOSTIC_SEVERITY_WARNING = 4;
const DIAGNOSTIC_SEVERITY_INFO = 2;
const DIAGNOSTIC_SEVERITY_HINT = 1;

function lspDiagnosticToMarker(
  diag: Record<string, unknown>,
): Monaco.editor.IMarkerData | null {
  const range = safeRange(diag.range);
  if (range === null) return null;
  const severityNum = typeof diag.severity === "number" ? diag.severity : 1;
  const severity =
    severityNum === 1
      ? DIAGNOSTIC_SEVERITY_ERROR
      : severityNum === 2
        ? DIAGNOSTIC_SEVERITY_WARNING
        : severityNum === 3
          ? DIAGNOSTIC_SEVERITY_INFO
          : severityNum === 4
            ? DIAGNOSTIC_SEVERITY_HINT
            : DIAGNOSTIC_SEVERITY_ERROR;
  const message = typeof diag.message === "string" ? diag.message : "";
  if (message.length === 0) return null;
  const source = typeof diag.source === "string" ? diag.source : undefined;
  const code = typeof diag.code === "string" ? diag.code : undefined;
  return {
    severity: severity as Monaco.MarkerSeverity,
    message,
    source,
    code,
    startLineNumber: range.start.line + 1,
    startColumn: range.start.character + 1,
    endLineNumber: range.end.line + 1,
    endColumn: range.end.character + 1,
  };
}

function hasTauriRuntime(): boolean {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
}

function LspDiagnosticsListener(): ReactNode {
  useEffect(() => {
    if (!hasTauriRuntime()) return undefined;
    let unlisten: (() => void) | undefined;
    let cancelled = false;
    void import("@tauri-apps/api/event")
      .then(({ listen }) =>
        listen<{
          language: string;
          method: string;
          params: { uri?: string; diagnostics?: unknown[] };
        }>("lsp://textDocument/publishDiagnostics", (e) => {
          const payload = e.payload;
          if (payload === undefined || payload === null) return;
          const uri = payload.params?.uri;
          const diagnostics = payload.params?.diagnostics;
          if (uri === undefined || !Array.isArray(diagnostics)) return;
          // The server keys diagnostics by the absolute URI we sent it; map
          // back onto the workspace-relative model.
          const modelUri = docModelUriByAbs.get(uri) ?? uri;
          void import("monaco-editor").then((monaco) => {
            const model = monaco.editor.getModel(monaco.Uri.parse(modelUri));
            if (model === null) return;
            const markers: Monaco.editor.IMarkerData[] = [];
            for (const diag of diagnostics) {
              if (typeof diag !== "object" || diag === null) continue;
              const marker = lspDiagnosticToMarker(diag as Record<string, unknown>);
              if (marker !== null) markers.push(marker);
            }
            monaco.editor.setModelMarkers(model, "lsp", markers);
          });
        }),
      )
      .then((fn) => {
        if (cancelled) fn();
        else unlisten = fn;
      });
    return () => {
      cancelled = true;
      unlisten?.();
    };
  }, []);
  return null;
}

/**
 * Languages whose Monaco providers are already registered. Providers are
 * wired lazily on the first editor mount of a language, because the
 * authoritative language set arrives from the SDK registry after activation
 * (ADR-0037) — a one-shot loop over a static list would miss plugin languages.
 */
const wiredLanguages = new Set<string>();

/** Test-only: forget provider wiring so a fresh language set can re-register. */
export function resetLspWiringForTest(): void {
  wiredLanguages.clear();
}

/** Registers every LSP provider for a language once (idempotent). */
export function ensureLspLanguageWired(monaco: typeof Monaco, language: string): void {
  if (!isLspLanguage(language) || wiredLanguages.has(language)) return;
  wiredLanguages.add(language);
  monaco.languages.registerCompletionItemProvider(language, makeCompletionProvider(monaco, language));
  monaco.languages.registerSignatureHelpProvider(language, makeSignatureHelpProvider(language));
  monaco.languages.registerHoverProvider(language, makeHoverProvider(language));
  monaco.languages.registerDefinitionProvider(language, makeDefinitionProvider(monaco, language));
  monaco.languages.registerDeclarationProvider(language, makeDeclarationProvider(monaco, language));
  monaco.languages.registerReferenceProvider(language, makeReferenceProvider(monaco, language));
  monaco.languages.registerDocumentSymbolProvider(language, makeDocumentSymbolProvider(language));
  monaco.languages.registerTypeDefinitionProvider(language, makeTypeDefinitionProvider(monaco, language));
  monaco.languages.registerImplementationProvider(language, makeImplementationProvider(monaco, language));
  monaco.languages.registerCodeActionProvider(language, makeCodeActionProvider(monaco, language));
  monaco.languages.registerDocumentFormattingEditProvider(
    language,
    makeFormattingProvider(monaco, language),
  );
}

export const lspBridgeExtension = {
  id: EXT_ID,
  titleI18nKey: "editor.ext.lspBridge",
  contribute(ctx: EditorExtContext): void {
    ctx.registerEditorReady((monaco, editor) => {
      ensureLspEditorOpener(monaco);
      bindFileSync(monaco, editor);
      const model = editor.getModel();
      const language = model?.getLanguageId() ?? null;
      if (model !== null && language !== null && isLspLanguage(language)) {
        ensureLspLanguageWired(monaco, language);
        // F2 overrides Monaco's built-in rename: the standalone bulk edit
        // service throws on edits targeting not-yet-open models, so the
        // WorkspaceEdit application must go through our own pipeline.
        editor.addCommand(monaco.KeyCode.F2, () => {
          void startRename(editor);
        });
        editor.addAction({
          id: "nuomi.lspRenameSymbol",
          label: i18n.t("editor.rename.menuLabel"),
          keybindings: [monaco.KeyCode.F2],
          contextMenuGroupId: "navigation",
          run: () => {
            void startRename(editor);
          },
        });
        // ADR-0031 M3: explicit entries for the type-definition and
        // implementation variants (Monaco binds no default chord for type
        // definition; Ctrl+F12 mirrors VSCode's Go to Implementations).
        // Cross-file jumps land through the registered opener.
        editor.addAction({
          id: "nuomi.goToTypeDefinition",
          label: i18n.t("editor.nav.goToTypeDefinition"),
          contextMenuGroupId: "navigation",
          run: () => {
            void editor.getAction("editor.action.goToTypeDefinition")?.run();
          },
        });
        editor.addAction({
          id: "nuomi.goToImplementation",
          label: i18n.t("editor.nav.goToImplementation"),
          keybindings: [monaco.KeyMod.CtrlCmd | monaco.KeyCode.F12],
          contextMenuGroupId: "navigation",
          run: () => {
            void editor.getAction("editor.action.goToImplementation")?.run();
          },
        });
        editor.addAction({
          id: "nuomi.goToDeclaration",
          label: i18n.t("editor.nav.goToDeclaration"),
          contextMenuGroupId: "navigation",
          run: () => {
            void editor.getAction("editor.action.goToDeclaration")?.run();
          },
        });
        editor.addAction({
          id: "nuomi.goToReferences",
          label: i18n.t("editor.nav.goToReferences"),
          keybindings: [monaco.KeyMod.Shift | monaco.KeyCode.F12],
          contextMenuGroupId: "navigation",
          run: () => {
            void editor.getAction("editor.action.goToReferences")?.run();
          },
        });
      }
    });
    ctx.registerOverlay({ id: `${EXT_ID}.diagnostics`, Component: LspDiagnosticsListener });
    // The status badge moved into the editor status bar (MonacoTab bottom
    // strip, via lib/lsp-status-badge.ts) — no overlay here anymore.
    ctx.registerOverlay({ id: `${EXT_ID}.rename`, Component: LspRenamePanel });
    ctx.reportCapability("lsp.completion");
    ctx.reportCapability("lsp.signatureHelp");
    ctx.reportCapability("lsp.hover");
    ctx.reportCapability("lsp.definition");
    ctx.reportCapability("lsp.declaration");
    ctx.reportCapability("lsp.references");
    ctx.reportCapability("lsp.documentSymbol");
    ctx.reportCapability("lsp.rename");
    ctx.reportCapability("lsp.typeDefinition");
    ctx.reportCapability("lsp.implementation");
    ctx.reportCapability("lsp.codeAction");
    ctx.reportCapability("lsp.formatting");
    ctx.reportCapability("lsp.diagnostics");
  },
} as const;
