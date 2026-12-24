import { act, render } from "@testing-library/react";
import { beforeEach, describe, expect, it } from "vitest";
import { emitTestEvent } from "../../lib/events/transport";
import { DOMAIN_CHANNEL } from "../../lib/events/types";
import { useUiStore } from "../../lib/store/uiStore";
import { stubLocalStorage } from "../../test/stubStorage";
import { StewardConversationBridge } from "./StewardConversationBridge";

async function flushFrame(): Promise<void> {
  await act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 20));
  });
}

beforeEach(() => {
  stubLocalStorage();
  useUiStore.setState({
    openSessionIds: [],
    selectedSessionId: null,
    activeWorkspaceId: "ws-1",
    view: "settings",
    activeArea: "workbench",
    layoutMode: "single",
    pendingWorkspaceAction: null,
  });
});

describe("StewardConversationBridge", () => {
  it("opens and selects a conversation tab on conversation.open_requested", async () => {
    render(<StewardConversationBridge />);
    act(() => {
      emitTestEvent(DOMAIN_CHANNEL, {
        type: "conversation.open_requested",
        payload: { sessionId: "s1", workspaceId: "ws-1", workspaceLabel: "Alpha" },
      });
    });
    await flushFrame();
    const state = useUiStore.getState();
    expect(state.openSessionIds).toEqual(["s1"]);
    expect(state.selectedSessionId).toBe("s1");
    expect(state.view).toBe("chat");
  });

  it("removes the conversation tab on conversation.close_requested", async () => {
    useUiStore.setState({ openSessionIds: ["s1", "s2"], selectedSessionId: "s2" });
    render(<StewardConversationBridge />);
    act(() => {
      emitTestEvent(DOMAIN_CHANNEL, {
        type: "conversation.close_requested",
        payload: { sessionId: "s2" },
      });
    });
    await flushFrame();
    expect(useUiStore.getState().openSessionIds).toEqual(["s1"]);
  });

  it("ignores malformed payloads", async () => {
    render(<StewardConversationBridge />);
    act(() => {
      emitTestEvent(DOMAIN_CHANNEL, {
        type: "conversation.open_requested",
        payload: { sessionId: 123 },
      });
      emitTestEvent(DOMAIN_CHANNEL, {
        type: "conversation.close_requested",
        payload: null,
      });
      emitTestEvent(DOMAIN_CHANNEL, {
        type: "conversation.open_requested",
        payload: ["s1"],
      });
    });
    await flushFrame();
    const state = useUiStore.getState();
    expect(state.openSessionIds).toEqual([]);
    expect(state.selectedSessionId).toBeNull();
  });
});
