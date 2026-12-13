import type * as Monaco from "monaco-editor";
import type { ContextMenuItem } from "../../../components/ui/ContextMenu";
import { readClipboardText, writeClipboardText } from "../../../lib/clipboard";

export interface MonacoMenuConfig {
  editor: Monaco.editor.IStandaloneCodeEditor;
  t: (key: string) => string;
  absolutePath: string;
  relativePath: string;
  readOnly: boolean;
  onSave: () => void;
  /** Omit for surfaces without a workspace tree (external temp tabs). */
  onReveal?: () => void;
  onPasteUnavailable: () => void;
  /** Markdown only: switch from Monaco source back to WYSIWYG. */
  onToggleSource?: () => void;
}

function actionId(
  editor: Monaco.editor.IStandaloneCodeEditor,
  primary: string,
  fallback?: string,
): string | null {
  if (editor.getAction(primary) !== null) return primary;
  if (fallback !== undefined && editor.getAction(fallback) !== null) return fallback;
  return null;
}

function runAction(editor: Monaco.editor.IStandaloneCodeEditor, id: string | null): void {
  if (id === null) return;
  const action = editor.getAction(id);
  if (action !== null) void action.run();
}

function item(
  id: string,
  label: string,
  onSelect: () => void,
  extra: { shortcut?: string; disabled?: boolean; danger?: boolean } = {},
): ContextMenuItem {
  return { type: "item", id, label, onSelect, ...extra };
}

/**
 * VS Code-like context menu for the Monaco source editor. Items are resolved
 * at open time: extension-contributed actions (nuomi.*) may be absent when the
 * owning extension is disabled, so each navigation entry detects its action
 * and falls back to the matching Monaco built-in.
 */
export function buildMonacoMenu(config: MonacoMenuConfig): ContextMenuItem[] {
  const { editor, t, readOnly } = config;
  const selection = editor.getSelection();
  const hasSelection = selection !== null && !selection.isEmpty();
  const clipboardReadable =
    typeof navigator !== "undefined" && typeof navigator.clipboard?.readText === "function";
  const gotoDefinition = actionId(editor, "nuomi.gotoDefinition", "editor.action.goToDefinition");
  const peekDefinition = actionId(editor, "editor.action.peekDefinition");
  const gotoTypeDefinition = actionId(editor, "nuomi.goToTypeDefinition", "editor.action.goToTypeDefinition");
  const gotoImplementation = actionId(editor, "nuomi.goToImplementation", "editor.action.goToImplementation");
  const findReferences = actionId(editor, "nuomi.goToReferences", "editor.action.goToReferences");
  const rename = actionId(editor, "nuomi.lspRenameSymbol", "editor.action.rename");
  const format = actionId(editor, "editor.action.formatDocument");

  const edit = (id: string): void => {
    editor.trigger("contextMenu", id, null);
    editor.focus();
  };

  const copySelection = (): void => {
    const text = selection !== null ? editor.getModel()?.getValueInRange(selection) ?? "" : "";
    if (text !== "") writeClipboardText(text);
    edit("editor.action.clipboardCopyAction");
  };

  const paste = (): void => {
    void (async () => {
      const text = await readClipboardText();
      if (text === null) {
        config.onPasteUnavailable();
        return;
      }
      const position = editor.getPosition();
      if (position === null) return;
      const range = editor.getSelection() ?? {
        startLineNumber: position.lineNumber,
        startColumn: position.column,
        endLineNumber: position.lineNumber,
        endColumn: position.column,
      };
      editor.pushUndoStop();
      editor.executeEdits("contextMenu.paste", [{ range, text, forceMoveMarkers: true }]);
      editor.pushUndoStop();
      editor.focus();
    })();
  };

  const items: ContextMenuItem[] = [
    item("undo", t("editor.menu.undo"), () => edit("undo"), { shortcut: "Ctrl+Z", disabled: readOnly }),
    item("redo", t("editor.menu.redo"), () => edit("redo"), { shortcut: "Ctrl+Shift+Z", disabled: readOnly }),
    { type: "separator" },
    item("cut", t("editor.menu.cut"), () => edit("editor.action.clipboardCutAction"), {
      shortcut: "Ctrl+X",
      disabled: readOnly || !hasSelection,
    }),
    item("copy", t("editor.menu.copy"), copySelection, { shortcut: "Ctrl+C", disabled: !hasSelection }),
    item("paste", t("editor.menu.paste"), paste, {
      shortcut: "Ctrl+V",
      disabled: readOnly || !clipboardReadable,
    }),
    item("selectAll", t("editor.menu.selectAll"), () => {
      const model = editor.getModel();
      if (model !== null) editor.setSelection(model.getFullModelRange());
      editor.focus();
    }, { shortcut: "Ctrl+A" }),
    { type: "separator" },
    item("gotoDefinition", t("editor.menu.gotoDefinition"), () => runAction(editor, gotoDefinition), {
      shortcut: "F12",
      disabled: gotoDefinition === null,
    }),
    item("peekDefinition", t("editor.menu.peekDefinition"), () =>
      runAction(editor, peekDefinition), { shortcut: "Alt+F12", disabled: peekDefinition === null }),
    item("gotoTypeDefinition", t("editor.menu.gotoTypeDefinition"), () =>
      runAction(editor, gotoTypeDefinition), { disabled: gotoTypeDefinition === null }),
    item("gotoImplementation", t("editor.menu.gotoImplementation"), () =>
      runAction(editor, gotoImplementation), { shortcut: "Ctrl+F12", disabled: gotoImplementation === null }),
    item("findReferences", t("editor.menu.findReferences"), () =>
      runAction(editor, findReferences), { shortcut: "Shift+F12", disabled: findReferences === null }),
    item("renameSymbol", t("editor.menu.renameSymbol"), () => runAction(editor, rename), {
      shortcut: "F2",
      disabled: readOnly || rename === null,
    }),
    { type: "separator" },
    item("find", t("editor.menu.find"), () => runAction(editor, "actions.find"), { shortcut: "Ctrl+F" }),
    item("replace", t("editor.menu.replace"), () =>
      runAction(editor, "editor.action.startFindReplaceAction"), { shortcut: "Ctrl+H" }),
    { type: "separator" },
    item("save", t("editor.menu.save"), config.onSave, { shortcut: "Ctrl+S", disabled: readOnly }),
    item("format", t("editor.menu.format"), () => runAction(editor, format), {
      shortcut: "Shift+Alt+F",
      disabled: readOnly || format === null,
    }),
    { type: "separator" },
    item("copyPath", t("editor.menu.copyPath"), () => writeClipboardText(config.absolutePath)),
    item("copyRelativePath", t("editor.menu.copyRelativePath"), () =>
      writeClipboardText(config.relativePath)),
  ];

  if (config.onReveal !== undefined) {
    items.push(item("revealInTree", t("editor.menu.revealInTree"), config.onReveal));
  }

  if (config.onToggleSource !== undefined) {
    items.push({ type: "separator" });
    items.push(item("toggleSource", t("editor.menu.toggleWysiwyg"), config.onToggleSource));
  }

  return items;
}
