import { ipc } from "../../lib/ipc/client";
import type { ConversationDto, RoleDto } from "../../lib/ipc/bindings.gen";
import {
  isSelectableRoleAgent,
  readAgentProfileId,
  readModelId,
} from "../../lib/conversation/roleReady";
import {
  findBoundConversationsForDirectory,
  type BoundConversationTarget,
} from "../../lib/conversation/boundConversations";
import { useUiStore } from "../../lib/store/uiStore";
import type { EditorSelectionContext } from "./types";
import { formatSelectionMessage } from "./selectionMessage";

export interface SelectionTargetContext {
  workspaceId: string;
  workDirectoryId: string | null;
  workDirectoryName: string | null;
}

export type { BoundConversationTarget } from "../../lib/conversation/boundConversations";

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
 * Conversations of the active workspace bound to the active work directory
 * with at least one ready, selectable RoleAgent participant (shared with the
 * right floating toolbar).
 */
export async function findBoundConversations(
  ctx: SelectionTargetContext,
): Promise<BoundConversationTarget[]> {
  return findBoundConversationsForDirectory(ctx.workspaceId, ctx.workDirectoryId);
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
