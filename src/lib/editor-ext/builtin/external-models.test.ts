/**
 * External library model cache: preload / adopt / LRU eviction. Uses a tiny
 * fake Monaco namespace with real Uri.fsPath semantics so the canonical-key
 * path is exercised without a DOM.
 */
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import type * as Monaco from "monaco-editor";
import { injectIpcCommands, resetIpcCommands } from "../../ipc/client";
import { tdSeedFiles, testDoubleCommands } from "../../ipc/test-double";
import {
  adoptExternalModel,
  preloadExternalModels,
  preloadVirtualModels,
  resetExternalModelsForTest,
} from "./external-models";
import { resetExternalModelPathsForTest } from "./lsp-uri";

interface FakeModel {
  uri: { toString: () => string; fsPath: string };
  disposed: boolean;
  isDisposed: () => boolean;
  dispose: () => void;
}

/** `file:///C:/x` → `C:/x` (the shape Monaco's Uri.fsPath returns). */
function fsPathOf(uri: string): string {
  let raw = uri.replace(/^file:\/\//i, "");
  if (/^\/[A-Za-z]:[\\/]/.test(raw)) raw = raw.slice(1);
  return raw;
}

function fakeMonaco(): {
  monaco: typeof Monaco;
  models: Map<string, FakeModel>;
  created: FakeModel[];
} {
  const models = new Map<string, FakeModel>();
  const created: FakeModel[] = [];
  const makeModel = (uri: string): FakeModel => ({
    uri: {
      toString: () => uri,
      fsPath: fsPathOf(uri),
    },
    disposed: false,
    isDisposed() {
      return this.disposed;
    },
    dispose() {
      this.disposed = true;
    },
  });
  const monaco = {
    Uri: {
      parse: (raw: string) => ({
        toString: () => raw,
        fsPath: fsPathOf(raw),
      }),
    },
    editor: {
      getModel: (uri: { toString: () => string }) => models.get(uri.toString()) ?? null,
      createModel: (content: string, language: string, uri: { toString: () => string }) => {
        void content;
        void language;
        const model = makeModel(uri.toString());
        models.set(uri.toString(), model);
        created.push(model);
        return model;
      },
      getEditors: () => [],
    },
  } as unknown as typeof Monaco;
  return { monaco, models, created };
}

describe("external-models — preload / adopt / LRU", () => {
  beforeEach(() => {
    resetIpcCommands();
    injectIpcCommands(testDoubleCommands());
    resetExternalModelsForTest();
    resetExternalModelPathsForTest();
  });

  afterEach(() => {
    resetExternalModelsForTest();
    resetExternalModelPathsForTest();
    resetIpcCommands();
  });

  it("creates a Monaco model per external file and reuses it on repeat", async () => {
    tdSeedFiles({ "C:/lib/pkg/a.py": "def f():\n    pass\n" });
    const { monaco, created } = fakeMonaco();

    await preloadExternalModels(monaco, ["file:///C:/lib/pkg/a.py"]);
    expect(created).toHaveLength(1);
    expect(created[0]?.uri.toString()).toBe("file:///C:/lib/pkg/a.py");

    // Repeat: cache hit, no new model, no second IPC read.
    await preloadExternalModels(monaco, ["file:///C:/lib/pkg/a.py"]);
    expect(created).toHaveLength(1);
  });

  it("adopts an already-open tab model instead of creating a duplicate", async () => {
    tdSeedFiles({ "C:/lib/pkg/b.py": "VALUE = 1\n" });
    const { monaco, models, created } = fakeMonaco();
    const model = {
      uri: {
        toString: () => "file:///C:/lib/pkg/b.py",
        fsPath: "C:/lib/pkg/b.py",
      },
      disposed: false,
      isDisposed() {
        return this.disposed;
      },
      dispose() {
        this.disposed = true;
      },
    } as FakeModel;
    models.set(model.uri.toString(), model);

    await preloadExternalModels(monaco, ["file:///C:/lib/pkg/b.py"]);
    expect(created).toHaveLength(0);
    expect(model.disposed).toBe(false);
  });

  it("evicts the oldest unused model beyond the cap", async () => {
    const files: Record<string, string> = {};
    for (let i = 0; i < 9; i += 1) files[`C:/lib/pkg/m${i}.py`] = "x = 1\n";
    tdSeedFiles(files);
    const { monaco, created } = fakeMonaco();
    const uris = Object.keys(files).map((path) => `file:///${path}`);

    await preloadExternalModels(monaco, uris);
    expect(created).toHaveLength(9);
    expect(created[0]?.disposed).toBe(true); // oldest evicted
    expect(created[8]?.disposed).toBe(false);
  });

  it("ignores non-file URIs", async () => {
    const { monaco, created } = fakeMonaco();
    await preloadExternalModels(monaco, ["jdt://contents/Foo.class"]);
    expect(created).toHaveLength(0);
  });

  it("loads jdt virtual documents through java/classFileContents", async () => {
    const { monaco, models } = fakeMonaco();
    const uri = "jdt://contents/java.base/java.util/List.java?=x";
    await preloadVirtualModels(monaco, [uri], "java", "file:///C:/ws");
    const model = models.get(uri);
    expect(model).toBeDefined();
    expect(model?.isDisposed()).toBe(false);
  });

  it("adoptExternalModel registers the path and does not dispose a live model", () => {
    const { monaco } = fakeMonaco();
    const model = {
      uri: { toString: () => "file:///C:/lib/pkg/c.py", fsPath: "C:/lib/pkg/c.py" },
      disposed: false,
      isDisposed() {
        return this.disposed;
      },
      dispose() {
        this.disposed = true;
      },
    } as FakeModel;
    adoptExternalModel(monaco, model as unknown as Monaco.editor.ITextModel, "C:/lib/pkg/c.py");
    expect(model.disposed).toBe(false);
  });
});
