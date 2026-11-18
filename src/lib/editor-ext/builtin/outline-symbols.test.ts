import { describe, expect, it } from "vitest";
import {
  extractSymbols,
  groupByPath,
  lspDocSymbolsToOutline,
  lspSymbolKindToCoarse,
} from "./outline-symbols";

describe("outline-symbols LSP outline bridge (ADR-0032 R3)", () => {
  const range = (sl: number, sc: number, el: number, ec: number) => ({
    start: { line: sl, character: sc },
    end: { line: el, character: ec },
  });

  it("maps LSP SymbolKind numbers to coarse kinds", () => {
    expect(lspSymbolKindToCoarse(12)).toBe("function");
    expect(lspSymbolKindToCoarse(6)).toBe("method");
    expect(lspSymbolKindToCoarse(5)).toBe("class");
    expect(lspSymbolKindToCoarse(23)).toBe("struct");
    expect(lspSymbolKindToCoarse(2)).toBe("module");
    expect(lspSymbolKindToCoarse(14)).toBe("const");
    expect(lspSymbolKindToCoarse(999)).toBe("symbol");
  });

  it("flattens the hierarchical tree breadth-first, keeping 0-based ranges", () => {
    const items = [
      {
        name: "mod a",
        kind: 2,
        range: range(0, 0, 10, 0),
        selectionRange: range(0, 4, 0, 5),
        detail: null,
        children: [
          {
            name: "fn b",
            kind: 12,
            range: range(2, 0, 3, 0),
            selectionRange: range(2, 3, 2, 4),
            detail: null,
            children: [],
          },
        ],
      },
    ];
    const out = lspDocSymbolsToOutline(items);
    expect(out).toHaveLength(2);
    expect(out[0]).toMatchObject({ name: "mod a", kind: "module", detail: undefined });
    expect(out[0]?.range.start.line).toBe(0);
    expect(out[0]?.selectionRange.start.character).toBe(4);
    expect(out[1]?.name).toBe("fn b");
    expect(out[1]?.kind).toBe("function");
  });

  it("falls back to range when selectionRange is not contained in range", () => {
    const items = [
      {
        name: "weird",
        kind: 12,
        // selectionRange points before the enclosing range — inverted server data.
        range: range(5, 0, 8, 0),
        selectionRange: range(1, 0, 1, 3),
        detail: null,
        children: [],
      },
    ];
    const out = lspDocSymbolsToOutline(items);
    expect(out[0]?.selectionRange).toEqual(out[0]?.range);
    // Contained selectionRange survives untouched.
    const ok = lspDocSymbolsToOutline([
      {
        name: "fine",
        kind: 12,
        range: range(5, 0, 8, 0),
        selectionRange: range(5, 2, 5, 5),
        detail: null,
        children: [],
      },
    ]);
    expect(ok[0]?.selectionRange).toEqual(range(5, 2, 5, 5));
  });

  it("carries detail (containerName from flat SymbolInformation) through", () => {
    const out = lspDocSymbolsToOutline([
      {
        name: "fn c",
        kind: 12,
        range: range(3, 0, 4, 0),
        selectionRange: range(3, 3, 3, 5),
        detail: "mod a",
        children: [],
      },
    ]);
    expect(out[0]?.detail).toBe("mod a");
  });

  it("groups hits by file preserving first-seen order", () => {
    const groups = groupByPath([
      { path: "a.ts", line: 1, text: "x" },
      { path: "b.ts", line: 2, text: "y" },
      { path: "a.ts", line: 5, text: "z" },
    ]);
    expect(groups).toHaveLength(2);
    expect(groups[0]?.path).toBe("a.ts");
    expect(groups[0]?.items).toHaveLength(2);
    expect(groups[1]?.path).toBe("b.ts");
    expect(groupByPath([])).toEqual([]);
  });

  it("regex extractSymbols stays green as the outline fallback", () => {
    const syms = extractSymbols("typescript", "function greet() {}\n");
    expect(syms.map((s) => s.name)).toContain("greet");
  });
});
