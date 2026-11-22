/**
 * VSCode-style palette overlay (需求: 全局快捷键):
 * - Ctrl/Cmd+P        → quick file open (workspace file search);
 * - Ctrl/Cmd+Shift+P  → global command palette;
 * - Ctrl/Cmd+T        → workspace symbols via the active file's LSP (ADR-0031 M2);
 * - Ctrl/Cmd+F        → find within the open file (only when a Monaco editor
 *   surface registered a find action — see triggerActiveEditorFind).
 *
 * One modal, three modes (paletteStore.mode). Builtin commands self-register
 * at module scope; other modules can contribute via registerPaletteCommand.
 * Shortcuts are handled at window keydown CAPTURE phase so neither Monaco
 * keybindings nor browser defaults (print / find-in-page) observe them —
 * same 不可覆盖 pattern as the Alt+H/Alt+E nav chords in Shell.
 */
import type { ReactNode } from "react";
import { useEffect, useMemo, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { useQuery } from "@tanstack/react-query";
import { listWorkspaceFiles, requestOpenSymbol, triggerActiveEditorFind } from "../../lib/editor-ext/indexer/workspace-index";
import { lspUriToRelativePath, nextReqId } from "../../lib/editor-ext/builtin/lsp-bridge";
import { lspFileUri } from "../../lib/editor-ext/builtin/lsp-uri";

/** Fire-and-forget LSP request cancellation (ADR-0032 R1). */
function cancelRequest(id: number): void {
  void ipc.lspCancel(id).catch(() => {});
}
import { registerPaletteCommand, usePaletteCommands, type PaletteCommand } from "../../lib/commands/palette";
import { usePaletteStore } from "../../lib/store/paletteStore";
import { THEME_STORAGE_KEY, nextTheme, useUiStore } from "../../lib/store/uiStore";
import { ipc } from "../../lib/ipc/client";

const MAX_RESULTS = 50;

const SYMBOL_LANGUAGES = ["typescript", "javascript", "rust", "python", "java", "go", "c", "cpp"];

interface SymbolHit {
  name: string;
  kind: number;
  container: string | null;
  fsPath: string;
  line: number; // 0-based
}

type PaletteItem =
  | { kind: "file"; path: string; sourceWorkspaceId?: string; sourceWorkspaceName?: string }
  | { kind: "command"; cmd: PaletteCommand }
  | { kind: "symbol"; hit: SymbolHit };

// ── builtin commands ─────────────────────────────────────────────────────

/** useTheme-free theme cycle (runs outside React render/hook context). */
function toggleTheme(): void {
  const current = useUiStore.getState().theme;
  const next = nextTheme(current);
  useUiStore.getState().setTheme(next);
  const root = document.documentElement;
  root.dataset.theme = next;
  root.classList.toggle("dark", next === "chalkboard-dark" || next === "high-contrast");
  try {
    localStorage.setItem(THEME_STORAGE_KEY, next);
  } catch {
    // Storage unavailable — theme still applies for this session.
  }
}

let builtinRegistered = false;

function registerBuiltinCommands(): void {
  if (builtinRegistered) return;
  builtinRegistered = true;
  const palette = usePaletteStore.getState;
  const ui = useUiStore.getState;
  registerPaletteCommand({
    id: "shell.gotoFile",
    titleKey: "palette.cmd.gotoFile",
    hint: "Ctrl+P",
    run: () => palette().open("files"),
  });
  registerPaletteCommand({
    id: "shell.commandPalette",
    titleKey: "palette.cmd.commandPalette",
    hint: "Ctrl+Shift+P",
    run: () => palette().open("commands"),
  });
  registerPaletteCommand({ id: "shell.toggleTheme", titleKey: "palette.cmd.toggleTheme", run: toggleTheme });
  registerPaletteCommand({
    id: "shell.gotoChat",
    titleKey: "palette.cmd.gotoChat",
    run: () => ui().setActiveArea("chat"),
  });
  registerPaletteCommand({
    id: "shell.gotoEditor",
    titleKey: "palette.cmd.gotoEditor",
    run: () => {
      ui().setActiveArea("workbench");
    },
  });
  registerPaletteCommand({
    id: "shell.closeFile",
    titleKey: "palette.cmd.closeFile",
    run: () => {
      const { activeWorkspaceId, editorByWorkspace, closeFile } = ui();
      const activeFile = activeWorkspaceId !== null ? (editorByWorkspace[activeWorkspaceId]?.activeFile ?? null) : null;
      if (activeFile !== null && activeWorkspaceId !== null) closeFile(activeFile, activeWorkspaceId);
    },
  });
  // Workspace commands (task 8.2; two-level model ADR-0021: open-by-path
  // joins/creates the owning workspace, layout is single/overview only).
  registerPaletteCommand({
    id: "workspace.openDirectory",
    title: "添加目录到工作区…",
    run: () => {
      void import("@tauri-apps/plugin-dialog").then(({ open }) =>
        open({ directory: true }).then((selected) => {
          if (typeof selected !== "string") return;
          void ui().openDirectory(selected);
        }),
      );
    },
  });
  registerPaletteCommand({
    id: "workspace.single",
    title: "单工作区视图",
    run: () => void ui().setLayoutMode("single"),
  });
  registerPaletteCommand({
    id: "workspace.overview",
    title: "概览模式",
    run: () => void ui().setLayoutMode("overview"),
  });
}
registerBuiltinCommands();

// ── global shortcuts ─────────────────────────────────────────────────────

/**
 * Ctrl/Cmd+P and Ctrl/Cmd+Shift+P toggle/switch the palette; Ctrl/Cmd+F
 * finds in the open file (only intercepted when a Monaco surface registered
 * a find action, otherwise the browser default is left alone).
 */
export function useGlobalPaletteShortcuts(): void {
  const handler = useRef<(e: KeyboardEvent) => void>(() => {});
  handler.current = (e: KeyboardEvent): void => {
    if (!(e.ctrlKey || e.metaKey) || e.altKey) return;
    const palette = usePaletteStore.getState();
    if (e.code === "KeyP") {
      e.preventDefault();
      e.stopImmediatePropagation();
      if (e.shiftKey) {
        if (palette.mode === "commands") palette.close();
        else palette.open("commands");
      } else {
        if (palette.mode === "files") palette.close();
        else palette.open("files");
      }
      return;
    }
    if (e.code === "KeyT" && !e.shiftKey) {
      e.preventDefault();
      e.stopImmediatePropagation();
      if (palette.mode === "symbols") palette.close();
      else palette.open("symbols");
      return;
    }
    if (e.code === "KeyF" && !e.shiftKey) {
      // Palette owns the keyboard while open — swallow the chord.
      if (palette.mode !== null) {
        e.preventDefault();
        e.stopImmediatePropagation();
        return;
      }
      if (triggerActiveEditorFind()) {
        e.preventDefault();
        e.stopImmediatePropagation();
      }
    }
  };
  useEffect(() => {
    const listener = (e: KeyboardEvent): void => handler.current(e);
    window.addEventListener("keydown", listener, true);
    return () => window.removeEventListener("keydown", listener, true);
  }, []);
}

// ── filtering ─────────────────────────────────────────────────────────────

/** Match score: basename prefix < basename hit < path hit < subsequence. */
function scorePath(path: string, q: string): number | null {
  const lower = path.toLowerCase();
  const base = lower.split(/[\\/]/).pop() ?? lower;
  if (base.startsWith(q)) return 0;
  if (base.includes(q)) return 1;
  if (lower.includes(q)) return 2;
  let i = 0;
  for (const ch of lower) {
    if (ch === q[i]) i += 1;
    if (i === q.length) return 3;
  }
  return i === q.length ? 3 : null;
}

// ── overlay ───────────────────────────────────────────────────────────────

export function QuickOpen(): ReactNode {
  const { t } = useTranslation();
  const mode = usePaletteStore((s) => s.mode);
  const close = usePaletteStore((s) => s.close);
  const openFile = useUiStore((s) => s.openFile);
  const activeWorkspaceId = useUiStore((s) => s.activeWorkspaceId);
  const registerCrossRef = useUiStore((s) => s.registerCrossRef);
  const commands = usePaletteCommands();
  const [query, setQuery] = useState("");
  const [activeIdx, setActiveIdx] = useState(0);
  const [scope, setScope] = useState<"current" | "all">("current");
  const inputRef = useRef<HTMLInputElement | null>(null);

  const filesQuery = useQuery({
    queryKey: ["workspace-files"],
    queryFn: listWorkspaceFiles,
    enabled: mode === "files" && scope === "current",
    staleTime: 60_000,
  });

  const crossQuery = useQuery({
    queryKey: ["cross-workspace-files", query],
    queryFn: () => ipc.crossWorkspaceSearch(query, false),
    enabled: mode === "files" && scope === "all" && query.trim().length > 0,
    staleTime: 30_000,
  });

  // Workspace-symbol mode (ADR-0031 M2): language comes from the focused
  // editor; the LSP query itself is debounced like a search box.
  const [symbolLang, setSymbolLang] = useState<string | null>(null);
  const [debouncedQuery, setDebouncedQuery] = useState("");
  useEffect(() => {
    if (mode !== "symbols") {
      setSymbolLang(null);
      return;
    }
    void import("monaco-editor").then((monaco) => {
      const editors = monaco.editor.getEditors();
      const focused = editors.find((e) => e.hasTextFocus()) ?? editors[0];
      const lang = focused?.getModel()?.getLanguageId() ?? null;
      setSymbolLang(lang !== null && SYMBOL_LANGUAGES.includes(lang) ? lang : null);
    });
  }, [mode]);
  useEffect(() => {
    const timer = setTimeout(() => setDebouncedQuery(query.trim()), 200);
    return () => clearTimeout(timer);
  }, [query]);

  const symbolsQuery = useQuery({
    queryKey: ["workspace-symbols", symbolLang, debouncedQuery],
    queryFn: async ({ signal }): Promise<SymbolHit[]> => {
      if (symbolLang === null) return [];
      const ws = await ipc.getWorkspace();
      const root = ws.root ?? "";
      if (root === "") return [];
      const id = nextReqId();
      signal.addEventListener("abort", () => cancelRequest(id), { once: true });
      const result = await ipc.lspWorkspaceSymbols(symbolLang, lspFileUri(root), {
        id,
        query: debouncedQuery,
      });
      if (typeof result !== "object" || result === null || !Array.isArray(result.items)) return [];
      const hits: SymbolHit[] = [];
      for (const raw of result.items) {
        if (typeof raw !== "object" || raw === null) continue;
        const s = raw as Record<string, unknown>;
        const loc = s.location;
        if (typeof loc !== "object" || loc === null) continue;
        const l = loc as Record<string, unknown>;
        const range = l.range;
        const uri = typeof l.uri === "string" ? l.uri : null;
        if (uri === null || typeof range !== "object" || range === null) continue;
        const r = range as Record<string, unknown>;
        const start = r.start;
        if (typeof start !== "object" || start === null) continue;
        const line = (start as Record<string, unknown>).line;
        if (typeof line !== "number") continue;
        hits.push({
          name: typeof s.name === "string" ? s.name : "",
          kind: typeof s.kind === "number" ? s.kind : 0,
          container: typeof s.containerName === "string" && s.containerName !== "" ? s.containerName : null,
          fsPath: uri.replace(/^file:\/\//, ""),
          line,
        });
      }
      // Cap at the query-result level too (ADR-0032 R3): huge symbol tables
      // stop at 200 entries; the UI list further slices to MAX_RESULTS.
      return hits.filter((h) => h.name !== "").slice(0, 200);
    },
    enabled: mode === "symbols" && symbolLang !== null,
    staleTime: 15_000,
  });

  // Reset per open and per keystroke (VSCode resets selection on type).
  useEffect(() => {
    setQuery("");
    setActiveIdx(0);
    if (mode !== null) inputRef.current?.focus();
  }, [mode]);
  useEffect(() => {
    setActiveIdx(0);
  }, [query]);

  const items = useMemo<PaletteItem[]>(() => {
    if (mode === "files") {
      if (scope === "all") {
        const groups = crossQuery.data?.groups ?? [];
        const q = query.trim().toLowerCase();
        const results: PaletteItem[] = [];
        for (const group of groups) {
          for (const match of group.matches) {
            if (q === "" || match.relativePath.toLowerCase().includes(q)) {
              results.push({
                kind: "file",
                path: match.relativePath,
                sourceWorkspaceId: group.workspaceId,
                sourceWorkspaceName: group.workspaceName,
              });
            }
          }
        }
        return results.slice(0, MAX_RESULTS);
      }
      const paths = filesQuery.data ?? [];
      const q = query.trim().toLowerCase();
      if (q === "") return paths.slice(0, MAX_RESULTS).map((path) => ({ kind: "file" as const, path }));
      const scored: Array<{ path: string; score: number }> = [];
      for (const path of paths) {
        const score = scorePath(path, q);
        if (score !== null) scored.push({ path, score });
      }
      scored.sort((a, b) => a.score - b.score || a.path.length - b.path.length || a.path.localeCompare(b.path));
      return scored.slice(0, MAX_RESULTS).map(({ path }) => ({ kind: "file" as const, path }));
    }
    if (mode === "commands") {
      const q = query.trim().toLowerCase();
      return commands
        .filter((c) => {
          if (q === "") return true;
          const title = (c.titleKey !== undefined ? t(c.titleKey) : (c.title ?? c.id)).toLowerCase();
          return title.includes(q) || c.id.toLowerCase().includes(q);
        })
        .map((cmd) => ({ kind: "command" as const, cmd }));
    }
    if (mode === "symbols") {
      // Client-side filter on top of the debounced server query — the LSP
      // already does fuzzy matching, the local pass keeps keystroke gaps
      // consistent while the debounce catches up.
      const q = query.trim().toLowerCase();
      return (symbolsQuery.data ?? [])
        .filter((h) => q === "" || h.name.toLowerCase().includes(q))
        .slice(0, MAX_RESULTS)
        .map((hit) => ({ kind: "symbol" as const, hit }));
    }
    return [];
  }, [mode, filesQuery.data, crossQuery.data, scope, query, commands, symbolsQuery.data, t]);

  const clampedIdx = Math.min(activeIdx, Math.max(0, items.length - 1));

  const runItem = (item: PaletteItem): void => {
    close();
    if (item.kind === "file" && activeWorkspaceId !== null) {
      const sourceWs = item.sourceWorkspaceId ?? activeWorkspaceId;
      openFile(item.path, activeWorkspaceId);
      if (item.sourceWorkspaceId !== undefined && item.sourceWorkspaceId !== activeWorkspaceId) {
        registerCrossRef(activeWorkspaceId, item.path, sourceWs, item.path);
      }
    } else if (item.kind === "command") item.cmd.run();
    else if (item.kind === "symbol") {
      void (async () => {
        const ws = await ipc.getWorkspace();
        const relative = lspUriToRelativePath(item.hit.fsPath, ws.root ?? "");
        if (relative !== null) requestOpenSymbol(relative, item.hit.line);
      })();
    }
  };

  const onKeyDown = (e: React.KeyboardEvent): void => {
    if (e.key === "ArrowDown") {
      e.preventDefault();
      setActiveIdx((i) => Math.min(i + 1, Math.max(0, items.length - 1)));
    } else if (e.key === "ArrowUp") {
      e.preventDefault();
      setActiveIdx((i) => Math.max(i - 1, 0));
    } else if (e.key === "Enter") {
      e.preventDefault();
      const item = items[clampedIdx];
      if (item !== undefined) runItem(item);
    } else if (e.key === "Escape") {
      e.preventDefault();
      close();
    }
  };

  if (mode === null) return null;
  const placeholder =
    mode === "files"
      ? t("palette.filePlaceholder")
      : mode === "symbols"
        ? t("palette.symbolPlaceholder")
        : t("palette.commandPlaceholder");
  return (
    <div
      role="dialog"
      aria-label={placeholder}
      className="fixed inset-0 z-50 flex items-start justify-center"
    >
      {/* Backdrop: click dismisses (tabIndex -1 keeps tab order inside panel). */}
      <div
        aria-hidden="true"
        className="absolute inset-0 bg-surface-scrim"
        onMouseDown={(e) => {
          e.preventDefault();
          close();
        }}
      />
      <div
        data-testid="quick-open"
        className="sketch-panel relative mt-[10vh] w-full max-w-xl overflow-hidden border border-ink-muted/40 bg-surface-raised shadow-2xl"
      >
        <input
          ref={inputRef}
          data-testid="quick-open-input"
          value={query}
          onChange={(e) => setQuery(e.target.value)}
          onKeyDown={onKeyDown}
          placeholder={placeholder}
          className="w-full border-b border-ink-muted/30 bg-transparent px-3 py-2 text-sm text-ink outline-none placeholder:text-ink-muted"
        />
        {mode === "files" && (
          <div className="flex items-center gap-1 border-b border-ink-muted/30 px-2 py-1 text-[11px]">
            <button
              type="button"
              data-testid="scope-current"
              onClick={() => setScope("current")}
              className={`rounded px-2 py-0.5 ${
                scope === "current" ? "bg-surface-overlay text-ink" : "text-ink-muted hover:bg-surface-overlay/50"
              }`}
            >
              {t("palette.scopeCurrent")}
            </button>
            <button
              type="button"
              data-testid="scope-all"
              onClick={() => setScope("all")}
              className={`rounded px-2 py-0.5 ${
                scope === "all" ? "bg-surface-overlay text-ink" : "text-ink-muted hover:bg-surface-overlay/50"
              }`}
            >
              {t("palette.scopeAll")}
            </button>
          </div>
        )}
        <ul role="listbox" aria-label={placeholder} className="max-h-80 overflow-y-auto p-1">
          {items.length === 0 && (
            <li className="px-2 py-3 text-center text-xs text-ink-muted" role="option" aria-selected={false}>
              {mode === "symbols" && symbolLang === null ? t("palette.noSymbolLanguage") : t("palette.noResults")}
            </li>
          )}
          {items.map((item, i) =>
            item.kind === "file" ? (
              <li key={item.path}>
                <button
                  type="button"
                  role="option"
                  aria-selected={i === clampedIdx}
                  onMouseDown={(e) => e.preventDefault()}
                  onMouseMove={() => setActiveIdx(i)}
                  onClick={() => runItem(item)}
                  className={`flex w-full items-center justify-between gap-3 rounded px-2 py-1.5 text-left text-sm ${
                    i === clampedIdx ? "bg-surface-overlay text-ink" : "text-ink-muted"
                  }`}
                >
                  <span className="truncate">{item.path.split(/[\\/]/).pop() ?? item.path}</span>
                  <span className="flex shrink-0 items-center gap-2 truncate font-mono text-[10px] opacity-70">
                    {item.sourceWorkspaceName !== undefined && (
                      <span className="rounded bg-surface-overlay/60 px-1 text-ink-muted">
                        {item.sourceWorkspaceName}
                      </span>
                    )}
                    {item.path}
                  </span>
                </button>
              </li>
            ) : item.kind === "symbol" ? (
              <li key={`${item.hit.fsPath}-${item.hit.line}-${item.hit.name}`}>
                <button
                  type="button"
                  role="option"
                  aria-selected={i === clampedIdx}
                  onMouseDown={(e) => e.preventDefault()}
                  onMouseMove={() => setActiveIdx(i)}
                  onClick={() => runItem(item)}
                  className={`flex w-full items-center justify-between gap-3 rounded px-2 py-1.5 text-left text-sm ${
                    i === clampedIdx ? "bg-surface-overlay text-ink" : "text-ink-muted"
                  }`}
                >
                  <span className="min-w-0 truncate">
                    {item.hit.container !== null && (
                      <span className="mr-1 text-[10px] opacity-60">{item.hit.container}·</span>
                    )}
                    {item.hit.name}
                  </span>
                  <span className="flex shrink-0 items-center gap-2 truncate font-mono text-[10px] opacity-70">
                    <span className="rounded bg-surface-overlay/60 px-1">{item.hit.line + 1}</span>
                    {item.hit.fsPath.replace(/^file:\/+\//, "")}
                  </span>
                </button>
              </li>
            ) : (
              <li key={item.cmd.id}>
                <button
                  type="button"
                  role="option"
                  aria-selected={i === clampedIdx}
                  onMouseDown={(e) => e.preventDefault()}
                  onMouseMove={() => setActiveIdx(i)}
                  onClick={() => runItem(item)}
                  className={`flex w-full items-center justify-between gap-3 rounded px-2 py-1.5 text-left text-sm ${
                    i === clampedIdx ? "bg-surface-overlay text-ink" : "text-ink-muted"
                  }`}
                >
                  <span className="truncate">
                    {item.cmd.titleKey !== undefined ? t(item.cmd.titleKey) : (item.cmd.title ?? item.cmd.id)}
                  </span>
                  {item.cmd.hint !== undefined && (
                    <span className="shrink-0 font-mono text-[10px] opacity-70">{item.cmd.hint}</span>
                  )}
                </button>
              </li>
            ),
          )}
        </ul>
        <div className="border-t border-ink-muted/30 px-3 py-1 text-[10px] text-ink-muted">{t("palette.hint")}</div>
      </div>
    </div>
  );
}
