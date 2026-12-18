import { ipc } from "../ipc/client";
import type { ConversationDto } from "../ipc/bindings.gen";
import { isSelectableRoleAgent } from "./roleReady";

export interface BoundConversationTarget {
  id: string;
  title: string;
  roleNames: string;
  updatedAt: number;
}

/**
 * RoleAgent conversations of a workspace bound to one work directory.
 * listConversations does not populate workDirectoryId, so each candidate is
 * fetched via getConversation. Only conversations with at least one ready,
 * selectable RoleAgent participant qualify; newest first.
 */
export async function findBoundConversationsForDirectory(
  workspaceId: string,
  workDirectoryId: string | null,
): Promise<BoundConversationTarget[]> {
  if (workDirectoryId === null) return [];
  const [conversations, roles] = await Promise.all([
    ipc.listConversations("chat", workspaceId),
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
    if ((full.workDirectoryId ?? null) !== workDirectoryId) continue;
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
