import { act, fireEvent, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { emitTestEvent } from "../../lib/events/transport";
import { sessionChannel } from "../../lib/events/types";
import { seedConversation, tdState } from "../../lib/ipc/test-double";
import { renderWithProviders } from "../../test/helpers";
import { ipc } from "../../lib/ipc/client";
import { useUiStore } from "../../lib/store/uiStore";
import "../../i18n";
import { ChatView } from "./ChatView";

async function submitViaComposer(text: string): Promise<void> {
  const input = await screen.findByPlaceholderText("输入消息，Enter 发送（Shift+Enter 换行）");
  fireEvent.change(input, { target: { value: text } });
  fireEvent.keyDown(input, { key: "Enter" });
}

describe("ChatView — intermediate trace handoff (capsule → chip)", () => {
  afterEach(() => {
    vi.restoreAllMocks();
    useUiStore.setState({ selectedSessionId: null });
  });

  it("shows trace summaries in the capsule then exposes the timeline under the streaming bubble's chip", async () => {
    seedConversation({ id: "tr1", title: "trace", createdAt: 1, updatedAt: 1 });
    tdState.events.set("tr1", []);
    useUiStore.getState().selectSession("tr1");
    vi.spyOn(ipc, "submitTask").mockImplementation(
      () => new Promise(() => undefined) as ReturnType<typeof ipc.submitTask>,
    );
    renderWithProviders(<ChatView />);
    await screen.findByText(/暂无消息/);
    await submitViaComposer("查一下状态机");

    const channel = sessionChannel("tr1");
    act(() => {
      emitTestEvent(channel, {
        type: "tool.call",
        sessionId: "tr1",
        payload: { tool: "read_file", arguments: { path: "src/lib.rs" } },
      });
    });
    await waitFor(() => expect(screen.getByRole("status").textContent).toContain("🔧 调用 read_file（src/lib.rs）…"));
    expect(screen.getByTestId("status-pill")).toBeInTheDocument();
    expect(screen.queryByTestId("trace-chip")).toBeNull();
    expect(screen.getByText("中间结果 · 工具 1")).toBeInTheDocument();

    act(() => {
      emitTestEvent(channel, {
        type: "tool.result",
        sessionId: "tr1",
        payload: { tool: "read_file", tool_call_id: "call-1", ok: false, content: "boom" },
      });
    });
    await waitFor(() => expect(screen.getByRole("status").textContent).toBe("⚠️ 工具失败：boom"));

    // First stream token hands off to a streaming assistant bubble whose
    // chip carries the same intermediate items; the capsule fades away.
    act(() => {
      emitTestEvent(channel, {
        type: "session.delta",
        sessionId: "tr1",
        payload: { sessionId: "tr1", text: "开始回答" },
      });
    });
    await waitFor(() => expect(screen.getByTestId("trace-chip")).toBeInTheDocument());
    const chip = screen.getByTestId("trace-chip");
    expect(chip).toHaveTextContent("已调用 1 次工具");
    expect(chip).toHaveTextContent("1 项失败");
    await waitFor(() => expect(screen.queryByTestId("status-pill")).toBeNull(), { timeout: 2000 });

    fireEvent.click(chip);
    expect(screen.getByTestId("trace-panel")).toBeInTheDocument();
    expect(screen.getByText("read_file · src/lib.rs")).toBeInTheDocument();
    expect(screen.getByText("工具失败")).toBeInTheDocument();
    expect(screen.getByText("read_file · boom")).toBeInTheDocument();
  });

  it("coalesces streaming thought deltas into one reasoning item and marks it running until a tool arrives", async () => {
    seedConversation({ id: "tr2", title: "thought", createdAt: 1, updatedAt: 1 });
    tdState.events.set("tr2", []);
    useUiStore.getState().selectSession("tr2");
    vi.spyOn(ipc, "submitTask").mockImplementation(
      () => new Promise(() => undefined) as ReturnType<typeof ipc.submitTask>,
    );
    renderWithProviders(<ChatView />);
    await screen.findByText(/暂无消息/);
    await submitViaComposer("想一想");

    const channel = sessionChannel("tr2");
    act(() => {
      emitTestEvent(channel, {
        type: "session.thought",
        sessionId: "tr2",
        payload: { sessionId: "tr2", content: "先推理" },
      });
    });
    await waitFor(() => expect(screen.getByRole("status").textContent).toContain("🧠 推理中：先推理"));
    act(() => {
      emitTestEvent(channel, {
        type: "session.thought",
        sessionId: "tr2",
        payload: { sessionId: "tr2", content: "状态" },
      });
    });
    await waitFor(() => expect(screen.getByRole("status").textContent).toContain("🧠 推理中：先推理状态"));
    expect(screen.getByText("中间结果 · 推理进行中")).toBeInTheDocument();

    fireEvent.click(screen.getByLabelText("展开状态详情"));
    expect(document.querySelectorAll('[data-trace-kind="reasoning"]')).toHaveLength(1);
    expect(screen.getByText("思考中…")).toBeInTheDocument();
    expect(screen.getAllByText("先推理状态").length).toBeGreaterThan(0);

    act(() => {
      emitTestEvent(channel, {
        type: "tool.call",
        sessionId: "tr2",
        payload: { tool: "grep", arguments: { pattern: "x" } },
      });
    });
    await waitFor(() => expect(screen.getByText("中间结果 · 推理 1 段 · 工具 1")).toBeInTheDocument());
    expect(screen.getAllByText("先推理状态").length).toBeGreaterThan(0);
  });
});
