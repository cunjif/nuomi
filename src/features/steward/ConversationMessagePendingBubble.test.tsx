import { fireEvent, screen, waitFor } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { injectIpcCommands } from "../../lib/ipc/client";
import { testDoubleCommands } from "../../lib/ipc/test-double";
import { renderWithProviders } from "../../test/helpers";
import type {
  IpcError,
  MessageQueueItemDto,
  Result,
  StewardReplyDto,
} from "../../lib/ipc/bindings.gen";
import { useToastStore } from "../../lib/store/toastStore";
import { ConversationMessagePendingBubble } from "./ConversationMessagePendingBubble";

const pendingReply: Extract<StewardReplyDto, { type: "conversation_message_pending" }> = {
  type: "conversation_message_pending",
  pending_id: "p-1",
  target_session_id: "s-1",
  target_title: "Fix login",
  target_workspace_label: "Alpha",
  text: "run the tests",
  confirm_handle: "steward_confirm_conversation_message",
};

describe("ConversationMessagePendingBubble", () => {
  it("renders target details and confirms with pending id + true", async () => {
    const confirm = vi.fn(
      async (
        _pendingId: string,
        confirmed: boolean,
      ): Promise<Result<MessageQueueItemDto | null, IpcError>> => ({
        status: "ok",
        data: confirmed ? { id: "q-1", text: "run the tests", seq: 1, createdAt: 1 } : null,
      }),
    );
    injectIpcCommands({
      ...testDoubleCommands(),
      stewardConfirmConversationMessage: confirm,
    });
    renderWithProviders(<ConversationMessagePendingBubble reply={pendingReply} />);

    expect(screen.getByText("代发消息确认")).toBeInTheDocument();
    expect(screen.getByText(/Fix login/)).toBeInTheDocument();
    expect(screen.getByText(/Alpha/)).toBeInTheDocument();
    expect(screen.getByText("run the tests")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "确认发送" }));
    await waitFor(() => expect(confirm).toHaveBeenCalledWith("p-1", true));
    await screen.findByText("已加入队列，目标会话将处理该指令");
  });

  it("cancels with pending id + false", async () => {
    const confirm = vi.fn(
      async (): Promise<Result<MessageQueueItemDto | null, IpcError>> => ({
        status: "ok",
        data: null,
      }),
    );
    injectIpcCommands({
      ...testDoubleCommands(),
      stewardConfirmConversationMessage: confirm,
    });
    renderWithProviders(<ConversationMessagePendingBubble reply={pendingReply} />);

    fireEvent.click(screen.getByRole("button", { name: "取消" }));
    await waitFor(() => expect(confirm).toHaveBeenCalledWith("p-1", false));
    await screen.findByText("已取消发送");
  });

  it("toasts on server error and keeps the controls", async () => {
    const confirm = vi.fn(
      async (): Promise<Result<MessageQueueItemDto | null, IpcError>> => ({
        status: "error",
        error: {
          generic: {
            code: "steward.conversation_message_not_pending",
            message: "pending message is no longer pending",
          },
        },
      }),
    );
    injectIpcCommands({
      ...testDoubleCommands(),
      stewardConfirmConversationMessage: confirm,
    });
    renderWithProviders(<ConversationMessagePendingBubble reply={pendingReply} />);

    fireEvent.click(screen.getByRole("button", { name: "确认发送" }));
    await waitFor(() => expect(useToastStore.getState().toasts.length).toBe(1));
    expect(useToastStore.getState().toasts[0]?.kind).toBe("error");
    expect(screen.getByRole("button", { name: "确认发送" })).toBeInTheDocument();
  });
});
