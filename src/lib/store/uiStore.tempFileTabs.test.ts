import { describe, expect, it } from "vitest";
import { useUiStore } from "./uiStore";

function reset(): void {
  useUiStore.setState({
    tempFileTab: null,
    tempFileTabs: [],
    activeTempFile: null,
    activeWorkspaceId: null,
    editorByWorkspace: {},
  });
}

describe("uiStore tempFileTabs multi-tab", () => {
  it("opens multiple files as independent tabs and de-dups by absPath", () => {
    reset();
    const s = useUiStore.getState();
    s.openTempFileTab("C:\\a.txt", "a.txt", "content-a");
    s.openTempFileTab("C:\\b.txt", "b.txt", "content-b");
    // Re-open a.txt → focus, no new tab
    s.openTempFileTab("C:\\a.txt", "a.txt", "content-a");

    const state = useUiStore.getState();
    expect(state.tempFileTabs).toHaveLength(2);
    expect(state.activeTempFile).toBe("C:\\a.txt");
    expect(state.tempFileTabs[0]?.absPath).toBe("C:\\a.txt");
    expect(state.tempFileTabs[1]?.absPath).toBe("C:\\b.txt");
  });

  it("updates draft and sets dirty; clears dirty after save", () => {
    reset();
    const s = useUiStore.getState();
    s.openTempFileTab("C:\\a.txt", "a.txt", "original");
    s.updateTempFileDraft("C:\\a.txt", "edited");
    const mid = useUiStore.getState();
    expect(mid.tempFileTabs[0]?.draft).toBe("edited");
    expect(mid.tempFileTabs[0]?.dirty).toBe(true);
    // Save → content becomes draft, dirty cleared
    s.clearTempFileDirty("C:\\a.txt");
    const saved = useUiStore.getState();
    expect(saved.tempFileTabs[0]?.content).toBe("edited");
    expect(saved.tempFileTabs[0]?.dirty).toBe(false);
  });

  it("closing the active tab activates the neighbor", () => {
    reset();
    useUiStore.getState().openTempFileTab("C:\\a.txt", "a.txt", "a");
    useUiStore.getState().openTempFileTab("C:\\b.txt", "b.txt", "b");
    expect(useUiStore.getState().activeTempFile).toBe("C:\\b.txt");
    useUiStore.getState().closeTempFileTab("C:\\b.txt");
    const state = useUiStore.getState();
    expect(state.tempFileTabs).toHaveLength(1);
    expect(state.activeTempFile).toBe("C:\\a.txt");
  });

  it("stores an explicit language for virtual library documents", () => {
    reset();
    useUiStore
      .getState()
      .openTempFileTab("jdt://contents/List.class", "List.java", "class List {}", {
        readOnly: true,
        library: true,
        language: "java",
      });
    expect(useUiStore.getState().tempFileTabs[0]?.language).toBe("java");
  });

  it("replaces a library tab in place for nested navigation", () => {
    reset();
    const s = useUiStore.getState();
    s.openTempFileTab("jdt://a", "A.java", "class A {}", { readOnly: true, library: true, language: "java" });
    s.openTempFileTab("C:\\b.txt", "b.txt", "b");
    s.replaceTempFileTab("jdt://a", "jdt://b", "B.java", "class B {}", { language: "java" });
    const state = useUiStore.getState();
    // Same slot/order, new identity + content; the unrelated tab is untouched.
    expect(state.tempFileTabs.map((t) => t.absPath)).toEqual(["jdt://b", "C:\\b.txt"]);
    expect(state.tempFileTabs[0]).toMatchObject({
      name: "B.java",
      content: "class B {}",
      draft: "class B {}",
      dirty: false,
      readOnly: true,
      library: true,
      language: "java",
    });
    expect(state.activeTempFile).toBe("jdt://b");
  });

  it("switching to a workspace tab deactivates (but keeps) library tabs", () => {
    reset();
    useUiStore.setState({ activeWorkspaceId: "ws-a" });
    useUiStore.getState().openTempFileTab("jdt://a", "A.java", "class A {}", {
      readOnly: true,
      library: true,
      language: "java",
    });
    useUiStore.getState().setActiveFile("src/Main.java", "ws-a");
    const state = useUiStore.getState();
    expect(state.activeTempFile).toBeNull();
    expect(state.tempFileTab).toBeNull();
    expect(state.tempFileTabs).toHaveLength(1);
  });

  it("workspace switch destroys all temp tabs", () => {
    reset();
    useUiStore.getState().openTempFileTab("C:\\a.txt", "a.txt", "a");
    useUiStore.getState().openTempFileTab("C:\\b.txt", "b.txt", "b");
    useUiStore.getState().setActiveWorkspaceId("ws-new");
    const state = useUiStore.getState();
    expect(state.tempFileTabs).toHaveLength(0);
    expect(state.activeTempFile).toBeNull();
    expect(state.tempFileTab).toBeNull();
  });
});
