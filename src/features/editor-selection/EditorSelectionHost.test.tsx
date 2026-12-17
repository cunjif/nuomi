import { useRef, type ReactElement } from "react";
import { fireEvent, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import "../../test/helpers";
import { useUiStore } from "../../lib/store/uiStore";
import {
  seedConversation,
  seedRole,
  tdState,
} from "../../lib/ipc/test-double-state";
import { renderWithProviders } from "../../test/helpers";
import { EditorSelectionHost } from "./EditorSelectionHost";

function Harness(): ReactElement {
  const ref = useRef<HTMLDivElement | null>(null);
  return (
    <div ref={ref} style={{ width: 800, height: 600 }}>
      <EditorSelectionHost workspaceId="ws-1" editorColumnRef={ref}>
        <div
          data-editor-selection-surface="preview"
          data-selection-file="README.md"
          data-selection-language="markdown"
        >
          <p id="sel-target">hello selection text</p>
        </div>
        <div className="monaco-editor">
          <textarea id="monaco-input" aria-label="monaco input" />
        </div>
      </EditorSelectionHost>
    </div>
  );
}

function selectParagraph(): void {
  const p = document.getElementById("sel-target");
  if (p === null) throw new Error("missing selection target");
  const range = document.createRange();
  range.selectNodeContents(p);
  const sel = window.getSelection();
  if (sel === null) throw new Error("missing selection");
  sel.removeAllRanges();
  sel.addRange(range);
}

function mockRangeRect(): void {
  const rect = {
    top: 120,
    left: 150,
    right: 320,
    bottom: 140,
    width: 170,
    height: 20,
    x: 150,
    y: 120,
    toJSON: () => ({}),
  } as DOMRect;
  Object.defineProperty(Range.prototype, "getClientRects", {
    configurable: true,
    value: () => ({ length: 1, item: () => rect, 0: rect }) as unknown as DOMRectList,
  });
  Object.defineProperty(Range.prototype, "getBoundingClientRect", {
    configurable: true,
    value: () => rect,
  });
}

function seedWorkspace(): void {
  tdState.workspaces.push({
    id: "ws-1",
    rootPath: "/repo",
    colorTag: "blue",
    createdAt: 1,
    isActive: true,
    directoryPresent: true,
    directories: [
      {
        id: "dir-1",
        absPath: "/repo/nuomi",
        displayName: "nuomi",
        mounted: true,
        addedAt: 1,
        available: true,
        isActive: true,
      },
    ],
  });
  tdState.activeDirectoryId = "dir-1";
}

afterEach(() => {
  vi.restoreAllMocks();
});

beforeEach(() => {
  useUiStore.setState({
    view: "chat",
    activeArea: "chat",
    selectedSessionId: null,
    openSessionIds: [],
    pendingSessionSend: null,
    pendingStewardSend: null,
  });
});

describe("EditorSelectionHost", () => {
  it("shows the selection bar for a DOM selection and opens the Q&A panel", async () => {
    mockRangeRect();
    renderWithProviders(<Harness />);
    selectParagraph();
    document.dispatchEvent(new Event("selectionchange"));
    const ask = await screen.findByRole("button", { name: /^(问答|Ask)$/ });
    fireEvent.click(ask);
    await waitFor(() => {
      expect(screen.getByRole("dialog", { name: /编辑问答|Editor Q&A/ })).toBeTruthy();
    });
  });

  it("sends a selection to the single bound RoleAgent conversation and jumps", async () => {
    mockRangeRect();
    seedWorkspace();
    seedRole({ id: "role-a", name: "前端工程师", providerId: "p1" });
    seedConversation({
      id: "conv-1",
      title: "修复选区定位问题",
      workspaceId: "ws-1",
      participantAgents: [{ kind: "role", id: "role-a", name: "前端工程师" }],
    });
    tdState.sessionDirectories["conv-1"] = "dir-1";
    renderWithProviders(<Harness />);
    selectParagraph();
    document.dispatchEvent(new Event("selectionchange"));
    const sendRole = await screen.findByRole("button", { name: /^(发送给角色|Send to role)$/ });
    fireEvent.click(sendRole);
    await waitFor(() => {
      expect(useUiStore.getState().selectedSessionId).toBe("conv-1");
    });
    const pending = useUiStore.getState().pendingSessionSend;
    expect(pending?.sessionId).toBe("conv-1");
    expect(pending?.text.startsWith("[文件: README.md]")).toBe(true);
    expect(useUiStore.getState().view).toBe("chat");
  });

  it("supports Tab focus and Esc dismiss while focus is in an editor textarea", async () => {
    mockRangeRect();
    renderWithProviders(<Harness />);
    selectParagraph();
    document.dispatchEvent(new Event("selectionchange"));
    const ask = await screen.findByRole("button", { name: /^(问答|Ask)$/ });
    const monacoInput = document.getElementById("monaco-input") as HTMLTextAreaElement;

    monacoInput.focus();
    fireEvent.keyDown(monacoInput, { key: "Tab" });
    expect(document.activeElement).toBe(ask);

    monacoInput.focus();
    fireEvent.keyDown(monacoInput, { key: "Escape" });
    await waitFor(() => {
      expect(screen.queryByRole("button", { name: /^(问答|Ask)$/ })).toBeNull();
    });
  });
});
