import { fireEvent, screen, waitFor, within } from "@testing-library/react";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { afterEach, describe, expect, it, vi } from "vitest";
import { injectIpcCommands } from "../../lib/ipc/client";
import { tdSeedFiles, tdState, testDoubleCommands } from "../../lib/ipc/test-double";
import { renderWithProviders } from "../../test/helpers";
import { Toaster } from "../../components/ui/Toaster";
import {
  activateBuiltinEditorExtensions,
  ensureEditorExtensionsActivated,
  setEditorExtensionEnabled,
} from "../../lib/editor-ext";
import { requestOpenSymbol } from "../../lib/editor-ext/indexer/workspace-index";
import { getActiveOutline } from "../../lib/editor-ext/activeOutline";
import {
  applySdkLanguageEntries,
  resetLanguageRegistryForTest,
} from "../../lib/languageRegistry";
import { MonacoTab } from "./MonacoTab";

// MonacoTab is normally hosted by EditorArea, which activates the builtin
// editor extensions at module load; standalone tests do it explicitly so the
// WYSIWYG/preview registrations are queryable.
activateBuiltinEditorExtensions();

// Monaco never loads in jsdom — stand in with a plain textarea.
vi.mock("@monaco-editor/react", () => ({
  default: (props: { value: string; onChange: (v: string) => void }) => (
    <textarea aria-label="editor" value={props.value} onChange={(e) => props.onChange(e.target.value)} />
  ),
}));
// Skip the self-hosted monaco wiring (imports the real editor kernel).
vi.mock("./monacoSetup", () => ({}));

function renderTab(path: string): void {
  renderWithProviders(
    <>
      <MonacoTab path={path} workspaceId="ws-test" />
      <Toaster />
    </>,
  );
}

describe("MonacoTab — edit + Ctrl+S save flow (AC10)", () => {
  it("writes the edited content on Ctrl+S (source mode)", async () => {
    tdSeedFiles({ "README.md": "hello" });
    const base = testDoubleCommands();
    const writeFile = vi.fn(base.writeFile);
    injectIpcCommands({ ...base, writeFile });

    renderTab("README.md");

    // .md files open in Typora-style WYSIWYG by default; switch to source.
    await screen.findByTestId("wysiwyg-editor");
    fireEvent.click(screen.getByRole("button", { name: "源码" }));

    const editor = await screen.findByLabelText("editor");
    expect(editor).toHaveValue("hello");

    fireEvent.change(editor, { target: { value: "hello nuomi" } });
    fireEvent.keyDown(editor.closest("section") as HTMLElement, { key: "s", ctrlKey: true });

    await waitFor(() => expect(writeFile).toHaveBeenCalledWith("README.md", "hello nuomi", "ws-test"));
    await screen.findByText("文件已保存");
  });

  it("saves WYSIWYG edits round-tripped back to markdown on Ctrl+S", async () => {
    tdSeedFiles({ "notes.md": "hello" });
    const base = testDoubleCommands();
    const writeFile = vi.fn(base.writeFile);
    injectIpcCommands({ ...base, writeFile });

    renderTab("notes.md");

    // Click the rendered block: it swaps to a raw-source textarea (Typora).
    const container = await screen.findByTestId("wysiwyg-editor");
    fireEvent.mouseDown(container.querySelector("[data-block-index]") as HTMLElement);
    const ta = container.querySelector("textarea") as HTMLTextAreaElement;
    fireEvent.change(ta, { target: { value: "hello nuomi" } });
    fireEvent.keyDown(ta, { key: "s", ctrlKey: true });

    await waitFor(() => expect(writeFile).toHaveBeenCalledWith("notes.md", "hello nuomi", "ws-test"));
    await screen.findByText("文件已保存");
  });

  it("publishes the markdown outline to the shell toolbar registry and drops the rendered preview in source mode", async () => {
    tdSeedFiles({ "doc.md": "# Title\n\nbody" });
    const base = testDoubleCommands();
    injectIpcCommands({ ...base });

    renderTab("doc.md");

    await screen.findByTestId("wysiwyg-editor");
    // The outline toggle moved into the shell right floating toolbar; the
    // editor itself only keeps the view-mode toggle here.
    expect(screen.queryByRole("button", { name: "大纲" })).toBeNull();
    await waitFor(() => expect(getActiveOutline()?.path).toBe("doc.md"));
    expect(getActiveOutline()?.symbols.map((s) => s.name)).toContain("Title");
    expect(getActiveOutline()?.jumpToLine).toBeTypeOf("function");

    fireEvent.click(screen.getByRole("button", { name: "源码" }));
    await screen.findByLabelText("editor");
    // Source mode is plain Monaco — no rendered markdown pane (需求: 源码不显示渲染).
    expect(screen.queryByTestId("markdown-preview")).toBeNull();
    // The published outline snapshot survives the mode switch.
    expect(getActiveOutline()?.path).toBe("doc.md");
    expect(getActiveOutline()?.symbols.map((s) => s.name)).toContain("Title");
  });

  it("lands a pending cross-file jump in WYSIWYG mode (markdown never mounts Monaco)", async () => {
    tdSeedFiles({ "doc.md": "# Title\n\nbody" });
    const base = testDoubleCommands();
    injectIpcCommands({ ...base });

    // F12 from another file while doc.md is closed: the jump is queued.
    requestOpenSymbol("doc.md", 2); // 0-based line of "body"
    renderTab("doc.md");

    const container = await screen.findByTestId("wysiwyg-editor");
    await waitFor(() =>
      expect((container.querySelector("textarea") as HTMLTextAreaElement | null)?.value).toBe("body"),
    );
  });

  it("opens the WYSIWYG context menu and switches to source", async () => {
    tdSeedFiles({ "menu.md": "# Title\n\nbody" });
    const base = testDoubleCommands();
    injectIpcCommands({ ...base });

    renderTab("menu.md");
    const container = await screen.findByTestId("wysiwyg-editor");
    fireEvent.contextMenu(container);

    const menu = await screen.findByRole("menu");
    expect(within(menu).getByRole("menuitem", { name: /切换源码/ })).toBeInTheDocument();
    fireEvent.click(within(menu).getByRole("menuitem", { name: /切换源码/ }));

    await screen.findByLabelText("editor");
  });

  it("shows a toast when the path escapes the workspace", async () => {
    tdSeedFiles({ "README.md": "x" });
    const base = testDoubleCommands();
    injectIpcCommands({
      ...base,
      writeFile: async () => ({
        status: "error",
        error: { generic: { code: "workspace.escape_denied", message: "escape" } },
      }),
    });
    (tdState.files.get("README.md") as { content: string }).content = "x";

    renderTab("README.md");
    await screen.findByTestId("wysiwyg-editor");
    fireEvent.click(screen.getByRole("button", { name: "源码" }));
    const editor = await screen.findByLabelText("editor");
    fireEvent.change(editor, { target: { value: "y" } });
    fireEvent.keyDown(editor.closest("section") as HTMLElement, { key: "s", ctrlKey: true });

    await screen.findByText(/路径越界/);
  });

  it("pins VSCode-style peek for ambiguous definitions/references (ADR-0031)", () => {
    // jsdom never mounts Monaco (textarea mock), so the option is guarded as
    // a source-level contract the same way monacoThemes guards theme data.
    const source = readFileSync(resolve("src/features/shell/MonacoTab.tsx"), "utf8");
    expect(source).toContain('gotoLocation: { multipleDefinitions: "peek", multipleReferences: "peek" }');
  });
});

describe("MonacoTab — bottom status row LSP element", () => {
  it("renders the LSP status element for an LSP-wired language", async () => {
    tdSeedFiles({ "main.ts": "const x = 1;\n" });
    const base = testDoubleCommands();
    injectIpcCommands(base);

    renderTab("main.ts");

    // No Tauri runtime in jsdom → the badge settles on not_started, but the
    // element must be present in the status row (dot + label side by side).
    const badge = await screen.findByTestId("status-lsp");
    expect(badge).toHaveTextContent("LSP");
    expect(badge.querySelector("span.rounded-full")).not.toBeNull();
  });

  it("omits the LSP element for a non-LSP language", async () => {
    tdSeedFiles({ "notes.txt": "plain" });
    const base = testDoubleCommands();
    injectIpcCommands(base);

    renderTab("notes.txt");

    await screen.findByLabelText("editor");
    expect(screen.queryByTestId("status-lsp")).toBeNull();
    // The language is still shown in the same row.
    expect(screen.getByText(/语言/)).toHaveTextContent("plaintext");
  });

  it("shows an explicit off state when the LSP bridge extension is disabled", async () => {
    setEditorExtensionEnabled("builtin.lsp-bridge", false);
    tdSeedFiles({ "main.ts": "const x = 1;\n" });
    injectIpcCommands(testDoubleCommands());
    renderTab("main.ts");
    const badge = await screen.findByTestId("status-lsp-off");
    expect(badge).toHaveTextContent("LSP 关");
    expect(screen.queryByTestId("status-lsp")).toBeNull();

    // One click re-enables the bridge; the live editor re-binds via the
    // extension-version effect (no tab switch needed).
    fireEvent.click(badge);
    await waitFor(() => expect(screen.getByTestId("status-lsp")).toBeDefined());
  });

  it("recognizes a plugin-contributed language and shows its LSP element", async () => {
    applySdkLanguageEntries([{ language: "elixir", fileExtensions: [".ex"], lsp: {} }]);
    tdSeedFiles({ "app.ex": "defmodule App do\nend\n" });
    injectIpcCommands(testDoubleCommands());
    renderTab("app.ex");
    const badge = await screen.findByTestId("status-lsp");
    expect(badge).toHaveTextContent("LSP");
    expect(screen.getByText(/语言/)).toHaveTextContent("elixir");
    resetLanguageRegistryForTest();
  });
});

afterEach(() => {
  resetLanguageRegistryForTest();
  setEditorExtensionEnabled("builtin.lsp-bridge", true);
  ensureEditorExtensionsActivated();
});
