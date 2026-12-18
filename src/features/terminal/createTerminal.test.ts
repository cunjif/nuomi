import { beforeEach, describe, expect, it } from "vitest";
import "../../test/helpers";
import { injectIpcCommands } from "../../lib/ipc/client";
import { tdState, testDoubleCommands } from "../../lib/ipc/test-double";
import type { WorkDirectoryDto } from "../../lib/ipc/bindings.gen";
import {
  TERMINAL_SESSIONS_SETTINGS_KEY,
  useUiStore,
} from "../../lib/store/uiStore";
import { createAndAddTerminal } from "./createTerminal";

const ws = "ws-create-terminal";

function dir(id: string, name: string): WorkDirectoryDto {
  return {
    id,
    absPath: "C:/repo/" + name,
    displayName: name,
    mounted: true,
    available: true,
    addedAt: 1,
    isActive: false,
  };
}

beforeEach(() => {
  useUiStore.setState({
    activeWorkspaceId: ws,
    terminalByWorkspace: {},
    terminalHydrated: false,
  });
  tdState.workspaces.push({
    id: ws,
    rootPath: "C:/repo",
    colorTag: "ink-blue",
    createdAt: 1,
    isActive: true,
    directoryPresent: true,
    name: "repo",
    label: "repo",
    labelFull: "repo",
    isOpen: true,
    isFocused: true,
    directories: [dir("dir-a", "alpha"), dir("dir-b", "beta")],
  });
});

describe("createAndAddTerminal", () => {
  it("waits for in-flight hydration and binds to the hydrated active terminal directory", async () => {
    const base = testDoubleCommands();
    const persisted = JSON.stringify({
      version: 1,
      workspaces: {
        [ws]: {
          activeDirId: "dir-b",
          activeTerminalByDir: { "dir-b": "persisted-1" },
          terminals: [
            {
              id: "persisted-1",
              title: "Restored",
              createdAt: 1,
              dirId: "dir-b",
              cwd: "C:/repo/dir-b",
              cwdSource: "workspace",
            },
          ],
        },
      },
    });
    const deferred: {
      resolve: ((result: Awaited<ReturnType<typeof base.appSettingGet>>) => void) | null;
    } = { resolve: null };
    const hydrationResult = new Promise<Awaited<ReturnType<typeof base.appSettingGet>>>((resolve) => {
      deferred.resolve = resolve;
    });
    let hydrationCalls = 0;
    injectIpcCommands({
      ...base,
      appSettingGet: async (key: string) => {
        if (key === TERMINAL_SESSIONS_SETTINGS_KEY) {
          hydrationCalls += 1;
          return hydrationResult;
        }
        return base.appSettingGet(key);
      },
    });

    const firstHydration = useUiStore.getState().hydrateTerminalSessions();
    await Promise.resolve();
    expect(hydrationCalls).toBe(1);

    let created: Awaited<ReturnType<typeof createAndAddTerminal>> | null = null;
    const creation = createAndAddTerminal({ workspaceId: ws }).then((instance) => {
      created = instance;
      return instance;
    });
    await Promise.resolve();
    expect(created).toBeNull();
    expect(useUiStore.getState().terminalByWorkspace[ws]).toBeUndefined();

    deferred.resolve?.({ status: "ok", data: persisted });
    await firstHydration;
    const instance = await creation;
    expect(instance.dirId).toBe("dir-b");
    const bucket = useUiStore.getState().terminalByWorkspace[ws];
    expect(bucket?.terminals.map((t) => t.id)).toContain("persisted-1");
    expect(bucket?.terminals).toHaveLength(2);
  });
});
