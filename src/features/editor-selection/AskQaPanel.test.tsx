import { act, fireEvent, screen, waitFor } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { ipc } from "../../lib/ipc/client";
import { toast } from "../../lib/store/toastStore";
import { seedRole } from "../../lib/ipc/test-double-state";
import { renderWithProviders } from "../../test/helpers";
import { AskQaPanel } from "./AskQaPanel";
import type { EditorSelectionContext } from "./types";

const context: EditorSelectionContext = {
  text: "const x = 1;",
  filePath: "src/demo.ts",
  language: "typescript",
  startLine: 3,
  endLine: 4,
  surface: "monaco",
  rect: { top: 100, left: 200, right: 320, bottom: 124, width: 120, height: 24 },
};

function input(): HTMLTextAreaElement {
  return screen.getByRole("textbox", { name: /向编辑问答提问|Ask Editor Q&A/ }) as HTMLTextAreaElement;
}

describe("AskQaPanel", () => {
  it("shows the unconfigured state and disables input when no QA role is bound", async () => {
    renderWithProviders(
      <AskQaPanel
        workspaceId="ws-1"
        context={context}
        editorColumnRef={{ current: null }}
        onClose={() => {}}
      />,
    );
    await waitFor(() => {
      expect(screen.getByText(/尚未配置编辑问答 Agent|Editor Q&A Agent not configured/)).toBeTruthy();
    });
    expect(input().disabled).toBe(true);
  });

  it("sends with recall off by default, keeps thread history, and turns recall on explicitly", async () => {
    seedRole({ id: "role_editor_qa_main", name: "Editor QA: Main", providerId: "p1" });
    const spy = vi.spyOn(ipc, "askEditorQuestion");
    renderWithProviders(
      <AskQaPanel
        workspaceId="ws-1"
        context={context}
        editorColumnRef={{ current: null }}
        onClose={() => {}}
      />,
    );
    await waitFor(() => expect(input().disabled).toBe(false));

    fireEvent.change(input(), { target: { value: "解释这段代码" } });
    fireEvent.click(screen.getByRole("button", { name: /^发送$|^Send$/ }));
    await waitFor(() => {
      expect(screen.getByText(/编辑问答：解释这段代码/)).toBeTruthy();
    });
    expect(spy).toHaveBeenCalledTimes(1);
    expect(spy.mock.calls[0]?.[0].explicitRecall).toBe(false);
    expect(spy.mock.calls[0]?.[0].history).toEqual([]);

    const toggle = screen.getByRole("button", { name: /引用历史问答|Recall prior Q&A/ });
    fireEvent.click(toggle);
    fireEvent.change(input(), { target: { value: "它和上下文如何配合？" } });
    fireEvent.click(screen.getByRole("button", { name: /^发送$|^Send$/ }));
    await waitFor(() => expect(spy).toHaveBeenCalledTimes(2));
    const second = spy.mock.calls[1]?.[0];
    expect(second?.explicitRecall).toBe(true);
    expect(second?.history).toHaveLength(2);
    expect(second?.history[0]).toEqual({ role: "user", content: "解释这段代码" });
    await waitFor(() => {
      expect(screen.getByText(/已检索编辑问答记忆|Recalled \d+ editor Q&A memories/)).toBeTruthy();
    });
  });

  it("guards same-tick double sends and treats close-cancel as a user stop", async () => {
    seedRole({ id: "role_editor_qa_main", name: "Editor QA: Main", providerId: "p1" });
    let rejectAsk: (error: Error) => void = () => {};
    const askSpy = vi.spyOn(ipc, "askEditorQuestion").mockImplementation(
      () =>
        new Promise((_, reject) => {
          rejectAsk = reject;
        }),
    );
    const cancelSpy = vi.spyOn(ipc, "cancelEditorQuestion").mockResolvedValue(true);
    const errorSpy = vi.spyOn(toast, "error");
    const onClose = vi.fn();
    renderWithProviders(
      <AskQaPanel
        workspaceId="ws-1"
        context={context}
        editorColumnRef={{ current: null }}
        onClose={onClose}
      />,
    );
    await waitFor(() => expect(input().disabled).toBe(false));

    const suggestion = screen.getByRole("button", { name: /解释这段代码|Explain this code/ });
    act(() => {
      suggestion.click();
      suggestion.click();
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 20));
    });
    expect(askSpy).toHaveBeenCalledTimes(1);

    fireEvent.click(screen.getByRole("button", { name: /关闭编辑问答|Close Editor Q&A/ }));
    expect(cancelSpy).toHaveBeenCalledTimes(1);
    expect(onClose).toHaveBeenCalledTimes(1);

    await act(async () => {
      rejectAsk(new Error("editor Q&A cancelled"));
      await new Promise((resolve) => setTimeout(resolve, 20));
    });
    expect(errorSpy).not.toHaveBeenCalled();
  });
});
