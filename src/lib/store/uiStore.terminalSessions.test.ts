import { beforeEach, describe, expect, it, vi } from "vitest";
import { injectIpcCommands, ipc } from "../ipc/client";
import { testDoubleCommands } from "../ipc/test-double";
import "../../test/helpers";
import {
  TERMINAL_SESSIONS_SETTINGS_KEY,
  UNASSIGNED_DIR_KEY,
  useUiStore,
  type TerminalInstance,
} from "./uiStore";

const ws = "ws-session-test";

function term(over: Partial<TerminalInstance> = {}): TerminalInstance {
  return {
    id: "t1",
    title: "Terminal 1",
    createdAt: 1,
    dirId: "d1",
    cwd: "/ws/a",
    cwdSource: "workspace",
    ...over,
  };
}

beforeEach(() => {
  useUiStore.setState({ terminalByWorkspace: {}, terminalHydrated: false });
});

describe("uiStore — terminal directories", () => {
  it("groups terminals by directory and remembers the active tab per directory", () => {
    const s = useUiStore.getState();
    s.addTerminal(ws, term());
    s.addTerminal(ws, term({ id: "t2", dirId: "d2" }));
    s.addTerminal(ws, term({ id: "t3", dirId: "d2" }));

    const bucket = useUiStore.getState().terminalByWorkspace[ws]!;
    expect(bucket.activeDirId).toBe("d1");
    expect(bucket.activeTerminalByDir).toEqual({ d1: "t1", d2: "t3" });

    useUiStore.getState().setActiveTerminal(ws, "t2");
    expect(
      useUiStore.getState().terminalByWorkspace[ws]!.activeTerminalByDir.d2,
    ).toBe("t2");
  });

  it("falls back to a sibling when the active tab is closed", () => {
    const s = useUiStore.getState();
    s.addTerminal(ws, term({ id: "t1", dirId: "d1" }));
    s.addTerminal(ws, term({ id: "t2", dirId: "d1" }));
    s.setActiveTerminal(ws, "t1");
    s.removeTerminal(ws, "t1");

    const bucket = useUiStore.getState().terminalByWorkspace[ws]!;
    expect(bucket.terminals.map((t) => t.id)).toEqual(["t2"]);
    expect(bucket.activeTerminalByDir.d1).toBe("t2");
  });

  it("drops a directory's terminals and its active pointer", () => {
    const s = useUiStore.getState();
    s.addTerminal(ws, term({ id: "t1", dirId: "d1" }));
    s.addTerminal(ws, term({ id: "t2", dirId: "d2" }));
    s.setActiveTerminalDir(ws, "d1");
    s.removeTerminalsOfDir(ws, "d1");

    const bucket = useUiStore.getState().terminalByWorkspace[ws]!;
    expect(bucket.terminals.map((t) => t.id)).toEqual(["t2"]);
    expect(bucket.activeTerminalByDir.d1).toBeUndefined();
    expect(bucket.activeDirId).toBeNull();
  });

  it("keeps unassigned terminals under their own key", () => {
    const s = useUiStore.getState();
    s.addTerminal(ws, term({ id: "t1", dirId: null }));
    const bucket = useUiStore.getState().terminalByWorkspace[ws]!;
    expect(bucket.activeDirId).toBeNull();
    expect(bucket.activeTerminalByDir[UNASSIGNED_DIR_KEY]).toBe("t1");
  });
});

describe("uiStore — terminal session persistence", () => {
  it("persists without backendId or initialCommand", async () => {
    vi.useFakeTimers();
    try {
      useUiStore.getState().addTerminal(
        ws,
        term({ backendId: "pty-1", initialCommand: "npm run build" }),
      );
      await vi.runAllTimersAsync();

      const raw = await ipc.appSettingGet(TERMINAL_SESSIONS_SETTINGS_KEY);
      expect(raw).toBeTruthy();
      const parsed = JSON.parse(raw ?? "{}") as {
        workspaces: Record<string, { terminals: Array<Record<string, unknown>> }>;
      };
      const saved = parsed.workspaces[ws]!.terminals[0]!;
      expect(saved.backendId).toBeUndefined();
      expect(saved.initialCommand).toBeUndefined();
      expect(saved.dirId).toBe("d1");
      expect(saved.cwd).toBe("/ws/a");
    } finally {
      vi.useRealTimers();
    }
  });

  it("hydrates terminals as restored, without a PTY handle or command", async () => {
    const blob = JSON.stringify({
      version: 1,
      workspaces: {
        [ws]: {
          activeDirId: "d1",
          activeTerminalByDir: { d1: "t1" },
          terminals: [
            {
              id: "t1",
              title: "Terminal 1",
              createdAt: 1,
              dirId: "d1",
              cwd: "/ws/a",
              cwdSource: "workspace",
              backendId: "pty-1",
              initialCommand: "npm run build",
            },
          ],
        },
      },
    });
    await ipc.appSettingSet(TERMINAL_SESSIONS_SETTINGS_KEY, blob);
    await useUiStore.getState().hydrateTerminalSessions();

    const bucket = useUiStore.getState().terminalByWorkspace[ws]!;
    const restored = bucket.terminals[0]!;
    expect(restored.restored).toBe(true);
    expect(restored.backendId).toBeUndefined();
    expect(restored.initialCommand).toBeUndefined();
    expect(restored.dirId).toBe("d1");
    expect(bucket.activeDirId).toBe("d1");
    expect(bucket.activeTerminalByDir.d1).toBe("t1");
  });

  it("keeps in-memory buckets over the persisted blob (memory wins)", async () => {
    useUiStore.getState().addTerminal(ws, term({ id: "live" }));
    const blob = JSON.stringify({
      version: 1,
      workspaces: {
        [ws]: {
          activeDirId: "d1",
          activeTerminalByDir: { d1: "old" },
          terminals: [{ id: "old", title: "Old", createdAt: 1, dirId: "d1" }],
        },
      },
    });
    await ipc.appSettingSet(TERMINAL_SESSIONS_SETTINGS_KEY, blob);
    await useUiStore.getState().hydrateTerminalSessions();

    const bucket = useUiStore.getState().terminalByWorkspace[ws]!;
    expect(bucket.terminals.map((t) => t.id)).toEqual(["live"]);
  });

  it("ignores a corrupted blob", async () => {
    await ipc.appSettingSet(TERMINAL_SESSIONS_SETTINGS_KEY, "{not json");
    await useUiStore.getState().hydrateTerminalSessions();
    expect(useUiStore.getState().terminalByWorkspace[ws]).toBeUndefined();
  });

  it("defers persistence writes while hydration is still loading", async () => {
    vi.useFakeTimers();
    try {
      const base = testDoubleCommands();
      const deferred: {
        resolve: ((result: Awaited<ReturnType<typeof base.appSettingGet>>) => void) | null;
      } = { resolve: null };
      const pendingGet = new Promise<Awaited<ReturnType<typeof base.appSettingGet>>>((resolve) => {
        deferred.resolve = resolve;
      });
      let setCalls = 0;
      injectIpcCommands({
        ...base,
        appSettingGet: async (key) => (key === TERMINAL_SESSIONS_SETTINGS_KEY ? pendingGet : base.appSettingGet(key)),
        appSettingSet: async (key, value) => {
          if (key === TERMINAL_SESSIONS_SETTINGS_KEY) setCalls += 1;
          return base.appSettingSet(key, value);
        },
      });

      const hydration = useUiStore.getState().hydrateTerminalSessions();
      useUiStore.getState().addTerminal(ws, term({ id: "live" }));
      await vi.advanceTimersByTimeAsync(300);
      expect(setCalls).toBe(0);

      const blob = JSON.stringify({
        version: 1,
        workspaces: {
          [ws]: {
            activeDirId: "d1",
            activeTerminalByDir: { d1: "old" },
            terminals: [{ id: "old", title: "Old", createdAt: 1, dirId: "d1" }],
          },
        },
      });
      deferred.resolve?.({ status: "ok", data: blob });
      await hydration;
      await Promise.resolve();
      expect(setCalls).toBe(1);
    } finally {
      vi.useRealTimers();
    }
  });
});
