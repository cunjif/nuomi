/**
 * Editable temp-file tab (workbench_enhance spec 5.2 / design 2.2.2).
 * Monaco editor for external files dragged into the temp workspace, and the
 * read-only viewer for external library files opened through code navigation
 * (SDK standard library / third-party dependencies).
 *
 * Editable entries sync to the tempFileTabsStore draft + dirty flag; Ctrl+S
 * opens the SaveTargetDialog for an explicit target path (spec 5.2.1-3).
 * Read-only library entries use an absolute `file:` model URI, attach the
 * LSP providers (hover / definition / references keep working inside the
 * dependency source) and consume pending navigation jumps.
 */
import type { ReactNode } from "react";
import { lazy, Suspense, useEffect, useRef, useState } from "react";
import type * as Monaco from "monaco-editor";
import { useTranslation } from "react-i18next";
import { useUiStore, type TempFileEntry } from "../../../lib/store/uiStore";
import { attachMonacoProviders, useEditorExtVersion } from "../../../lib/editor-ext";
import {
  bindJumpHistoryNavigation,
  jumpBack,
  jumpForward,
  registerActiveEditor,
  unregisterActiveEditor,
} from "../../../lib/editor-ext/indexer/workspace-index";
import {
  isSchemeUri,
  modelUriForExternalPath,
  registerExternalModelPath,
} from "../../../lib/editor-ext/builtin/lsp-uri";
import { adoptExternalModel } from "../../../lib/editor-ext/builtin/external-models";
import { languageForPath } from "../editorLanguage";
import { defineNuomiThemes, monacoThemeFor } from "../monacoThemes";
import { monoFontStack } from "../../../lib/theme/monoFont";
import { useTheme } from "../../../lib/store/useTheme";
import { SaveTargetDialog } from "./SaveTargetDialog";
import { ContextMenu } from "../../../components/ui/ContextMenu";
import { buildMonacoMenu } from "../editor-menu/monacoMenu";
import { toast } from "../../../lib/store/toastStore";
import { useMonacoSelectionReporter } from "../../editor-selection/useMonacoSelectionReporter";

const MonacoEditor = lazy(async () => {
  await import("../monacoSetup");
  return import("@monaco-editor/react");
});

export function EditableTempFileTab({ entry }: { entry: TempFileEntry }): ReactNode {
  const { t } = useTranslation();
  const { theme } = useTheme();
  const updateTempFileDraft = useUiStore((s) => s.updateTempFileDraft);
  const closeTempFileTab = useUiStore((s) => s.closeTempFileTab);
  const pendingTempJump = useUiStore((s) => s.pendingTempJump);
  const jumpBackStack = useUiStore((s) => s.jumpBackStack);
  const jumpForwardStack = useUiStore((s) => s.jumpForwardStack);
  const extVersion = useEditorExtVersion();
  const [saveOpen, setSaveOpen] = useState(false);
  const [confirmCloseOpen, setConfirmCloseOpen] = useState(false);
  const [menuPoint, setMenuPoint] = useState<{ x: number; y: number } | null>(null);
  const [editorApi, setEditorApi] = useState<{
    editor: Monaco.editor.IStandaloneCodeEditor;
    monaco: typeof Monaco;
  } | null>(null);
  const editorRef = useRef<Monaco.editor.IStandaloneCodeEditor | null>(null);
  const monacoRef = useRef<typeof Monaco | null>(null);

  const readOnly = entry.readOnly === true;
  // Library virtual documents (jdt:// class sources) carry an explicit
  // language: their URI/name may end in .class or encode the class path, which
  // the path table cannot map.
  const language = entry.language ?? languageForPath(entry.name);
  useMonacoSelectionReporter(
    editorApi?.editor ?? null,
    "temp:" + entry.absPath,
    entry.absPath,
    language,
  );
  // Library sources: absolute files get the canonical file: URI; server-defined
  // virtual documents (jdt:// class sources) keep their scheme verbatim.
  const modelPath = readOnly ? modelUriForExternalPath(entry.absPath) : undefined;

  const revealLine = (line1Based: number): void => {
    const editor = editorRef.current;
    if (editor === null) return;
    editor.revealLineInCenter(line1Based);
    editor.setPosition({ lineNumber: line1Based, column: 1 });
    editor.focus();
  };

  const handleClose = (): void => {
    if (entry.dirty && !readOnly) {
      setConfirmCloseOpen(true);
    } else {
      closeTempFileTab(entry.absPath);
    }
  };

  const handleSave = (): void => {
    if (readOnly) return;
    setSaveOpen(true);
  };

  // Ctrl/Cmd+S → open save dialog (editable entries only).
  useEffect(() => {
    const onKey = (e: KeyboardEvent): void => {
      if ((e.ctrlKey || e.metaKey) && e.key === "s") {
        e.preventDefault();
        handleSave();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  });

  // Re-attach extension contributions when a toggle flips (idempotent per
  // editor) so re-enabling the LSP bridge binds didOpen/providers live.
  useEffect(() => {
    const editor = editorRef.current;
    const monaco = monacoRef.current;
    if (readOnly && editor !== null && monaco !== null) attachMonacoProviders(monaco, editor);
  }, [extVersion, readOnly]);

  // Pending cross-file jump (go-to-definition into a library): the tab may
  // already be mounted when another jump targets it, so this is an effect,
  // not a one-shot onMount call.
  useEffect(() => {
    if (pendingTempJump === null || pendingTempJump.absPath !== entry.absPath) return;
    const line = useUiStore.getState().consumeTempJump(entry.absPath);
    if (line !== null) revealLine(line + 1);
  }, [pendingTempJump, entry.absPath]);

  return (
    <div
      data-testid="editable-temp-file-tab"
      data-readonly={readOnly ? "true" : "false"}
      className="flex min-h-0 flex-1 flex-col"
    >
      <div className="flex shrink-0 items-center justify-between gap-2 border-b border-ink-muted/30 px-3 py-1.5">
        <div className="flex min-w-0 items-center gap-2">
          <span
            className="rounded-sm bg-surface-overlay px-1 py-0.5 text-[10px] uppercase text-ink-muted"
            title={entry.library === true ? t("editor.externalLibraryHint") : undefined}
          >
            {entry.library === true ? t("editor.externalLibraryBadge") : t("chat.sources.tempFile")}
          </span>
          <span className="truncate text-sm text-ink" title={entry.absPath}>
            {entry.name}
            {entry.dirty && !readOnly && <span className="ml-0.5 text-state-warn">•</span>}
          </span>
        </div>
        <div className="flex shrink-0 items-center gap-1">
          {readOnly && (
            <div className="flex items-center gap-0.5">
              <button
                type="button"
                aria-label={t("editor.nav.jumpBack")}
                title={t("editor.nav.jumpBack")}
                disabled={jumpBackStack.length === 0}
                onClick={() => jumpBack()}
                className="rounded px-1 text-xs text-ink-muted hover:bg-surface-overlay hover:text-ink disabled:cursor-default disabled:opacity-30 focus-visible:ring-2 focus-visible:ring-ink-accent"
              >
                ←
              </button>
              <button
                type="button"
                aria-label={t("editor.nav.jumpForward")}
                title={t("editor.nav.jumpForward")}
                disabled={jumpForwardStack.length === 0}
                onClick={() => jumpForward()}
                className="rounded px-1 text-xs text-ink-muted hover:bg-surface-overlay hover:text-ink disabled:cursor-default disabled:opacity-30 focus-visible:ring-2 focus-visible:ring-ink-accent"
              >
                →
              </button>
            </div>
          )}
          <button
            type="button"
            aria-label={t("chat.sources.closeTempFile")}
            onClick={handleClose}
            className="rounded-full p-1 text-ink-muted hover:bg-surface hover:text-ink"
          >
            <svg viewBox="0 0 16 16" className="h-3.5 w-3.5 fill-current">
              <path d="M3.7 2.3L2.3 3.7 6.6 8l-4.3 4.3 1.4 1.4L8 9.4l4.3 4.3 1.4-1.4L9.4 8l4.3-4.3-1.4-1.4L8 6.6 3.7 2.3z" />
            </svg>
          </button>
        </div>
      </div>
      <div className="min-h-0 flex-1">
        <Suspense fallback={null}>
          <MonacoEditor
            value={entry.draft}
            language={language}
            path={modelPath}
            keepCurrentModel={readOnly}
            beforeMount={defineNuomiThemes}
            onMount={(editor, monaco) => {
              editorRef.current = editor;
              monacoRef.current = monaco;
              setEditorApi({ editor, monaco });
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
              const model = editor.getModel();
              if (model !== null && model.getLanguageId() !== language) {
                monaco.editor.setModelLanguage(model, language);
              }
              bindJumpHistoryNavigation(monaco, editor);
              if (readOnly && model !== null) {
                if (!isSchemeUri(entry.absPath)) registerExternalModelPath(entry.absPath);
                adoptExternalModel(monaco, model, entry.absPath);
                attachMonacoProviders(monaco, editor);
              }
              registerActiveEditor(
                entry.absPath,
                (line) => revealLine(line + 1),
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
                true,
              );
              editor.onDidDispose(() => {
                containerDom.removeEventListener("contextmenu", handleDomContextMenu, true);
                setEditorApi(null);
                setMenuPoint(null);
                if (editorRef.current === editor) {
                  editorRef.current = null;
                  monacoRef.current = null;
                  unregisterActiveEditor(entry.absPath);
                }
              });
              const pending = useUiStore.getState().consumeTempJump(entry.absPath);
              if (pending !== null) revealLine(pending + 1);
            }}
            theme={monacoThemeFor(theme)}
            onChange={(v: string | undefined) => {
              if (!readOnly) updateTempFileDraft(entry.absPath, v ?? "");
            }}
            options={{
              fontFamily: monoFontStack(),
              fontSize: 13,
              minimap: { enabled: false },
              automaticLayout: true,
              tabSize: 2,
              renderWhitespace: "selection",
              smoothScrolling: true,
              scrollBeyondLastLine: false,
              gotoLocation: { multipleDefinitions: "peek", multipleReferences: "peek" },
              contextmenu: false,
              readOnly,
            }}
          />
        </Suspense>
      </div>
      {!readOnly && (
        <SaveTargetDialog
          open={saveOpen}
          absPath={entry.absPath}
          content={entry.draft}
          onClose={() => setSaveOpen(false)}
        />
      )}
      {confirmCloseOpen && (
        <ConfirmCloseDialog
          onConfirm={() => {
            setConfirmCloseOpen(false);
            closeTempFileTab(entry.absPath);
          }}
          onCancel={() => setConfirmCloseOpen(false)}
        />
      )}
      {menuPoint !== null && editorApi !== null && (
        <ContextMenu
          open
          x={menuPoint.x}
          y={menuPoint.y}
          items={buildMonacoMenu({
            editor: editorApi.editor,
            t: (key) => t(key),
            absolutePath: entry.absPath,
            relativePath: entry.absPath,
            readOnly,
            onSave: handleSave,
            onPasteUnavailable: () => toast.info(t("editor.menu.pasteUnavailable")),
          })}
          onClose={() => {
            setMenuPoint(null);
            editorApi.editor.focus();
          }}
        />
      )}
    </div>
  );
}

function ConfirmCloseDialog({ onConfirm, onCancel }: { onConfirm: () => void; onCancel: () => void }): ReactNode {
  const { t } = useTranslation();
  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/30" role="dialog">
      <div className="rounded-sm border border-dashed border-ink-muted/40 bg-surface p-4">
        <p className="text-sm text-ink">{t("workbench.tempWorkspace.unsavedHint")}</p>
        <div className="mt-3 flex justify-end gap-2">
          <button type="button" onClick={onCancel} className="text-xs text-ink-muted hover:text-ink">
            {t("common.cancel")}
          </button>
          <button type="button" onClick={onConfirm} className="text-xs text-state-danger hover:underline">
            {t("workbench.tempWorkspace.confirmClose")}
          </button>
        </div>
      </div>
    </div>
  );
}
