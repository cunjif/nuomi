import { act, fireEvent, screen, waitFor } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { renderWithProviders } from "../../../test/helpers";
import { Toaster } from "../../../components/ui/Toaster";
import { TERMINAL_SESSIONS_SETTINGS_KEY, useUiStore } from "../../../lib/store/uiStore";
import { injectIpcCommands } from "../../../lib/ipc/client";
import { tdSeedFiles, testDoubleCommands } from "../../../lib/ipc/test-double";
import { RunEntryButtons } from "./RunEntryButtons";

function setActiveFile(path: string): void {
  useUiStore.setState({
    activeWorkspaceId: "ws-test",
    editorByWorkspace: {
      "ws-test": {
        openFiles: [path],
        activeFile: path,
        selectedPaths: [],
        lastSelectedPath: null,
        clipboardPaths: [],
        clipboardMode: null,
        dirtyPaths: {},
        crossRefs: {},
      },
    },
  });
}

describe("RunEntryButtons", () => {
  it("renders clickable run/build buttons when a runnable file is active", async () => {
    tdSeedFiles({ "main.py": "print('hi')" });
    setActiveFile("main.py");
    renderWithProviders(
      <>
        <RunEntryButtons />
        <Toaster />
      </>,
    );

    const runBtn = await screen.findByRole("button", { name: "运行代码" });
    await waitFor(() => expect(runBtn).not.toBeDisabled());
  });

  it("disables run button when no active file", async () => {
    useUiStore.setState({ activeWorkspaceId: null, editorByWorkspace: {} });
    renderWithProviders(
      <>
        <RunEntryButtons />
        <Toaster />
      </>,
    );

    const runBtn = await screen.findByRole("button", { name: "运行代码" });
    expect(runBtn).toBeDisabled();
  });

  it("disables run button for unsupported languages", async () => {
    tdSeedFiles({ "README.md": "# title" });
    setActiveFile("README.md");
    renderWithProviders(
      <>
        <RunEntryButtons />
        <Toaster />
      </>,
    );

    const runBtn = await screen.findByRole("button", { name: "运行代码" });
    await waitFor(() => expect(runBtn).toBeDisabled());
  });

  it("does not switch to terminal after the workspace changes while creation is pending", async () => {
    tdSeedFiles({ "main.py": "print('hi')" });
    setActiveFile("main.py");
    useUiStore.setState({
      activeArea: "workbench",
      terminalByWorkspace: {},
      terminalHydrated: false,
    });
    const base = testDoubleCommands();
    const deferred: {
      resolve: ((result: Awaited<ReturnType<typeof base.appSettingGet>>) => void) | null;
    } = { resolve: null };
    const pending = new Promise<Awaited<ReturnType<typeof base.appSettingGet>>>((resolve) => {
      deferred.resolve = resolve;
    });
    let hydrationCalls = 0;
    injectIpcCommands({
      ...base,
      appSettingGet: async (key: string) => {
        if (key === TERMINAL_SESSIONS_SETTINGS_KEY) {
          hydrationCalls += 1;
          return pending;
        }
        return base.appSettingGet(key);
      },
    });
    renderWithProviders(
      <>
        <RunEntryButtons />
        <Toaster />
      </>,
    );
    const runBtn = await screen.findByRole("button", { name: "运行代码" });
    await waitFor(() => expect(runBtn).not.toBeDisabled());

    fireEvent.click(runBtn);
    await waitFor(() => expect(hydrationCalls).toBe(1));
    act(() => {
      useUiStore.setState({ activeWorkspaceId: "ws-other" });
    });
    await act(async () => {
      deferred.resolve?.({ status: "ok", data: null });
      await new Promise((resolve) => setTimeout(resolve, 10));
    });
    expect(useUiStore.getState().activeArea).toBe("workbench");
  });
});
