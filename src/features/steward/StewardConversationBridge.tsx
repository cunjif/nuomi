/**
 * Persistent app-level bridge for steward-initiated conversation-tab commands
 * (ADR-0050). Listens on the global domain channel and translates
 * `conversation.open_requested` / `conversation.close_requested` into
 * ephemeral UI store actions. UI-only: never stops or mutates a conversation.
 */
import type { ReactNode } from "react";
import { useDomainEvents } from "../../lib/events/useDomainEvents";
import { DOMAIN_CHANNEL } from "../../lib/events/types";
import { useUiStore } from "../../lib/store/uiStore";

function asNonEmptyString(value: unknown): string | null {
  return typeof value === "string" && value.length > 0 ? value : null;
}

export function StewardConversationBridge(): ReactNode {
  useDomainEvents([DOMAIN_CHANNEL], (batch) => {
    for (const ev of batch) {
      if (ev.payload === null || typeof ev.payload !== "object" || Array.isArray(ev.payload)) {
        continue;
      }
      const record = ev.payload as Record<string, unknown>;
      const sessionId = asNonEmptyString(record.sessionId);
      if (sessionId === null) continue;
      if (ev.type === "conversation.open_requested") {
        const rawWorkspaceId = asNonEmptyString(record.workspaceId);
        const workspaceId =
          rawWorkspaceId === null || rawWorkspaceId === "__migrated__" ? null : rawWorkspaceId;
        const workspaceLabel = asNonEmptyString(record.workspaceLabel) ?? undefined;
        void useUiStore.getState().openConversation(sessionId, workspaceId, workspaceLabel);
      } else if (ev.type === "conversation.close_requested") {
        useUiStore.getState().closeChatTab(sessionId);
      }
    }
  });
  return null;
}
