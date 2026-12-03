import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { registerActiveEditor } from "./editor-ext/indexer/workspace-index";
import { useUiStore } from "./store/uiStore";
import { bindJumpHistoryMouseNavigation } from "./jump-history-mouse";

let cleanup: (() => void) | null = null;
let revealed: number | null = null;

function mouse(type: string, button: number): MouseEvent {
  const event = new MouseEvent(type, { button, bubbles: true, cancelable: true });
  window.dispatchEvent(event);
  return event;
}

describe("jump-history-mouse — mouse back/forward side buttons", () => {
  beforeEach(() => {
    useUiStore.setState({
      jumpBackStack: [],
      jumpForwardStack: [],
      activeWorkspaceId: "ws-a",
    });
    revealed = null;
    registerActiveEditor(
      "a.ts",
      (line) => {
        revealed = line;
      },
      { find: () => {}, position: () => ({ line: 20, col: 1 }) },
    );
    cleanup = bindJumpHistoryMouseNavigation(window);
  });

  afterEach(() => {
    cleanup?.();
    cleanup = null;
    registerActiveEditor(null, () => {});
  });

  it("navigates back on the back side button", () => {
    useUiStore.setState({
      jumpBackStack: [{ workspaceId: "ws-a", path: "a.ts", line: 10, col: 1 }],
    });
    mouse("mouseup", 3);
    expect(revealed).toBe(9);
    expect(useUiStore.getState().jumpBackStack).toHaveLength(0);
    expect(useUiStore.getState().jumpForwardStack).toEqual([
      { workspaceId: "ws-a", path: "a.ts", line: 20, col: 1 },
    ]);
  });

  it("navigates forward on the forward side button", () => {
    useUiStore.setState({
      jumpForwardStack: [{ workspaceId: "ws-a", path: "a.ts", line: 5, col: 1 }],
    });
    mouse("mouseup", 4);
    expect(revealed).toBe(4);
    expect(useUiStore.getState().jumpForwardStack).toHaveLength(0);
  });

  it("collapses the mouseup + auxclick pair into one navigation", () => {
    useUiStore.setState({
      jumpBackStack: [
        { workspaceId: "ws-a", path: "a.ts", line: 10, col: 1 },
        { workspaceId: "ws-a", path: "a.ts", line: 30, col: 1 },
      ],
    });
    mouse("mouseup", 3);
    mouse("auxclick", 3);
    expect(useUiStore.getState().jumpBackStack).toEqual([
      { workspaceId: "ws-a", path: "a.ts", line: 10, col: 1 },
    ]);
  });

  it("suppresses the WebView history action on side-button mousedown", () => {
    expect(mouse("mousedown", 3).defaultPrevented).toBe(true);
    expect(mouse("mousedown", 4).defaultPrevented).toBe(true);
  });

  it("leaves primary clicks alone", () => {
    useUiStore.setState({
      jumpBackStack: [{ workspaceId: "ws-a", path: "a.ts", line: 10, col: 1 }],
    });
    const event = mouse("mouseup", 0);
    expect(event.defaultPrevented).toBe(false);
    expect(revealed).toBeNull();
    expect(useUiStore.getState().jumpBackStack).toHaveLength(1);
  });

  it("stops listening after cleanup", () => {
    useUiStore.setState({
      jumpBackStack: [{ workspaceId: "ws-a", path: "a.ts", line: 10, col: 1 }],
    });
    cleanup?.();
    cleanup = null;
    mouse("mouseup", 3);
    expect(revealed).toBeNull();
    expect(useUiStore.getState().jumpBackStack).toHaveLength(1);
  });
});
