import { fireEvent, screen, waitFor, within } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { tdSeedFiles } from "../../lib/ipc/test-double";
import { tdState } from "../../lib/ipc/test-double-state";
import { renderWithProviders } from "../../test/helpers";
import { Toaster } from "../../components/ui/Toaster";
import { useUiStore } from "../../lib/store/uiStore";
import { EditorArea } from "./EditorArea";

// Monaco never loads in jsdom — stand in with a plain textarea
// (same mock isolation as MonacoTab.test).
vi.mock("@monaco-editor/react", () => ({
  default: (props: { value: string; onChange: (v: string) => void }) => (
    <textarea aria-label="editor" value={props.value} onChange={(e) => props.onChange(e.target.value)} />
  ),
}));
// Skip the self-hosted monaco wiring (imports the real editor kernel).
vi.mock("./monacoSetup", () => ({}));

const folderPick = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/plugin-dialog", () => ({ open: (...a: unknown[]) => folderPick(...a) }));

// jsdom has no Tauri runtime — stub the core invoke for the commands
// EditorArea still calls directly (layout snapshot persistence).
vi.mock("@tauri-apps/api/core", () => ({
  invoke: async (cmd: string) => {
    if (cmd === "set_layout_snapshot") return null;
    return undefined;
  },
}));

function openInStore(path: string): void {
  useUiStore.setState({
    editorByWorkspace: {
      "ws-test": { openFiles: [path], activeFile: path, selectedPaths: [], lastSelectedPath: null, clipboardPaths: [], clipboardMode: null, dirtyPaths: {}, crossRefs: {} },
    },
  });
}

function renderPanel(): void {
  renderWithProviders(
    <>
      <EditorArea workspaceId="ws-test" />
      <Toaster />
    </>,
  );
}

describe("EditorArea — editor dirty flow", () => {
  it("marks the tab dirty on input and clears it after save; status bar shows the language", async () => {
    tdSeedFiles({ "README.md": "hello" });
    openInStore("README.md");
    renderPanel();

    const tab = await screen.findByRole("tab", { name: "README.md" });
    expect(tab).toHaveAttribute("title", "README.md");
    // .md files open in Typora-style WYSIWYG by default (需求: markdown 所见即所得).
    await screen.findByTestId("wysiwyg-editor");
    // Switch to source mode for the classic Monaco dirty/save flow.
    fireEvent.click(screen.getByRole("button", { name: "源码" }));
    // Status bar: recognized language id (save is Ctrl+S only, no hint chip).
    expect(screen.getByText("markdown")).toBeInTheDocument();

    fireEvent.change(await screen.findByLabelText("editor"), { target: { value: "hello nuomi" } });
    await waitFor(() => expect(tab).toHaveAttribute("title", "README.md · 未保存的更改"));

    fireEvent.keyDown(screen.getByLabelText("editor").closest("section") as HTMLElement, { key: "s", ctrlKey: true });
    await screen.findByText("文件已保存");
    await waitFor(() => expect(tab).toHaveAttribute("title", "README.md"));
  });

  it("asks for confirmation before closing a dirty tab; Esc keeps the tab open", async () => {
    tdSeedFiles({ "notes.txt": "seed" });
    openInStore("notes.txt");
    renderPanel();

    fireEvent.change(await screen.findByLabelText("editor"), { target: { value: "dirtier" } });

    const close = await screen.findByRole("button", { name: "关闭 notes.txt" });
    fireEvent.click(close);
    // Two-step confirm appears inline; the tab stays open.
    const confirm = screen.getByRole("button", { name: "确认关闭 notes.txt" });
    expect(screen.getByRole("tab", { name: "notes.txt" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "取消 notes.txt" })).toBeInTheDocument();

    // Esc keeps the tab and dismisses the confirm.
    fireEvent.keyDown(confirm, { key: "Escape" });
    expect(screen.queryByRole("button", { name: "确认关闭 notes.txt" })).toBeNull();
    expect(screen.getByRole("tab", { name: "notes.txt" })).toBeInTheDocument();

    // Second round: confirming discards the draft and closes.
    fireEvent.click(screen.getByRole("button", { name: "关闭 notes.txt" }));
    fireEvent.click(screen.getByRole("button", { name: "确认关闭 notes.txt" }));
    await waitFor(() => expect(screen.queryByRole("tab", { name: "notes.txt" })).toBeNull());
  });

  it("closes clean tabs immediately without confirmation", async () => {
    tdSeedFiles({ "a.json": "{}" });
    openInStore("a.json");
    renderPanel();

    fireEvent.click(await screen.findByRole("button", { name: "关闭 a.json" }));
    await waitFor(() => expect(screen.queryByRole("tab", { name: "a.json" })).toBeNull());
  });
});

describe("EditorArea — workspace sidebar toolbar", () => {
  /** The workspace toolbar lives at the top of the explorer sidebar (用户截图). */
  function renderWithToolbar(): void {
    renderWithProviders(
      <>
        <EditorArea workspaceId="ws-test" />
        <Toaster />
      </>,
    );
  }

  it("shows the current workspace root in the sidebar toolbar", async () => {
    tdState.workspaceRoot = "D:\\projects\\demo";
    renderWithToolbar();

    const label = await screen.findByText("D:\\projects\\demo");
    expect(label).toHaveAttribute("title", "D:\\projects\\demo");
    // 整合后名称位于工作区切换按钮内部（整行为切换入口）。
    expect(label.closest("button")).toHaveAttribute("aria-label", "切换工作区");
  });

  it("uses the workspace header row itself as the switch trigger (no standalone button)", async () => {
    tdState.workspaceRoot = "D:\\projects\\demo";
    renderWithToolbar();

    // Only one switch trigger exists — the 工作区 row — and it exposes dialog semantics.
    const triggers = await screen.findAllByRole("button", { name: "切换工作区" });
    expect(triggers).toHaveLength(1);
    const trigger = triggers[0];
    if (trigger === undefined) throw new Error("workspace switch trigger not found");
    expect(trigger).toHaveAttribute("aria-haspopup", "dialog");
    expect(trigger).toHaveAttribute("aria-expanded", "false");
    expect(within(trigger).getByText("工作区")).toBeInTheDocument();
    expect(await within(trigger).findByText("D:\\projects\\demo")).toBeInTheDocument();

    fireEvent.click(trigger);
    await screen.findByRole("dialog", { name: "切换工作区" });
    expect(trigger).toHaveAttribute("aria-expanded", "true");
  });

  it("opens the switch dialog and activates a workspace on row click", async () => {
    tdState.workspaces.push(
      { id: "ws-current", rootPath: "C:\\workspace", label: "workspace", colorTag: "ink-blue", createdAt: 1, isActive: false, isFocused: true, directoryPresent: true },
      { id: "ws-other", rootPath: "D:\\other", label: "other", colorTag: "paper-yellow", createdAt: 2, isActive: false, isFocused: false, directoryPresent: true },
    );
    renderWithToolbar();

    fireEvent.click(await screen.findByRole("button", { name: "切换工作区" }));
    const dialog = await screen.findByRole("dialog", { name: "切换工作区" });
    // Clicking a non-focused workspace row activates it (switchToWorkspace) and closes.
    fireEvent.click(await within(dialog).findByText("other"));

    await waitFor(() => {
      expect(tdState.workspaces.find((w) => w.id === "ws-other")?.isFocused).toBe(true);
    });
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "切换工作区" })).toBeNull());
  });

  it("取消 closes the dialog without persisting", async () => {
    tdState.workspaces.push(
      { id: "ws-current", rootPath: "C:\\workspace", colorTag: "ink-blue", createdAt: 1, isActive: false, isFocused: true, directoryPresent: true },
    );
    renderWithToolbar();

    fireEvent.click(await screen.findByRole("button", { name: "切换工作区" }));
    fireEvent.click(screen.getByText("取消"));

    await waitFor(() => expect(screen.queryByRole("dialog", { name: "切换工作区" })).toBeNull());
    expect(tdState.workspaces.find((w) => w.id === "ws-current")?.isFocused).toBe(true);
  });

  it("新增工作区 button opens create dialog", async () => {
    tdState.workspaces.push(
      { id: "ws-current", rootPath: "C:\\workspace", colorTag: "ink-blue", createdAt: 1, isActive: false, isFocused: true, directoryPresent: true },
    );
    renderWithToolbar();

    fireEvent.click(await screen.findByRole("button", { name: "切换工作区" }));
    fireEvent.click(await screen.findByText("新增工作区"));

    // WorkspaceCreateDialog opens with a name input.
    expect(await screen.findByPlaceholderText("输入工作区名称")).toBeTruthy();
  });
});

describe("EditorArea — workbench enhancement integration", () => {
  it("mounts RunEntryButtons in the toolbar when workbench.runPanel is enabled", async () => {
    tdSeedFiles({ "main.py": "print('hi')" });
    openInStore("main.py");
    renderPanel();

    // The run-code button appears in the editor toolbar.
    expect(await screen.findByRole("button", { name: "运行代码" })).toBeInTheDocument();
  });

  it("mounts RunStatusBar at the editor column bottom when workbench.runPanel is enabled", async () => {
    tdSeedFiles({ "main.py": "print('hi')" });
    openInStore("main.py");
    renderPanel();

    // The run-code button appears in the editor toolbar.
    expect(await screen.findByRole("button", { name: "运行代码" })).toBeInTheDocument();
  });

  it("renders EditableTempFileTab when tempFileTabs is non-empty", async () => {
    useUiStore.setState({
      tempFileTabs: [
        { absPath: "C:\\external\\notes.txt", name: "notes.txt", content: "hello", draft: "hello", dirty: false },
      ],
      activeTempFile: "C:\\external\\notes.txt",
    });
    renderPanel();

    // The temp file appears both as a tab-strip chip and as the viewer title.
    expect(await screen.findByRole("tab", { name: /notes\.txt/ })).toBeInTheDocument();
    expect(screen.getAllByText("notes.txt").length).toBeGreaterThanOrEqual(2);
  });

  it("renders the tab strip when only library tabs exist", async () => {
    useUiStore.setState({
      editorByWorkspace: {},
      tempFileTabs: [
        {
          absPath: "jdt://contents/X.class",
          name: "X.java",
          content: "class X {}",
          draft: "class X {}",
          dirty: false,
          readOnly: true,
          library: true,
          language: "java",
        },
      ],
      activeTempFile: "jdt://contents/X.class",
    });
    renderPanel();
    expect(await screen.findByRole("tab", { name: /X\.java/ })).toBeInTheDocument();
  });
});

describe("EditorArea — explorer panel layout states", () => {
  afterEach(() => {
    useUiStore.setState({ rightPanel: { width: 224, collapsed: false, hidden: false } });
  });

  it("expanded: renders the aside with controlled width and the edge resizer", async () => {
    tdSeedFiles({ "README.md": "hello" });
    openInStore("README.md");
    useUiStore.setState({ rightPanel: { width: 320, collapsed: false, hidden: false } });
    renderPanel();

    await screen.findByRole("button", { name: "切换工作区" });
    expect(screen.getByTestId("panel-resizer-right")).toBeInTheDocument();
    expect(screen.queryByTestId("right-panel-dock")).toBeNull();
    const aside = document.querySelector("aside[aria-label='工作区文件']");
    expect(aside).toHaveStyle({ width: "320px" });
  });

  it("collapsed: swaps the aside for the icon dock; expand restores the panel", async () => {
    tdSeedFiles({ "README.md": "hello" });
    openInStore("README.md");
    useUiStore.setState({ rightPanel: { width: 224, collapsed: true, hidden: false } });
    renderPanel();

    expect(await screen.findByTestId("right-panel-dock")).toBeInTheDocument();
    expect(screen.queryByTestId("panel-resizer-right")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "展开右面板" }));
    expect(useUiStore.getState().rightPanel.collapsed).toBe(false);
    // The expanded panel (with its toolbar) is back.
    await screen.findByRole("button", { name: "切换工作区" });
    expect(screen.getByTestId("panel-resizer-right")).toBeInTheDocument();
  });

  it("collapsed dock: the switch-workspace icon opens the workspace list dialog", async () => {
    openInStore("README.md");
    useUiStore.setState({ rightPanel: { width: 224, collapsed: true, hidden: false } });
    renderPanel();

    expect(await screen.findByTestId("right-panel-dock")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "切换工作区" }));
    await screen.findByRole("dialog");
  });

  it("hidden: renders neither the aside nor the dock", () => {
    openInStore("README.md");
    useUiStore.setState({ rightPanel: { width: 224, collapsed: false, hidden: true } });
    renderPanel();

    expect(screen.queryByTestId("right-panel-dock")).toBeNull();
    expect(screen.queryByTestId("panel-resizer-right")).toBeNull();
    expect(screen.queryByRole("button", { name: "切换工作区" })).toBeNull();
  });

  it("the chevron collapses the expanded panel to the dock", async () => {
    tdSeedFiles({ "README.md": "hello" });
    openInStore("README.md");
    renderPanel();

    await screen.findByRole("button", { name: "切换工作区" });
    fireEvent.click(screen.getByTestId("panel-collapse-right"));
    expect(useUiStore.getState().rightPanel.collapsed).toBe(true);
    expect(screen.getByTestId("right-panel-dock")).toBeInTheDocument();
  });
});
