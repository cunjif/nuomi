import { createContext, useContext } from "react";
import type { EditorSelectionContext } from "./types";

export interface EditorSelectionReporter {
  /** Report a Monaco selection snapshot; null clears only the same surface. */
  report: (surfaceId: string, context: EditorSelectionContext | null) => void;
}

export const EditorSelectionReporterContext = createContext<EditorSelectionReporter | null>(null);

export function useEditorSelectionReporter(): EditorSelectionReporter | null {
  return useContext(EditorSelectionReporterContext);
}
