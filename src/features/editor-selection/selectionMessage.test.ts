import { describe, expect, it } from "vitest";
import type { EditorSelectionContext } from "./types";
import {
  formatSelectionMessage,
  isExplicitRecallQuestion,
  selectionLocationLabel,
} from "./selectionMessage";

function selection(overrides: Partial<EditorSelectionContext> = {}): EditorSelectionContext {
  return {
    text: "const x = 1;",
    filePath: "src/demo.ts",
    language: "typescript",
    startLine: 3,
    endLine: 5,
    surface: "monaco",
    rect: { top: 10, left: 20, right: 120, bottom: 34, width: 100, height: 24 },
    ...overrides,
  };
}

describe("selectionMessage", () => {
  it("formats file, line range and a fenced code block", () => {
    const message = formatSelectionMessage(selection({ text: "const x = 1;  \n" }));
    expect(message).toBe("[文件: src/demo.ts (L3-L5)]\n```typescript\nconst x = 1;\n```");
  });

  it("omits the range for single lines and non-line surfaces", () => {
    expect(formatSelectionMessage(selection({ startLine: 3, endLine: 3 }))).toContain("(L3)");
    const dom = formatSelectionMessage(
      selection({ filePath: "README.md", language: "markdown", startLine: null, endLine: null }),
    );
    expect(dom.startsWith("[文件: README.md]\n")).toBe(true);
  });

  it("picks a fence longer than backtick runs inside the selection", () => {
    const message = formatSelectionMessage(selection({ text: "a ``` block" }));
    expect(message).toContain("\n````typescript\na ``` block\n````");
  });

  it("labels locations and detects explicit recall mentions", () => {
    expect(selectionLocationLabel({ startLine: 2, endLine: 2 })).toBe("L2");
    expect(selectionLocationLabel({ startLine: 2, endLine: 7 })).toBe("L2-L7");
    expect(selectionLocationLabel({ startLine: null, endLine: null })).toBe("");
    expect(isExplicitRecallQuestion("解释这段代码")).toBe(false);
    expect(isExplicitRecallQuestion("之前问过悬浮条滚动偏移的问题")).toBe(true);
    expect(isExplicitRecallQuestion("Please recall the earlier question")).toBe(true);
  });
});
