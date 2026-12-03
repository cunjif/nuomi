/**
 * Workspace code index (需求重构 2): an automatic, in-app code index that
 * powers VSCode-style navigation — go-to-definition, find-references and
 * hover info. The workspace is walked over the existing listDir/readFile
 * IPC (no Agent, no external MCP); symbols come from the registered
 * SymbolProviders (outline-symbols regexes today, tree-sitter/LSP tomorrow)
 * and references from a word scan.
 *
 * Reactivity mirrors the editor-ext registry: a version counter + subscribe
 * API, so consumers re-render when a rebuild lands.
 */
import type * as Monaco from "monaco-editor";
import { ipc } from "../../ipc/client";
import { languageForPath } from "../../../features/shell/editorLanguage";
import { useUiStore } from "../../store/uiStore";
import type { JumpEntry } from "../../store/uiStore";
import { toast } from "../../store/toastStore";
import { describeError, i18n } from "../../../i18n";
import { getOutlineProviders } from "../registry";
import { registerExternalModelPath } from "../builtin/lsp-uri";
import type { DocumentSymbol, SymbolProvider } from "../types";

export interface IndexedSymbol {
  name: string;
  kind: string;
  /** Workspace-relative file path. */
  path: string;
  /** 0-based declaration line. */
  line: number;
  /** Trimmed declaration line (the hover signature). */
  signature: string;
  /** Doc comment attached above the declaration (注释), if any. */
  doc: string | null;
  /** Enclosing class-like symbol name, if any ("Declared in X"). */
  container: string | null;
}

export interface ReferenceHit {
  path: string;
  line: number;
  /** Trimmed line snippet (≤120 chars) for reference-list display. */
  text: string;
}

export interface WorkspaceIndexData {
  definitions: Map<string, IndexedSymbol[]>;
  references: Map<string, ReferenceHit[]>;
  fileCount: number;
  builtAt: number;
}

export type WorkspaceIndexStatus = "idle" | "indexing" | "ready" | "error";

const SKIP_DIRS = new Set([
  "node_modules",
  ".git",
  "target",
  "dist",
  "build",
  "coverage",
  ".next",
  ".vite",
  "__pycache__",
]);
const MAX_FILES = 3000;
const MAX_FILE_CHARS = 400_000;
const MAX_REFS_PER_WORD = 1000;
const WORD_RE = /[A-Za-z_$][\w$]*/g;
const READ_CONCURRENCY = 16;

export interface IndexedFile {
  path: string;
  language: string;
  content: string;
}

// --- pure builders (unit-tested) ---------------------------------------------

/**
 * Doc comment attached to the symbol at `symbolLine`: either a contiguous
 * `//`/`///`/`#` comment block directly above, or a `/** ... *​/` block.
 */
export function extractDocComment(lines: string[], symbolLine: number): string | null {
  let i = symbolLine - 1;
  if (i < 0) return null;
  const above = (lines[i] ?? "").trim();
  if (above.endsWith("*/")) {
    const parts: string[] = [];
    if (/^\/\*+/.test(above)) return stripBlockComment(above) || null;
    while (i >= 0 && symbolLine - i <= 40) {
      const l = (lines[i] ?? "").trim();
      parts.unshift(stripBlockComment(l));
      if (/^\/\*+/.test(l)) return parts.join("\n").trim() || null;
      i -= 1;
    }
    return parts.join("\n").trim() || null;
  }
  const parts: string[] = [];
  while (i >= 0 && symbolLine - i <= 40) {
    const l = lines[i] ?? "";
    const m = /^\s*(?:\/\/+|#(?!\[))\s?(.*)$/.exec(l);
    if (m === null) break;
    parts.unshift(m[1] ?? "");
    i -= 1;
  }
  const doc = parts.join("\n").trim();
  return doc === "" ? null : doc;
}

function stripBlockComment(line: string): string {
  return line
    .replace(/\*\/\s*$/, "")
    .replace(/^\/?\*+\s?/, "")
    .trim();
}

const CONTAINER_KINDS = new Set(["class", "struct", "interface", "trait", "enum", "impl"]);

/** Build the definition/reference maps from a set of in-memory files. */
export function buildIndexFromFiles(files: IndexedFile[], providers: SymbolProvider[]): WorkspaceIndexData {
  const definitions = new Map<string, IndexedSymbol[]>();
  const references = new Map<string, ReferenceHit[]>();
  const pushDefinition = (entry: IndexedSymbol): void => {
    const arr = definitions.get(entry.name);
    if (arr === undefined) definitions.set(entry.name, [entry]);
    else arr.push(entry);
  };
  const pushReference = (hit: ReferenceHit, word: string): void => {
    const arr = references.get(word);
    if (arr === undefined) references.set(word, [hit]);
    else if (arr.length < MAX_REFS_PER_WORD) arr.push(hit);
  };

  for (const file of files) {
    const lines = file.content.split(/\r?\n/);
    const active = providers.filter((p) => p.languages.includes("*") || p.languages.includes(file.language));
    const symbols = active.flatMap((p) =>
      p.provideSymbols({ path: file.path, language: file.language, content: file.content }),
    );
    const codeSymbols = symbols.filter((s) => s.kind !== "heading");
    const containers = codeSymbols.filter((s) => CONTAINER_KINDS.has(s.kind));
    for (const sym of codeSymbols) {
      const line = sym.range.start.line;
      const nearest = containers.reduce<DocumentSymbol | null>((best, c) => {
        if (c.range.start.line >= line || c.name === sym.name) return best;
        if (best === null || c.range.start.line > best.range.start.line) return c;
        return best;
      }, null);
      pushDefinition({
        name: sym.name,
        kind: sym.kind,
        path: file.path,
        line,
        signature: (lines[line] ?? "").trim(),
        doc: extractDocComment(lines, line),
        container: nearest?.name ?? null,
      });
    }
    // Reference scan: every identifier occurrence, line-addressed with a
    // trimmed snippet for list display.
    for (let ln = 0; ln < lines.length; ln += 1) {
      const line = lines[ln] ?? "";
      for (const m of line.matchAll(WORD_RE)) {
        const word = m[0];
        if (word.length < 2) continue;
        pushReference({ path: file.path, line: ln, text: line.trim().slice(0, 120) }, word);
      }
    }
  }
  return { definitions, references, fileCount: files.length, builtAt: Date.now() };
}

// --- reactive store ------------------------------------------------------------

let status: WorkspaceIndexStatus = "idle";
let data: WorkspaceIndexData | null = null;
const listeners = new Set<() => void>();
let version = 0;
let rerunPending = false;

function notify(): void {
  version += 1;
  listeners.forEach((l) => l());
}

export function subscribeWorkspaceIndex(listener: () => void): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

export function getWorkspaceIndexVersion(): number {
  return version;
}

export function getWorkspaceIndex(): { status: WorkspaceIndexStatus; data: WorkspaceIndexData | null } {
  return { status, data };
}

/**
 * Walk the workspace over listDir IPC and return every file path (dirs in
 * SKIP_DIRS excluded, MAX_FILES cap). Shared by the indexer (which filters
 * plaintext before reading) and the Ctrl+P quick-open palette (which shows
 * everything).
 */
export async function listWorkspaceFiles(): Promise<string[]> {
  const paths: string[] = [];
  const queue: string[] = [""];
  while (queue.length > 0 && paths.length < MAX_FILES) {
    const dir = queue.shift() ?? "";
    let entries;
    try {
      entries = await ipc.listDir(dir);
    } catch {
      continue; // unreadable dir — skip
    }
    for (const entry of entries) {
      const path = dir === "" ? entry.name : `${dir}/${entry.name}`;
      if (entry.isDir) {
        if (!SKIP_DIRS.has(entry.name)) queue.push(path);
        continue;
      }
      if (paths.length >= MAX_FILES) break;
      paths.push(path);
    }
  }
  return paths;
}

/**
 * Rebuild the whole index from the workspace over IPC. Safe to call
 * concurrently: a call landing while a build runs schedules exactly one
 * rerun afterwards.
 */
export async function reindexWorkspace(): Promise<void> {
  if (status === "indexing") {
    rerunPending = true;
    return;
  }
  status = "indexing";
  notify();
  try {
    const files: IndexedFile[] = (await listWorkspaceFiles())
      .map((path) => ({ path, language: languageForPath(path), content: "" }))
      .filter((f) => f.language !== "plaintext");
    // Bounded-concurrency reads.
    let cursor = 0;
    const readNext = async (): Promise<void> => {
      while (cursor < files.length) {
        const file = files[cursor];
        cursor += 1;
        if (file === undefined) return;
        try {
          const content = await ipc.readFile(file.path);
          if (content.length <= MAX_FILE_CHARS) file.content = content;
        } catch {
          // Unreadable/binary file — drop it.
        }
      }
    };
    await Promise.all(Array.from({ length: READ_CONCURRENCY }, () => readNext()));
    const readable = files.filter((f) => f.content !== "");
    data = buildIndexFromFiles(readable, getOutlineProviders());
    status = "ready";
  } catch {
    status = "error";
  }
  notify();
  if (rerunPending) {
    rerunPending = false;
    void reindexWorkspace();
  }
}

/** Incremental refresh after an in-app save: recompute just this file. */
export function updateFileIndex(path: string, content: string): void {
  if (data === null) return;
  for (const [name, arr] of data.definitions) {
    const filtered = arr.filter((d) => d.path !== path);
    if (filtered.length === 0) data.definitions.delete(name);
    else data.definitions.set(name, filtered);
  }
  for (const [word, arr] of data.references) {
    const filtered = arr.filter((r) => r.path !== path);
    if (filtered.length === 0) data.references.delete(word);
    else data.references.set(word, filtered);
  }
  const fresh = buildIndexFromFiles([{ path, language: languageForPath(path), content }], getOutlineProviders());
  for (const [name, arr] of fresh.definitions) {
    const existing = data.definitions.get(name);
    data.definitions.set(name, existing === undefined ? arr : [...existing, ...arr]);
  }
  for (const [word, arr] of fresh.references) {
    const existing = data.references.get(word);
    data.references.set(word, existing === undefined ? arr : [...existing, ...arr]);
  }
  data.fileCount = Math.max(data.fileCount, 1);
  data.builtAt = Date.now();
  notify();
}

// --- cross-file jump + find plumbing --------------------------------------------

let activeEditor: {
  reveal: (line: number) => void;
  path: string | null;
  find?: () => void;
  /** Current 1-based cursor position (jump-history origin capture); null when unavailable. */
  position?: () => { line: number; col: number } | null;
  /** True when `path` is an absolute external-library path. */
  external: boolean;
} | null = null;
let pendingJump: { path: string; line: number } | null = null;

/** MonacoTab registers the live editor so jumps land without remounts. */
export function registerActiveEditor(
  path: string | null,
  reveal: (line: number) => void,
  actions?: {
    find(): void;
    /** 1-based cursor position getter; omit in surfaces without a caret (wysiwyg). */
    position?(): { line: number; col: number } | null;
  },
  external = false,
): void {
  activeEditor = {
    path,
    reveal,
    find: actions?.find,
    position: actions?.position,
    external,
  };
}

/** Clears the active-editor registration only when it still points at `path`. */
export function unregisterActiveEditor(path: string): void {
  if (activeEditor !== null && activeEditor.path === path) activeEditor = null;
}

/** ADR-0031: the current editor position as a jump-history entry (null outside Monaco tabs). */
function currentJumpEntry(): JumpEntry | null {
  if (activeEditor === null || activeEditor.path === null) return null;
  const pos = activeEditor.position?.() ?? null;
  if (pos === null) return null;
  const workspaceId = useUiStore.getState().activeWorkspaceId;
  if (workspaceId === null) return null;
  return {
    workspaceId,
    path: activeEditor.path,
    line: pos.line,
    col: pos.col,
    ...(activeEditor.external ? { external: true } : {}),
  };
}

/** Execute a recorded jump entry through the same plumbing as requestOpenSymbol. */
function navigateTo(entry: JumpEntry): void {
  if (activeEditor !== null && activeEditor.path === entry.path) {
    activeEditor.reveal(entry.line - 1);
    return;
  }
  if (entry.external === true) {
    void openExternalFileAt(entry.path, entry.line - 1);
    return;
  }
  pendingJump = { path: entry.path, line: entry.line - 1 };
  const s = useUiStore.getState();
  if (s.activeWorkspaceId === null) return;
  if (entry.workspaceId !== s.activeWorkspaceId) {
    // Cross-workspace entry (single-open model): switch only — the target
    // workspace's bucket restores its own last active file. Going through
    // switchToWorkspace keeps the dirty-guard dialog flow intact.
    void s.switchToWorkspace(entry.workspaceId);
    return;
  }
  s.openFile(entry.path, s.activeWorkspaceId);
}

// --- virtual library sources (jdt:// class-file contents) --------------------
//
// jdtls answers definitions into JDK/Maven classes with `jdt://` URIs whose
// text only exists through `java/classFileContents`. The fetched source is
// cached so re-opening the tab (jump history, repeated Ctrl+Click) needs no
// second server round-trip.

const MAX_VIRTUAL_SOURCES = 32;
interface VirtualSource {
  content: string;
  name: string;
  language: string;
}
const virtualSourceCache = new Map<string, VirtualSource>();

/** True for a non-file scheme URI (jdt://, untitled:, …). */
function isVirtualSourceUri(value: string): boolean {
  return /^[a-zA-Z][a-zA-Z0-9+.-]*:\/\//.test(value) && !/^file:/i.test(value);
}

/**
 * Remembers a virtual document (text + display name + Monaco language) so a
 * jump-history re-open needs neither the server nor the URI for its title.
 */
export function cacheVirtualSource(uri: string, source: VirtualSource): void {
  if (virtualSourceCache.has(uri)) virtualSourceCache.delete(uri);
  virtualSourceCache.set(uri, source);
  while (virtualSourceCache.size > MAX_VIRTUAL_SOURCES) {
    const oldest = virtualSourceCache.keys().next().value;
    if (oldest === undefined) break;
    virtualSourceCache.delete(oldest);
  }
}

/** Test-only: drops cached virtual sources. */
export function resetVirtualSourceCacheForTest(): void {
  virtualSourceCache.clear();
}

/**
 * Opens (or focuses) an external library file in a read-only tab at a 0-based
 * line. Returns false when the file cannot be read (binary / oversized /
 * missing) — the toast explains why.
 *
 * Tab policy:
 * - a workspace-file jump opens a NEW library tab (previous library tabs stay);
 * - a jump made from inside a library tab reuses that tab in place, so a nested
 *   chain (A → B → C) lives in one tab and Alt+←/→ walks it (ADR-0031 history);
 * - an already-open target is focused instead of duplicated.
 *
 * `opts.content` short-circuits the disk read (virtual jdt:// sources);
 * `opts.name` / `opts.language` override title and syntax highlighting.
 */
export async function openExternalFileAt(
  absPath: string,
  line: number,
  opts?: { name?: string; content?: string; language?: string },
): Promise<boolean> {
  const initial = useUiStore.getState();
  initial.requestTempJump(absPath, line);
  const existing = initial.tempFileTabs.find((t) => t.absPath === absPath);
  if (existing !== undefined) {
    if (existing.readOnly === true) {
      // Reuse the loaded content; upgrade the provenance to a library target.
      useUiStore
        .getState()
        .openTempFileTab(existing.absPath, existing.name, existing.content, {
          readOnly: true,
          library: true,
          ...(existing.language !== undefined ? { language: existing.language } : {}),
        });
    } else {
      // An editable temp file keeps its editability — just focus it.
      useUiStore.getState().focusTempFileTab(absPath);
    }
    return true;
  }
  try {
    const cached = isVirtualSourceUri(absPath) ? virtualSourceCache.get(absPath) : undefined;
    const content = opts?.content ?? cached?.content ?? (await ipc.readExternalFile(absPath));
    const name = opts?.name ?? cached?.name ?? absPath.split(/[\\/]/).pop() ?? absPath;
    const language = opts?.language ?? cached?.language;
    if (!isVirtualSourceUri(absPath)) registerExternalModelPath(absPath);
    const store = useUiStore.getState();
    const active =
      store.activeTempFile !== null
        ? (store.tempFileTabs.find((t) => t.absPath === store.activeTempFile) ?? null)
        : null;
    const reuseActiveTab = active !== null && active.readOnly === true && active.library === true;
    const tabOpts = {
      readOnly: true,
      library: true,
      ...(language !== undefined ? { language } : {}),
    };
    if (reuseActiveTab) {
      store.replaceTempFileTab(active.absPath, absPath, name, content, language !== undefined ? { language } : undefined);
    } else {
      store.openTempFileTab(absPath, name, content, tabOpts);
    }
    return true;
  } catch (error) {
    useUiStore.setState({ pendingTempJump: null });
    toast.error(`${i18n.t("editor.externalFileOpenFailed")}: ${describeError(error)}`);
    return false;
  }
}

/** Records the current position, then opens a server-defined virtual document. */
export async function requestOpenVirtualFile(
  uri: string,
  name: string,
  content: string,
  line: number,
  language: string,
): Promise<boolean> {
  const origin = currentJumpEntry();
  if (
    origin !== null &&
    !(origin.external === true && origin.path === uri && origin.line === line + 1)
  ) {
    useUiStore.getState().recordJumpOrigin(origin);
  }
  cacheVirtualSource(uri, { content, name, language });
  return openExternalFileAt(uri, line, { name, content, language });
}

/** Records the current position, then opens an external library file. */
export async function requestOpenExternalFile(
  absPath: string,
  line: number,
  language?: string,
): Promise<boolean> {
  const origin = currentJumpEntry();
  if (
    origin !== null &&
    !(origin.external === true && origin.path === absPath && origin.line === line + 1)
  ) {
    useUiStore.getState().recordJumpOrigin(origin);
  }
  return openExternalFileAt(absPath, line, language !== undefined ? { language } : undefined);
}

/** Open a workspace file at a 0-based line (go-to-definition / references). */
export function requestOpenSymbol(path: string, line: number): void {
  // ADR-0031: record where the navigation started so Alt+← can return.
  const origin = currentJumpEntry();
  if (origin !== null && !(origin.path === path && origin.line === line + 1)) {
    useUiStore.getState().recordJumpOrigin(origin);
  }
  if (activeEditor !== null && activeEditor.path === path) {
    activeEditor.reveal(line);
    return;
  }
  pendingJump = { path, line };
  const s = useUiStore.getState();
  if (s.activeWorkspaceId !== null) s.openFile(path, s.activeWorkspaceId);
}

/** ADR-0031: navigate back through the jump history (VSCode navigateBack). */
export function jumpBack(): void {
  const s = useUiStore.getState();
  const target = s.popJumpOrigin();
  if (target === null) return;
  const current = currentJumpEntry();
  if (current !== null) s.recordJumpForward(current);
  navigateTo(target);
}

/** ADR-0031: re-apply a position parked by jumpBack (VSCode navigateForward). */
export function jumpForward(): void {
  const s = useUiStore.getState();
  const target = s.popJumpForward();
  if (target === null) return;
  const current = currentJumpEntry();
  if (current !== null) s.recordJumpBackKeepForward(current);
  navigateTo(target);
}

/** MonacoTab consumes the jump targeted at its file once mounted. */
export function consumePendingJump(path: string): number | null {
  if (pendingJump !== null && pendingJump.path === path) {
    const line = pendingJump.line;
    pendingJump = null;
    return line;
  }
  return null;
}

/**
 * ADR-0031: VSCode-style navigateBack / navigateForward keyboard chords.
 *
 * Alt+Left / Alt+Right while the editor has focus (captured by the editor, so
 * it never fights browser zoom or text editing). Bound here rather than in an
 * optional editor extension: the history lives in workspace-index, so the
 * chords must keep working when codebase-index or the LSP bridge is disabled.
 *
 * Mouse side buttons are global (lib/jump-history-mouse.ts): they must also
 * suppress the WebView's own history navigation, which is a window concern.
 */
export function bindJumpHistoryNavigation(
  monaco: typeof Monaco,
  editor: Monaco.editor.IStandaloneCodeEditor,
): void {
  editor.addCommand(monaco.KeyMod.Alt | monaco.KeyCode.LeftArrow, () => jumpBack());
  editor.addCommand(monaco.KeyMod.Alt | monaco.KeyCode.RightArrow, () => jumpForward());
  editor.addAction({
    id: "nuomi.jumpBack",
    label: i18n.t("editor.nav.jumpBack"),
    contextMenuGroupId: "navigation",
    run: () => jumpBack(),
  });
  editor.addAction({
    id: "nuomi.jumpForward",
    label: i18n.t("editor.nav.jumpForward"),
    contextMenuGroupId: "navigation",
    run: () => jumpForward(),
  });
}

/**
 * Global Ctrl+F: run the find-in-file action of the live Monaco editor.
 * Returns false when no editor surface registered one (browser default).
 */
export function triggerActiveEditorFind(): boolean {
  const find = activeEditor?.find;
  if (find === undefined) return false;
  find();
  return true;
}
