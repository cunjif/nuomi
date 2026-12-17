import { useEffect } from "react";
import type * as Monaco from "monaco-editor";
import { useEditorSelectionReporter } from "./editorSelectionContext";

/**
 * Reports Monaco text selections into the EditorSelectionHost. Position is
 * derived from getScrolledVisiblePosition + container rect (viewport coords).
 */
export function useMonacoSelectionReporter(
  editor: Monaco.editor.IStandaloneCodeEditor | null,
  surfaceId: string,
  filePath: string,
  language: string,
): void {
  const reporter = useEditorSelectionReporter();
  useEffect(() => {
    if (editor === null || reporter === null) return;
    let disposed = false;
    const report = (): void => {
      if (disposed) return;
      const selection = editor.getSelection();
      const model = editor.getModel();
      if (selection === null || model === null || selection.isEmpty()) {
        reporter.report(surfaceId, null);
        return;
      }
      const text = model.getValueInRange(selection);
      if (text.trim() === "") {
        reporter.report(surfaceId, null);
        return;
      }
      const container = editor.getContainerDomNode();
      if (container === null) {
        reporter.report(surfaceId, null);
        return;
      }
      const containerRect = container.getBoundingClientRect();
      const startPos = selection.getStartPosition();
      const endPos = selection.getEndPosition();
      const start = editor.getScrolledVisiblePosition(startPos);
      if (start === null) {
        reporter.report(surfaceId, null);
        return;
      }
      const top = containerRect.top + start.top;
      if (top < containerRect.top - 4 || top > containerRect.bottom) {
        reporter.report(surfaceId, null);
        return;
      }
      const left = containerRect.left + start.left;
      let width = Math.min(320, Math.max(120, containerRect.right - left - 16));
      if (startPos.lineNumber === endPos.lineNumber) {
        const end = editor.getScrolledVisiblePosition(endPos);
        if (end !== null) width = Math.max(24, end.left - start.left);
      }
      const height = Math.max(16, start.height);
      let startLine = selection.startLineNumber;
      let endLine = selection.endLineNumber;
      if (startLine > endLine) {
        const tmp = startLine;
        startLine = endLine;
        endLine = tmp;
      }
      if (selection.endColumn === 1 && endLine > startLine) endLine -= 1;
      reporter.report(surfaceId, {
        text,
        filePath,
        language,
        startLine,
        endLine,
        surface: "monaco",
        rect: {
          top,
          left,
          right: left + width,
          bottom: top + height,
          width,
          height,
        },
      });
    };
    const selectionDisp = editor.onDidChangeCursorSelection(report);
    const focusDisp = editor.onDidFocusEditorText(report);
    report();
    return () => {
      disposed = true;
      selectionDisp.dispose();
      focusDisp.dispose();
      reporter.report(surfaceId, null);
    };
  }, [editor, reporter, surfaceId, filePath, language]);
}
