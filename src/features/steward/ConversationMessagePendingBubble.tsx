import { useState, type ReactNode } from "react";
import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { describeError } from "../../i18n";
import { ipc } from "../../lib/ipc/client";
import { toast } from "../../lib/store/toastStore";
import type { StewardReplyDto } from "../../lib/ipc/bindings.gen";

/** A steward-initiated message to another RoleAgent conversation awaiting
 * in-chat confirmation (ADR-0050). Only `pending_id` + `confirmed` cross the
 * IPC boundary; the server owns the text/target and consumes the pending row
 * atomically so replayed or duplicate confirms cannot enqueue twice. */
export type ConversationMessagePendingReply = Extract<
  StewardReplyDto,
  { type: "conversation_message_pending" }
>;

export type ConversationMessagePendingBubbleProps = {
  reply: ConversationMessagePendingReply;
};

export function ConversationMessagePendingBubble({
  reply,
}: ConversationMessagePendingBubbleProps): ReactNode {
  const { t } = useTranslation();
  const qc = useQueryClient();
  const [resolution, setResolution] = useState<"pending" | "sent" | "cancelled">("pending");
  const confirmMut = useMutation({
    mutationFn: (confirmed: boolean) =>
      ipc.stewardConfirmConversationMessage(reply.pending_id, confirmed),
    onSuccess: (item) => {
      if (item === null) {
        setResolution("cancelled");
        toast.success(t("steward.conversationMessage.cancelled"));
      } else {
        setResolution("sent");
        toast.success(t("steward.conversationMessage.sent"));
      }
      void qc.invalidateQueries({ queryKey: ["steward"] });
    },
    onError: (e) => {
      toast.error(
        t("steward.conversationMessage.failed", { message: describeError(e) }),
      );
    },
  });
  const busy = confirmMut.isPending;
  return (
    <div
      className="max-w-[80%] rounded-lg border border-ink-muted/40 bg-surface-raised p-3"
      data-testid="conversation-message-pending"
    >
      <p className="mb-2 text-sm font-medium text-ink">
        {t("steward.conversationMessage.title")}
      </p>
      <p className="mb-1 text-xs text-ink-muted">
        {t("steward.conversationMessage.target", { title: reply.target_title })}
        {reply.target_workspace_label !== null && (
          <>
            {" · "}
            {t("steward.conversationMessage.workspace", {
              label: reply.target_workspace_label,
            })}
          </>
        )}
      </p>
      <p className="mb-3 whitespace-pre-wrap rounded bg-surface px-2 py-1 text-xs text-ink">
        {reply.text}
      </p>
      {resolution === "pending" ? (
        <div className="flex gap-2">
          <button
            type="button"
            className="rounded bg-ink-accent px-3 py-1 text-xs text-surface disabled:opacity-50"
            onClick={() => confirmMut.mutate(true)}
            disabled={busy}
          >
            {confirmMut.isPending
              ? t("steward.conversationMessage.confirming")
              : t("steward.conversationMessage.confirm")}
          </button>
          <button
            type="button"
            className="rounded border border-ink-muted/40 px-3 py-1 text-xs text-ink-muted hover:bg-surface disabled:opacity-50"
            onClick={() => confirmMut.mutate(false)}
            disabled={busy}
          >
            {t("steward.conversationMessage.cancel")}
          </button>
        </div>
      ) : (
        <p className="text-xs text-ink-muted">
          {resolution === "sent"
            ? t("steward.conversationMessage.sent")
            : t("steward.conversationMessage.cancelled")}
        </p>
      )}
    </div>
  );
}
