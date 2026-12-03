/**
 * Runtime language registry: SDK snapshot application, extension mapping,
 * LSP set, version notifications, and cold-start fallback.
 */
import { afterEach, describe, expect, it } from "vitest";
import {
  applySdkLanguageEntries,
  getLanguageRegistryVersion,
  getLspLanguages,
  isLspLanguage,
  languageForExtension,
  resetLanguageRegistryForTest,
  subscribeLanguageRegistry,
} from "./languageRegistry";

describe("languageRegistry — SDK snapshot", () => {
  afterEach(() => {
    resetLanguageRegistryForTest();
  });

  it("falls back to the built-in LSP set before the registry loads", () => {
    expect(isLspLanguage("rust")).toBe(true);
    expect(isLspLanguage("elixir")).toBe(false);
    expect(languageForExtension("ex")).toBeNull();
  });

  it("maps plugin extensions and LSP contributions", () => {
    applySdkLanguageEntries([
      { language: "elixir", fileExtensions: [".ex", ".exs"], lsp: {} },
      { language: "shell", fileExtensions: [".sh"], lsp: null },
    ]);
    expect(languageForExtension("ex")).toBe("elixir");
    expect(languageForExtension("EXS")).toBe("elixir");
    expect(languageForExtension("sh")).toBe("shell");
    expect(isLspLanguage("elixir")).toBe(true);
    expect(isLspLanguage("shell")).toBe(false);
    // Fallback languages remain available even if the registry is partial.
    expect(isLspLanguage("python")).toBe(true);
    expect(getLspLanguages()).toContain("elixir");
  });

  it("normalizes extensions without a leading dot and ignores blanks", () => {
    applySdkLanguageEntries([
      { language: "ruby", fileExtensions: ["rb", "  ", ".rake"], lsp: null },
    ]);
    expect(languageForExtension("rb")).toBe("ruby");
    expect(languageForExtension("rake")).toBe("ruby");
    expect(languageForExtension("")).toBeNull();
  });

  it("empty snapshots restore the fallback set and clear extensions", () => {
    applySdkLanguageEntries([{ language: "kotlin", fileExtensions: [".kt"], lsp: {} }]);
    expect(languageForExtension("kt")).toBe("kotlin");
    applySdkLanguageEntries([]);
    expect(languageForExtension("kt")).toBeNull();
    expect(isLspLanguage("kotlin")).toBe(false);
    expect(isLspLanguage("go")).toBe(true);
  });

  it("bumps the version and notifies subscribers on every apply", () => {
    let calls = 0;
    const unsubscribe = subscribeLanguageRegistry(() => {
      calls += 1;
    });
    const before = getLanguageRegistryVersion();
    applySdkLanguageEntries([]);
    expect(getLanguageRegistryVersion()).toBeGreaterThan(before);
    expect(calls).toBe(1);
    unsubscribe();
    applySdkLanguageEntries([]);
    expect(calls).toBe(1);
  });
});
