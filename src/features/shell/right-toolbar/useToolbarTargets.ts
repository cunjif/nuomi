import { useQuery } from "@tanstack/react-query";
import { ipc } from "../../../lib/ipc/client";
import type { ConversationDto, WorkspaceEntryDto, WorkDirectoryDto } from "../../../lib/ipc/bindings.gen";
import { useUiStore } from "../../../lib/store/uiStore";
import { useOpenWorkspace } from "../../../lib/store/workspaceQueries";
import { defaultDirId } from "../../terminal/terminalDirs";

export type ToolbarSurface = "chat" | "workbench" | "terminal";

export type ToolbarInvalidReason =
  | "missingWorkspace"
  | "resolvingTarget"
  | "resolveFailed"
  | "boundUnavailable"
  | "noDirectory"
  | "focusedUnavailable"
  | "terminalUnavailable";

export interface ToolbarTargetResolution {
  dir: WorkDirectoryDto | null;
  invalidReason: ToolbarInvalidReason | null;
}

export interface ResolveToolbarTargetInput {
  surface: ToolbarSurface;
  workspaceId: string;
  open: WorkspaceEntryDto | null;
  conversation: ConversationDto | null | undefined;
  conversationPending: boolean;
  conversationFailed: boolean;
  terminalActiveDirId: string | null;
}

/** The workspace's focused directory: active row first, else first usable mounted row. */
export function findFocusedDirectory(open: WorkspaceEntryDto | null): WorkDirectoryDto | null {
  const dirs = open?.directories ?? [];
  return (
    dirs.find((d) => d.isActive) ??
    dirs.find((d) => d.mounted && d.available) ??
    null
  );
}

/**
 * Resolves the work directory the right floating toolbar jumps against:
 * - chat: the selected RoleAgent session's bound directory (fallback to the
 *   focused directory when unbound); a bound-but-gone directory is invalid.
 * - workbench: the currently focused directory.
 * - terminal: the terminal bucket's active directory (fallback to focused).
 */
export function resolveToolbarTarget(input: ResolveToolbarTargetInput): ToolbarTargetResolution {
  const { surface, workspaceId, open, conversation } = input;
  if (open === null || open.id !== workspaceId) {
    return { dir: null, invalidReason: "missingWorkspace" };
  }
  const dirs = open.directories ?? [];

  if (surface === "chat") {
    if (input.conversationPending) {
      return { dir: null, invalidReason: "resolvingTarget" };
    }
    if (input.conversationFailed) {
      return { dir: null, invalidReason: "resolveFailed" };
    }
    const boundId = conversation?.workDirectoryId ?? null;
    if (boundId !== null) {
      const bound = dirs.find((d) => d.id === boundId) ?? null;
      if (bound === null || !bound.available) {
        return { dir: bound, invalidReason: "boundUnavailable" };
      }
      return { dir: bound, invalidReason: null };
    }
  } else if (surface === "terminal") {
    const active =
      input.terminalActiveDirId !== null
        ? dirs.find((d) => d.id === input.terminalActiveDirId) ?? null
        : null;
    let target = active;
    if (target === null) {
      const fallbackId = defaultDirId(open);
      target = fallbackId !== null ? dirs.find((d) => d.id === fallbackId) ?? null : null;
    }
    if (target === null) target = findFocusedDirectory(open);
    if (target === null) {
      return { dir: null, invalidReason: "noDirectory" };
    }
    if (!target.available) {
      return { dir: target, invalidReason: "terminalUnavailable" };
    }
    return { dir: target, invalidReason: null };
  }

  const focused = findFocusedDirectory(open);
  if (focused === null) {
    return { dir: null, invalidReason: "noDirectory" };
  }
  if (!focused.available) {
    return { dir: focused, invalidReason: "focusedUnavailable" };
  }
  return { dir: focused, invalidReason: null };
}

/**
 * Reads the open workspace, the selected RoleAgent conversation (chat surface
 * only), and the terminal active directory, then resolves the jump target.
 * The conversation query shares ConversationView's ["conversation", id] cache.
 */
export function useToolbarTargets(
  workspaceId: string,
  surface: ToolbarSurface,
): { resolution: ToolbarTargetResolution; open: WorkspaceEntryDto | null } {
  const openQuery = useOpenWorkspace();
  const openData = openQuery.data;
  const open = openData != null && openData.id === workspaceId ? openData : null;
  const selectedSessionId = useUiStore((s) => s.selectedSessionId);
  const terminalActiveDirId = useUiStore(
    (s) => s.terminalByWorkspace[workspaceId]?.activeDirId ?? null,
  );
  const chatEnabled = surface === "chat" && selectedSessionId !== null;
  const conversationQuery = useQuery({
    queryKey: ["conversation", selectedSessionId],
    queryFn: () =>
      selectedSessionId !== null
        ? ipc.getConversation(selectedSessionId)
        : Promise.reject(new Error("no session")),
    enabled: chatEnabled,
    staleTime: 10_000,
  });
  const resolution = resolveToolbarTarget({
    surface,
    workspaceId,
    open,
    conversation: conversationQuery.data,
    conversationPending: chatEnabled && conversationQuery.isPending,
    conversationFailed: chatEnabled && conversationQuery.isError,
    terminalActiveDirId,
  });
  return { resolution, open };
}
