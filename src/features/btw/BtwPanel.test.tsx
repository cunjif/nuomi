import { fireEvent, screen, waitFor } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { ipc } from "../../lib/ipc/client";
import { renderWithProviders } from "../../test/helpers";
import { BtwPanel } from "./BtwPanel";

const placeholder = () => screen.getByPlaceholderText(/想问什么|What do you want/);
const askButton = () => screen.getByRole("button", { name: /提问|Ask/ }) as HTMLButtonElement;

describe("BtwPanel", () => {
  it("asks the backend and renders the answer", async () => {
    const spy = vi.spyOn(ipc, "askSideQuestion").mockResolvedValue({
      id: "btw-1",
      sessionId: "s1",
      answer: "答案是 42",
      steps: 1,
      truncated: false,
      toolCalls: [],
      usage: null,
      cliSessionId: null,
    });

    renderWithProviders(<BtwPanel sessionId="s1" onClose={() => {}} />);
    fireEvent.change(placeholder(), { target: { value: "答案是什么" } });
    fireEvent.click(askButton());

    await waitFor(() => expect(screen.getByText("答案是 42")).toBeTruthy());
    expect(spy).toHaveBeenCalledWith("s1", "答案是什么", null, null);
  });

  it("auto-sends the initial /btw question and clears the input", async () => {
    const spy = vi.spyOn(ipc, "askSideQuestion").mockResolvedValue({
      id: "btw-2",
      sessionId: "s1",
      answer: "晴",
      steps: 1,
      truncated: false,
      toolCalls: [],
      usage: null,
      cliSessionId: null,
    });

    renderWithProviders(
      <BtwPanel sessionId="s1" initialQuestion="今天天气" onClose={() => {}} />,
    );

    await waitFor(() => expect(spy).toHaveBeenCalledWith("s1", "今天天气", null, null));
    expect((placeholder() as HTMLTextAreaElement).value).toBe("");
    await waitFor(() => expect(screen.getByText("晴")).toBeTruthy());
    // The asked question stays visible above the answer.
    expect(screen.getByText("今天天气")).toBeTruthy();
  });

  it("surfaces a backend failure without adding a chat bubble", async () => {
    vi.spyOn(ipc, "askSideQuestion").mockRejectedValue(new Error("旁问超时，请重试"));

    renderWithProviders(<BtwPanel sessionId="s1" onClose={() => {}} />);
    fireEvent.change(placeholder(), { target: { value: "还在吗" } });
    fireEvent.click(askButton());

    await waitFor(() => expect(screen.getByText(/旁问超时/)).toBeTruthy());
  });

  it("anchors the question at the clicked bubble", async () => {
    const spy = vi.spyOn(ipc, "askSideQuestion").mockResolvedValue({
      id: "btw-3",
      sessionId: "s1",
      answer: "因为上下文",
      steps: 1,
      truncated: false,
      toolCalls: [],
      usage: null,
      cliSessionId: null,
    });

    renderWithProviders(<BtwPanel sessionId="s1" contextSeq={7} onClose={() => {}} />);
    expect(screen.getByText(/基于该消息|uses this message/)).toBeTruthy();
    fireEvent.change(placeholder(), { target: { value: "这条为什么这样" } });
    fireEvent.click(askButton());

    await waitFor(() =>
      expect(spy).toHaveBeenCalledWith("s1", "这条为什么这样", null, 7),
    );
  });

  it("keeps the whole thread when asking again", async () => {
    const spy = vi
      .spyOn(ipc, "askSideQuestion")
      .mockResolvedValueOnce({
        id: "btw-4",
        sessionId: "s1",
        answer: "第一个答案",
        steps: 1,
        truncated: false,
        toolCalls: [],
        usage: null,
        cliSessionId: null,
      })
      .mockResolvedValueOnce({
        id: "btw-5",
        sessionId: "s1",
        answer: "第二个答案",
        steps: 1,
        truncated: false,
        toolCalls: [],
        usage: null,
        cliSessionId: null,
      });

    renderWithProviders(<BtwPanel sessionId="s1" onClose={() => {}} />);
    fireEvent.change(placeholder(), { target: { value: "第一问" } });
    fireEvent.click(askButton());
    await waitFor(() => expect(screen.getByText("第一个答案")).toBeTruthy());

    fireEvent.change(placeholder(), { target: { value: "第二问" } });
    fireEvent.click(askButton());
    await waitFor(() => expect(screen.getByText("第二个答案")).toBeTruthy());

    expect(spy).toHaveBeenCalledTimes(2);
    expect(screen.getByText("第一问")).toBeTruthy();
    expect(screen.getByText("第二问")).toBeTruthy();
    expect(screen.getByText("第一个答案")).toBeTruthy();
  });

  it("promotes and dispatches an answered exchange", async () => {
    vi.spyOn(ipc, "askSideQuestion").mockResolvedValue({
      id: "btw-6",
      sessionId: "s1",
      answer: "正式答案",
      steps: 1,
      truncated: false,
      toolCalls: [],
      usage: null,
      cliSessionId: null,
    });
    const onPromote = vi.fn().mockResolvedValue(undefined);
    const onDispatchTask = vi.fn().mockResolvedValue(undefined);

    renderWithProviders(
      <BtwPanel
        sessionId="s1"
        onPromote={onPromote}
        onDispatchTask={onDispatchTask}
        onClose={() => {}}
      />,
    );
    fireEvent.change(placeholder(), { target: { value: "问一句" } });
    fireEvent.click(askButton());
    await waitFor(() => expect(screen.getByText("正式答案")).toBeTruthy());

    fireEvent.click(screen.getByRole("button", { name: /转为正式消息/ }));
    await waitFor(() =>
      expect(onPromote).toHaveBeenCalledWith({ question: "问一句", answer: "正式答案" }),
    );

    fireEvent.click(screen.getByRole("button", { name: /派为后台任务/ }));
    await waitFor(() =>
      expect(onDispatchTask).toHaveBeenCalledWith({ question: "问一句", answer: "正式答案" }),
    );
  });

  it("shows the anchored bubble text above the input", () => {
    renderWithProviders(
      <BtwPanel
        sessionId="s1"
        contextSeq={7}
        contextText="被选中的那条消息"
        onClose={() => {}}
      />,
    );
    expect(screen.getByText("基于这条消息")).toBeTruthy();
    expect(screen.getByText("被选中的那条消息")).toBeTruthy();
  });

  it("requires an explicit member when the group has more than one", () => {
    renderWithProviders(
      <BtwPanel
        sessionId="s1"
        members={[
          { id: "r1", name: "架构师" },
          { id: "r2", name: "实现者" },
        ]}
        onClose={() => {}}
      />,
    );
    fireEvent.change(placeholder(), { target: { value: "谁来答？" } });
    expect(askButton().disabled).toBe(true);

    fireEvent.change(screen.getByRole("combobox"), { target: { value: "r2" } });
    expect(askButton().disabled).toBe(false);
  });
});
