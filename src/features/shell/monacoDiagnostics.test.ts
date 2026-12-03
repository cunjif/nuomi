import { describe, expect, it, vi } from "vitest";
import { disableMonacoBuiltinDiagnostics } from "./monacoDiagnostics";

function fakeMonaco() {
  const spies = {
    tsDiagnostics: vi.fn(),
    jsDiagnostics: vi.fn(),
    jsonDiagnostics: vi.fn(),
    cssOptions: vi.fn(),
    scssOptions: vi.fn(),
    lessOptions: vi.fn(),
    htmlMode: vi.fn(),
    handlebarMode: vi.fn(),
    razorMode: vi.fn(),
  };
  const monaco = {
    typescript: {
      typescriptDefaults: { setDiagnosticsOptions: spies.tsDiagnostics },
      javascriptDefaults: { setDiagnosticsOptions: spies.jsDiagnostics },
    },
    json: { jsonDefaults: { setDiagnosticsOptions: spies.jsonDiagnostics } },
    css: {
      cssDefaults: { setOptions: spies.cssOptions },
      scssDefaults: { setOptions: spies.scssOptions },
      lessDefaults: { setOptions: spies.lessOptions },
    },
    html: {
      htmlDefaults: {
        modeConfiguration: { completionItems: true, diagnostics: true },
        setModeConfiguration: spies.htmlMode,
      },
      handlebarDefaults: {
        modeConfiguration: { completionItems: true, diagnostics: true },
        setModeConfiguration: spies.handlebarMode,
      },
      razorDefaults: {
        modeConfiguration: { completionItems: true, diagnostics: true },
        setModeConfiguration: spies.razorMode,
      },
    },
  };
  return { monaco: monaco as unknown as typeof import("monaco-editor"), spies };
}

describe("disableMonacoBuiltinDiagnostics — LSP owns diagnostics (ADR-0041)", () => {
  it("turns off semantic, syntax and suggestion validation for TS and JS", () => {
    const { monaco, spies } = fakeMonaco();
    disableMonacoBuiltinDiagnostics(monaco);
    const off = {
      noSemanticValidation: true,
      noSyntaxValidation: true,
      noSuggestionDiagnostics: true,
    };
    expect(spies.tsDiagnostics).toHaveBeenCalledWith(off);
    expect(spies.jsDiagnostics).toHaveBeenCalledWith(off);
  });

  it("turns off JSON validation (JSONC comments/trailing commas are valid here)", () => {
    const { monaco, spies } = fakeMonaco();
    disableMonacoBuiltinDiagnostics(monaco);
    expect(spies.jsonDiagnostics).toHaveBeenCalledWith({ validate: false });
  });

  it("turns off CSS validation for css/scss/less", () => {
    const { monaco, spies } = fakeMonaco();
    disableMonacoBuiltinDiagnostics(monaco);
    for (const spy of [spies.cssOptions, spies.scssOptions, spies.lessOptions]) {
      expect(spy).toHaveBeenCalledWith({ validate: false });
    }
  });

  it("keeps HTML feature providers but drops their diagnostics", () => {
    const { monaco, spies } = fakeMonaco();
    disableMonacoBuiltinDiagnostics(monaco);
    for (const spy of [spies.htmlMode, spies.handlebarMode, spies.razorMode]) {
      expect(spy).toHaveBeenCalledWith(
        expect.objectContaining({ completionItems: true, diagnostics: false }),
      );
    }
  });
});
