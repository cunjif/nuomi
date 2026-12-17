import { ipc } from "../../lib/ipc/client";
import type { ConversationDto, RoleDto } from "../../lib/ipc/bindings.gen";
import {
  isSelectableRoleAgent,
  readAgentProfileId,
  readModelId,
} from "../../lib/conversation/roleReady";
import { useUiStore } from "../../lib/store/uiStore";
import type { EditorSelectionContext } from "./types";
import { formatSelectionMessage } from "./selectionMessage";

export interface SelectionTargetContext {
  workspaceId: string;
  workDirectoryId: string | null;
  workDirectoryName: string | null;
}

export interface BoundConversationTarget {
  id: string;
  title: string;
  roleNames: string;
  updatedAt: number;
}

/** Resolve the active workspace + focused work directory for send actions. */
export async function resolveSelectionTargetContext(
  fallbackWorkspaceId: string,
): Promise<SelectionTargetContext> {
  const open = await ipc.workspaceGetOpen();
  const workspaceId = open?.id ?? fallbackWorkspaceId;
  const activeDir = (open?.directories ?? []).find(
    (d) => d.isActive && d.mounted && d.available,
  );
  return {
    workspaceId,
    workDirectoryId: activeDir?.id ?? null,
    workDirectoryName: activeDir?.displayName ?? activeDir?.absPath ?? null,
  };
}

/**
 * Conversations of the active workspace that are bound to the active work
 * directory and have at least one ready, selectable RoleAgent participant.
 * listConversations does not populate workDirectoryId, so each candidate is
 * fetched via getConversation. Sorted by most recently updated.
 */
export async function findBoundConversations(
  ctx: SelectionTargetContext,
): Promise<BoundConversationTarget[]> {
  if (ctx.workDirectoryId === null) return [];
  const [conversations, roles] = await Promise.all([
    ipc.listConversations("chat", ctx.workspaceId),
    ipc.listRoles(),
  ]);
  const readyRoleIds = new Set(roles.filter(isSelectableRoleAgent).map((r) => r.id));
  if (readyRoleIds.size === 0) return [];
  const details = await Promise.all(
    conversations
      .filter((c) => c.archivedAt == null)
      .map(async (c): Promise<ConversationDto | null> => {
        try {
          return await ipc.getConversation(c.id);
        } catch {
          return null;
        }
      }),
  );
  const targets: BoundConversationTarget[] = [];
  for (const full of details) {
    if (full === null) continue;
    if (full.workDirectoryId !== ctx.workDirectoryId) continue;
    const names = full.participantAgents
      .filter((a) => a.kind === "role" && readyRoleIds.has(a.id))
      .map((a) => a.name || a.id);
    if (names.length === 0) continue;
    targets.push({
      id: full.id,
      title: full.title.trim() !== "" ? full.title : full.id,
      roleNames: names.join(" / "),
      updatedAt: full.updatedAt,
    });
  }
  targets.sort((a, b) => b.updatedAt - a.updatedAt);
  return targets;
}

export async function listSelectableRoles(): Promise<RoleDto[]> {
  const roles = await ipc.listRoles();
  return roles.filter(isSelectableRoleAgent);
}

export function describeRoleBinding(role: RoleDto): string {
  const profile = readAgentProfileId(role.params);
  if (profile !== null) return "CLI · " + profile;
  const model = readModelId(role.params);
  if (model !== null) return "Provider · " + model;
  if (role.providerId !== null) return "Provider · " + role.providerId;
  return "RoleAgent";
}

/** Queue a one-shot selection message into an existing conversation + jump. */
export function queueToExistingConversation(
  sessionId: string,
  selection: EditorSelectionContext,
): void {
  const text = formatSelectionMessage(selection);
  const store = useUiStore.getState();
  store.queuePendingSessionSend(sessionId, text);
  store.setView("chat");
  store.selectSession(sessionId);
}

/** Create a new workspace/workdir-bound RoleAgent conversation, queue + jump. */
export async function createRoleConversationAndQueue(
  role: RoleDto,
  target: SelectionTargetContext,
  selection: EditorSelectionContext,
): Promise<ConversationDto> {
  const session = await ipc.createConversation({
    kind: "chat",
    title: null,
    agent: { kind: "role", id: role.id },
    teamId: null,
    workspaceId: target.workspaceId,
    workDirectoryId: target.workDirectoryId,
  });
  const text = formatSelectionMessage(selection);
  const store = useUiStore.getState();
  store.queuePendingSessionSend(session.id, text);
  store.setView("chat");
  store.selectSession(session.id);
  return session;
}

/** Queue the selection message for the steward singleton chat + jump. */
export function queueToSteward(selection: EditorSelectionContext): void {
  const text = formatSelectionMessage(selection);
  const store = useUiStore.getState();
  store.queuePendingStewardSend(text);
  store.setView("steward");
}

export function clearBrowserSelection(): void {
  try {
    window.getSelection()?.removeAllRanges();
  } catch {
    // ignore DOM selection edge cases
  }
}
