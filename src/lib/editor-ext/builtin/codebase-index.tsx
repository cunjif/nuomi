/**
 * Builtin codebase-index extension (需求重构 2): automatic, in-app workspace
 * code index driving VSCode-style navigation — no Agent, no external MCP.
 *
 * - An invisible overlay kicks off `reindexWorkspace()` whenever the
 *   workspace root appears/changes (the workspace query is shared with the
 *   shell, so it fires once the kernel is ready).
 * - Registers Monaco definition/reference providers backed by the index.
 *   Ctrl+Click / Shift+F12 use Monaco's native peek (all locations are
 *   returned); F12 jumps straight to the single definition or opens the
 *   navigation picker when a symbol has several; Alt+F1 opens the
 *   references panel with line snippets. Cross-file jumps go through
 *   uiStore.openFile + the pending-jump plumbing (with a landing flash).
 */
import type { ReactNode } from "react";
import { useEffect, useRef } from "react";
import { useClickOutside } from "../../../components/ui/useClickOutside";
import { create } from "zustand";
import { useQuery } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import type * as Monaco from "monaco-editor";
import type { EditorExtContext } from "../types";
import { getOutlineProviders } from "../registry";
import { ipc } from "../../../lib/ipc/client";
import { i18n } from "../../../i18n";
import { useUiStore } from "../../../lib/store/uiStore";
import {
  jumpBack,
  jumpForward,
  getWorkspaceIndex,
  reindexWorkspace,
  requestOpenSymbol,
  type ReferenceHit,
} from "../indexer/workspace-index";
import { LSP_LANGUAGES, lspBlocked, lspReady, nextReqId, seqOfDoc } from "./lsp-bridge";
import { absoluteDocUri, lspFileUri } from "./lsp-uri";
import type { LspCallHierarchyItemDto } from "../../../lib/ipc/client";
import { groupByPath } from "./outline-symbols";

export const EXT_ID = "builtin.codebase-index";

const NAV_LANGUAGES = [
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

/** References panel cap (ADR-0032 R3): LSP results beyond this are truncated
 * with an explicit notice instead of freezing the DOM. */
const REFERENCES_PANEL_CAP = 500;

function wordAt(model: Monaco.editor.ITextModel, position: Monaco.Position): string | null {
  const word = model.getWordAtPosition(position);
  return word === null ? null : word.word;
}

/**
 * Providers only run once the lazy Monaco kernel is loaded, so the Uri
 * constructor comes from a dynamic import of the same chunk (no eager
 * monaco in the main bundle).
 */
async function fileLocation(path: string, range: { startLineNumber: number; endColumn: number }): Promise<Monaco.languages.Location> {
  const { Uri } = await import("monaco-editor");
  return {
    uri: Uri.parse(`file:///${path.replaceAll("\\", "/")}`),
    range: {
      startLineNumber: range.startLineNumber,
      startColumn: 1,
      endLineNumber: range.startLineNumber,
      endColumn: range.endColumn,
    },
  };
}

const definitionProvider: Monaco.languages.DefinitionProvider = {
  async provideDefinition(model, position) {
    // The server's definition wins when it is ready — Monaco collects every
    // provider's locations, so index hits would pollute the peek list.
    if (lspReady(model.getLanguageId())) return null;
    const word = wordAt(model, position);
    if (word === null) return null;
    let hits = getWorkspaceIndex().data?.definitions.get(word) ?? [];
    // Index not built yet (or word unindexed): fall back to an on-the-fly
    // outline scan of the open file so in-file navigation still works.
    if (hits.length === 0) {
      const language = model.getLanguageId();
      const local = getOutlineProviders()
        .filter((p) => p.languages.includes("*") || p.languages.includes(language))
        .flatMap((p) => p.provideSymbols({ path: "", language, content: model.getValue() }))
        .find((s) => s.name === word);
      if (local !== undefined) {
        // Same-file fallback: target the open model's own URI (an empty
        // path used to produce `file:///` and Monaco dropped the jump).
        const line = local.range.start.line + 1;
        return {
          uri: model.uri,
          range: { startLineNumber: line, startColumn: 1, endLineNumber: line, endColumn: 1 },
        };
      }
      return null;
    }
    hits = hits.slice();
    // Same-file definitions first (VSCode-like preference).
    const modelPath = model.uri.path.replace(/^\//, "");
    hits.sort((a, b) => Number(b.path === modelPath) - Number(a.path === modelPath));
    return Promise.all(
      hits.map((d) => fileLocation(d.path, { startLineNumber: d.line + 1, endColumn: (d.signature.length || 1) + 1 })),
    );
  },
};

const referenceProvider: Monaco.languages.ReferenceProvider = {
  async provideReferences(model, position) {
    if (lspReady(model.getLanguageId())) return null;
    const word = wordAt(model, position);
    if (word === null) return null;
    const hits = getWorkspaceIndex().data?.references.get(word);
    if (hits === undefined || hits.length === 0) return null;
    return Promise.all(hits.map((r) => fileLocation(r.path, { startLineNumber: r.line + 1, endColumn: 1 })));
  },
};

// --- navigation picker / references side panel ---------------------------------

interface NavHit {
  path: string;
  line: number;
  text: string;
  /** B2: serialized CallHierarchyItem — present only on hierarchy hits; the
   * expand button feeds it back as the direction query's item. */
  itemJson?: string;
  /** B2: tree depth (0 = root level). Depth 3 is the recursion cap. */
  depth?: number;
}

/** Wire shape of `lsp_references_stream` channel messages (ADR-0032 R4-3f;
 * structural mirror of the bindings' LspRefStreamMessageDto). */
type NavStreamMessage =
  | { kind: "batch"; source: string; items: Array<{ uri: string; range: { start: { line: number } } }> }
  | { kind: "done"; total: number };

export interface NavPanelOptions {
  /** Result provenance shown as a badge: "lsp" (exact) vs "index" (local). */
  source?: string | null;
  /** How many hits were dropped beyond the panel cap (0 = none). */
  truncated?: number;
}

/** Panel content kind (ADR-0032 R4-10): references (Alt+F1) vs call
 * hierarchy directions (Alt+Shift+H / Ctrl+Alt+H). */
type NavPanelKind = "references" | "incoming" | "outgoing" | "supertypes" | "subtypes";

interface NavPanelState {
  open: boolean;
  word: string;
  kind: NavPanelKind;
  hits: NavHit[];
  source: string | null;
  loading: boolean;
  truncated: number;
  close: () => void;
  /** Immediate display of a query still in flight (loading=true). */
  showLoading: (word: string, kind: NavPanelKind) => void;
  show: (word: string, hits: NavHit[], opts?: NavPanelOptions & { kind?: NavPanelKind }) => void;
  /** Stream mode (R4-3f): append a batch if the panel is still on this word. */
  appendHits: (word: string, hits: NavHit[], source: string) => void;
  /** Stream mode: close the stream with the server-side deduped total. */
  finalize: (total: number, emitted: number) => void;
  /** Backfills a line snippet once fetched from disk. */
  updateHitText: (path: string, line: number, text: string) => void;
  /** B2 tree expansion: inserts child hits right after the parent hit. */
  insertChildren: (parentIndex: number, children: NavHit[]) => void;
}

export const useNavPanelStore = create<NavPanelState>((set) => ({
  open: false,
  word: "",
  kind: "references" as NavPanelKind,
  hits: [],
  source: null,
  loading: false,
  truncated: 0,
  close: () => set({ open: false }),
  showLoading: (word, kind) =>
    set({ open: true, word, kind, hits: [], source: null, loading: true, truncated: 0 }),
  show: (word, hits, opts) =>
    set({
      open: true,
      word,
      kind: opts?.kind ?? "references",
      hits,
      source: opts?.source ?? null,
      loading: false,
      truncated: opts?.truncated ?? 0,
    }),
  appendHits: (word, hits, source) =>
    set((s) => (s.open && s.word === word ? { hits: [...s.hits, ...hits], source } : {})),
  finalize: (total, emitted) => set({ loading: false, truncated: Math.max(0, total - emitted) }),
  updateHitText: (path, line, text) =>
    set((s) => ({
      hits: s.hits.map((h) => (h.path === path && h.line === line && h.text === "" ? { ...h, text } : h)),
    })),
  insertChildren: (parentIndex, children) =>
    set((s) => {
      if (!s.open) return {};
      const hits = [...s.hits];
      hits.splice(parentIndex + 1, 0, ...children);
      return { hits };
    }),
}));

function toNavHits(hits: ReferenceHit[]): NavHit[] {
  return hits.map((h) => ({ path: h.path, line: h.line, text: h.text }));
}

/** Fetch line snippets for LSP hits (server locations carry no text). Serial
 * reads capped at one pass; failures leave the snippet empty. */
async function fetchMissingLineTexts(hits: NavHit[]): Promise<void> {
  const missingPaths = [...new Set(hits.filter((h) => h.text === "").map((h) => h.path))];
  if (missingPaths.length === 0) return;
  const wsId = useUiStore.getState().activeWorkspaceId;
  if (wsId === null) return;
  for (const path of missingPaths) {
    let lines: string[] | null = null;
    try {
      const content = await ipc.readFile(path, wsId);
      lines = content.split("\n");
    } catch {
      lines = null;
    }
    if (lines === null) continue;
    const { updateHitText } = useNavPanelStore.getState();
    for (const hit of hits.filter((h) => h.path === path && h.text === "")) {
      const text = (lines[hit.line] ?? "").trim();
      if (text !== "") updateHitText(path, hit.line, text);
    }
  }
}

function NavPanel(): ReactNode {
  const { t } = useTranslation();
  const open = useNavPanelStore((s) => s.open);
  const word = useNavPanelStore((s) => s.word);
  const hits = useNavPanelStore((s) => s.hits);
  const source = useNavPanelStore((s) => s.source);
  const kind = useNavPanelStore((s) => s.kind);
  const loading = useNavPanelStore((s) => s.loading);
  const truncated = useNavPanelStore((s) => s.truncated);
  const close = useNavPanelStore((s) => s.close);
  const rootRef = useRef<HTMLDivElement>(null);
  useClickOutside([rootRef], { enabled: open, onOutside: close });

  const grouped = groupByPath(hits);

  // LSP hits carry no line text: backfill snippets from disk once per query.
  useEffect(() => {
    if (!open || loading || hits.length === 0) return;
    let cancelled = false;
    void (async () => {
      const missing = hits.filter((h) => h.text === "");
      if (missing.length === 0) return;
      // Wait one tick so updateHitText writes have settled before re-checking.
      await fetchMissingLineTexts(missing);
      if (cancelled) return;
    })();
    return () => {
      cancelled = true;
    };
  }, [open, loading, hits]);

  if (!open) return null;
  const sourceLabel =
    source === "lsp" ? t("editor.nav.sourceLsp") : source === "index" ? t("editor.nav.sourceIndex") : null;
  const kindLabel =
    kind === "incoming"
      ? t("editor.nav.callers")
      : kind === "outgoing"
        ? t("editor.nav.callees")
        : kind === "supertypes"
          ? t("editor.nav.supertypes")
          : kind === "subtypes"
            ? t("editor.nav.subtypes")
            : t("editor.nav.findReferences");
  return (
    <div
      ref={rootRef}
      role="dialog"
      aria-label={kindLabel}
      className="absolute bottom-4 right-4 z-20 flex max-h-96 w-96 flex-col gap-2 rounded border border-ink-muted/40 bg-surface-raised p-3 shadow-lg"
    >
      <div className="flex items-center justify-between gap-2">
        <h3 className="flex min-w-0 items-center gap-1.5 truncate text-xs font-semibold text-ink">
          <span className="font-mono">{word}</span>
          {sourceLabel !== null && (
            <span className="shrink-0 rounded bg-ink-muted/15 px-1 py-px text-[10px] font-normal text-ink-muted">
              {sourceLabel}
            </span>
          )}
          {!loading && <span className="shrink-0 font-normal text-ink-muted">· {hits.length}</span>}
        </h3>
        <button
          type="button"
          onClick={close}
          aria-label={t("common.close")}
          className="px-1 text-xs text-ink-muted hover:text-ink focus-visible:ring-2 focus-visible:ring-ink-accent"
        >
          ×
        </button>
      </div>
      {loading && <p className="text-xs text-ink-muted">{t("editor.nav.loadingReferences")}</p>}
      {!loading && (
        <ul className="min-h-0 flex-1 overflow-y-auto">
          {hits.length === 0 && (
            <li className="text-xs text-ink-muted">
              {kind === "references"
                ? t("editor.nav.noReferences")
                : kind === "incoming" || kind === "outgoing"
                  ? t("editor.nav.noCalls")
                  : t("editor.nav.noTypes")}
            </li>
          )}
          {grouped.map((group) => (
            <li key={group.path} className="mb-1">
              <div
                className="truncate px-1 py-0.5 text-[10px] font-semibold uppercase tracking-wide text-ink-muted"
                title={group.path}
              >
                {group.path} · {group.items.length}
              </div>
              <ul>
                {group.items.map((hit, i) => {
                  const expandable =
                    (kind === "incoming" || kind === "outgoing" || kind === "supertypes" || kind === "subtypes") &&
                    hit.itemJson !== undefined &&
                    (hit.depth ?? 0) < 3;
                  return (
                    <li key={`${hit.path}-${hit.line}-${i}`}>
                      <div
                        className="flex w-full items-baseline gap-1 rounded px-1 py-0.5 text-left text-xs hover:bg-surface-overlay"
                        style={{ paddingLeft: `${8 + (hit.depth ?? 0) * 14}px` }}
                        title={`${hit.path}:${hit.line + 1}`}
                      >
                        {expandable && (
                          <button
                            type="button"
                            aria-label={t("editor.nav.expandChildren")}
                            onClick={() => {
                              const flatIdx = hits.findIndex(
                                (h) =>
                                  h.path === hit.path && h.line === hit.line && h.depth === hit.depth,
                              );
                              if (flatIdx >= 0) {
                                void expandHierarchyEntry(
                                  boundEditor,
                                  flatIdx,
                                  hit as NavHit & { itemJson: string },
                                  kind as "incoming" | "outgoing" | "supertypes" | "subtypes",
                                  kind === "supertypes" || kind === "subtypes" ? "type" : "call",
                                );
                              }
                            }}
                            className="shrink-0 px-0.5 text-ink-muted hover:text-ink focus-visible:ring-2 focus-visible:ring-ink-accent"
                          >
                            ▸
                          </button>
                        )}
                        <button
                          type="button"
                          onClick={() => {
                            close();
                            requestOpenSymbol(hit.path, hit.line);
                          }}
                          className="flex min-w-0 flex-1 items-baseline gap-2 text-left focus-visible:ring-2 focus-visible:ring-ink-accent"
                        >
                          {hit.text !== "" && (
                            <span className="min-w-0 flex-1 truncate font-mono text-ink">{hit.text}</span>
                          )}
                          <span className="shrink-0 font-mono text-ink-muted">:{hit.line + 1}</span>
                        </button>
                      </div>
                    </li>
                  );
                })}
              </ul>
            </li>
          ))}
          {truncated > 0 && (
            <li className="px-1 py-0.5 text-[10px] text-ink-muted">
              {t("editor.nav.referencesTruncated", { total: hits.length + truncated })}
            </li>
          )}
        </ul>
      )}
    </div>
  );
}

/** B2: the live editor bound by bindEditorCommands — the tree expansion
 * needs the model's URI as the doc context for direction queries. */
let boundEditor: Monaco.editor.IStandaloneCodeEditor | null = null;

/** B2 tree expansion: query the direction for an existing hit's item and
 * insert the children right after it (depth + 1, capped at 3). Reuses the
 * same language/root plumbing as the initial hierarchy query. Module-level
 * so the NavPanel (outside bindEditorCommands) can reach it. */
async function expandHierarchyEntry(
  editor: Monaco.editor.IStandaloneCodeEditor | null,
  hitIndex: number,
  hit: NavHit & { itemJson: string },
  direction: "incoming" | "outgoing" | "supertypes" | "subtypes",
  family: "call" | "type",
): Promise<void> {
  if ((hit.depth ?? 0) >= 3) return;
  const language = editor?.getModel()?.getLanguageId() ?? "";
  if (!LSP_LANGUAGES.includes(language) || lspBlocked(language)) return;
  try {
    const ws = await ipc.getWorkspace();
    const root = ws.root ?? "";
    if (root === "") return;
    const rootUri = lspFileUri(root);
    const model = editor?.getModel() ?? null;
    const docUri = model !== null ? absoluteDocUri(root, model.uri.toString()) : rootUri;
    const req = { id: nextReqId(), seq: seqOfDoc(docUri), line: 0, character: 0 };
    const item = JSON.parse(hit.itemJson) as LspCallHierarchyItemDto;
    const raw: Array<{ item: LspCallHierarchyItemDto }> =
      family === "call"
        ? direction === "incoming"
          ? await ipc.lspIncomingCalls(language, rootUri, docUri, req, item)
          : await ipc.lspOutgoingCalls(language, rootUri, docUri, req, item)
        : direction === "supertypes"
          ? (await ipc.lspSupertypes(language, rootUri, docUri, req, item)).map((i) => ({ item: i }))
          : (await ipc.lspSubtypes(language, rootUri, docUri, req, item)).map((i) => ({ item: i }));
    const { Uri } = await import("monaco-editor");
    const children: NavHit[] = raw.map((entry) => {
      const fsPath = Uri.parse(entry.item.uri).fsPath.replaceAll("\\", "/");
      const rel = fsPath.toLowerCase().startsWith(`${root.toLowerCase()}/`)
        ? fsPath.slice(root.length + 1)
        : fsPath;
      return {
        path: rel,
        line: entry.item.selectionRange.start.line,
        text: entry.item.name,
        itemJson: JSON.stringify(entry.item),
        depth: (hit.depth ?? 0) + 1,
      };
    });
    useNavPanelStore.getState().insertChildren(hitIndex, children);
  } catch {
    // Expansion failure degrades silently — the parent hit stays visible.
  }
}

/** Editor command surface: F12 definition jump/picker, Alt+F1 references,
 * Alt+←/→ navigation history (ADR-0031). */
function bindEditorCommands(monaco: typeof Monaco, editor: Monaco.editor.IStandaloneCodeEditor): void {
  boundEditor = editor;
  const currentWord = (): string | null => {
    const model = editor.getModel();
    if (model === null) return null;
    const position = editor.getPosition() ?? { lineNumber: 1, column: 1 };
    const word = model.getWordAtPosition(position);
    return word === null ? null : word.word;
  };
  const jumpToDefinition = (): void => {
    const model = editor.getModel();
    const language = model?.getLanguageId() ?? "";
    // ADR-0032 follow-up: F12 and Ctrl+Click must use the same source. Once
    // the server is ready the index providers stood down, so delegating to
    // Monaco's built-in action resolves through the LSP definition path
    // (including cross-file jumps through the editor opener).
    if (model !== null && LSP_LANGUAGES.includes(language) && lspReady(language)) {
      void editor.getAction("editor.action.goToDefinition")?.run();
      return;
    }
    const word = currentWord();
    if (word === null) return;
    const defs = getWorkspaceIndex().data?.definitions.get(word) ?? [];
    if (defs.length === 1) {
      const d = defs[0];
      if (d !== undefined) requestOpenSymbol(d.path, d.line);
      return;
    }
    if (defs.length > 1) {
      // Ambiguous symbol: pick from the navigation panel instead of guessing.
      useNavPanelStore
        .getState()
        .show(word, defs.map((d) => ({ path: d.path, line: d.line, text: d.signature })));
    }
  };
  const findReferences = (): void => {
    const word = currentWord();
    if (word === null) return;
    const model = editor.getModel();
    const position = editor.getPosition();
    void findReferencesAsync(word, model, position);
  };

  /** Alt+F1 semantics (ADR-0032 R3/R4-3): the exact LSP references result wins
   * whenever the LS is usable (empty result = symbol genuinely has no
   * references); the local index is the fallback when LSP is blocked,
   * unconfigured, or fails. Results stream in per-provider batches through a
   * Tauri channel (R4-3f) — earlier providers land before slower ones. */
  async function findReferencesAsync(
    word: string,
    model: Monaco.editor.ITextModel | null,
    position: Monaco.Position | null,
  ): Promise<void> {
    const language = model?.getLanguageId() ?? "";
    if (model !== null && position !== null && LSP_LANGUAGES.includes(language) && !lspBlocked(language)) {
      useNavPanelStore.getState().showLoading(word, "references");
      try {
        const ws = await ipc.getWorkspace();
        const root = ws.root ?? "";
        if (root !== "") {
          const rootUri = lspFileUri(root);
          const [{ Channel }, { Uri }] = await Promise.all([
            import("@tauri-apps/api/core"),
            import("monaco-editor"),
          ]);
          const normRoot = root.replaceAll("\\", "/").replace(/\/+$/, "");
          const relativeOf = (uri: string): string | null => {
            const fsPath = Uri.parse(uri).fsPath.replaceAll("\\", "/");
            if (!fsPath.toLowerCase().startsWith(`${normRoot.toLowerCase()}/`)) return null;
            return fsPath.slice(normRoot.length + 1);
          };

          const channel = new Channel<NavStreamMessage>();
          let shown = 0;
          let emitted = 0;
          channel.onmessage = (msg) => {
            if (msg.kind === "batch") {
              const hits: NavHit[] = [];
              for (const loc of msg.items) {
                if (shown >= REFERENCES_PANEL_CAP) break;
                const relative = relativeOf(loc.uri);
                if (relative === null) continue;
                hits.push({ path: relative, line: loc.range.start.line, text: "" });
                shown += 1;
                emitted += 1;
              }
              if (hits.length > 0) {
                useNavPanelStore.getState().appendHits(word, hits, msg.source);
              }
            } else if (msg.kind === "done") {
              const { finalize } = useNavPanelStore.getState();
              finalize(msg.total, emitted);
            }
          };

          await ipc.lspReferencesStream(
            language,
            rootUri,
            absoluteDocUri(root, model.uri.toString()),
            {
              id: nextReqId(),
              seq: seqOfDoc(model.uri.toString()),
              line: position.lineNumber - 1,
              character: position.column - 1,
            },
            channel,
          );
          return;
        }
      } catch {
        // LSP failed — fall through to the local index.
        useNavPanelStore.getState().close();
      }
    }
    useNavPanelStore.getState().show(word, toNavHits(getWorkspaceIndex().data?.references.get(word) ?? []), {
      kind: "references",
      source: "index",
    });
  }

  editor.addCommand(monaco.KeyCode.F12, jumpToDefinition);
  editor.addCommand(monaco.KeyMod.Alt | monaco.KeyCode.F1, findReferences);

  // Call hierarchy (ADR-0032 R4-10): Alt+Shift+H = incoming (callers),
  // Ctrl+Alt+H = outgoing (callees). VSCode chord semantics, panel-reuse.
  const showCallHierarchy = (direction: "incoming" | "outgoing"): void => {
    const word = currentWord();
    if (word === null) return;
    const model = editor.getModel();
    const position = editor.getPosition();
    void showHierarchyAsync(word, model, position, direction, "call");
  };

  // Type hierarchy (ADR-0032 R4-12): same panel plumbing, type-direction
  // queries — supertypes = parents, subtypes = children.
  const showTypeHierarchy = (direction: "supertypes" | "subtypes"): void => {
    const word = currentWord();
    if (word === null) return;
    const model = editor.getModel();
    const position = editor.getPosition();
    void showHierarchyAsync(word, model, position, direction, "type");
  };

  /** Hierarchy plumbing shared by call (ADR-0032 R4-10) and type (R4-12)
   * directions: prepare at the cursor, then query the direction and fill the
   * NavPanel. LSP-only (hierarchy semantics live with the server). */
  async function showHierarchyAsync(
    word: string,
    model: Monaco.editor.ITextModel | null,
    position: Monaco.Position | null,
    direction: NavPanelKind,
    family: "call" | "type",
  ): Promise<void> {
    const language = model?.getLanguageId() ?? "";
    if (model === null || position === null || !LSP_LANGUAGES.includes(language) || lspBlocked(language)) {
      useNavPanelStore.getState().show(word, [], { kind: direction, source: null });
      return;
    }
    useNavPanelStore.getState().showLoading(word, direction);
    try {
      const ws = await ipc.getWorkspace();
      const root = ws.root ?? "";
      if (root === "") {
        useNavPanelStore.getState().show(word, [], { kind: direction, source: null });
        return;
      }
      const rootUri = lspFileUri(root);
      const docUri = absoluteDocUri(root, model.uri.toString());
      const req = {
        id: nextReqId(),
        seq: seqOfDoc(docUri),
        line: position.lineNumber - 1,
        character: position.column - 1,
      };
      const items =
        family === "call"
          ? await ipc.lspPrepareCallHierarchy(language, rootUri, docUri, req)
          : await ipc.lspPrepareTypeHierarchy(language, rootUri, docUri, req);
      const item = items[0];
      if (item === undefined) {
        useNavPanelStore.getState().show(word, [], { kind: direction, source: "lsp" });
        return;
      }
      // Direction queries return wrapped calls (call family) or a flat item
      // list (type family) — normalize to {item} per entry. Explicit array
      // typing keeps the union narrowable (TS infers a tuple otherwise).
      const raw: Array<{ item: LspCallHierarchyItemDto }> =
        family === "call"
          ? (direction === "incoming"
              ? await ipc.lspIncomingCalls(language, rootUri, docUri, req, item)
              : await ipc.lspOutgoingCalls(language, rootUri, docUri, req, item)
            ).map((c) => ({ item: c.item }))
          : direction === "supertypes"
            ? (await ipc.lspSupertypes(language, rootUri, docUri, req, item)).map((i) => ({ item: i }))
            : (await ipc.lspSubtypes(language, rootUri, docUri, req, item)).map((i) => ({ item: i }));
      const { Uri } = await import("monaco-editor");
      const hits: NavHit[] = [];
      for (const entry of raw) {
        // The related item's URI is the navigation target; its selectionRange
        // marks the caller/callee/parent/child definition.
        const fsPath = Uri.parse(entry.item.uri).fsPath.replaceAll("\\", "/");
        const rel = fsPath.toLowerCase().startsWith(`${root.toLowerCase()}/`)
          ? fsPath.slice(root.length + 1)
          : fsPath;
        hits.push({
          path: rel,
          line: entry.item.selectionRange.start.line,
          text: entry.item.name,
          // B2: carry the wire item so the panel can expand this entry into
          // its own direction query (recursive closure navigation).
          itemJson: JSON.stringify(entry.item),
          depth: 0,
        });
      }
      useNavPanelStore.getState().show(word, hits, { kind: direction, source: "lsp" });
    } catch {
      useNavPanelStore.getState().show(word, [], { kind: direction, source: null });
    }
  }

  editor.addCommand(monaco.KeyMod.Alt | monaco.KeyMod.Shift | monaco.KeyCode.KeyH, () =>
    showCallHierarchy("incoming"),
  );
  editor.addCommand(
    monaco.KeyMod.CtrlCmd | monaco.KeyMod.Alt | monaco.KeyCode.KeyH,
    () => showCallHierarchy("outgoing"),
  );
  editor.addCommand(
    monaco.KeyMod.CtrlCmd | monaco.KeyMod.Alt | monaco.KeyCode.KeyS,
    () => showTypeHierarchy("supertypes"),
  );
  editor.addCommand(
    monaco.KeyMod.CtrlCmd | monaco.KeyMod.Alt | monaco.KeyCode.KeyT,
    () => showTypeHierarchy("subtypes"),
  );
  // ADR-0031: VSCode navigateBack/Forward over the cross-tab jump history.
  // Alt+←/→ deliberately — Ctrl+- is the browser/webview zoom chord.
  editor.addCommand(monaco.KeyMod.Alt | monaco.KeyCode.LeftArrow, () => jumpBack());
  editor.addCommand(monaco.KeyMod.Alt | monaco.KeyCode.RightArrow, () => jumpForward());
  editor.addAction({
    id: "nuomi.jumpBack",
    label: i18n.t("editor.nav.jumpBack"),
    keybindings: [monaco.KeyMod.Alt | monaco.KeyCode.LeftArrow],
    contextMenuGroupId: "navigation",
    run: () => jumpBack(),
  });
  editor.addAction({
    id: "nuomi.jumpForward",
    label: i18n.t("editor.nav.jumpForward"),
    keybindings: [monaco.KeyMod.Alt | monaco.KeyCode.RightArrow],
    contextMenuGroupId: "navigation",
    run: () => jumpForward(),
  });
  editor.addAction({
    id: "nuomi.gotoDefinition",
    label: i18n.t("editor.nav.gotoDefinition"),
    keybindings: [monaco.KeyCode.F12],
    contextMenuGroupId: "navigation",
    run: jumpToDefinition,
  });
  editor.addAction({
    id: "nuomi.findReferences",
    label: i18n.t("editor.nav.findReferences"),
    keybindings: [monaco.KeyMod.Alt | monaco.KeyCode.F1],
    contextMenuGroupId: "navigation",
    run: findReferences,
  });
}

// --- automatic indexing trigger -------------------------------------------------

/** Invisible overlay: rebuild the index whenever the workspace root changes. */
function AutoIndexer(): ReactNode {
  const workspaceQuery = useQuery({ queryKey: ["workspace"], queryFn: ipc.getWorkspace, staleTime: 30_000 });
  const configured = workspaceQuery.data?.configured ?? false;
  const root = workspaceQuery.data?.root ?? null;
  const lastRootRef = useRef<string | null>(null);
  useEffect(() => {
    if (!configured || root === null) return;
    if (lastRootRef.current === root) return;
    lastRootRef.current = root;
    void reindexWorkspace();
  }, [configured, root]);
  return null;
}

export const codebaseIndexExtension = {
  id: EXT_ID,
  titleI18nKey: "editor.ext.codebaseIndex",
  contribute(ctx: EditorExtContext): void {
    for (const language of NAV_LANGUAGES) {
      ctx.registerDefinitionProvider(language, definitionProvider);
      ctx.registerReferenceProvider(language, referenceProvider);
    }
    ctx.registerOverlay({ id: `${EXT_ID}.auto`, Component: AutoIndexer });
    ctx.registerOverlay({ id: `${EXT_ID}.nav`, Component: NavPanel });
    ctx.registerEditorReady(bindEditorCommands);
    ctx.reportCapability("codebase.index");
    ctx.reportCapability("nav.definition");
    ctx.reportCapability("nav.references");
  },
} as const;
