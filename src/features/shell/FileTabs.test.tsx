import { fireEvent, screen } from "@testing-library/react";
import { beforeEach, describe, expect, it } from "vitest";
import { renderWithProviders } from "../../test/helpers";
import { useUiStore } from "../../lib/store/uiStore";
import { FileTabs } from "./FileTabs";

function seedWorkspaceFile(): void {
  useUiStore.setState({
    activeWorkspaceId: "ws-a",
    editorByWorkspace: {
      "ws-a": {
        openFiles: ["src/Main.java"],
        activeFile: "src/Main.java",
        selectedPaths: [],
        lastSelectedPath: null,
        clipboardPaths: [],
        clipboardMode: null,
        dirtyPaths: {},
        crossRefs: {},
      },
    },
    tempFileTabs: [],
    activeTempFile: null,
    tempFileTab: null,
    pendingTempJump: null,
  });
}

function openLibraryTab(): void {
  useUiStore.getState().openTempFileTab("jdt://contents/List.class", "List.java", "class List {}", {
    readOnly: true,
    library: true,
    language: "java",
  });
}

describe("FileTabs — library temp tabs", () => {
  beforeEach(() => {
    seedWorkspaceFile();
  });

  it("shows library tabs next to workspace tabs with a badge", () => {
    openLibraryTab();
    renderWithProviders(<FileTabs workspaceId="ws-a" />);
    const libraryTab = screen.getByRole("tab", { name: /List\.java/ });
    expect(libraryTab.textContent).toContain("库文件");
    expect(screen.getByRole("tab", { name: "src/Main.java" })).toBeInTheDocument();
  });

  it("switches between a workspace tab and a library tab", () => {
    openLibraryTab();
    renderWithProviders(<FileTabs workspaceId="ws-a" />);
    const libraryTab = screen.getByRole("tab", { name: /List\.java/ });
    expect(libraryTab).toHaveAttribute("aria-selected", "true");

    fireEvent.click(screen.getByRole("tab", { name: "src/Main.java" }));
    expect(useUiStore.getState().activeTempFile).toBeNull();
    expect(libraryTab).toHaveAttribute("aria-selected", "false");

    fireEvent.click(libraryTab);
    expect(useUiStore.getState().activeTempFile).toBe("jdt://contents/List.class");
    expect(libraryTab).toHaveAttribute("aria-selected", "true");
  });

  it("closes a library tab from the strip", () => {
    openLibraryTab();
    renderWithProviders(<FileTabs workspaceId="ws-a" />);
    fireEvent.click(screen.getByRole("button", { name: /关闭 List\.java/ }));
    expect(useUiStore.getState().tempFileTabs).toHaveLength(0);
  });
});
