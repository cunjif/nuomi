import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { injectIpcCommands, resetIpcCommands } from "../../ipc/client";
import { testDoubleCommands, tdState } from "../../ipc/test-double";
import { useToastStore } from "../../../lib/store/toastStore";
import { maybeOfferLspInstall, resetInstallOffers } from "./lsp-bridge";
import { useUiStore } from "../../store/uiStore";
import {
  applyLspTextEdits,
  bumpDocSeq,
  clearLspMarkers,
  ensureLspEditorOpener,
  ensureLspLanguageWired,
  isNavigationTokenType,
  lspCodeActionsToMonaco,
  lspDocumentSymbolsToMonaco,
  lspReady,
  lspUriToRelativePath,
  makeCodeActionProvider,
  makeDefinitionProvider,
  makeDocumentSymbolProvider,
  makeImplementationProvider,
  makeTypeDefinitionProvider,
  monacoChangesToLsp,
  nextReqId,
  openWorkspaceLocation,
  parseWorkspaceEdit,
  releaseDocSeq,
  resetDocSeq,
  resetLspDocResolutionForTest,
  resetLspEditorOpenerForTest,
  resetLspWiringForTest,
  seqOfDoc,
  resolveDocUri,
  updateLspStatusCache,
  withTimeout,
} from "./lsp-bridge";
import type * as Monaco from "monaco-editor";
import {
  applySdkLanguageEntries,
  resetLanguageRegistryForTest,
} from "../../../lib/languageRegistry";

describe("lsp-bridge diagnostics lifecycle", () => {
  it("clears the LSP marker owner without touching other owners", () => {
    const setModelMarkers = vi.fn();
    const model = { uri: { toString: () => "file:///src/a.ts" } };
    clearLspMarkers(
      { editor: { setModelMarkers } } as unknown as typeof Monaco,
      model as unknown as Monaco.editor.ITextModel,
    );
    expect(setModelMarkers).toHaveBeenCalledWith(model, "lsp", []);
  });
});

describe("lsp-bridge withTimeout", () => {
  it("returns the resolved value when the promise fulfills first", async () => {
    const result = await withTimeout(Promise.resolve("ok"), 1000);
    expect(result).toBe("ok");
  });

  it("returns null when the promise rejects (LS unavailable → fall back, no throw)", async () => {
    const result = await withTimeout(Promise.reject(new Error("jdtls: program not found")), 1000);
    expect(result).toBeNull();
  });

  it("returns null when the timeout fires before the promise resolves", async () => {
    const result = await withTimeout(new Promise<string>(() => {}), 10);
    expect(result).toBeNull();
  });
});

describe("lsp-bridge document symbol mapping", () => {
  it("maps the hierarchical DocumentSymbol tree with 0-based kind offset", () => {
    const tree = [
      {
        name: "Greeter",
        detail: "class",
        kind: 5, // LSP Class
        range: { start: { line: 0, character: 0 }, end: { line: 9, character: 1 } },
        selectionRange: { start: { line: 0, character: 6 }, end: { line: 0, character: 13 } },
        children: [
          {
            name: "greet",
            kind: 6, // LSP Method
            range: { start: { line: 2, character: 2 }, end: { line: 4, character: 3 } },
            selectionRange: { start: { line: 2, character: 7 }, end: { line: 2, character: 12 } },
          },
        ],
      },
    ];
    const mapped = lspDocumentSymbolsToMonaco(tree);
    expect(mapped).toHaveLength(1);
    const cls = mapped[0];
    expect(cls).toMatchObject({ name: "Greeter", detail: "class", kind: 4 }); // Monaco Class = 4
    expect(cls?.range).toEqual({ startLineNumber: 1, startColumn: 1, endLineNumber: 10, endColumn: 2 });
    const firstChild = cls?.children?.[0];
    expect(cls?.children).toHaveLength(1);
    expect(firstChild).toMatchObject({ name: "greet", kind: 5 }); // Monaco Method = 5
  });

  it("flattens SymbolInformation entries into top-level symbols", () => {
    const flat = [
      {
        name: "helper",
        kind: 12, // LSP Function
        location: {
          uri: "file:///x.ts",
          range: { start: { line: 3, character: 0 }, end: { line: 3, character: 10 } },
        },
      },
    ];
    const mapped = lspDocumentSymbolsToMonaco(flat);
    expect(mapped).toHaveLength(1);
    expect(mapped[0]).toMatchObject({
      name: "helper",
      kind: 11, // Monaco Function
      range: { startLineNumber: 4, startColumn: 1, endLineNumber: 4, endColumn: 11 },
    });
    expect(mapped[0]?.children).toHaveLength(0);
  });

  it("drops malformed entries instead of throwing", () => {
    const mapped = lspDocumentSymbolsToMonaco([
      null,
      { kind: 5 }, // no name
      { name: "x", selectionRange: {}, range: null }, // missing ranges
      "noise",
    ]);
    expect(mapped).toHaveLength(0);
  });
});

describe("lsp-bridge provider fast-fail (status cache)", () => {
  afterEach(() => {
    resetIpcCommands();
    updateLspStatusCache({});
    updateLspStatusCache({ typescript: "not_started" });
  });

  function fakeModel(content = ""): Monaco.editor.ITextModel {
    return {
      uri: { toString: () => "file:///C:/ws/a.ts" } as Monaco.Uri,
      getLanguageId: () => "typescript",
      getValue: () => content,
    } as unknown as Monaco.editor.ITextModel;
  }

  const noToken = { onCancellationRequested: () => ({ dispose() {} }) } as unknown as Monaco.CancellationToken;

  it("returns undefined from the definition provider without an IPC call when failed", async () => {
    updateLspStatusCache({ typescript: "failed" });
    const base = testDoubleCommands();
    const lspDefinition = vi.fn(base.lspDefinition);
    injectIpcCommands({ ...base, lspDefinition });
    const provider = makeDefinitionProvider({} as typeof Monaco, "typescript");
    const result = await provider.provideDefinition(fakeModel(), { lineNumber: 1, column: 1 } as Monaco.Position, noToken);
    expect(result).toBeUndefined();
    expect(lspDefinition).not.toHaveBeenCalled();
  });

  it("falls back to regex outline symbols when the LS is failed (quick outline stays alive)", async () => {
    updateLspStatusCache({ typescript: "disabled" });
    const base = testDoubleCommands();
    const lspDocumentSymbols = vi.fn(base.lspDocumentSymbols);
    injectIpcCommands({ ...base, lspDocumentSymbols });
    const provider = makeDocumentSymbolProvider("typescript");
    const result = await provider.provideDocumentSymbols(fakeModel("function greet() {}\n"), noToken);
    expect(lspDocumentSymbols).not.toHaveBeenCalled();
    expect(result?.map((s: Monaco.languages.DocumentSymbol) => s.name)).toContain("greet");
  });

  it("maps LSP symbols and falls back to regex when the LSP result is empty", async () => {
    tdState.workspaceRoot = "C:/ws";
    tdState.workspaceConfigured = true;
    const base = testDoubleCommands();
    const lspDocumentSymbols = vi.fn(base.lspDocumentSymbols);
    injectIpcCommands({
      ...base,
      lspDocumentSymbols: async (...args: Parameters<typeof base.lspDocumentSymbols>) => {
        await lspDocumentSymbols(...args);
        return {
          status: "ok" as const,
          data: {
            source: "lsp",
            precision: "precise",
            items: [{ name: "LspSym", kind: 5, range: { start: { line: 0, character: 0 }, end: { line: 1, character: 0 } }, selectionRange: { start: { line: 0, character: 0 }, end: { line: 0, character: 6 } }, children: [] }],
          },
        };
      },
    });
    const provider = makeDocumentSymbolProvider("typescript");
    const result = await provider.provideDocumentSymbols(fakeModel(""), noToken);
    expect(lspDocumentSymbols).toHaveBeenCalledOnce();
    expect(result?.map((s: Monaco.languages.DocumentSymbol) => s.name)).toContain("LspSym");

    // Empty LSP result → regex outline fallback (never silent).
    injectIpcCommands({
      ...base,
      lspDocumentSymbols: async () => ({ status: "ok" as const, data: { source: "lsp", precision: "precise", items: [] } }),
    });
    const fallback = await makeDocumentSymbolProvider("typescript").provideDocumentSymbols(
      fakeModel("function greet() {}\n"),
      noToken,
    );
    expect(fallback?.map((s: Monaco.languages.DocumentSymbol) => s.name)).toContain("greet");
  });
});

describe("lsp-bridge rename plumbing (ADR-0031 M2)", () => {
  const range = (sl: number, sc: number, el: number, ec: number) => ({
    start: { line: sl, character: sc },
    end: { line: el, character: ec },
  });

  describe("applyLspTextEdits", () => {
    it("applies multiple edits from the end backwards without shift drift", () => {
      const content = "const alpha = 1;\nconst beta = 2;\nconst gamma = 3;\n";
      const next = applyLspTextEdits(content, [
        { range: range(0, 6, 0, 11), newText: "delta" },
        { range: range(2, 6, 2, 11), newText: "epsilon" },
      ]);
      expect(next).toBe("const delta = 1;\nconst beta = 2;\nconst epsilon = 3;\n");
    });

    it("handles multi-line insertions and deletions", () => {
      const content = "a\nb\nc";
      // Replace "a\nb" (lines 0-1 through the newline) with a single line.
      const next = applyLspTextEdits(content, [{ range: range(0, 0, 1, 1), newText: "ab" }]);
      expect(next).toBe("ab\nc");
      const inserted = applyLspTextEdits("ab", [{ range: range(0, 1, 0, 1), newText: "X\nY" }]);
      expect(inserted).toBe("aX\nYb");
    });

    it("works on CRLF content (offsets computed on the raw string)", () => {
      const content = "one\r\ntwo\r\n";
      const next = applyLspTextEdits(content, [{ range: range(1, 0, 1, 3), newText: "TWO" }]);
      expect(next).toBe("one\r\nTWO\r\n");
    });

    it("clamps out-of-range positions instead of throwing", () => {
      const next = applyLspTextEdits("hi", [{ range: range(99, 99, 99, 99), newText: "!" }]);
      expect(next).toBe("hi!");
    });
  });

  describe("parseWorkspaceEdit", () => {
    it("parses the changes map shape", () => {
      const we = {
        changes: {
          "file:///C:/ws/a.ts": [{ range: range(0, 0, 0, 3), newText: "new" }],
        },
      };
      expect(parseWorkspaceEdit(we)).toEqual([
        { uri: "file:///C:/ws/a.ts", edits: [{ range: range(0, 0, 0, 3), newText: "new" }] },
      ]);
    });

    it("parses the documentChanges shape and skips create/rename kinds", () => {
      const we = {
        documentChanges: [
          { textDocument: { uri: "file:///C:/ws/b.ts", version: 3 }, edits: [{ range: range(1, 0, 1, 2), newText: "x" }] },
          { kind: "create", uri: "file:///C:/ws/c.ts" },
        ],
      };
      expect(parseWorkspaceEdit(we)).toEqual([
        { uri: "file:///C:/ws/b.ts", edits: [{ range: range(1, 0, 1, 2), newText: "x" }] },
      ]);
    });

    it("drops malformed entries and non-object payloads", () => {
      expect(parseWorkspaceEdit(null)).toEqual([]);
      expect(parseWorkspaceEdit({ changes: { "file:///x": [null, { range: null }] } })).toEqual([]);
    });
  });

  describe("lspUriToRelativePath", () => {
    it("maps in-root paths case-insensitively (Windows)", () => {
      expect(lspUriToRelativePath("C:/Ws/sub/b.ts", "C:/ws")).toBe("sub/b.ts");
    });

    it("returns null outside the root and on empty roots", () => {
      expect(lspUriToRelativePath("D:/elsewhere/x.ts", "C:/ws")).toBeNull();
      expect(lspUriToRelativePath("C:/ws/a.ts", "")).toBeNull();
    });
  });
});

describe("lsp-bridge M3 — typeDefinition / implementation / codeAction", () => {
  afterEach(() => {
    resetIpcCommands();
    updateLspStatusCache({});
    updateLspStatusCache({ typescript: "not_started" });
  });

  const noopUriFactory = (uri: string) => ({ fsPath: uri } as unknown as Monaco.Uri);
  const noToken = { onCancellationRequested: () => ({ dispose() {} }) } as unknown as Monaco.CancellationToken;

  function fakeModel(content = ""): Monaco.editor.ITextModel {
    return {
      uri: { toString: () => "file:///C:/ws/a.ts" } as Monaco.Uri,
      getLanguageId: () => "typescript",
      getValue: () => content,
    } as unknown as Monaco.editor.ITextModel;
  }

  describe("lspCodeActionsToMonaco", () => {
    it("converts edit-bearing actions with the kind passthrough and flat edits", () => {
      const actions = lspCodeActionsToMonaco(
        [
          {
            title: "Add missing import",
            kind: "quickfix",
            edit: {
              changes: {
                "file:///C:/ws/a.ts": [{ range: { start: { line: 0, character: 0 }, end: { line: 0, character: 0 } }, newText: "import x;\n" }],
              },
            },
          },
        ],
        noopUriFactory,
      );
      expect(actions).toHaveLength(1);
      expect(actions[0]).toMatchObject({ title: "Add missing import", kind: "quickfix" });
      expect(actions[0]?.edit?.edits).toHaveLength(1);
    });

    it("merges documentChanges files into one flat edit list", () => {
      const actions = lspCodeActionsToMonaco(
        [
          {
            title: "Refactor",
            kind: "refactor.extract",
            edit: {
              documentChanges: [
                { textDocument: { uri: "file:///a" }, edits: [{ range: { start: { line: 1, character: 0 }, end: { line: 1, character: 2 } }, newText: "y" }] },
                { textDocument: { uri: "file:///b" }, edits: [{ range: { start: { line: 2, character: 0 }, end: { line: 2, character: 2 } }, newText: "z" }] },
              ],
            },
          },
        ],
        noopUriFactory,
      );
      expect(actions).toHaveLength(1);
      expect(actions[0]?.edit?.edits).toHaveLength(2);
    });

    it("skips command-only and edit-less actions", () => {
      const actions = lspCodeActionsToMonaco(
        [
          { title: "Run command", command: { title: "run", command: "x.run" } },
          { title: "No edit here" },
          { title: "Empty edit", edit: { changes: {} } },
        ],
        noopUriFactory,
      );
      expect(actions).toHaveLength(0);
    });

    it("drops malformed entries", () => {
      expect(lspCodeActionsToMonaco([null, "noise", { edit: { changes: { "file:///x": [null] } } }], noopUriFactory)).toHaveLength(0);
    });
  });

  it("fails fast without IPC when the LS is failed (all three providers)", async () => {
    updateLspStatusCache({ typescript: "failed" });
    const base = testDoubleCommands();
    const spies = {
      lspTypeDefinition: vi.fn(base.lspTypeDefinition),
      lspImplementation: vi.fn(base.lspImplementation),
      lspCodeAction: vi.fn(base.lspCodeAction),
    };
    injectIpcCommands({ ...base, ...spies });
    const fakeMonaco = {
      editor: { getModelMarkers: () => [] },
    } as unknown as typeof Monaco;
    const position = { lineNumber: 1, column: 1 } as Monaco.Position;
    const modelRange = { startLineNumber: 1, startColumn: 1, endLineNumber: 1, endColumn: 5 } as unknown as Monaco.Range;
    expect(await makeTypeDefinitionProvider(fakeMonaco, "typescript").provideTypeDefinition(fakeModel(), position, noToken)).toBeUndefined();
    expect(await makeImplementationProvider(fakeMonaco, "typescript").provideImplementation(fakeModel(), position, noToken)).toBeUndefined();
    const actions = await makeCodeActionProvider(fakeMonaco, "typescript").provideCodeActions(fakeModel(), modelRange, { only: undefined, trigger: 0 } as never, noToken);
    expect(actions ?? null).toBeNull();
    expect(spies.lspTypeDefinition).not.toHaveBeenCalled();
    expect(spies.lspImplementation).not.toHaveBeenCalled();
    expect(spies.lspCodeAction).not.toHaveBeenCalled();
  });

  it("maps markers into the codeAction context diagnostics and returns converted actions", async () => {
    tdState.workspaceRoot = "C:/ws";
    tdState.workspaceConfigured = true;
    const base = testDoubleCommands();
    const lspCodeAction = vi.fn(base.lspCodeAction);
    injectIpcCommands({
      ...base,
      lspCodeAction: async (...args: Parameters<typeof base.lspCodeAction>) => {
        await lspCodeAction(...args);
        return {
          status: "ok" as const,
          data: [
            {
              title: "Fix typo",
              kind: "quickfix",
              edit: { changes: { "file:///C:/ws/a.ts": [{ range: { start: { line: 0, character: 0 }, end: { line: 0, character: 3 } }, newText: "fixed" }] } },
            },
          ],
        };
      },
    });
    const fakeMonaco = {
      editor: {
        getModelMarkers: () => [
          {
            startLineNumber: 1,
            startColumn: 1,
            endLineNumber: 1,
            endColumn: 4,
            message: "cannot find name",
            severity: 8,
            source: "ts",
          },
        ],
      },
      Uri: { parse: (u: string) => ({ fsPath: u }) },
    } as unknown as typeof Monaco;
    const modelRange = { startLineNumber: 1, startColumn: 1, endLineNumber: 1, endColumn: 4 } as unknown as Monaco.Range;
    const result = await makeCodeActionProvider(fakeMonaco, "typescript").provideCodeActions(
      fakeModel(),
      modelRange,
      { only: undefined, trigger: 0 } as never,
      noToken,
    );
    const list = result as { actions: Array<{ title: string; edit: unknown }>; dispose: () => void };
    expect(list.actions).toHaveLength(1);
    expect(list.actions[0]?.title).toBe("Fix typo");
    expect(lspCodeAction).toHaveBeenCalledWith(
      "typescript",
      "file:///C:/ws",
      "file:///C:/ws/a.ts",
      expect.objectContaining({
        line: 0,
        character: 0,
        diagnostics: expect.arrayContaining([expect.objectContaining({ message: "cannot find name", severity: 1 })]),
      }),
    );
  });
});

describe("lsp-bridge editor opener (ADR-0031)", () => {
  afterEach(() => {
    resetIpcCommands();
    resetLspEditorOpenerForTest();
  });

  it("maps in-root locations to workspace jumps and outside-root locations to read-only tabs", async () => {
    tdState.workspaceRoot = "C:/ws";
    tdState.workspaceConfigured = true;
    tdState.files.clear();
    tdState.files.set("D:/elsewhere/x.ts", { isDir: false, size: 20, content: "export const x = 1;" });
    useUiStore.setState({
      jumpBackStack: [],
      jumpForwardStack: [],
      activeWorkspaceId: "ws-a",
      tempFileTab: null,
      tempFileTabs: [],
      activeTempFile: null,
      pendingTempJump: null,
    });
    injectIpcCommands(testDoubleCommands());
    const openers: Array<{ openCodeEditor: (src: unknown, resource: unknown, sel: unknown) => boolean | Promise<boolean> }> = [];
    ensureLspEditorOpener({
      editor: {
        registerEditorOpener: (o: (typeof openers)[number]) => {
          openers.push(o);
        },
      },
    } as unknown as typeof Monaco);
    expect(openers).toHaveLength(1); // idempotent across editor mounts
    const handler = openers[0];
    if (handler === undefined) throw new Error("opener not registered");

    // In-root location → jump recorded (pendingJump + openFile, not yet open).
    const handled = await handler.openCodeEditor(
      null,
      { scheme: "file", fsPath: "C:/ws/sub/b.ts" },
      { startLineNumber: 7, startColumn: 3 },
    );
    expect(handled).toBe(true);
    expect(useUiStore.getState().editorByWorkspace["ws-a"]?.openFiles).toContain("sub/b.ts");

    // Outside the workspace root → read-only external library tab (P0).
    expect(
      await handler.openCodeEditor(null, { scheme: "file", fsPath: "D:/elsewhere/x.ts" }, { startLineNumber: 1 }),
    ).toBe(true);
    const external = useUiStore.getState();
    expect(external.tempFileTabs).toHaveLength(1);
    expect(external.tempFileTabs[0]?.absPath).toBe("D:/elsewhere/x.ts");
    expect(external.tempFileTabs[0]?.readOnly).toBe(true);
    expect(external.pendingTempJump).toEqual({ absPath: "D:/elsewhere/x.ts", line: 0 });

    // Non-file scheme → passthrough.
    expect(await handler.openCodeEditor(null, { scheme: "https", fsPath: "x" }, undefined)).toBe(false);
    tdState.files.clear();
  });

  it("opens jdt:// class sources through java/classFileContents", async () => {
    tdState.workspaceRoot = "C:/ws";
    tdState.workspaceConfigured = true;
    tdState.files.clear();
    useUiStore.setState({
      jumpBackStack: [],
      jumpForwardStack: [],
      activeWorkspaceId: "ws-a",
      tempFileTab: null,
      tempFileTabs: [],
      activeTempFile: null,
      pendingTempJump: null,
    });
    injectIpcCommands(testDoubleCommands());
    const openers: Array<{ openCodeEditor: (src: unknown, resource: unknown, sel: unknown) => boolean | Promise<boolean> }> = [];
    ensureLspEditorOpener({
      editor: {
        registerEditorOpener: (o: (typeof openers)[number]) => {
          openers.push(o);
        },
      },
    } as unknown as typeof Monaco);
    const handler = openers[0];
    if (handler === undefined) throw new Error("opener not registered");
    const jdtUri = "jdt://contents/java.base/java.util/List.java?=x";
    const sourceModel = {
      uri: { toString: () => "file:///C:/ws/A.java" },
      getLanguageId: () => "java",
      getValue: () => "import java.util.List;",
    };
    const source = { getModel: () => sourceModel };
    expect(
      await handler.openCodeEditor(
        source,
        { scheme: "jdt", fsPath: "/contents/List.java", toString: () => jdtUri },
        { startLineNumber: 142 },
      ),
    ).toBe(true);
    const s = useUiStore.getState();
    expect(s.tempFileTabs).toHaveLength(1);
    expect(s.tempFileTabs[0]).toMatchObject({
      absPath: jdtUri,
      name: "List.java",
      readOnly: true,
      content: "public class VirtualSource {\n}\n",
    });
    expect(s.pendingTempJump).toEqual({ absPath: jdtUri, line: 141 });
  });
});

describe("lsp-bridge document sync sequence (ADR-0032 R1)", () => {
  it("resets to 1 on open, bumps monotonically per sent change, releases on close", () => {
    const uri = "file:///C:/ws/a.ts";
    resetDocSeq(uri);
    expect(seqOfDoc(uri)).toBe(1);
    expect(bumpDocSeq(uri)).toBe(2);
    expect(bumpDocSeq(uri)).toBe(3);
    expect(seqOfDoc(uri)).toBe(3);
    releaseDocSeq(uri);
    // Unknown/never-opened documents default to 1 (the didOpen seq).
    expect(seqOfDoc("file:///C:/ws/never-opened.ts")).toBe(1);
    releaseDocSeq("file:///C:/ws/never-opened.ts");
  });

  it("keeps independent documents independent", () => {
    const a = "file:///C:/ws/a.ts";
    const b = "file:///C:/ws/b.ts";
    resetDocSeq(a);
    resetDocSeq(b);
    bumpDocSeq(a);
    expect(seqOfDoc(a)).toBe(2);
    expect(seqOfDoc(b)).toBe(1);
    releaseDocSeq(a);
    releaseDocSeq(b);
  });

  it("issues monotonically increasing request ids", () => {
    const first = nextReqId();
    const second = nextReqId();
    expect(second).toBeGreaterThan(first);
  });
});

describe("lsp-bridge monacoChangesToLsp (ADR-0032 R1)", () => {
  it("converts Monaco ranges to 0-based UTF-16 LSP shape", () => {
    const result = monacoChangesToLsp([
      {
        range: { startLineNumber: 1, startColumn: 3, endLineNumber: 2, endColumn: 5 },
        rangeOffset: 2,
        rangeLength: 7,
        text: "hello",
      },
    ]);
    expect(result).toEqual([
      { range: [0, 2, 1, 4], text: "hello" },
    ]);
  });

  it("passes multiple changes through in order", () => {
    const result = monacoChangesToLsp([
      { range: { startLineNumber: 1, startColumn: 1, endLineNumber: 1, endColumn: 1 }, rangeOffset: 0, rangeLength: 0, text: "a" },
      { range: { startLineNumber: 5, startColumn: 2, endLineNumber: 6, endColumn: 2 }, rangeOffset: 9, rangeLength: 3, text: "" },
    ]);
    expect(result).toHaveLength(2);
    expect(result[0]?.text).toBe("a");
    expect(result[1]?.range).toEqual([4, 1, 5, 1]);
    expect(result[1]?.text).toBe("");
  });
});

describe("lsp-bridge install offer (VS-3, VSCode parity)", () => {
  beforeEach(() => {
    resetInstallOffers();
  });

  afterEach(() => {
    useToastStore.setState({ toasts: [] });
    resetIpcCommands();
    updateLspStatusCache({});
    resetLanguageRegistryForTest();
  });

  function toastItems() {
    return useToastStore.getState().toasts;
  }
  function lastToast() {
    const t = useToastStore.getState().toasts;
    return t[t.length - 1];
  }
  /** The backend error shape for a command that could not be spawned. */
  function spawnFailure() {
    return { code: "lsp.process_spawn", message: "typescript-language-server: not found" };
  }

  it("offers install after a spawn failure, with an install action", async () => {
    await maybeOfferLspInstall("python", spawnFailure());
    const t = lastToast();
    expect(t).toBeDefined();
    expect(t?.message).toContain("python");
    expect(t?.action?.label).toBeTruthy();
  });

  it("never offers merely because the server has not started yet", async () => {
    // Regression: a cache miss / not_started used to be treated as "not
    // installed", so opening a file prompted an install for an installed
    // server that simply had not been lazily started (or polled) yet.
    updateLspStatusCache({ go: "not_started", python: "failed: spawn ENOENT" });
    await maybeOfferLspInstall("go");
    await maybeOfferLspInstall("python");
    expect(toastItems()).toHaveLength(0);
  });

  it("does not offer for failures an install cannot fix", async () => {
    for (const code of ["lsp.initialize_failed", "lsp.transport", "lsp.timeout"]) {
      await maybeOfferLspInstall("rust", { code, message: code });
    }
    expect(toastItems()).toHaveLength(0);
  });

  it("never offers when the user disabled the server", async () => {
    updateLspStatusCache({ rust: "disabled" });
    await maybeOfferLspInstall("rust", spawnFailure());
    expect(toastItems()).toHaveLength(0);
  });

  it("offers once per language per session", async () => {
    await maybeOfferLspInstall("python", spawnFailure());
    const count = toastItems().length;
    await maybeOfferLspInstall("python", spawnFailure());
    await maybeOfferLspInstall("python", spawnFailure());
    expect(toastItems().length).toBe(count);
  });

  it("only offers for plugin languages that declare an install source", async () => {
    applySdkLanguageEntries([{ language: "elixir", fileExtensions: [".ex"], lsp: {} }]);
    // Default double: empty SDK list → no declared installer.
    await maybeOfferLspInstall("elixir", spawnFailure());
    expect(toastItems()).toHaveLength(0);

    resetInstallOffers();
    injectIpcCommands({
      ...testDoubleCommands(),
      sdkListConfigs: async () => ({
        status: "ok" as const,
        data: [
          {
            language: "elixir",
            label: "Elixir",
            fileExtensions: [".ex"],
            runtime: null,
            build: null,
            source: "builtin" as const,
            lsp: {
              serverCommand: "elixir-ls",
              serverArgs: [],
              installSource: "github-release",
              installRepo: "elixir-lsp/elixir-ls",
              installPackage: null,
              assetGlob: null,
              requiresRuntime: null,
            },
          },
        ],
      }),
    });
    await maybeOfferLspInstall("elixir", spawnFailure());
    expect(lastToast()).toBeDefined();
  });

  it("non-LSP languages never nag", async () => {
    await maybeOfferLspInstall("plaintext", spawnFailure());
    expect(toastItems().length).toBe(0);
  });
});

describe("lsp-bridge ctrl-hover cursor (token filter)", () => {
  it("accepts identifier-like tokens", () => {
    for (const type of ["identifier", "type.identifier", "variable", "function", "property"]) {
      expect(isNavigationTokenType(type)).toBe(true);
    }
  });

  it("rejects comments, strings, keywords, numbers and punctuation", () => {
    for (const type of [
      "comment",
      "comment.doc",
      "string",
      "string.quote",
      "keyword",
      "keyword.control",
      "number",
      "number.hex",
      "delimiter",
      "operator",
      "whitespace",
      "tag",
      "attribute.name",
    ]) {
      expect(isNavigationTokenType(type)).toBe(false);
    }
  });
});

describe("lspReady", () => {
  it("is true only for the ready status (builtin providers stand down)", () => {
    updateLspStatusCache({ typescript: "ready" });
    expect(lspReady("typescript")).toBe(true);
    updateLspStatusCache({ typescript: "initializing" });
    expect(lspReady("typescript")).toBe(false);
  });
});

describe("lsp-bridge — dynamic language provider wiring (ADR-0037)", () => {
  const PROVIDER_METHODS = [
    "registerCompletionItemProvider",
    "registerSignatureHelpProvider",
    "registerHoverProvider",
    "registerDefinitionProvider",
    "registerDeclarationProvider",
    "registerReferenceProvider",
    "registerDocumentSymbolProvider",
    "registerTypeDefinitionProvider",
    "registerImplementationProvider",
    "registerCodeActionProvider",
    "registerDocumentFormattingEditProvider",
  ] as const;

  function fakeMonaco(calls: string[]): typeof Monaco {
    const languages: Record<string, (language: string, provider: unknown) => void> = {};
    for (const method of PROVIDER_METHODS) {
      languages[method] = (language: string, provider: unknown) => {
        void provider;
        calls.push(`${method}:${language}`);
      };
    }
    return { languages } as unknown as typeof Monaco;
  }

  afterEach(() => {
    resetLspWiringForTest();
    resetLanguageRegistryForTest();
  });

  it("wires every provider for a plugin-contributed language exactly once", () => {
    applySdkLanguageEntries([
      { language: "elixir", fileExtensions: [".ex"], lsp: {} },
    ]);
    const calls: string[] = [];
    const monaco = fakeMonaco(calls);
    ensureLspLanguageWired(monaco, "elixir");
    ensureLspLanguageWired(monaco, "elixir"); // idempotent
    expect(calls).toHaveLength(PROVIDER_METHODS.length);
    expect(calls.every((call) => call.endsWith(":elixir"))).toBe(true);
  });

  it("does not wire a language without an LSP contribution", () => {
    applySdkLanguageEntries([
      { language: "shell", fileExtensions: [".sh"], lsp: null },
    ]);
    const calls: string[] = [];
    ensureLspLanguageWired(fakeMonaco(calls), "shell");
    expect(calls).toHaveLength(0);
  });
});

describe("lsp-bridge — multi-root document URI (ADR-0021 / ADR-0040)", () => {
  function seedTwoRoots(): void {
    tdState.workspaceRoot = "C:/proj/a";
    tdState.workspaceConfigured = true;
    tdState.workspaces.length = 0;
    tdState.workspaces.push({
      id: "w1",
      rootPath: "C:/proj/a",
      colorTag: "paper-yellow",
      createdAt: 1,
      isActive: true,
      directoryPresent: true,
      isPinned: false,
      isOpen: true,
      isFocused: true,
      openedAt: null,
      lastFocusedAt: null,
      label: null,
      labelFull: null,
      directories: [
        {
          id: "d1",
          absPath: "C:/proj/a",
          displayName: "a",
          mounted: true,
          available: true,
          addedAt: 1,
          isActive: true,
        },
        {
          id: "d2",
          absPath: "C:/proj/b",
          displayName: "b",
          mounted: true,
          available: true,
          addedAt: 2,
          isActive: false,
        },
      ],
    } as unknown as (typeof tdState.workspaces)[number]);
  }

  beforeEach(() => {
    resetLspDocResolutionForTest();
    tdState.sourceProbes.clear();
    seedTwoRoots();
    injectIpcCommands(testDoubleCommands());
  });

  afterEach(() => {
    resetLspDocResolutionForTest();
    tdState.sourceProbes.clear();
    tdState.workspaces.length = 0;
  });

  it("resolves a file under a non-active work directory against its real root", async () => {
    tdState.sourceProbes.set("C:/proj/b/src/Main.java", {
      kind: "workspace_file",
      workspaceId: "w1",
      directoryId: "d2",
      relativePath: "src/Main.java",
      normalizedTarget: null,
      available: true,
    });
    const loc = await resolveDocUri("file:///src/Main.java");
    expect(loc).toEqual({
      root: "C:/proj/b",
      rootUri: "file:///C:/proj/b",
      docUri: "file:///C:/proj/b/src/Main.java",
    });
  });

  it("falls back to the active root when no work directory contains the file", async () => {
    const loc = await resolveDocUri("file:///src/Missing.java");
    expect(loc).toEqual({
      root: "C:/proj/a",
      rootUri: "file:///C:/proj/a",
      docUri: "file:///C:/proj/a/src/Missing.java",
    });
  });

  it("focuses the target work directory before opening a cross-root jump", async () => {
    useUiStore.setState({
      activeWorkspaceId: "w1",
      editorByWorkspace: {},
      jumpBackStack: [],
      jumpForwardStack: [],
    });
    const opened = await openWorkspaceLocation("C:/proj/b/src/Main.java", 4);
    expect(opened).toBe(true);
    expect(tdState.activeDirectoryId).toBe("d2");
    expect(useUiStore.getState().editorByWorkspace["w1"]?.openFiles).toContain("src/Main.java");
  });
});
