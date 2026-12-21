/**
 * WorkspaceBottomBar (v2, ADR-0021) tests: mounted-directory chips, focus
 * switching, stale-directory toast (spec 5.5.3-1c), right-click remove with
 * the dirty guard, and the "+" popover (mount unmounted / browse new).
 */
import { fireEvent, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { renderWithProviders } from "../../test/helpers";
import { tdState } from "../../lib/ipc/test-double-state";
import type { WorkDirectoryDto, WorkspaceEntryDto } from "../../lib/ipc/bindings.gen";
import { Toaster } from "../../components/ui/Toaster";
import { useUiStore } from "../../lib/store/uiStore";
import { WorkspaceBottomBar } from "./WorkspaceBottomBar";

const folderPick = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/plugin-dialog", () => ({ open: (...a: unknown[]) => folderPick(...a) }));

function makeDir(
  overrides: Partial<WorkDirectoryDto> & { id: string; displayName: string },
): WorkDirectoryDto {
  return {
    absPath: `C:\\dirs\\${overrides.displayName}`,
    mounted: true,
    addedAt: 1,
    available: true,
    isActive: false,
    ...overrides,
  };
}

function seedOpenWs(dirs: WorkDirectoryDto[]): WorkspaceEntryDto {
  const label = dirs.map((d) => d.displayName).join("-");
  const ws: WorkspaceEntryDto = {
    id: "ws-1",
    rootPath: "C:\\legacy-root",
    colorTag: "ink-blue",
    createdAt: 1,
    isActive: true,
    isFocused: true,
    isOpen: true,
    directoryPresent: dirs.some((d) => d.available),
    label,
    labelFull: label,
    directories: dirs,
  };
  tdState.workspaces.push(ws);
  return ws;
}

/** jsdom has no PointerEvent constructor, so fireEvent drops clientX/Y.
 * Dispatch a MouseEvent with the pointer event names + pointerId instead. */
function firePointer(
  target: Element | Window,
  type: "pointerdown" | "pointermove" | "pointerup",
  x: number,
  y: number,
): void {
  const ev = new MouseEvent(type, {
    bubbles: true,
    cancelable: true,
    clientX: x,
    clientY: y,
    button: 0,
  });
  Object.defineProperty(ev, "pointerId", { value: 1 });
  fireEvent(target, ev);
}

function renderBar(workspaceId = "ws-1"): ReturnType<typeof renderWithProviders> {
  return renderWithProviders(
    <>
      <WorkspaceBottomBar workspaceId={workspaceId} />
      <Toaster />
    </>,
  );
}

beforeEach(() => {
  folderPick.mockReset();
  useUiStore.setState({ activeWorkspaceId: "ws-1", editorByWorkspace: {} });
});

describe("WorkspaceBottomBar — directory chips", () => {
  it("renders only mounted directories; the active one is selected", async () => {
    seedOpenWs([
      makeDir({ id: "dir-alpha", displayName: "alpha" }),
      makeDir({ id: "dir-beta", displayName: "beta" }),
      makeDir({ id: "dir-gamma", displayName: "gamma", mounted: false }),
    ]);
    renderBar();

    const alpha = await screen.findByRole("tab", { name: "alpha" });
    expect(alpha).toHaveAttribute("aria-selected", "true");
    expect(alpha).toHaveAttribute("title", "C:\\dirs\\alpha");
    expect(screen.getByRole("tab", { name: "beta" })).toHaveAttribute("aria-selected", "false");
    expect(screen.queryByRole("tab", { name: "gamma" })).toBeNull();
  });

  it("renders nothing when the open workspace is a different one", () => {
    seedOpenWs([makeDir({ id: "dir-alpha", displayName: "alpha" })]);
    renderBar("ws-other");
    expect(screen.queryByRole("tablist")).toBeNull();
    expect(screen.queryByRole("button", { name: "添加目录" })).toBeNull();
  });
});

describe("WorkspaceBottomBar — focus switching", () => {
  it("clicking an available chip focuses it", async () => {
    seedOpenWs([
      makeDir({ id: "dir-alpha", displayName: "alpha" }),
      makeDir({ id: "dir-beta", displayName: "beta" }),
    ]);
    renderBar();

    fireEvent.click(await screen.findByRole("tab", { name: "beta" }));
    await waitFor(() => {
      expect(screen.getByRole("tab", { name: "beta" })).toHaveAttribute("aria-selected", "true");
      expect(screen.getByRole("tab", { name: "alpha" })).toHaveAttribute("aria-selected", "false");
    });
    expect(tdState.activeDirectoryId).toBe("dir-beta");
  });

  it("clicking a stale chip toasts the missing-directory hint instead of focusing", async () => {
    seedOpenWs([
      makeDir({ id: "dir-alpha", displayName: "alpha" }),
      makeDir({ id: "dir-beta", displayName: "beta", available: false }),
    ]);
    renderBar();

    fireEvent.click(await screen.findByRole("tab", { name: /beta/ }));
    expect(await screen.findByText("目录不存在，可移除或重新定位")).toBeTruthy();
    expect(tdState.activeDirectoryId).not.toBe("dir-beta");
    expect(screen.getByRole("tab", { name: "alpha" })).toHaveAttribute("aria-selected", "true");
  });
});

describe("WorkspaceBottomBar — right-click menu", () => {
  it("offers focus and remove; remove drops the directory", async () => {
    seedOpenWs([
      makeDir({ id: "dir-alpha", displayName: "alpha" }),
      makeDir({ id: "dir-beta", displayName: "beta" }),
    ]);
    renderBar();

    fireEvent.contextMenu(await screen.findByRole("tab", { name: "beta" }));
    fireEvent.click(await screen.findByText("聚焦此目录"));
    fireEvent.contextMenu(screen.getByRole("tab", { name: "beta" }));
    fireEvent.click(screen.getByText("从工作区移除"));

    await waitFor(() => {
      expect(tdState.workspaces[0]?.directories?.map((d) => d.id)).toEqual(["dir-alpha"]);
    });
    await waitFor(() => expect(screen.queryByRole("tab", { name: "beta" })).toBeNull());
  });

  it("removing the active directory with dirty files asks for confirmation", async () => {
    seedOpenWs([makeDir({ id: "dir-alpha", displayName: "alpha" })]);
    useUiStore.setState({
      editorByWorkspace: {
        "ws-1": {
          openFiles: ["notes.txt"],
          activeFile: "notes.txt",
          selectedPaths: [],
          lastSelectedPath: null,
          clipboardPaths: [],
          clipboardMode: null,
          dirtyPaths: { "notes.txt": true },
          crossRefs: {},
        },
      },
    });
    renderBar();

    fireEvent.contextMenu(await screen.findByRole("tab", { name: "alpha" }));
    fireEvent.click(screen.getByText("从工作区移除"));
    expect(screen.getByText("该目录下有未保存的文件，移除目录将丢弃修改：")).toBeTruthy();
    expect(screen.getByText("notes.txt")).toBeTruthy();
    expect(tdState.workspaces[0]?.directories?.length).toBe(1);

    fireEvent.click(screen.getByRole("button", { name: "移除目录" }));
    await waitFor(() => {
      expect(tdState.workspaces[0]?.directories?.length ?? 0).toBe(0);
    });
    await waitFor(() => expect(useUiStore.getState().activeWorkspaceId).toBeNull());
  });

  it("removing a non-active directory skips the dirty confirmation", async () => {
    seedOpenWs([
      makeDir({ id: "dir-alpha", displayName: "alpha" }),
      makeDir({ id: "dir-beta", displayName: "beta" }),
    ]);
    useUiStore.setState({
      editorByWorkspace: {
        "ws-1": {
          openFiles: ["notes.txt"],
          activeFile: "notes.txt",
          selectedPaths: [],
          lastSelectedPath: null,
          clipboardPaths: [],
          clipboardMode: null,
          dirtyPaths: { "notes.txt": true },
          crossRefs: {},
        },
      },
    });
    renderBar();

    fireEvent.contextMenu(await screen.findByRole("tab", { name: "beta" }));
    fireEvent.click(screen.getByText("从工作区移除"));

    expect(screen.queryByText("该目录下有未保存的文件，移除目录将丢弃修改：")).toBeNull();
    await waitFor(() => {
      expect(tdState.workspaces[0]?.directories?.map((d) => d.id)).toEqual(["dir-alpha"]);
    });
  });
});

describe("WorkspaceBottomBar — collapse toggle", () => {
  it("collapses and expands the directory list from the header button", async () => {
    seedOpenWs([
      makeDir({ id: "dir-alpha", displayName: "alpha" }),
      makeDir({ id: "dir-beta", displayName: "beta" }),
    ]);
    renderBar();
    const firstTab = await screen.findByRole("tab", { name: "alpha" });
    const collapseBtn = screen.getByRole("button", { name: "折叠工作目录" });
    expect(collapseBtn).toHaveAttribute("aria-expanded", "true");
    expect(collapseBtn).toHaveAttribute("aria-controls", "workdir-list-ws-1");

    fireEvent.click(collapseBtn);
    expect(screen.getByRole("button", { name: "展开工作目录" })).toHaveAttribute(
      "aria-expanded",
      "false",
    );
    expect(firstTab).not.toBeVisible();
    expect(screen.getByRole("tablist", { hidden: true })).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "展开工作目录" }));
    expect(await screen.findByRole("tab", { name: "alpha" })).toBeVisible();
  });
});

describe("WorkspaceBottomBar — inline row actions", () => {
  it("reorders directories by dragging the handle onto another row", async () => {
    seedOpenWs([
      makeDir({ id: "dir-alpha", displayName: "alpha" }),
      makeDir({ id: "dir-beta", displayName: "beta" }),
      makeDir({ id: "dir-gamma", displayName: "gamma", mounted: false }),
    ]);
    renderBar();
    await screen.findByRole("tab", { name: "alpha" });

    const handle = screen.getByRole("button", { name: "拖动调整顺序 alpha" });
    firePointer(handle, "pointerdown", 4, 4);
    firePointer(handle, "pointermove", 4, 60);
    firePointer(handle, "pointerup", 4, 60);

    await waitFor(() => {
      expect(tdState.workspaces[0]?.directories?.map((d) => d.id)).toEqual([
        "dir-beta",
        "dir-alpha",
        "dir-gamma",
      ]);
    });
    await waitFor(() => {
      const tabs = screen.getAllByRole("tab").map((el) => el.getAttribute("title"));
      expect(tabs).toEqual(["C:\\dirs\\beta", "C:\\dirs\\alpha"]);
    });
  });

  it("does not start a drag before passing the 4px threshold", async () => {
    seedOpenWs([
      makeDir({ id: "dir-alpha", displayName: "alpha" }),
      makeDir({ id: "dir-beta", displayName: "beta" }),
    ]);
    renderBar();
    await screen.findByRole("tab", { name: "alpha" });

    const handle = screen.getByRole("button", { name: "拖动调整顺序 alpha" });
    firePointer(handle, "pointerdown", 4, 4);
    firePointer(handle, "pointermove", 4, 6);
    firePointer(handle, "pointerup", 4, 6);

    expect(document.querySelector("[data-ghost-id]")).toBeNull();
    expect(tdState.workspaces[0]?.directories?.map((d) => d.id)).toEqual([
      "dir-alpha",
      "dir-beta",
    ]);
  });

  it("cancels an active drag on Escape without committing", async () => {
    seedOpenWs([
      makeDir({ id: "dir-alpha", displayName: "alpha" }),
      makeDir({ id: "dir-beta", displayName: "beta" }),
    ]);
    renderBar();
    await screen.findByRole("tab", { name: "alpha" });

    const handle = screen.getByRole("button", { name: "拖动调整顺序 alpha" });
    firePointer(handle, "pointerdown", 4, 4);
    firePointer(handle, "pointermove", 4, 60);
    expect(document.querySelector("[data-ghost-id]")).toBeTruthy();
    fireEvent.keyDown(window, { key: "Escape" });

    await waitFor(() => {
      expect(tdState.workspaces[0]?.directories?.map((d) => d.id)).toEqual([
        "dir-alpha",
        "dir-beta",
      ]);
    });
    const titles = screen.getAllByRole("tab").map((el) => el.getAttribute("title"));
    expect(titles).toEqual(["C:\\dirs\\alpha", "C:\\dirs\\beta"]);
  });

  it("reorders with ArrowUp / ArrowDown on the focused handle", async () => {
    seedOpenWs([
      makeDir({ id: "dir-alpha", displayName: "alpha" }),
      makeDir({ id: "dir-beta", displayName: "beta" }),
    ]);
    renderBar();
    await screen.findByRole("tab", { name: "alpha" });

    const handle = screen.getByRole("button", { name: "拖动调整顺序 alpha" });
    fireEvent.keyDown(handle, { key: "ArrowDown" });

    await waitFor(() => {
      expect(tdState.workspaces[0]?.directories?.map((d) => d.id)).toEqual([
        "dir-beta",
        "dir-alpha",
      ]);
    });
    expect(await screen.findByText("已移动到第 2 位，共 2 个")).toBeTruthy();

    fireEvent.keyDown(screen.getByRole("button", { name: "拖动调整顺序 alpha" }), {
      key: "ArrowUp",
    });
    await waitFor(() => {
      expect(tdState.workspaces[0]?.directories?.map((d) => d.id)).toEqual([
        "dir-alpha",
        "dir-beta",
      ]);
    });
  });

  it("completes reordering under prefers-reduced-motion and leaves no ghost", async () => {
    const originalMatchMedia = window.matchMedia;
    const reducedMatchMedia = (query: string): MediaQueryList =>
      ({
        matches: query.includes("prefers-reduced-motion"),
        media: query,
        onchange: null,
        addListener: () => {},
        removeListener: () => {},
        addEventListener: () => {},
        removeEventListener: () => {},
        dispatchEvent: () => false,
      }) as unknown as MediaQueryList;
    window.matchMedia = reducedMatchMedia as typeof window.matchMedia;
    try {
      seedOpenWs([
        makeDir({ id: "dir-alpha", displayName: "alpha" }),
        makeDir({ id: "dir-beta", displayName: "beta" }),
      ]);
      renderBar();
      await screen.findByRole("tab", { name: "alpha" });

      const handle = screen.getByRole("button", { name: "拖动调整顺序 alpha" });
      firePointer(handle, "pointerdown", 4, 4);
      firePointer(handle, "pointermove", 4, 60);
      firePointer(handle, "pointerup", 4, 60);

      await waitFor(() => {
        expect(tdState.workspaces[0]?.directories?.map((d) => d.id)).toEqual([
          "dir-beta",
          "dir-alpha",
        ]);
      });
      expect(document.querySelector("[data-ghost-id]")).toBeNull();
    } finally {
      window.matchMedia = originalMatchMedia;
    }
  });

  it("removes a directory from its inline delete button", async () => {
    seedOpenWs([
      makeDir({ id: "dir-alpha", displayName: "alpha" }),
      makeDir({ id: "dir-beta", displayName: "beta" }),
    ]);
    renderBar();
    await screen.findByRole("tab", { name: "alpha" });

    fireEvent.click(screen.getByRole("button", { name: "从工作区移除 beta" }));
    await waitFor(() => {
      expect(tdState.workspaces[0]?.directories?.map((d) => d.id)).toEqual(["dir-alpha"]);
    });
  });

  it("routes the active directory's inline delete through the dirty-files confirm dialog", async () => {
    seedOpenWs([makeDir({ id: "dir-alpha", displayName: "alpha" })]);
    useUiStore.setState({
      editorByWorkspace: {
        "ws-1": {
          openFiles: ["notes.txt"],
          activeFile: "notes.txt",
          selectedPaths: [],
          lastSelectedPath: null,
          clipboardPaths: [],
          clipboardMode: null,
          dirtyPaths: { "notes.txt": true },
          crossRefs: {},
        },
      },
    });
    renderBar();
    await screen.findByRole("tab", { name: "alpha" });

    fireEvent.click(screen.getByRole("button", { name: "从工作区移除 alpha" }));
    expect(screen.getByText("该目录下有未保存的文件，移除目录将丢弃修改：")).toBeTruthy();
    expect(tdState.workspaces[0]?.directories?.length).toBe(1);
  });
});

describe("WorkspaceBottomBar — add-directory popover", () => {
  it("lists unmounted directories, disables stale ones, mounts on click", async () => {
    seedOpenWs([
      makeDir({ id: "dir-alpha", displayName: "alpha" }),
      makeDir({ id: "dir-beta", displayName: "beta", mounted: false }),
      makeDir({ id: "dir-gamma", displayName: "gamma", mounted: false, available: false }),
    ]);
    renderBar();

    fireEvent.click(await screen.findByRole("button", { name: "添加目录" }));
    const betaBtn = screen.getByRole("button", { name: /beta/ });
    const gammaBtn = screen.getByRole("button", { name: /gamma/ });
    expect((gammaBtn as HTMLButtonElement).disabled).toBe(true);

    fireEvent.click(betaBtn);
    await waitFor(() => {
      expect(screen.getByRole("tab", { name: "beta" })).toHaveAttribute("aria-selected", "true");
    });
    expect(
      tdState.workspaces[0]?.directories?.find((d) => d.id === "dir-beta")?.mounted,
    ).toBe(true);
  });

  it("browsing joins the picked directory and focuses it", async () => {
    folderPick.mockResolvedValue("C:\\new-project");
    seedOpenWs([makeDir({ id: "dir-alpha", displayName: "alpha" })]);
    renderBar();

    fireEvent.click(await screen.findByRole("button", { name: "添加目录" }));
    fireEvent.click(await screen.findByText("浏览新目录…"));

    await waitFor(() => {
      expect(
        tdState.workspaces[0]?.directories?.some((d) => d.displayName === "new-project"),
      ).toBe(true);
    });
    expect(folderPick).toHaveBeenCalledWith({ directory: true, multiple: false });
    await waitFor(() => {
      expect(screen.getByRole("tab", { name: "new-project" })).toHaveAttribute(
        "aria-selected",
        "true",
      );
    });
  });
});
