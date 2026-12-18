import { describe, expect, it } from "vitest";
import type { ConversationDto, WorkspaceEntryDto, WorkDirectoryDto } from "../../../lib/ipc/bindings.gen";
import { findFocusedDirectory, resolveToolbarTarget } from "./useToolbarTargets";

function dir(id: string, over: Partial<WorkDirectoryDto> = {}): WorkDirectoryDto {
  return {
    id,
    absPath: "C:/repo/" + id,
    displayName: id,
    mounted: true,
    available: true,
    addedAt: 1,
    isActive: false,
    ...over,
  };
}

function workspace(directories: WorkDirectoryDto[]): WorkspaceEntryDto {
  return {
    id: "ws",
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
    directories,
  };
}

function conversation(workDirectoryId: string | null): ConversationDto {
  return {
    id: "s1",
    title: "t",
    kind: "chat",
    teamId: null,
    taskId: null,
    scheduleId: null,
    createdAt: 1,
    updatedAt: 1,
    goal: null,
    mainAgentId: null,
    routeMode: null,
    whiteboardRouteMode: null,
    participantAgents: [],
    todoList: [],
    workspaceId: "ws",
    workDirectoryId,
  };
}

const base = {
  workspaceId: "ws",
  conversation: undefined,
  conversationPending: false,
  conversationFailed: false,
  terminalActiveDirId: null,
};

describe("findFocusedDirectory", () => {
  it("prefers the active directory, then the first mounted+available row", () => {
    const active = dir("b", { isActive: true });
    expect(findFocusedDirectory(workspace([dir("a"), active]))).toEqual(active);
    expect(findFocusedDirectory(workspace([dir("gone", { available: false }), dir("c")]))?.id).toBe("c");
    expect(findFocusedDirectory(null)).toBeNull();
  });
});

describe("resolveToolbarTarget", () => {
  it("requires the open workspace to match", () => {
    expect(resolveToolbarTarget({ ...base, surface: "workbench", open: null }).invalidReason).toBe("missingWorkspace");
    expect(
      resolveToolbarTarget({ ...base, surface: "workbench", open: workspace([dir("a")]), workspaceId: "other" }).invalidReason,
    ).toBe("missingWorkspace");
  });

  it("chat follows the selected session binding and falls back to the focused directory when unbound", () => {
    const open = workspace([dir("a", { isActive: true }), dir("b")]);
    const bound = resolveToolbarTarget({
      ...base,
      surface: "chat",
      open,
      conversation: conversation("b"),
    });
    expect(bound.invalidReason).toBeNull();
    expect(bound.dir?.id).toBe("b");

    const unbound = resolveToolbarTarget({ ...base, surface: "chat", open, conversation: conversation(null) });
    expect(unbound.invalidReason).toBeNull();
    expect(unbound.dir?.id).toBe("a");
  });

  it("chat reports pending/failed resolution and missing bound directories", () => {
    const open = workspace([dir("a", { isActive: true })]);
    expect(
      resolveToolbarTarget({ ...base, surface: "chat", open, conversationPending: true }).invalidReason,
    ).toBe("resolvingTarget");
    expect(
      resolveToolbarTarget({ ...base, surface: "chat", open, conversationFailed: true }).invalidReason,
    ).toBe("resolveFailed");
    expect(
      resolveToolbarTarget({ ...base, surface: "chat", open, conversation: conversation("missing") }).invalidReason,
    ).toBe("boundUnavailable");
    const unavailable = resolveToolbarTarget({
      ...base,
      surface: "chat",
      open: workspace([dir("a", { isActive: true }), dir("b", { available: false })]),
      conversation: conversation("b"),
    });
    expect(unavailable.invalidReason).toBe("boundUnavailable");
    expect(unavailable.dir?.id).toBe("b");
  });

  it("workbench uses the focused directory and flags an unavailable focused row", () => {
    const ok = resolveToolbarTarget({
      ...base,
      surface: "workbench",
      open: workspace([dir("a", { isActive: true })]),
    });
    expect(ok.invalidReason).toBeNull();
    expect(ok.dir?.id).toBe("a");

    const stale = resolveToolbarTarget({
      ...base,
      surface: "workbench",
      open: workspace([dir("a", { isActive: true, available: false })]),
    });
    expect(stale.invalidReason).toBe("focusedUnavailable");
    expect(stale.dir?.id).toBe("a");

    expect(
      resolveToolbarTarget({ ...base, surface: "workbench", open: workspace([]) }).invalidReason,
    ).toBe("noDirectory");
  });

  it("terminal uses the terminal active directory and falls back to the focused directory", () => {
    const open = workspace([dir("a", { isActive: true }), dir("b"), dir("c", { available: false })]);
    const selected = resolveToolbarTarget({
      ...base,
      surface: "terminal",
      open,
      terminalActiveDirId: "b",
    });
    expect(selected.invalidReason).toBeNull();
    expect(selected.dir?.id).toBe("b");

    const fallback = resolveToolbarTarget({
      ...base,
      surface: "terminal",
      open,
      terminalActiveDirId: "missing",
    });
    expect(fallback.invalidReason).toBeNull();
    expect(fallback.dir?.id).toBe("a");

    const stale = resolveToolbarTarget({
      ...base,
      surface: "terminal",
      open,
      terminalActiveDirId: "c",
    });
    expect(stale.invalidReason).toBe("terminalUnavailable");
    expect(stale.dir?.id).toBe("c");
  });
});
