/**
 * NewConversationDialog — workspace defaulting + work-directory candidates.
 *
 * Policy: auto-select a workspace only when exactly one is registered.
 * With several, nothing is checked until the user chooses — the selector must
 * never render a visual-only fallback that disagrees with the dialog state.
 */
import { fireEvent, screen, waitFor, within } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { renderWithProviders } from "../../../test/helpers";
import { seedRole, tdState } from "../../../lib/ipc/test-double-state";
import { useUiStore } from "../../../lib/store/uiStore";
import { NewConversationDialog } from "./NewConversationDialog";

function dir(id: string, displayName: string, mounted: boolean, available: boolean) {
  return { id, absPath: `C:\\${displayName}`, displayName, mounted, available, addedAt: 2, isActive: false };
}

function seedWorkspace(id: string, name: string, directories: ReturnType<typeof dir>[]): void {
  tdState.workspaces.push({
    id,
    rootPath: `C:\\${name}`,
    colorTag: "ink-blue",
    createdAt: 1,
    isActive: true,
    isFocused: true,
    isOpen: true,
    directoryPresent: true,
    name,
    label: name,
    labelFull: name,
    directories,
  });
}

function workspaceSelector(): HTMLElement {
  const label = screen.getByText("选择工作区");
  const section = label.parentElement;
  if (section === null) throw new Error("workspace selector section not found");
  return section;
}

function directorySelector(): HTMLElement {
  return screen.getByTestId("directory-selector");
}

describe("NewConversationDialog workspace defaulting", () => {
  it("auto-selects the only workspace and lists its usable directories", async () => {
    useUiStore.setState({ activeWorkspaceId: null });
    seedWorkspace("ws-1", "repo", [
      dir("dir-1", "alpha-dir", true, true),
      dir("dir-2", "beta-dir", true, true),
      dir("dir-3", "gone-dir", true, false),
      dir("dir-4", "off-dir", false, true),
    ]);

    renderWithProviders(<NewConversationDialog kind="chat" onClose={() => {}} />);

    const selector = directorySelector();
    await waitFor(() => expect(within(selector).getByText("alpha-dir")).toBeTruthy());
    expect(within(selector).getByText("beta-dir")).toBeTruthy();
    expect(within(selector).queryByText("gone-dir")).toBeNull();
    expect(within(selector).queryByText("off-dir")).toBeNull();
    expect(within(workspaceSelector()).getByText("✓")).toBeTruthy();
  });

  it("checks nothing and shows no directories when several workspaces exist", async () => {
    useUiStore.setState({ activeWorkspaceId: "ws-1" });
    seedWorkspace("ws-1", "repo", [dir("dir-1", "alpha-dir", true, true)]);
    seedWorkspace("ws-2", "notes", [dir("dir-2", "beta-dir", true, true)]);

    renderWithProviders(<NewConversationDialog kind="chat" onClose={() => {}} />);

    await waitFor(() => expect(screen.getByRole("button", { name: "repo" })).toBeTruthy());
    expect(within(workspaceSelector()).queryByText("✓")).toBeNull();
    const selector = directorySelector();
    expect(within(selector).queryByText("alpha-dir")).toBeNull();
    expect(within(selector).queryByText("beta-dir")).toBeNull();
    expect(within(selector).getByText("不绑定目录")).toBeTruthy();
  });

  it("reveals directories only after the user picks a workspace explicitly", async () => {
    useUiStore.setState({ activeWorkspaceId: "ws-1" });
    seedWorkspace("ws-1", "repo", [dir("dir-1", "alpha-dir", true, true)]);
    seedWorkspace("ws-2", "notes", [dir("dir-2", "beta-dir", true, true)]);

    renderWithProviders(<NewConversationDialog kind="chat" onClose={() => {}} />);

    fireEvent.click(await screen.findByRole("button", { name: "notes" }));
    const selector = directorySelector();
    await waitFor(() => expect(within(selector).getByText("beta-dir")).toBeTruthy());
    expect(within(selector).queryByText("alpha-dir")).toBeNull();
  });

  it("honors initial workspace/directory presets and reports the created conversation", async () => {
    seedWorkspace("ws-1", "repo", [dir("dir-1", "alpha-dir", true, true)]);
    seedWorkspace("ws-2", "notes", [dir("dir-2", "beta-dir", true, true)]);
    seedRole({ id: "role-1", name: "helper", providerId: "prov-1" });
    const onClose = vi.fn();
    const onCreated = vi.fn();

    renderWithProviders(
      <NewConversationDialog
        kind="chat"
        onClose={onClose}
        initialWorkspaceId="ws-2"
        initialDirectoryId="dir-2"
        onCreated={onCreated}
      />,
    );

    const selector = await waitFor(() => screen.getByTestId("directory-selector"));
    await waitFor(() => expect(within(selector).getByText("beta-dir")).toBeTruthy());
    expect(within(selector).getByRole("button", { name: /beta-dir/ }).textContent).toContain("✓");
    expect(within(selector).queryByText("alpha-dir")).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: /helper/ }));
    fireEvent.click(screen.getByRole("button", { name: "创建" }));

    await waitFor(() => expect(onCreated).toHaveBeenCalledTimes(1));
    const created = onCreated.mock.calls[0]?.[0] as { id: string; workspaceId: string };
    expect(created.workspaceId).toBe("ws-2");
    expect(tdState.sessionDirectories[created.id]).toBe("dir-2");
    expect(useUiStore.getState().selectedSessionId).toBe(created.id);
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("switches to the chat view and activates the chosen workspace after creating", async () => {
    useUiStore.setState({
      view: "settings",
      activeArea: "workbench",
      activeWorkspaceId: "ws-1",
      editorByWorkspace: {},
      pendingWorkspaceAction: null,
      selectedSessionId: null,
    });
    seedWorkspace("ws-1", "repo", [dir("dir-1", "alpha-dir", true, true)]);
    seedWorkspace("ws-2", "notes", [dir("dir-2", "beta-dir", true, true)]);
    seedRole({ id: "role-2", name: "helper2", providerId: "prov-1" });

    renderWithProviders(
      <NewConversationDialog
        kind="chat"
        onClose={() => {}}
        initialWorkspaceId="ws-2"
        initialDirectoryId="dir-2"
      />,
    );

    const selector = await waitFor(() => screen.getByTestId("directory-selector"));
    await waitFor(() => expect(within(selector).getByText("beta-dir")).toBeTruthy());
    fireEvent.click(screen.getByRole("button", { name: /helper2/ }));
    fireEvent.click(screen.getByRole("button", { name: "创建" }));

    await waitFor(() => {
      expect(useUiStore.getState().activeWorkspaceId).toBe("ws-2");
    });
    await waitFor(() => {
      expect(useUiStore.getState().view).toBe("chat");
    });
    expect(useUiStore.getState().selectedSessionId).not.toBeNull();
  });
});
