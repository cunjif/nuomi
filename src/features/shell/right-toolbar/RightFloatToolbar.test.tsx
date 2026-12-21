import { act, fireEvent, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { renderWithProviders } from "../../../test/helpers";
import { injectIpcCommands } from "../../../lib/ipc/client";
import {
  seedConversation,
  seedRole,
  tdState,
  testDoubleCommands,
} from "../../../lib/ipc/test-double";
import type { WorkDirectoryDto } from "../../../lib/ipc/bindings.gen";
import { clearActiveOutline, publishActiveOutline } from "../../../lib/editor-ext/activeOutline";
import type { DocumentSymbol } from "../../../lib/editor-ext/types";
import { useToastStore } from "../../../lib/store/toastStore";
import {
  TERMINAL_SESSIONS_SETTINGS_KEY,
  terminalDirKey,
  useUiStore,
  type TerminalInstance,
} from "../../../lib/store/uiStore";
import { RightFloatToolbar } from "./RightFloatToolbar";
import type { ToolbarSurface } from "./useToolbarTargets";

const ws = "ws-toolbar";

function dir(id: string, name: string, over: Partial<WorkDirectoryDto> = {}): WorkDirectoryDto {
  return {
    id,
    absPath: "C:/repo/" + name,
    displayName: name,
    mounted: true,
    available: true,
    addedAt: 1,
    isActive: false,
    ...over,
  };
}

function seedWorkspace(dirs: WorkDirectoryDto[]): void {
  tdState.workspaces.push({
    id: ws,
    rootPath: "C:/repo",
    colorTag: "ink-blue",
    createdAt: 1,
    isActive: true,
    directoryPresent: true,
    name: "repo",
    label: "repo",
    labelFull: "repo",
    isOpen: true,
    isFocused: true,
    directories: dirs,
  });
}

function selectableRole(id = "role-a", name = "核心工程师"): void {
  seedRole({ id, name, providerId: "prov-1" });
}

function seedChat(
  id: string,
  title: string,
  dirId: string | null,
  updatedAt: number,
  roleId = "role-a",
  roleName = "核心工程师",
): void {
  seedConversation({
    id,
    title,
    workspaceId: ws,
    updatedAt,
    participantAgents: [{ kind: "role", id: roleId, name: roleName }],
  });
  if (dirId !== null) tdState.sessionDirectories[id] = dirId;
}

function terminal(id: string, title: string, dirId: string): TerminalInstance {
  return { id, title, createdAt: 1, cwd: "C:/repo/" + dirId, cwdSource: "workspace", dirId };
}

function symbol(name: string, kind: string, line: number): DocumentSymbol {
  return {
    name,
    kind,
    range: { start: { line, character: 0 }, end: { line, character: 1 } },
    selectionRange: { start: { line, character: 0 }, end: { line, character: 1 } },
  };
}

function toolbar(): HTMLElement {
  return screen.getByRole("toolbar", { name: "右侧悬浮工具栏" });
}

function button(name: string): HTMLElement {
  return within(toolbar()).getByRole("button", { name });
}

async function waitEnabled(btn: HTMLElement): Promise<void> {
  await waitFor(() => expect(btn).not.toHaveAttribute("aria-disabled", "true"));
}

function renderToolbar(surface: ToolbarSurface) {
  return renderWithProviders(<RightFloatToolbar workspaceId={ws} surface={surface} />);
}

beforeEach(() => {
  useUiStore.setState({
    activeWorkspaceId: ws,
    activeArea: "workbench",
    view: "chat",
    selectedSessionId: null,
    openSessionIds: [],
    editorByWorkspace: {},
    terminalByWorkspace: {},
    terminalHydrated: true,
    rightPanel: { width: 224, collapsed: false, hidden: false },
    pendingSessionSend: null,
  });
  useToastStore.setState({ toasts: [] });
});

afterEach(() => {
  clearActiveOutline("src/toolbar.ts");
});

describe("RightFloatToolbar — surfaces", () => {
  it("renders the three jump buttons, highlights the active surface, and shows outline only in workbench", () => {
    seedWorkspace([dir("dir-a", "alpha")]);
    const first = renderToolbar("chat");
    expect(within(toolbar()).getByRole("button", { name: "对话" })).toHaveAttribute("aria-current", "true");
    expect(within(toolbar()).getByRole("button", { name: "工作目录" })).toBeInTheDocument();
    expect(within(toolbar()).getByRole("button", { name: "终端" })).toBeInTheDocument();
    expect(within(toolbar()).queryByRole("button", { name: "大纲" })).toBeNull();
    first.unmount();

    const second = renderToolbar("workbench");
    expect(within(toolbar()).getByRole("button", { name: "工作目录" })).toHaveAttribute("aria-current", "true");
    expect(within(toolbar()).getByRole("button", { name: "大纲" })).toBeInTheDocument();
    second.unmount();

    renderToolbar("terminal");
    expect(within(toolbar()).getByRole("button", { name: "终端" })).toHaveAttribute("aria-current", "true");
    expect(within(toolbar()).queryByRole("button", { name: "大纲" })).toBeNull();
  });
});

describe("RightFloatToolbar — jump to conversation", () => {
  it("jumps directly when exactly one conversation is bound to the target directory", async () => {
    seedWorkspace([dir("dir-a", "alpha")]);
    selectableRole();
    seedChat("sess-1", "内核重构", "dir-a", 100);
    useUiStore.setState({ view: "board" });
    renderToolbar("workbench");
    const chatBtn = button("对话");
    await waitEnabled(chatBtn);

    fireEvent.click(chatBtn);

    await waitFor(() => expect(useUiStore.getState().selectedSessionId).toBe("sess-1"));
    expect(useUiStore.getState().view).toBe("chat");
    expect(useUiStore.getState().activeArea).toBe("chat");
  });

  it("lists multiple bound conversations, supports arrow keys, and closes on Escape", async () => {
    seedWorkspace([dir("dir-a", "alpha")]);
    selectableRole();
    seedChat("sess-old", "旧对话", "dir-a", 100);
    seedChat("sess-new", "新对话", "dir-a", 300);
    useUiStore.setState({ selectedSessionId: "sess-old" });
    renderToolbar("workbench");
    const chatBtn = button("对话");
    await waitEnabled(chatBtn);

    fireEvent.click(chatBtn);
    const dialog = await screen.findByRole("dialog", { name: "选择绑定的 RoleAgent 对话" });
    const options = within(dialog).getAllByRole("option");
    expect(options).toHaveLength(2);
    expect(options[0]).toHaveTextContent("新对话");
    expect(options[1]).toHaveTextContent("旧对话");
    expect(options[1]).toHaveTextContent("当前");
    expect(options[1]).toHaveFocus();

    fireEvent.keyDown(options[1] as HTMLElement, { key: "ArrowDown" });
    await waitFor(() => expect(within(dialog).getAllByRole("option")[0]).toHaveFocus());

    fireEvent.keyDown(document, { key: "Escape" });
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "选择绑定的 RoleAgent 对话" })).toBeNull());
    expect(chatBtn).toHaveFocus();
  });

  it("selects a candidate after opening the picker again", async () => {
    seedWorkspace([dir("dir-a", "alpha")]);
    selectableRole();
    seedChat("sess-old", "旧对话", "dir-a", 100);
    seedChat("sess-new", "新对话", "dir-a", 300);
    useUiStore.setState({ selectedSessionId: "sess-old" });
    renderToolbar("workbench");
    const chatBtn = button("对话");
    await waitEnabled(chatBtn);

    fireEvent.click(chatBtn);
    await screen.findByRole("dialog", { name: "选择绑定的 RoleAgent 对话" });
    fireEvent.click(screen.getByRole("option", { name: /新对话/ }));

    await waitFor(() => expect(useUiStore.getState().selectedSessionId).toBe("sess-new"));
    expect(useUiStore.getState().activeArea).toBe("chat");
    expect(screen.queryByRole("dialog", { name: "选择绑定的 RoleAgent 对话" })).toBeNull();
  });

  it("shows the empty state and creates a new conversation bound to the directory", async () => {
    seedWorkspace([dir("dir-empty", "empty")]);
    selectableRole();
    renderToolbar("workbench");
    const chatBtn = button("对话");
    await waitEnabled(chatBtn);

    fireEvent.click(chatBtn);
    const emptyDialog = await screen.findByRole("dialog", { name: "工作目录暂无绑定对话" });
    fireEvent.click(within(emptyDialog).getByRole("button", { name: /新建 RoleAgent 对话/ }));

    const dialog = await screen.findByRole("dialog", { name: "新建会话" });
    // Portaled to <body> so the toolbar's -translate-y-1/2 transform never
    // becomes the containing block of the fixed overlay (which squeezed it).
    expect(screen.getByTestId("right-float-toolbar").contains(dialog)).toBe(false);
    await waitFor(() => {
      const selector = screen.getByTestId("directory-selector");
      expect(within(selector).getByRole("button", { name: /empty/ })).toHaveTextContent("✓");
    });
    fireEvent.click(within(dialog).getByRole("button", { name: /核心工程师/ }));
    fireEvent.click(within(dialog).getByRole("button", { name: "创建" }));

    await waitFor(() => expect(tdState.sessions).toHaveLength(1));
    const created = tdState.sessions[0];
    if (created === undefined) throw new Error("created session missing");
    expect(tdState.sessionDirectories[created.id]).toBe("dir-empty");
    expect(useUiStore.getState().selectedSessionId).toBe(created.id);
    expect(useUiStore.getState().activeArea).toBe("chat");
    expect(useUiStore.getState().view).toBe("chat");
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "新建会话" })).toBeNull());
  });

  it("disables all jumps and explains why when the bound directory is unavailable", async () => {
    seedWorkspace([dir("dir-a", "alpha", { isActive: true })]);
    selectableRole();
    seedChat("sess-gone", "旧目录会话", "dir-gone", 100);
    useUiStore.setState({ selectedSessionId: "sess-gone", activeArea: "chat", view: "chat" });
    renderToolbar("chat");

    const chatBtn = button("对话");
    await waitFor(() => expect(chatBtn).toHaveAttribute("title", "绑定的工作目录已失效"));
    expect(chatBtn).toHaveAttribute("aria-disabled", "true");
    expect(button("工作目录")).toHaveAttribute("aria-disabled", "true");
    expect(button("终端")).toHaveAttribute("aria-disabled", "true");

    fireEvent.click(chatBtn);
    await waitFor(() =>
      expect(useToastStore.getState().toasts.some((t) => t.message === "绑定的工作目录已失效")).toBe(true),
    );
    expect(useUiStore.getState().selectedSessionId).toBe("sess-gone");
    expect(useUiStore.getState().activeArea).toBe("chat");
  });
});

describe("RightFloatToolbar — jump to workdir / terminal", () => {
  it("focuses the bound directory, switches to workbench, and restores the explorer sidebar", async () => {
    seedWorkspace([dir("dir-a", "alpha"), dir("dir-b", "beta")]);
    selectableRole();
    seedChat("sess-b", "绑定 beta", "dir-b", 100);
    useUiStore.setState({
      selectedSessionId: "sess-b",
      activeArea: "chat",
      view: "chat",
      rightPanel: { width: 224, collapsed: true, hidden: true },
    });
    renderToolbar("chat");
    const workdirBtn = button("工作目录");
    await waitEnabled(workdirBtn);

    fireEvent.click(workdirBtn);

    await waitFor(() => expect(useUiStore.getState().activeArea).toBe("workbench"));
    expect(useUiStore.getState().rightPanel).toEqual({ width: 224, collapsed: false, hidden: false });
    await waitFor(() => expect(tdState.activeDirectoryId).toBe("dir-b"));
  });

  it("auto-creates a terminal in the target directory when it has none", async () => {
    seedWorkspace([dir("dir-a", "alpha"), dir("dir-b", "beta")]);
    tdState.activeDirectoryId = "dir-a";
    selectableRole();
    seedChat("sess-b", "绑定 beta", "dir-b", 100);
    useUiStore.setState({
      selectedSessionId: "sess-b",
      activeArea: "chat",
      view: "chat",
      terminalByWorkspace: {},
    });
    renderToolbar("chat");
    const terminalBtn = button("终端");
    await waitEnabled(terminalBtn);

    fireEvent.click(terminalBtn);

    await waitFor(() => expect(useUiStore.getState().activeArea).toBe("terminal"));
    const bucket = useUiStore.getState().terminalByWorkspace[ws];
    expect(bucket?.terminals).toHaveLength(1);
    const created = bucket?.terminals[0];
    expect(created?.dirId).toBe("dir-b");
    expect(bucket?.activeDirId).toBe("dir-b");
    expect(bucket?.activeTerminalByDir[terminalDirKey("dir-b")]).toBe(created?.id);
  });

  it("activates the remembered terminal tab when the directory already has terminals", async () => {
    seedWorkspace([dir("dir-a", "alpha"), dir("dir-b", "beta")]);
    selectableRole();
    seedChat("sess-b", "绑定 beta", "dir-b", 100);
    const first = terminal("term-1", "Terminal 1", "dir-b");
    const second = terminal("term-2", "Terminal 2", "dir-b");
    useUiStore.setState({
      selectedSessionId: "sess-b",
      activeArea: "chat",
      view: "chat",
      terminalByWorkspace: {
        [ws]: {
          terminals: [first, second],
          activeDirId: "dir-a",
          activeTerminalByDir: { [terminalDirKey("dir-b")]: "term-2" },
        },
      },
    });
    renderToolbar("chat");
    const terminalBtn = button("终端");
    await waitEnabled(terminalBtn);

    fireEvent.click(terminalBtn);

    await waitFor(() => expect(useUiStore.getState().activeArea).toBe("terminal"));
    const bucket = useUiStore.getState().terminalByWorkspace[ws];
    expect(bucket?.terminals).toHaveLength(2);
    expect(bucket?.activeDirId).toBe("dir-b");
    expect(bucket?.activeTerminalByDir[terminalDirKey("dir-b")]).toBe("term-2");
  });

  it("hydrates persisted terminal sessions before deciding whether to create one", async () => {
    seedWorkspace([dir("dir-a", "alpha"), dir("dir-b", "beta")]);
    selectableRole();
    seedChat("sess-b", "绑定 beta", "dir-b", 100);
    tdState.appSettings.set(
      TERMINAL_SESSIONS_SETTINGS_KEY,
      JSON.stringify({
        version: 1,
        workspaces: {
          [ws]: {
            activeDirId: "dir-a",
            activeTerminalByDir: { [terminalDirKey("dir-b")]: "persisted-1" },
            terminals: [
              {
                id: "persisted-1",
                title: "Restored",
                createdAt: 1,
                dirId: "dir-b",
                cwd: "C:/repo/dir-b",
                cwdSource: "workspace",
              },
            ],
          },
        },
      }),
    );
    useUiStore.setState({
      selectedSessionId: "sess-b",
      activeArea: "chat",
      view: "chat",
      terminalByWorkspace: {},
      terminalHydrated: false,
    });
    renderToolbar("chat");
    const terminalBtn = button("终端");
    await waitEnabled(terminalBtn);

    fireEvent.click(terminalBtn);

    await waitFor(() => expect(useUiStore.getState().activeArea).toBe("terminal"));
    const bucket = useUiStore.getState().terminalByWorkspace[ws];
    expect(bucket?.terminals).toHaveLength(1);
    expect(bucket?.terminals[0]?.id).toBe("persisted-1");
    expect(bucket?.terminals[0]?.restored).toBe(true);
    expect(bucket?.activeDirId).toBe("dir-b");
    expect(bucket?.activeTerminalByDir[terminalDirKey("dir-b")]).toBe("persisted-1");
  });
});

describe("RightFloatToolbar — async race guards", () => {
  it("waits for an in-flight terminal hydration instead of creating a duplicate bucket", async () => {
    seedWorkspace([dir("dir-a", "alpha"), dir("dir-b", "beta")]);
    selectableRole();
    seedChat("sess-b", "绑定 beta", "dir-b", 100);
    const base = testDoubleCommands();
    const persisted = JSON.stringify({
      version: 1,
      workspaces: {
        [ws]: {
          activeDirId: "dir-a",
          activeTerminalByDir: { [terminalDirKey("dir-b")]: "persisted-1" },
          terminals: [
            {
              id: "persisted-1",
              title: "Restored",
              createdAt: 1,
              dirId: "dir-b",
              cwd: "C:/repo/dir-b",
              cwdSource: "workspace",
            },
          ],
        },
      },
    });
    let resolveHydration: ((result: Awaited<ReturnType<typeof base.appSettingGet>>) => void) | null = null;
    const hydrationResult = new Promise<Awaited<ReturnType<typeof base.appSettingGet>>>((resolve) => {
      resolveHydration = resolve;
    });
    let hydrationCalls = 0;
    injectIpcCommands({
      ...base,
      appSettingGet: async (key: string) => {
        if (key === TERMINAL_SESSIONS_SETTINGS_KEY) {
          hydrationCalls += 1;
          return hydrationResult;
        }
        return base.appSettingGet(key);
      },
    });
    useUiStore.setState({
      selectedSessionId: "sess-b",
      activeArea: "chat",
      view: "chat",
      terminalByWorkspace: {},
      terminalHydrated: false,
    });
    renderToolbar("chat");
    const terminalBtn = button("终端");
    await waitEnabled(terminalBtn);

    let firstHydration: Promise<void> = Promise.resolve();
    act(() => {
      firstHydration = useUiStore.getState().hydrateTerminalSessions();
    });
    await waitFor(() => expect(hydrationCalls).toBe(1));

    fireEvent.click(terminalBtn);
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 10));
    });
    expect(useUiStore.getState().terminalByWorkspace[ws]).toBeUndefined();

    await act(async () => {
      resolveHydration?.({ status: "ok", data: persisted });
      await firstHydration;
    });
    await waitFor(() => expect(useUiStore.getState().activeArea).toBe("terminal"));
    const bucket = useUiStore.getState().terminalByWorkspace[ws];
    expect(bucket?.terminals).toHaveLength(1);
    expect(bucket?.terminals[0]?.id).toBe("persisted-1");
    expect(bucket?.terminals[0]?.restored).toBe(true);
    expect(bucket?.activeDirId).toBe("dir-b");
    expect(bucket?.activeTerminalByDir[terminalDirKey("dir-b")]).toBe("persisted-1");
  });

  it("ignores a rapid second terminal jump while the first is pending", async () => {
    seedWorkspace([dir("dir-a", "alpha")]);
    selectableRole();
    seedChat("sess-a", "内核", "dir-a", 100);
    useUiStore.setState({
      selectedSessionId: "sess-a",
      activeArea: "chat",
      view: "chat",
      terminalByWorkspace: {},
    });
    renderToolbar("chat");
    const terminalBtn = button("终端");
    await waitEnabled(terminalBtn);

    fireEvent.click(terminalBtn);
    fireEvent.click(terminalBtn);

    await waitFor(() => expect(useUiStore.getState().activeArea).toBe("terminal"));
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 10));
    });
    const bucket = useUiStore.getState().terminalByWorkspace[ws];
    expect(bucket?.terminals).toHaveLength(1);
  });

  it("cancels a pending conversation lookup when another toolbar action starts", async () => {
    seedWorkspace([dir("dir-a", "alpha")]);
    selectableRole();
    seedChat("sess-a", "内核", "dir-a", 100);
    const base = testDoubleCommands();
    let resolveList: ((result: Awaited<ReturnType<typeof base.listConversations>>) => void) | null = null;
    const listResult = new Promise<Awaited<ReturnType<typeof base.listConversations>>>((resolve) => {
      resolveList = resolve;
    });
    let listCalls = 0;
    injectIpcCommands({
      ...base,
      listConversations: async (kind, workspaceId) => {
        if (kind === "chat" && workspaceId === ws) {
          listCalls += 1;
          return listResult;
        }
        return base.listConversations(kind, workspaceId);
      },
    });
    renderToolbar("workbench");
    const chatBtn = button("对话");
    await waitEnabled(chatBtn);

    fireEvent.click(chatBtn);
    await waitFor(() => expect(listCalls).toBe(1));
    fireEvent.click(button("工作目录"));

    await act(async () => {
      resolveList?.({ status: "ok", data: [] });
      await new Promise((resolve) => setTimeout(resolve, 10));
    });
    expect(useUiStore.getState().selectedSessionId).toBeNull();
    expect(useUiStore.getState().activeArea).toBe("workbench");
    expect(screen.queryByRole("dialog", { name: "工作目录暂无绑定对话" })).toBeNull();
  });

  it("cancels pending conversation work when the selected session changes context", async () => {
    seedWorkspace([dir("dir-a", "alpha"), dir("dir-b", "beta")]);
    selectableRole();
    seedChat("sess-a", "会话 A", "dir-a", 100);
    seedChat("sess-b", "会话 B", "dir-b", 200);
    const base = testDoubleCommands();
    const deferred: {
      resolve: ((result: Awaited<ReturnType<typeof base.listConversations>>) => void) | null;
    } = { resolve: null };
    const listResult = new Promise<Awaited<ReturnType<typeof base.listConversations>>>((resolve) => {
      deferred.resolve = resolve;
    });
    let listCalls = 0;
    injectIpcCommands({
      ...base,
      listConversations: async (kind, workspaceId) => {
        if (kind === "chat" && workspaceId === ws) {
          listCalls += 1;
          return listResult;
        }
        return base.listConversations(kind, workspaceId);
      },
    });
    useUiStore.setState({ selectedSessionId: "sess-a", activeArea: "chat", view: "chat" });
    renderToolbar("chat");
    const chatBtn = button("对话");
    await waitEnabled(chatBtn);

    fireEvent.click(chatBtn);
    await waitFor(() => expect(listCalls).toBe(1));
    act(() => {
      useUiStore.getState().selectSession("sess-b");
    });
    await waitFor(() => expect(useUiStore.getState().selectedSessionId).toBe("sess-b"));

    await act(async () => {
      deferred.resolve?.({ status: "ok", data: [] });
      await new Promise((resolve) => setTimeout(resolve, 10));
    });
    expect(useUiStore.getState().selectedSessionId).toBe("sess-b");
    expect(screen.queryByRole("dialog", { name: "工作目录暂无绑定对话" })).toBeNull();
  });

  it("cancels pending terminal work when the toolbar unmounts", async () => {
    seedWorkspace([dir("dir-a", "alpha")]);
    selectableRole();
    seedChat("sess-a", "内核", "dir-a", 100);
    const base = testDoubleCommands();
    let resolveHydration: ((result: Awaited<ReturnType<typeof base.appSettingGet>>) => void) | null = null;
    const hydrationResult = new Promise<Awaited<ReturnType<typeof base.appSettingGet>>>((resolve) => {
      resolveHydration = resolve;
    });
    let hydrationCalls = 0;
    injectIpcCommands({
      ...base,
      appSettingGet: async (key: string) => {
        if (key === TERMINAL_SESSIONS_SETTINGS_KEY) {
          hydrationCalls += 1;
          return hydrationResult;
        }
        return base.appSettingGet(key);
      },
    });
    useUiStore.setState({
      selectedSessionId: "sess-a",
      activeArea: "chat",
      view: "chat",
      terminalByWorkspace: {},
      terminalHydrated: false,
    });
    const view = renderToolbar("chat");
    const terminalBtn = button("终端");
    await waitEnabled(terminalBtn);

    fireEvent.click(terminalBtn);
    await waitFor(() => expect(hydrationCalls).toBe(1));
    view.unmount();

    await act(async () => {
      resolveHydration?.({ status: "ok", data: null });
      await new Promise((resolve) => setTimeout(resolve, 10));
    });
    expect(useUiStore.getState().activeArea).toBe("chat");
    expect(useUiStore.getState().terminalByWorkspace[ws]).toBeUndefined();
  });
});

describe("RightFloatToolbar — outline", () => {
  it("is disabled without symbols, then opens, navigates, jumps and closes on Escape", async () => {
    seedWorkspace([dir("dir-a", "alpha")]);
    const jump = vi.fn();
    renderToolbar("workbench");
    const outlineBtn = button("大纲");
    expect(outlineBtn).toHaveAttribute("aria-disabled", "true");

    fireEvent.click(outlineBtn);
    await waitFor(() =>
      expect(useToastStore.getState().toasts.some((t) => t.message === "当前文件暂无可导航符号")).toBe(true),
    );
    expect(screen.queryByRole("dialog", { name: "大纲" })).toBeNull();

    act(() => {
      publishActiveOutline({
        path: "src/toolbar.ts",
        symbols: [symbol("resolveTargetDirectory", "function", 2), symbol("jumpToTerminal", "function", 5)],
        jumpToLine: jump,
      });
    });
    await waitFor(() => expect(outlineBtn).not.toHaveAttribute("aria-disabled", "true"));

    fireEvent.click(outlineBtn);
    const dialog = await screen.findByRole("dialog", { name: "大纲" });
    expect(outlineBtn).toHaveAttribute("aria-pressed", "true");
    const options = within(dialog).getAllByRole("option");
    expect(options).toHaveLength(2);
    expect(options[0]).toHaveTextContent("resolveTargetDirectory");
    expect(options[0]).toHaveTextContent("L3");
    expect(options[1]).toHaveTextContent("jumpToTerminal");
    expect(options[1]).toHaveTextContent("L6");
    expect(options[0]).toHaveFocus();

    fireEvent.keyDown(options[0] as HTMLElement, { key: "ArrowDown" });
    expect(options[1]).toHaveFocus();

    fireEvent.click(options[1] as HTMLElement);
    expect(jump).toHaveBeenCalledWith(6);
    await waitFor(() =>
      expect(within(dialog).getAllByRole("option")[1]).toHaveAttribute("aria-selected", "true"),
    );

    fireEvent.keyDown(document, { key: "Escape" });
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "大纲" })).toBeNull());
    expect(outlineBtn).toHaveFocus();
    expect(outlineBtn).toHaveAttribute("aria-pressed", "false");
  });
});
