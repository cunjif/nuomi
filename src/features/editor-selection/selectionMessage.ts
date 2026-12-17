import type { EditorSelectionContext } from "./types";

/** Picks a backtick fence longer than any run inside the selected text. */
function fenceFor(text: string): string {
  let maxRun = 0;
  let run = 0;
  for (const ch of text) {
    if (ch === "`") {
      run += 1;
      if (run > maxRun) maxRun = run;
    } else {
      run = 0;
    }
  }
  return "`".repeat(Math.max(maxRun, 2) + 1);
}

export function selectionLocationLabel(sel: Pick<EditorSelectionContext, "startLine" | "endLine">): string {
  if (sel.startLine === null || sel.startLine <= 0) return "";
  if (sel.endLine === null || sel.endLine === sel.startLine) return "L" + String(sel.startLine);
  return "L" + String(sel.startLine) + "-L" + String(sel.endLine);
}

/** Message body sent to RoleAgent / Steward: file + line range + fenced code. */
export function formatSelectionMessage(sel: EditorSelectionContext): string {
  const loc = selectionLocationLabel(sel);
  const header = "[文件: " + sel.filePath + (loc !== "" ? " (" + loc + ")" : "") + "]";
  const fence = fenceFor(sel.text);
  const lang = sel.language.trim() !== "" ? sel.language.trim() : "text";
  return header + "\n" + fence + lang + "\n" + sel.text.replace(/\s+$/, "") + "\n" + fence;
}

/** Explicit user mention of prior editor Q&A memory (default recall stays off). */
export function isExplicitRecallQuestion(question: string): boolean {
  return /(之前问过|历史问答|回忆|上次问|以前问|记得.*问|previous question|earlier question|recall)/i.test(question);
}
