import { describe, expect, it } from "vitest";
import { absoluteDocUri, lspDocUri, lspFileUri, modelUriRelativePath } from "./lsp-uri";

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
});

describe("modelUriRelativePath", () => {
  it("strips the monaco file prefix", () => {
    expect(modelUriRelativePath("file:///src/foo.ts")).toBe("src/foo.ts");
  });

  it("returns null for non-file schemes", () => {
    expect(modelUriRelativePath("jdt://contents/Foo.class")).toBeNull();
  });
});