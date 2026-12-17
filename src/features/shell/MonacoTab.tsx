import type { ReactNode } from "react";
import { lazy, Suspense, useEffect, useMemo, useRef, useState } from "react";
import type * as Monaco from "monaco-editor";
import { useTranslation } from "react-i18next";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Spinner } from "../../components/ui/Spinner";
import { ContextMenu, type ContextMenuItem } from "../../components/ui/ContextMenu";
import { useClickOutside } from "../../components/ui/useClickOutside";
import { buildMonacoMenu } from "./editor-menu/monacoMenu";
import { writeClipboardText } from "../../lib/clipboard";
import { describeError } from "../../i18n";
import {
  activateBuiltinEditorExtensions,
  attachMonacoProviders,
  findPreviewForPath,
  ensureEditorExtensionsActivated,
  isEditorExtensionEnabled,
  setEditorExtensionEnabled,
  findWysiwygEditorForPath,
  getOutlineProviders,
  useEditorExtVersion,
} from "../../lib/editor-ext";
import type { DocumentSymbol, EditorWysiwygApi } from "../../lib/editor-ext";
import { WysiwygMarkdownEditor } from "../../lib/editor-ext/builtin/wysiwyg-markdown";
import { extractSymbols, lspDocSymbolsToOutline } from "../../lib/editor-ext/builtin/outline-symbols";
import { clearLspMarkers, isLspLanguage, lspBlocked, nextReqId, seqOfDoc, notifyDocSaved } from "../../lib/editor-ext/builtin/lsp-bridge";
import { LSP_STATUS_DOT_BG, useLspStatusBadge } from "../../lib/lsp-status-badge";
import { absoluteDocUri, lspFileUri } from "../../lib/editor-ext/builtin/lsp-uri";
import { ipc } from "../../lib/ipc/client";
import { monoFontStack } from "../../lib/theme/monoFont";
import { useTheme } from "../../lib/store/useTheme";
import { toast } from "../../lib/store/toastStore";
import { useUiStore } from "../../lib/store/uiStore";
import {
  bindJumpHistoryNavigation,
  consumePendingJump,
  registerActiveEditor,
  unregisterActiveEditor,
  updateFileIndex,
} from "../../lib/editor-ext/indexer/workspace-index";
import { defineNuomiThemes, monacoThemeFor } from "./monacoThemes";
import { languageForPath } from "./editorLanguage";
import { useMonacoSelectionReporter } from "../editor-selection/useMonacoSelectionReporter";

// Self-hosted Monaco: bundle the editor locally instead of the default CDN
// loader so the desktop app works fully offline. The setup module is pulled
// in lazily together with the editor chunk.
const MonacoEditor = lazy(async () => {
  await import("./monacoSetup");
  return import("@monaco-editor/react");
});

// Editor font = the shared --font-mono stack (single source in global.css,
// same as the `font-mono` class and .md-wysiwyg code). Resolved at render
// into a concrete face list: Monaco's canvas-based char measurement cannot
// resolve a var() reference, so the stack must be read, not inlined.
const monoFont = (): string => monoFontStack();

interface MonacoTabProps {
  path: string;
  workspaceId: string;
}

/**
 * One open file: lazy Monaco editor + Ctrl/Cmd+S save with toast feedback,
 * plus the plugin surface (需求 6):
 * - preview-matched files render their preview component instead of (split)
 *   or beside (replace) Monaco — matchers come from the extension registry;
 * - the symbol-outline side panel is fed by registered SymbolProviders and
 *   clicking a symbol jumps to its line via the live editor instance;
 * - on editor mount, queued Monaco providers (hover/definition/formatting)
 *   and editor-ready callbacks (e.g. hover-docs' Alt+F1) are attached.
 *
 * NOTE (不可覆盖 chords): Alt+H / Alt+E are owned by the shell at the
 * window keydown *capture* phase (Shell.tsx) and can never be overridden.
 * Monaco's keybinding system does not register Alt+H/Alt+E by default, and
 * we deliberately add no addCommand for them inside the editor — nothing in
 * this component may shadow the global handler.
 */
export function MonacoTab({ path, workspaceId }: MonacoTabProps): ReactNode {
  const { t } = useTranslation();
  const { theme } = useTheme();
  const qc = useQueryClient();
  const markDirty = useUiStore((s) => s.markDirty);
  // Cross-workspace edit ref (ADR 0017): if this tab is a cross-ref, reads
  // and writes go to the source workspace, not the hosting one.
  const crossRef = useUiStore((s) => s.editorByWorkspace[workspaceId]?.crossRefs[path] ?? null);
  const effectiveWsId = crossRef?.sourceWorkspaceId ?? workspaceId;
  const effectivePath = crossRef?.sourcePath ?? path;
  const productMatch = path.startsWith("product:") ? path.match(/^product:(\d+):/) : null;
  const productId = productMatch ? Number(productMatch[1]) : null;
  // Status-bar full path (ADR-0021): the file tab stores only a relative
  // path; prefix it with the hosting work directory's abs path so the
  // status row shows {work-directory-root}/{relative-path} instead of a
  // bare relative path. Resolve via listWorkspaces so cross-workspace edit
  // refs (effectiveWsId ≠ workspaceId) also show the correct root.
  const workspacesQuery = useQuery({
    queryKey: ["workspaces"],
    queryFn: () => ipc.listWorkspaces(),
    staleTime: 30_000,
  });
  const statusPath = useMemo(() => {
    if (productId !== null) return path.split(":").slice(2).join(":") || path;
    const ws = (workspacesQuery.data ?? []).find((w) => w.id === effectiveWsId);
    const activeDir = (ws?.directories ?? []).find(
      (d) => d.isActive && d.available && d.mounted,
    );
    const root = activeDir?.absPath ?? ws?.rootPath ?? "";
    if (root === "") return effectivePath;
    const sep = root.includes("\\") ? "\\" : "/";
    return `${root}${sep}${effectivePath}`;
  }, [workspacesQuery.data, effectiveWsId, effectivePath, productId, path]);
  // Re-render on registry changes so preview/outline swaps are live.
  useEditorExtVersion();
  // HMR may wipe the registry module (wysiwygEditors emptied); re-activate
  // builtin extensions once on mount. registerEditorExtension calls notify()
  // which bumps useEditorExtVersion → single re-render; empty deps => no loop.
  useEffect(() => {
    activateBuiltinEditorExtensions();
  }, []);
  const fileQuery = useQuery({
    queryKey: productId !== null ? ["product", productId] : ["file", effectiveWsId, effectivePath],
    queryFn: () => productId !== null ? ipc.productRead(productId) : ipc.readFile(effectivePath, effectiveWsId),
  });

  // Virtual document (ADR-0032 R4-6 第四钩子面): when the file read fails,
  // ask the resolve-virtual-document plugin face for content behind the URI.
  // A plugin answer turns the error tab into a read-only model.
  const virtualRoot = useMemo(() => {
    const ws = (workspacesQuery.data ?? []).find((w) => w.id === effectiveWsId);
    const root = (ws?.directories ?? []).find(
      (d) => d.isActive && d.available && d.mounted,
    )?.absPath ?? ws?.rootPath ?? "";
    return root.replaceAll("\\", "/").replace(/\/+$/, "");
  }, [workspacesQuery.data, effectiveWsId]);
  const virtualLanguage = languageForPath(path);
  const virtualQuery = useQuery({
    queryKey: ["lsp-virtual", virtualLanguage, virtualRoot, effectivePath],
    queryFn: () =>
      ipc.lspOpenVirtual(
        virtualLanguage,
        lspFileUri(virtualRoot),
        lspFileUri(`${virtualRoot}/${effectivePath.replaceAll("\\", "/")}`),
      ),
    enabled: fileQuery.isError && productId === null && isLspLanguage(virtualLanguage),
    staleTime: Infinity,
  });
  const vdata = virtualQuery.data;
  const isVirtualDocument = vdata?.outcome === "virtual";
  const virtualContent = isVirtualDocument && vdata !== undefined ? vdata.content : undefined;

  const [draft, setDraft] = useState<string | null>(null);
  const value = draft ?? fileQuery.data ?? virtualContent ?? "";
  const editorRef = useRef<Monaco.editor.IStandaloneCodeEditor | null>(null);
  const monacoRef = useRef<typeof Monaco | null>(null);
  // Context menu: the editor instance is mirrored into state once mounted so
  // the menu can be rendered declaratively (refs alone do not re-render).
  const [editorApi, setEditorApi] = useState<{
    editor: Monaco.editor.IStandaloneCodeEditor;
    monaco: typeof Monaco;
  } | null>(null);
  const [menuPoint, setMenuPoint] = useState<{ x: number; y: number } | null>(null);
  const [previewMenu, setPreviewMenu] = useState<{ x: number; y: number; selection: string } | null>(null);
  const previewRef = useRef<HTMLDivElement | null>(null);
  const requestReveal = useUiStore((s) => s.requestReveal);
  // WYSIWYG imperative surface (outline reveal) for markdown files. State
  // (not a ref) so pending-jump/active-editor effects re-run once the
  // surface is really mounted (the file query resolves asynchronously).
  const [wysiwygApi, setWysiwygApi] = useState<EditorWysiwygApi | null>(null);
  // Latest-save indirection: the Monaco Ctrl+S command registers once at
  // mount but must always invoke the current closure (value/pending state).
  const saveRef = useRef<() => void>(() => {});
  // Pending jump-flash timer, so a tab switch never clears a disposed
  // editor's decorations collection.
  const flashTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const [outlineOpen, setOutlineOpen] = useState(false);
  // Outline floating controls container — shared by the showEditor / wysiwygActive
  // branches (mutually exclusive, so a single ref is enough). Used by
  // useClickOutside to dismiss the outline panel on outside mousedown.
  const outlineControlsRef = useRef<HTMLDivElement>(null);

  useClickOutside([outlineControlsRef], {
    enabled: outlineOpen,
    onOutside: () => setOutlineOpen(false),
  });
  // Full-width WYSIWYG toolbar host: format buttons are portaled here by the
  // wysiwyg editor so the toolbar spans the outline panel too (用户布局).
  const [wysiwygToolbarHost, setWysiwygToolbarHost] = useState<HTMLDivElement | null>(null);
  // Tab unmount: drop the active-editor registration (reveal/find) even if
  // the Monaco instance was torn down without a dispose event, and cancel a
  // still-running jump flash.
  useEffect(
    () => () => {
      registerActiveEditor(null, () => {});
      if (flashTimerRef.current !== null) clearTimeout(flashTimerRef.current);
    },
    [],
  );

  const preview = findPreviewForPath(path);
  // WYSIWYG-capable files (markdown) get a Typora-style editor by default;
  // the toggle falls back to classic Monaco (with its split preview).
  // Fallback: if the registry is empty (HMR wiped wysiwygEditors), use the
  // directly-imported WysiwygMarkdownEditor so .md always has a WYSIWYG editor.
  const wysiwyg = findWysiwygEditorForPath(path) ??
    (/\.md$/i.test(path) ? { extId: "builtin.preview-markdown", component: WysiwygMarkdownEditor } : null);
  const [mdSourceMode, setMdSourceMode] = useState(false);
  const wysiwygActive = wysiwyg !== null && !mdSourceMode;
  const language = languageForPath(path);
  useMonacoSelectionReporter(
    editorApi?.editor ?? null,
    "monaco:" + effectivePath,
    effectivePath,
    language,
  );
  // LSP status element for the bottom status row (per-tab: this file's
  // language server status + $/progress percentage).
  // Plugin symbol providers fill their cache asynchronously (ADR 0010); the
  // version bump on cache fill re-runs this memo so the outline populates.
  const extVersion = useEditorExtVersion();
  // The LSP bridge is a toggleable editor extension, not an always-on
  // service. Surface its disabled state instead of a misleading "not_started"
  // dot, and re-bind the live editor when it is re-enabled.
  const lspBridgeEnabled = isEditorExtensionEnabled("builtin.lsp-bridge");
  const lspBadge = useLspStatusBadge(lspBridgeEnabled ? language : null);
  const enableLspBridge = (): void => {
    setEditorExtensionEnabled("builtin.lsp-bridge", true);
    ensureEditorExtensionsActivated();
  };

  // Re-attach extension contributions when a toggle flips. Attach is
  // idempotent per editor (ready callbacks track their bound editors), so a
  // re-enabled LSP bridge binds didOpen/providers without a tab remount.
  useEffect(() => {
    const editor = editorRef.current;
    const monaco = monacoRef.current;
    if (editor !== null && monaco !== null) attachMonacoProviders(monaco, editor);
  }, [extVersion]);

  // Disabling the bridge retires its diagnostics too: a stale red squiggle
  // from a server that no longer runs would be unresolvable for the user.
  useEffect(() => {
    if (lspBridgeEnabled) return;
    const editor = editorRef.current;
    const monaco = monacoRef.current;
    const model = editor?.getModel() ?? null;
    if (monaco !== null && model !== null) clearLspMarkers(monaco, model);
  }, [lspBridgeEnabled, extVersion]);

  const regexSymbols = useMemo<DocumentSymbol[]>(() => {
    if (fileQuery.isLoading || (fileQuery.isError && !isVirtualDocument)) return [];
    const providers = getOutlineProviders().filter(
      (p) => p.languages.includes("*") || p.languages.includes(language),
    );
    if (providers.length > 0) {
      return providers.flatMap((p) => p.provideSymbols({ path, language, content: value }));
    }
    // Fallback: HMR may have wiped the outlines registry; use the directly-
    // imported extractor so the outline panel still populates.
    return extractSymbols(language, value);
  }, [fileQuery.isLoading, fileQuery.isError, language, path, value, extVersion]);

  // LSP outline (ADR-0032 R3): exact documentSymbol tree, debounced 300ms,
  // refreshed while typing (seq-waited server-side, so results match text).
  // Regex outline keeps showing until the LSP tree lands — never blank.
  const [debouncedOutlineValue, setDebouncedOutlineValue] = useState(value);
  useEffect(() => {
    const t = setTimeout(() => setDebouncedOutlineValue(value), 300);
    return () => clearTimeout(t);
  }, [value]);
  const useLspOutline = isLspLanguage(language) && !lspBlocked(language);
  const lspOutlineQuery = useQuery({
    queryKey: ["lsp-outline", language, path, debouncedOutlineValue],
    queryFn: async (): Promise<DocumentSymbol[] | null> => {
      const model = editorRef.current?.getModel();
      if (model == null) return null;
      const ws = await ipc.getWorkspace();
      const root = ws.root ?? "";
      if (root === "") return null;
      const docUri = model.uri.toString();
      const nav = await ipc.lspDocumentSymbols(language, lspFileUri(root), absoluteDocUri(root, docUri), {
        id: nextReqId(),
        seq: seqOfDoc(docUri),
      });
      return lspDocSymbolsToOutline(nav.items);
    },
    enabled: useLspOutline,
    staleTime: 0,
    gcTime: 0,
    retry: false,
  });
  const symbols: DocumentSymbol[] =
    useLspOutline && lspOutlineQuery.data !== undefined && lspOutlineQuery.data !== null && lspOutlineQuery.data.length > 0
      ? lspOutlineQuery.data
      : regexSymbols;

  const saveMut = useMutation({
    mutationFn: () => ipc.writeFile(effectivePath, value, effectiveWsId),
    onSuccess: () => {
      setDraft(null);
      markDirty(path, false, workspaceId);
      void qc.invalidateQueries({ queryKey: ["file", effectiveWsId, effectivePath] });
      // Keep the workspace code index fresh for definition/reference nav.
      updateFileIndex(path, value);
      // LSP didSave (ADR-0032 R1): servers key formatting/diagnostics off it.
      const model = editorRef.current?.getModel();
      if (model != null) notifyDocSaved(language, model.uri.toString(), value);
      toast.success(t("files.saved"));
    },
    onError: (e) => toast.error(describeError(e)),
  });

  const save = (): void => {
    if (isVirtualDocument) {
      toast.info(t("editor.virtualReadonly"));
      return;
    }
    if (!saveMut.isPending && !fileQuery.isLoading) saveMut.mutate();
  };
  saveRef.current = save;

  const onKeyDown = (e: React.KeyboardEvent): void => {
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "s") {
      e.preventDefault();
      save();
    }
  };

  const jumpToLine = (line: number): void => {
    // WYSIWYG pane: reveal + focus the block containing this 0-based line.
    if (wysiwygActive) {
      wysiwygApi?.revealLine(line - 1);
      return;
    }
    const editor = editorRef.current;
    if (editor === null) return;
    editor.revealLineInCenter(line);
    editor.setPosition({ lineNumber: line, column: 1 });
    editor.focus();
  };

  // Latest-jump indirection: mount-time effects consume a pending jump and
  // must see the current WYSIWYG/Monaco routing.
  const jumpToLineRef = useRef(jumpToLine);
  jumpToLineRef.current = jumpToLine;

  const applyEdit = (next: string): void => {
    setDraft(next);
    markDirty(path, next !== (fileQuery.data ?? ""), workspaceId);
  };

  // WYSIWYG surface (markdown) never mounts Monaco, so it registers itself
  // as the active editor: cross-file jumps land through revealLine. No find
  // action is contributed — Ctrl+F keeps the webview's native behavior.
  useEffect(() => {
    if (!wysiwygActive) return;
    registerActiveEditor(path, (line) => {
      wysiwygApi?.revealLine(line);
    });
    return () => registerActiveEditor(null, () => {});
  }, [path, wysiwygActive, wysiwygApi]);

  // Consume a pending cross-file jump (F12/Alt+F1 from another file) once
  // this tab is mounted. Markdown needs it here — Monaco's onMount never
  // runs in WYSIWYG mode, so the jump used to be dropped and the stale
  // pendingJump fired later when the user switched to 源码.
  useEffect(() => {
    if (!wysiwygActive || wysiwygApi === null) return; // Monaco consumes it in onMount instead.
    const line = consumePendingJump(path);
    if (line !== null) jumpToLineRef.current(line + 1);
  }, [path, wysiwygActive, wysiwygApi]);

  // View-mode toggle (</> icon) and outline button both float at the editor's
  // top-right corner, stacked vertically (</> above, outline below). No active
  // highlight — just hover/click feedback. Save is Ctrl+S only (no button).
  const isMdFile = /\.md$/i.test(path) && !isVirtualDocument;
  const viewToggleButton: ReactNode = isMdFile && (
    <button
      type="button"
      onClick={() => setMdSourceMode((m) => !m)}
      title={mdSourceMode ? t("editor.viewWysiwyg") : t("editor.viewSource")}
      aria-label={mdSourceMode ? t("editor.viewWysiwyg") : t("editor.viewSource")}
      className="sketch-btn flex h-6 w-6 items-center justify-center text-[11px] font-mono text-ink-muted hover:bg-surface-overlay hover:text-ink focus-visible:ring-2 focus-visible:ring-ink-accent"
    >
      {"</>"}
    </button>
  );
  // Virtual document provenance badge: the content behind this URI comes
  // from a plugin, the tab is read-only, and Ctrl+S is a no-op toast.
  const virtualBadge: ReactNode = isVirtualDocument && (
    <span
      title={t("editor.virtualHint")}
      className="rounded bg-ink-muted/15 px-1.5 py-0.5 text-[10px] text-ink-muted"
    >
      {t("editor.virtualBadge")}
    </span>
  );
  const outlineButton: ReactNode = symbols.length > 0 && (
    <button
      type="button"
      onClick={() => setOutlineOpen((o) => !o)}
      aria-pressed={outlineOpen}
      className="sketch-btn px-2 py-0.5 text-xs text-ink-muted focus-visible:ring-2 focus-visible:ring-ink-accent"
    >
      {t("editor.outline")}
    </button>
  );

  // Virtual content stands in for a failed read: the editor mounts read-only
  // with a provenance badge instead of the error page.
  const editorBody = fileQuery.isError && !isVirtualDocument ? (
    <p className="p-3 text-sm text-state-danger">{describeError(fileQuery.error)}</p>
  ) : fileQuery.isLoading ? (
    <div className="p-3">
      <Spinner label={t("files.loadingFile")} />
    </div>
  ) : wysiwygActive ? (
    <wysiwyg.component
      path={path}
      content={value}
      onChange={applyEdit}
      toolbarContainer={wysiwygToolbarHost}
      onReady={setWysiwygApi}
      onCopyPath={(absolute) => writeClipboardText(absolute ? statusPath : effectivePath)}
      onToggleSource={() => setMdSourceMode(true)}
    />
  ) : (
    <Suspense
      fallback={
        <div className="p-3">
          <Spinner />
        </div>
      }
    >
      <MonacoEditor
        height="100%"
        defaultLanguage={language}
        beforeMount={defineNuomiThemes}
        onMount={(editor, monaco) => {
          editorRef.current = editor;
          monacoRef.current = monaco;
          setEditorApi({ editor, monaco });
          // Context menu is owned by us (native Monaco menu disabled via
          // options.contextmenu=false). Listen on the outer DOM because the
          // editor's own onContextMenu is not guaranteed to fire once the
          // native menu is switched off.
          const containerDom = editor.getContainerDomNode();
          const handleDomContextMenu = (event: MouseEvent): void => {
            event.preventDefault();
            event.stopPropagation();
            const target = editor.getTargetAtClientPoint(event.clientX, event.clientY);
            const position = target?.position ?? null;
            if (position !== null) {
              const selection = editor.getSelection();
              if (selection === null || selection.isEmpty() || !selection.containsPosition(position)) {
                editor.setPosition(position);
              }
            }
            setMenuPoint({ x: event.clientX, y: event.clientY });
          };
          containerDom.addEventListener("contextmenu", handleDomContextMenu, true);
          const removeDomContextMenu = (): void => {
            containerDom.removeEventListener("contextmenu", handleDomContextMenu, true);
          };
          const model = editor.getModel();
          if (model !== null && model.getLanguageId() !== language) {
            console.warn(`[MonacoTab] Language mismatch: model="${model.getLanguageId()}" expected="${language}" for path="${path}" — forcing correct language`);
            monaco.editor.setModelLanguage(model, language);
          }
          attachMonacoProviders(monaco, editor);
          // ADR-0031: Alt+←/→ and the mouse back/forward side buttons over
          // the cross-tab jump history. Always bound — not owned by an
          // optional extension.
          bindJumpHistoryNavigation(monaco, editor);
          // Landing flash: briefly highlight the target line of a workspace
          // index jump so the eye catches it (VSCode-like).
          const flash = (line1based: number): void => {
            const decorations = editor.createDecorationsCollection([
              {
                range: new monaco.Range(line1based, 1, line1based, 1),
                options: { isWholeLine: true, className: "jump-flash" },
              },
            ]);
            if (flashTimerRef.current !== null) clearTimeout(flashTimerRef.current);
            flashTimerRef.current = setTimeout(() => {
              flashTimerRef.current = null;
              decorations.clear();
            }, 1200);
          };
          // Workspace-index jump target registration + pending goto (F12
          // from another file lands here after this tab mounts) + the
          // global Ctrl+F find-in-file action + the cursor getter the jump
          // history uses to record navigation origins (ADR-0031).
          registerActiveEditor(
            path,
            (line) => {
              editor.revealLineInCenter(line + 1);
              editor.setPosition({ lineNumber: line + 1, column: 1 });
              editor.focus();
              flash(line + 1);
            },
            {
              find: () => {
                void editor.getAction("actions.find")?.run();
                editor.focus();
              },
              position: () => {
                const pos = editor.getPosition();
                return pos === null ? null : { line: pos.lineNumber, col: pos.column };
              },
            },
          );
          // Editor disposed (tab switch / WYSIWYG swap / unmount): drop the
          // registrations so global chords never touch a dead editor.
          editor.onDidDispose(() => {
            removeDomContextMenu();
            setEditorApi(null);
            setMenuPoint(null);
            if (editorRef.current === editor) {
              editorRef.current = null;
              monacoRef.current = null;
              unregisterActiveEditor(path);
            }
            if (flashTimerRef.current !== null) {
              clearTimeout(flashTimerRef.current);
              flashTimerRef.current = null;
            }
          });
          const jumpLine = consumePendingJump(path);
          if (jumpLine !== null) {
            editor.revealLineInCenter(jumpLine + 1);
            editor.setPosition({ lineNumber: jumpLine + 1, column: 1 });
            flash(jumpLine + 1);
          }
          // Native Monaco chord for Ctrl/Cmd+S (the React handler on the
          // section never sees keys Monaco consumes). Routes through the
          // latest-save ref so it always uses current state.
          editor.addCommand(monaco.KeyMod.CtrlCmd | monaco.KeyCode.KeyS, () => {
            saveRef.current();
          });
        }}
        theme={monacoThemeFor(theme)}
        value={value}
        path={path}
        onChange={(v) => {
          applyEdit(v ?? "");
        }}
        options={{
          fontFamily: monoFont(),
          fontSize: 13,
          minimap: { enabled: false },
          tabSize: 2,
          renderWhitespace: "selection",
          smoothScrolling: true,
          scrollBeyondLastLine: false,
          // ADR-0031: VSCode-style peek for ambiguous definition/reference
          // targets (Monaco's default happens to be peek; declared
          // explicitly so a Monaco upgrade can't silently change it).
          gotoLocation: { multipleDefinitions: "peek", multipleReferences: "peek" },
          // Native Monaco menu is replaced by the shared sketch-styled
          // context menu (feature: 文件编辑 tab 统一右键).
          contextmenu: false,
          readOnly: productId !== null || isVirtualDocument,
        }}
      />
    </Suspense>
  );

  const showEditor = !wysiwygActive && (preview === null || preview.mode === "split");
  // Files with a WYSIWYG editor never show the rendered preview pane — the
  // WYSIWYG view IS the rendering, and source mode is plain Monaco (需求:
  // 源码不显示渲染).
  const previewNode =
    wysiwyg === null && preview !== null ? <preview.component key={preview.extId} path={path} content={value} /> : null;

  // Read-only preview panes (image / PDF / Office) get the same sketch menu
  // with only text-copy and path actions; editing verbs stay out of it.
  const previewMenuItems: ContextMenuItem[] = previewMenu === null ? [] : [
    {
      type: "item",
      id: "copy",
      label: t("editor.menu.copy"),
      shortcut: "Ctrl+C",
      disabled: previewMenu.selection === "",
      onSelect: () => {
        if (previewMenu.selection !== "") writeClipboardText(previewMenu.selection);
      },
    },
    {
      type: "item",
      id: "selectAll",
      label: t("editor.menu.selectAll"),
      shortcut: "Ctrl+A",
      onSelect: () => {
        const root = previewRef.current;
        if (root === null) return;
        const range = document.createRange();
        range.selectNodeContents(root);
        const selection = window.getSelection();
        selection?.removeAllRanges();
        selection?.addRange(range);
      },
    },
    { type: "separator" },
    {
      type: "item",
      id: "copyPath",
      label: t("editor.menu.copyPath"),
      onSelect: () => writeClipboardText(statusPath),
    },
    {
      type: "item",
      id: "copyRelativePath",
      label: t("editor.menu.copyRelativePath"),
      onSelect: () => writeClipboardText(effectivePath),
    },
    {
      type: "item",
      id: "revealInTree",
      label: t("editor.menu.revealInTree"),
      onSelect: () => requestReveal(workspaceId, path),
    },
  ];

  const outlineList = (
    <ul className="space-y-0.5">
      {symbols.map((sym, i) => (
        <li key={`${sym.name}-${i}`}>
          <button
            type="button"
            onClick={() => jumpToLine(sym.range.start.line + 1)}
            className="block w-full truncate rounded text-left text-xs text-ink-muted hover:bg-surface-overlay hover:text-ink focus-visible:ring-2 focus-visible:ring-ink-accent"
            title={`${sym.kind} ${sym.name} · L${sym.range.start.line + 1}`}
          >
            <span aria-hidden="true" className="mr-1 text-[10px] uppercase text-ink-muted">
              {sym.kind}
            </span>
            {sym.name}
          </button>
        </li>
      ))}
    </ul>
  );

  return (
    <section
      aria-label={path}
      onKeyDown={onKeyDown}
      className="flex h-full min-h-0 min-w-0 flex-1 flex-col"
    >
      {crossRef !== null && (
        <div className="flex shrink-0 items-center gap-1.5 border-b border-state-warn/30 bg-state-warn/10 px-2 py-0.5 text-xs text-state-warn">
          <span aria-hidden="true">◆</span>
          <span>跨工作区编辑 · 保存将回写源工作区原文件</span>
        </div>
      )}
      {/* WYSIWYG toolbar row: format buttons only (view toggle + outline
      float at the editor's top-right corner, stacked vertically). */}
      {wysiwygActive && wysiwyg !== null && (
        <div className="flex shrink-0 items-center gap-2 border-b border-ink-muted/30 px-2 py-1">
          <div
            ref={setWysiwygToolbarHost}
            className="flex min-w-0 flex-wrap items-center gap-0.5"
            /* Format buttons are portaled into this host by the wysiwyg
            editor (toolbarContainer contract). */
            data-testid="wysiwyg-toolbar-host"
          />
        </div>
      )}
      <div className="flex min-h-0 flex-1">
        {/* Absolute-fill: Monaco measures its container; a definite (not
        content-driven) box guarantees the editor viewport never leaks its
        scrollbar into an outer scroll container. */}
        {showEditor && (
          <div className="relative min-h-0 min-w-0 flex-1">
            <div className={`absolute inset-0 ${outlineOpen && symbols.length > 0 ? 'pr-[11vw]' : ''}`}>{editorBody}</div>
            {/* Top-right floating controls: </> toggle (md only) + outline
            button row, with the outline panel dropping below as a block. */}
            {(isMdFile || symbols.length > 0) && (
              <div ref={outlineControlsRef} className="absolute right-1 top-1 z-20 flex flex-col items-end gap-1">
                <div className="flex items-center gap-1 rounded border border-ink-muted/40 bg-surface-raised p-1 shadow-sm">
                  {viewToggleButton}
                  {virtualBadge}
          {outlineButton}
                </div>
                {outlineOpen && symbols.length > 0 && (
                  <div className="max-h-[80vh] w-[10.8vw] overflow-y-auto rounded border border-ink-muted/40 bg-surface-raised p-2 shadow-sm">
                    {outlineList}
                  </div>
                )}
              </div>
            )}
          </div>
        )}
        {/* WYSIWYG pane owns its own scrolling (document-style single pane). */}
        {wysiwygActive && (
          <div className={`relative min-h-0 min-w-0 flex-1 ${outlineOpen && symbols.length > 0 ? 'pr-[11vw]' : ''}`}>
            {editorBody}
            {(isMdFile || symbols.length > 0) && (
              <div ref={outlineControlsRef} className="absolute right-1 top-1 z-20 flex flex-col items-end gap-1">
                <div className="flex items-center gap-1 rounded border border-ink-muted/40 bg-surface-raised p-1 shadow-sm">
                  {viewToggleButton}
                  {outlineButton}
                </div>
                {outlineOpen && symbols.length > 0 && (
                  <div className="max-h-[80vh] w-[10.8vw] overflow-y-auto rounded border border-ink-muted/40 bg-surface-raised p-2 shadow-sm">
                    {outlineList}
                  </div>
                )}
              </div>
            )}
          </div>
        )}
        {previewNode !== null && (
          <div
            ref={previewRef}
            data-editor-selection-surface="preview"
            data-selection-file={effectivePath}
            data-selection-language={language}
            onContextMenu={(event) => {
              event.preventDefault();
              const selection = window.getSelection();
              setPreviewMenu({
                x: event.clientX,
                y: event.clientY,
                selection: selection !== null && !selection.isCollapsed ? selection.toString() : "",
              });
            }}
            className="relative flex min-h-0 min-w-0 flex-1 flex-col"
          >
            {previewNode}
            <ContextMenu
              open={previewMenu !== null}
              x={previewMenu?.x ?? 0}
              y={previewMenu?.y ?? 0}
              items={previewMenuItems}
              onClose={() => setPreviewMenu(null)}
            />
          </div>
        )}
      </div>
      {(showEditor || wysiwygActive) && (
        <div className="flex shrink-0 items-center justify-between gap-2 border-t border-ink-muted/30 px-2 py-0.5 text-[10px] text-ink-muted">
          {/* Status row: full path left, language right. */}
          <span className="min-w-0 truncate font-mono" title={statusPath}>
            {statusPath}
          </span>
          <span className="flex shrink-0 items-center gap-2">
            <span>
              {t("editor.languageLabel")}: <span className="font-mono">{language}</span>
            </span>
            {isLspLanguage(language) && (
              lspBridgeEnabled ? (
                <span
                  className="flex items-center gap-1"
                  title={`LSP: ${lspBadge.raw}`}
                  data-testid="status-lsp"
                >
                  <span className={`inline-block h-1.5 w-1.5 rounded-full ${LSP_STATUS_DOT_BG[lspBadge.kind]}`} />
                  {lspBadge.kind === "initializing" ? "LSP…" : lspBadge.kind === "failed" ? "LSP!" : "LSP"}
                  {lspBadge.progressPct !== null && (
                    <span className="font-mono">…{lspBadge.progressPct}%</span>
                  )}
                </span>
              ) : (
                <button
                  type="button"
                  onClick={enableLspBridge}
                  className="flex items-center gap-1 rounded px-1 text-ink-muted hover:bg-surface-overlay hover:text-ink focus-visible:ring-1 focus-visible:ring-ink-accent"
                  title={t("editor.lspExtensionOff")}
                  data-testid="status-lsp-off"
                >
                  <span className="inline-block h-1.5 w-1.5 rounded-full bg-ink-muted/20" />
                  {t("editor.lspOff")} · {t("editor.lspEnable")}
                </button>
              )
            )}
          </span>
        </div>
      )}
      {menuPoint !== null && editorApi !== null && (
        <ContextMenu
          open
          x={menuPoint.x}
          y={menuPoint.y}
          items={buildMonacoMenu({
            editor: editorApi.editor,
            t: (key) => t(key),
            absolutePath: statusPath,
            relativePath: effectivePath,
            readOnly: productId !== null || isVirtualDocument,
            onSave: () => saveRef.current(),
            onReveal: () => requestReveal(workspaceId, path),
            onPasteUnavailable: () => toast.info(t("editor.menu.pasteUnavailable")),
            onToggleSource: isMdFile ? () => setMdSourceMode(false) : undefined,
          })}
          onClose={() => {
            setMenuPoint(null);
            editorApi.editor.focus();
          }}
        />
      )}
    </section>
  );
}
