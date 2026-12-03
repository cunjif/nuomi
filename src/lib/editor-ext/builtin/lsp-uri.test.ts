import { afterEach, describe, expect, it } from "vitest";
import {
  absoluteDocUri,
  isExternalModelPath,
  isSchemeUri,
  lspDocUri,
  lspFileUri,
  modelUriForExternalPath,
  modelUriFsPath,
  modelUriRelativePath,
  registerExternalModelPath,
  resetExternalModelPathsForTest,
  unregisterExternalModelPath,
} from "./lsp-uri";

describe("lspFileUri", () => {
  it("keeps the windows drive colon readable", () => {
    expect(lspFileUri("C:\\Users\\james\\proj\\src\\a.ts")).toBe(
      "file:///C:/Users/james/proj/src/a.ts",
    );
  });

  it("percent-encodes spaces and uri delimiters", () => {
    expect(lspFileUri("C:\\My Docs\\a#b?.ts")).toBe("file:///C:/My%20Docs/a%23b%3F.ts");
  });

  it("keeps posix paths absolute", () => {
    expect(lspFileUri("/home/u/p/a b.rs")).toBe("file:///home/u/p/a%20b.rs");
  });
});

describe("lspDocUri", () => {
  it("joins the root and the relative path", () => {
    expect(lspDocUri("C:\\proj", "src/foo.ts")).toBe("file:///C:/proj/src/foo.ts");
  });
});

describe("absoluteDocUri", () => {
  it("rebases a workspace-relative model uri onto the root", () => {
    expect(absoluteDocUri("C:\\proj", "file:///src/foo.ts")).toBe("file:///C:/proj/src/foo.ts");
  });

  it("decodes monaco's percent-encoded segments before re-encoding", () => {
    expect(absoluteDocUri("C:/proj", "file:///src/my%20file.ts")).toBe(
      "file:///C:/proj/src/my%20file.ts",
    );
  });

  it("passes already-absolute model uris through", () => {
    expect(absoluteDocUri("C:\\proj", "file:///C:/other/foo.ts")).toBe("file:///C:/other/foo.ts");
  });

  it("passes non-file schemes through (virtual documents)", () => {
    expect(absoluteDocUri("C:\\proj", "jdt://contents/Foo.class")).toBe(
      "jdt://contents/Foo.class",
    );
  });

  it("passes registered external library URIs through on POSIX roots", () => {
    registerExternalModelPath("/usr/lib/python3.12/os.py");
    expect(absoluteDocUri("/home/u/proj", "file:///usr/lib/python3.12/os.py")).toBe(
      "file:///usr/lib/python3.12/os.py",
    );
    unregisterExternalModelPath("/usr/lib/python3.12/os.py");
  });

  it("still rebases unregistered POSIX paths onto the workspace root", () => {
    expect(absoluteDocUri("/home/u/proj", "file:///src/foo.ts")).toBe(
      "file:///home/u/proj/src/foo.ts",
    );
  });
});

describe("external model registry", () => {
  afterEach(() => {
    resetExternalModelPathsForTest();
  });

  it("normalizes Windows drive case and separators", () => {
    registerExternalModelPath("C:\\Lib\\Foo.ts");
    expect(isExternalModelPath("c:/lib/foo.ts")).toBe(true);
    unregisterExternalModelPath("c:/LIB/foo.ts");
    expect(isExternalModelPath("C:/Lib/Foo.ts")).toBe(false);
  });

  it("keeps POSIX case sensitivity", () => {
    registerExternalModelPath("/usr/lib/foo.py");
    expect(isExternalModelPath("/usr/lib/foo.py")).toBe(true);
    expect(isExternalModelPath("/usr/lib/Foo.py")).toBe(false);
  });
});

describe("isSchemeUri / modelUriForExternalPath", () => {
  it("detects scheme URIs but not Windows drive paths", () => {
    expect(isSchemeUri("jdt://contents/java.base/java.util/List.java?=x")).toBe(true);
    expect(isSchemeUri("file:///C:/x.ts")).toBe(true);
    expect(isSchemeUri("C:/Users/james/x.ts")).toBe(false);
    expect(isSchemeUri("C:\\Users\\james\\x.ts")).toBe(false);
  });

  it("keeps virtual document URIs verbatim", () => {
    const jdt = "jdt://contents/java.base/java.util/List.java?=x";
    expect(modelUriForExternalPath(jdt)).toBe(jdt);
  });

  it("canonicalizes filesystem paths through lspFileUri", () => {
    expect(modelUriForExternalPath("C:\\lib\\Foo.java")).toBe("file:///C:/lib/Foo.java");
    expect(modelUriForExternalPath("/usr/lib/Foo.java")).toBe("file:///usr/lib/Foo.java");
  });
});

describe("modelUriFsPath", () => {
  it("decodes drive-letter and POSIX file URIs", () => {
    expect(modelUriFsPath("file:///C:/My%20Docs/a.ts")).toBe("C:/My Docs/a.ts");
    expect(modelUriFsPath("file:///home/u/a%20b.rs")).toBe("/home/u/a b.rs");
  });

  it("returns null for non-file schemes", () => {
    expect(modelUriFsPath("jdt://contents/Foo.class")).toBeNull();
  });
});

describe("modelUriRelativePath", () => {
  it("strips the monaco file prefix", () => {
    expect(modelUriRelativePath("file:///src/foo.ts")).toBe("src/foo.ts");
  });

  it("returns null for non-file schemes", () => {
    expect(modelUriRelativePath("jdt://contents/Foo.class")).toBeNull();
  });
});