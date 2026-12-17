import { beforeEach, describe, expect, it } from "vitest";
import "../../test/helpers";
import { useUiStore } from "../../lib/store/uiStore";
import { seedConversation, seedRole, tdState } from "../../lib/ipc/test-double-state";
import type { EditorSelectionContext } from "./types";
import {
  createRoleConversationAndQueue,
  findBoundConversations,
  listSelectableRoles,
  queueToExistingConversation,
  queueToSteward,
  resolveSelectionTargetContext,
} from "./selectionActions";

function seedWorkspace(id: string, dirId: string): void {
  tdState.workspaces.push({
    id,
    rootPath: "/repo",
    colorTag: "blue",
    createdAt: 1,
    isActive: true,
    directoryPresent: true,
    name: "nuomi",
    label: "nuomi",
    labelFull: "nuomi",
    isOpen: true,
    isFocused: true,
    directories: [
      {
        id: dirId,
        absPath: "/repo/nuomi",
        displayName: "nuomi",
        mounted: true,
        addedAt: 1,
        available: true,
        isActive: true,
      },
    ],
  });
  tdState.activeDirectoryId = dirId;
}

const selection: EditorSelectionContext = {
  text: "const x = 1;",
  filePath: "src/demo.ts",
  language: "typescript",
  startLine: 3,
  endLine: 4,
  surface: "monaco",
  rect: { top: 10, left: 20, right: 120, bottom: 34, width: 100, height: 24 },
};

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

describe("selectionActions", () => {
  it("resolves the focused work directory and finds bound conversations", async () => {
    seedWorkspace("ws-1", "dir-1");
    seedRole({ id: "role-a", name: "前端工程师", providerId: "p1" });
    seedRole({ id: "role_editor_qa_main", name: "Editor QA: Main", providerId: "p1" });
    seedConversation({
      id: "conv-old",
      title: "旧会话",
      workspaceId: "ws-1",
      updatedAt: 100,
      participantAgents: [{ kind: "role", id: "role-a", name: "前端工程师" }],
    });
    tdState.sessionDirectories["conv-old"] = "dir-1";
    seedConversation({
      id: "conv-new",
      title: "新会话",
      workspaceId: "ws-1",
      updatedAt: 200,
      participantAgents: [{ kind: "role", id: "role-a", name: "前端工程师" }],
    });
    tdState.sessionDirectories["conv-new"] = "dir-1";
    seedConversation({
      id: "conv-other-dir",
      title: "其他目录",
      workspaceId: "ws-1",
      updatedAt: 300,
      participantAgents: [{ kind: "role", id: "role-a", name: "前端工程师" }],
    });
    tdState.sessionDirectories["conv-other-dir"] = "dir-2";
    seedConversation({
      id: "conv-hidden",
      title: "隐藏角色会话",
      workspaceId: "ws-1",
      updatedAt: 400,
      participantAgents: [{ kind: "role", id: "role_editor_qa_main", name: "Editor QA: Main" }],
    });
    tdState.sessionDirectories["conv-hidden"] = "dir-1";

    const ctx = await resolveSelectionTargetContext("fallback");
    expect(ctx).toEqual({ workspaceId: "ws-1", workDirectoryId: "dir-1", workDirectoryName: "nuomi" });

    const found = await findBoundConversations(ctx);
    expect(found.map((c) => c.id)).toEqual(["conv-new", "conv-old"]);
    expect(found[0]?.roleNames).toBe("前端工程师");

    const roles = await listSelectableRoles();
    expect(roles.map((r) => r.id)).toEqual(["role-a"]);
  });

  it("queues a selection message into existing/new role chats and steward", async () => {
    seedWorkspace("ws-1", "dir-1");
    seedRole({ id: "role-a", name: "前端工程师", providerId: "p1" });
    seedConversation({ id: "conv-1", title: "已有会话", workspaceId: "ws-1" });

    queueToExistingConversation("conv-1", selection);
    let store = useUiStore.getState();
    expect(store.pendingSessionSend).toEqual({
      sessionId: "conv-1",
      text: "[文件: src/demo.ts (L3-L4)]\n```typescript\nconst x = 1;\n```",
    });
    expect(store.selectedSessionId).toBe("conv-1");
    expect(store.view).toBe("chat");

    const ctx = await resolveSelectionTargetContext("ws-1");
    const [role] = await listSelectableRoles();
    expect(role).toBeDefined();
    if (role === undefined) return;
    const created = await createRoleConversationAndQueue(role, ctx, selection);
    store = useUiStore.getState();
    expect(store.selectedSessionId).toBe(created.id);
    expect(store.pendingSessionSend?.sessionId).toBe(created.id);
    expect(tdState.sessionDirectories[created.id]).toBe("dir-1");
    expect(tdState.sessions.find((s) => s.id === created.id)?.participantAgents[0]?.id).toBe("role-a");

    queueToSteward(selection);
    store = useUiStore.getState();
    expect(store.view).toBe("steward");
    expect(store.pendingStewardSend).toContain("[文件: src/demo.ts (L3-L4)]");
  });
});
