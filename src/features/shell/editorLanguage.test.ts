import { afterEach, describe, expect, it } from "vitest";
import { languageForPath } from "./editorLanguage";
import {
  applySdkLanguageEntries,
  resetLanguageRegistryForTest,
} from "../../lib/languageRegistry";

const CASES: ReadonlyArray<readonly [path: string, expected: string]> = [
  // Every mapped extension.
  ["main.ts", "typescript"],
  ["app.tsx", "typescript"],
  ["mod.mts", "typescript"],
  ["mod.cts", "typescript"],
  ["index.js", "javascript"],
  ["component.jsx", "javascript"],
  ["util.mjs", "javascript"],
  ["legacy.cjs", "javascript"],
  ["package.json", "json"],
  ["README.md", "markdown"],
  ["NOTES.markdown", "markdown"],
  ["tool.py", "python"],
  ["lib.rs", "rust"],
  ["Cargo.toml", "toml"],
  ["query.sql", "sql"],
  ["ci.yaml", "yaml"],
  ["ci.yml", "yaml"],
  ["index.html", "html"],
  ["page.htm", "html"],
  ["style.css", "css"],
  ["theme.scss", "scss"],
  ["run.sh", "shell"],
  ["profile.bash", "shell"],
  ["config.xml", "xml"],
  ["main.go", "go"],
  ["App.java", "java"],
  ["alloc.c", "c"],
  ["kernel.cpp", "cpp"],
  ["vector.cc", "cpp"],
  ["lexer.cxx", "cpp"],
  ["types.h", "cpp"],
  ["geometry.hpp", "cpp"],
  // Nested paths keep only the last segment in play.
  ["src/deep/nested/file.ts", "typescript"],
  ["a.b.c/notes.md", "markdown"],
  // Case-insensitive extension match.
  ["FILE.PY", "python"],
  ["ReadMe.MD", "markdown"],
  ["Cargo.TOML", "toml"],
  // Unknown / no extension / dotfiles fall back to plaintext.
  ["archive.tar.gz", "plaintext"],
  ["file.", "plaintext"],
  ["Makefile", "plaintext"],
  [".gitignore", "plaintext"],
  ["", "plaintext"],
  ["C:\\win\\path\\main.rs", "rust"],
];

describe("languageForPath — table-driven extension map", () => {
  it.each(CASES)("%s → %s", (path, expected) => {
    expect(languageForPath(path)).toBe(expected);
  });
});

describe("languageForPath — plugin-contributed extensions (ADR-0037)", () => {
  afterEach(() => {
    resetLanguageRegistryForTest();
  });

  it("resolves plugin extensions before the static table", () => {
    applySdkLanguageEntries([
      { language: "elixir", fileExtensions: [".ex", ".exs"], lsp: {} },
      { language: "cpp", fileExtensions: [".h"], lsp: {} },
    ]);
    expect(languageForPath("lib/app.ex")).toBe("elixir");
    expect(languageForPath("LIB/APP.EXS")).toBe("elixir");
    // Plugin override wins over the built-in .h → cpp mapping.
    expect(languageForPath("include/types.h")).toBe("cpp");
  });

  it("keeps plaintext for extensions nobody declared", () => {
    applySdkLanguageEntries([
      { language: "elixir", fileExtensions: [".ex"], lsp: {} },
    ]);
    expect(languageForPath("archive.tar.gz")).toBe("plaintext");
    expect(languageForPath("Makefile")).toBe("plaintext");
  });
});
