/**
 * NewConversationDialog — workspace defaulting + work-directory candidates.
 *
 * Policy: auto-select a workspace only when exactly one is registered.
 * With several, nothing is checked until the user chooses — the selector must
 * never render a visual-only fallback that disagrees with the dialog state.
 */
import { fireEvent, screen, waitFor, within } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { renderWithProviders } from "../../../test/helpers";
import { tdState } from "../../../lib/ipc/test-double-state";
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
});
