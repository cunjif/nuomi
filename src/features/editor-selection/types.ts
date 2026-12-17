export interface SelectionRect {
  top: number;
  left: number;
  right: number;
  bottom: number;
  width: number;
  height: number;
}

export type SelectionSurface = "monaco" | "wysiwyg" | "preview" | "temp";

/** Snapshot of one text selection in the Editor Tab. */
export interface EditorSelectionContext {
  text: string;
  filePath: string;
  language: string;
  startLine: number | null;
  endLine: number | null;
  surface: SelectionSurface;
  /** Viewport coordinates of the selection anchor box. */
  rect: SelectionRect;
}
