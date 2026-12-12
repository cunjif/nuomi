import { describe, expect, it } from "vitest";
import type { WorkspaceEntryDto, WorkDirectoryDto } from "../../lib/ipc/bindings.gen";
import { UNASSIGNED_DIR_KEY, type TerminalInstance } from "../../lib/store/uiStore";
import {
  activeTerminalOfDir,
  countByDir,
  defaultDirId,
  dirsOfWorkspace,
  resolveDirTarget,
  terminalsOfDir,
} from "./terminalDirs";

function dir(over: Partial<WorkDirectoryDto> = {}): WorkDirectoryDto {
  return {
    id: "d1",
    absPath: "/ws/a",
    displayName: "a",
    mounted: true,
    addedAt: 1,
    available: true,
    isActive: false,
    ...over,
  };
}

function open(directories: WorkDirectoryDto[] | null): WorkspaceEntryDto {
  return {
    id: "ws",
    rootPath: "/ws",
    colorTag: "accent",
    createdAt: 1,
    isActive: true,
    directoryPresent: true,
    directories,
  };
}

function term(over: Partial<TerminalInstance> = {}): TerminalInstance {
  return { id: "t1", title: "Terminal 1", createdAt: 1, dirId: "d1", ...over };
}

describe("dirsOfWorkspace", () => {
  it("returns every directory, including unmounted and stale rows", () => {
    const rows = [dir(), dir({ id: "d2", mounted: false }), dir({ id: "d3", available: false })];
    expect(dirsOfWorkspace(open(rows))).toHaveLength(3);
    expect(dirsOfWorkspace(null)).toEqual([]);
    expect(dirsOfWorkspace(open(null))).toEqual([]);
  });
});

describe("terminalsOfDir", () => {
  it("groups by dirId and keeps the unassigned bucket separate", () => {
    const all = [term(), term({ id: "t2", dirId: "d2" }), term({ id: "t3", dirId: null })];
    expect(terminalsOfDir(all, "d1").map((t) => t.id)).toEqual(["t1"]);
    expect(terminalsOfDir(all, "d2").map((t) => t.id)).toEqual(["t2"]);
    expect(terminalsOfDir(all, null).map((t) => t.id)).toEqual(["t3"]);
    expect(terminalsOfDir(all, UNASSIGNED_DIR_KEY).map((t) => t.id)).toEqual(["t3"]);
  });
});

describe("countByDir", () => {
  it("counts per directory key", () => {
    const all = [term(), term({ id: "t2" }), term({ id: "t3", dirId: null })];
    expect(countByDir(all)).toEqual({ d1: 2, [UNASSIGNED_DIR_KEY]: 1 });
  });
});

describe("defaultDirId", () => {
  it("prefers the focused directory", () => {
    expect(defaultDirId(open([dir({ id: "d1" }), dir({ id: "d2", isActive: true })]))).toBe("d2");
  });

  it("falls back to the first mounted+available directory", () => {
    expect(
      defaultDirId(open([dir({ id: "d1", mounted: false }), dir({ id: "d2" })])),
    ).toBe("d2");
  });

  it("returns null when the workspace has no directories", () => {
    expect(defaultDirId(open([]))).toBeNull();
    expect(defaultDirId(null)).toBeNull();
  });
});

describe("resolveDirTarget", () => {
  it("binds an available directory to its absolute path", () => {
    expect(resolveDirTarget(open([dir()]), "d1")).toEqual({ dirId: "d1", cwd: "/ws/a" });
  });

  it("degrades to unassigned for missing or stale directories", () => {
    expect(resolveDirTarget(open([dir()]), "missing")).toEqual({ dirId: null, cwd: null });
    expect(resolveDirTarget(open([dir({ available: false })]), "d1")).toEqual({
      dirId: null,
      cwd: null,
    });
    expect(resolveDirTarget(open([dir()]), null)).toEqual({ dirId: null, cwd: null });
    expect(resolveDirTarget(open([dir()]), UNASSIGNED_DIR_KEY)).toEqual({
      dirId: null,
      cwd: null,
    });
  });
});

describe("activeTerminalOfDir", () => {
  it("returns the remembered tab, else the last one", () => {
    const all = [term(), term({ id: "t2" })];
    expect(activeTerminalOfDir(all, { d1: "t1" }, "d1")?.id).toBe("t1");
    expect(activeTerminalOfDir(all, {}, "d1")?.id).toBe("t2");
    expect(activeTerminalOfDir(all, { d1: "gone" }, "d1")?.id).toBe("t2");
    expect(activeTerminalOfDir(all, { d1: "t1" }, "d2")).toBeNull();
  });
});
