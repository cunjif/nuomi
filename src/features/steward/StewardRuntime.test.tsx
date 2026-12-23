import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { describe, expect, it, vi } from "vitest";
import { injectIpcCommands } from "../../lib/ipc/client";
import { testDoubleCommands } from "../../lib/ipc/test-double";
import type {
  IpcError,
  Result,
  StewardReplyDto,
  StewardSessionDto,
} from "../../lib/ipc/bindings.gen";
import { emitTestEvent } from "../../lib/events/transport";
import { sessionChannel } from "../../lib/events/types";
import { StewardChat } from "./StewardChat";
import { StewardRuntime } from "./StewardRuntime";

const okResult = <T,>(data: T): Result<T, IpcError> => ({ status: "ok", data });
const session = (id: string): StewardSessionDto => ({
  id,
  stewardId: "steward",
  title: "管家会话",
  goal: null,
  createdAt: 1,
  updatedAt: 1,
});

function Harness({ showSteward }: { showSteward: boolean }) {
  return (
    <StewardRuntime>
      {showSteward ? <StewardChat /> : <div>另一个页面</div>}
    </StewardRuntime>
  );
}

describe("StewardRuntime — view switch persistence", () => {
  it("keeps streaming and allows the next send after switching views", async () => {
    let resolveSend: (r: Result<StewardReplyDto, IpcError>) => void = () => {};
    const ensure = vi.fn(async () => okResult(session("st-s1")));
    const send = vi.fn(
      () =>
        new Promise<Result<StewardReplyDto, IpcError>>((res) => {
          resolveSend = res;
        }),
    );
    injectIpcCommands({
      ...testDoubleCommands(),
      stewardEnsureSingletonSession: ensure,
      stewardSendMessage: send,
    });
    const qc = new QueryClient({
      defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
    });
    const renderHarness = (showSteward: boolean) => (
      <QueryClientProvider client={qc}>
        <Harness showSteward={showSteward} />
      </QueryClientProvider>
    );
    const view = render(renderHarness(true));
    await screen.findByPlaceholderText("向管家发送消息...");
    await waitFor(() => expect(ensure).toHaveBeenCalledTimes(1));

    const input = screen.getByPlaceholderText("向管家发送消息...");
    fireEvent.change(input, { target: { value: "第一句" } });
    fireEvent.click(screen.getByRole("button", { name: "发送" }));
    await waitFor(() => expect(send).toHaveBeenCalledWith("st-s1", "第一句", null));

    // Switch to another page while the turn is in flight: StewardChat unmounts,
    // but StewardRuntime stays mounted at app level.
    view.rerender(renderHarness(false));
    expect(screen.getByText("另一个页面")).toBeInTheDocument();

    act(() => {
      emitTestEvent(sessionChannel("st-s1"), {
        type: "steward.delta",
        sessionId: "st-s1",
        payload: { sessionId: "st-s1", text: "流式回复中", seq: 1 },
      });
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 20));
    });

    // Coming back mid-turn restores the live bubble and keeps sends locked.
    view.rerender(renderHarness(true));
    await screen.findByText("流式回复中");
    expect(screen.getByRole("button", { name: "发送" })).toBeDisabled();

    await act(async () => {
      resolveSend(okResult({ type: "text", content: "最终回复" }));
    });
    await screen.findByText("最终回复");
    await waitFor(() =>
      expect(screen.getByPlaceholderText("向管家发送消息...")).not.toBeDisabled(),
    );

    // Next message can be sent after returning to the steward page.
    const composer = screen.getByPlaceholderText("向管家发送消息...");
    fireEvent.change(composer, { target: { value: "第二句" } });
    expect(screen.getByRole("button", { name: "发送" })).not.toBeDisabled();
    fireEvent.click(screen.getByRole("button", { name: "发送" }));
    await waitFor(() => expect(send).toHaveBeenCalledWith("st-s1", "第二句", null));
  });
});
