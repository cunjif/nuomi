/**
 * In-memory command implementations for the IPC test double
 * (ipc-contract rule: tests never touch the real Tauri runtime). Types are
 * imported from the generated bindings so drift fails typecheck.
 */
import type {
  AgentDetailDto,
  AgentProfileInput,
  AppStateSnapshotDto,
  AsrModelDto,
  ConfigChangeResultDto,
  ConfigProposalDto,
  ConfigTargetInput,
  CleanseReportDto,
  CleanseRulesInput,
  CleanseScopeInput,
  DevRoleBindingInput,
  DevTeamDto,
  EvolutionDataPoolDto,
  EvolutionTaskDto,
  EditorQaRequestDto,
  EvolutionCycleDto,
  EvolutionArtifactDto,
  CycleDetailDto,
  GateDecisionDto,
  ResolveOutcomeDto,
  StewardEventDto,
  ContextInjectionDto,
  ContextInjectionInput,
  ConversationDto,
  ConversationUpdateInput,
  CrossSearchOutcomeDto,
  DiffResultDto,
  FileReferenceDto,
  IpcError,
  IdleProposalSettingsInput,
  InjectableRuleDto,
  InjectableSessionDto,
  IntegrationDto,
  IntegrationInput,
  IsolationViolationDto,
  JsonValue,
  LayoutSnapshotDto,
  McpServerDto,
  McpServerInput,
  McpToolDto,
  OrphanSessionDto,
  PluginInfoDto,
  PluginListResultDto,
  ProviderInput,
  RecentWorkspaceDto,
  RemoveDirectoryResultDto,
  RemoveWorkspaceResult,
  Result,
  RoleDto,
  RoleInput,
  RunDto,
  ScheduleDto,
  RunningTaskSummaryDto,
  ScheduleInput,
  StewardSessionDto,
  StewardMessageDto,
  StewardAttachmentDto,
  StewardContextUsageDto,
  StewardPromptOptimizeResultDto,
  ContextUsageDto,
  PromptOptimizeResultDto,
  StewardSettingsDto,
  TaskDto,
  TeamDto,
  TeamInput,
  TeamPlanDto,
  WorkDirectoryDto,
  WorkspaceEntryDto,
  LspHoverDto,
  LspNavLocationsDto,
  LspNavDocSymbolsDto,
  LspNavWsSymbolsDto,
  LspRefStreamMessageDto,
  LspPluginSummaryDto,
  LspCallHierarchyItemDto,
  LspIncomingCallDto,
  LspOutgoingCallDto,
  LspVirtualOpenDto,
} from "./bindings.gen";
import type { commands as Commands } from "./bindings.gen";
import { listDir, nextId, tdState } from "./test-double-state";

type CommandSet = typeof Commands;

/** Preset role names mirrored from the backend catalog (deterministic double). */
const PRESET_ROLE_NAMES = [
  "Coder",
  "Code Reviewer",
  "Planner",
  "Docs Writer",
  "Test Engineer",
  "Data Analyst",
  "Translator",
  "Ops Rescuer",
  "Researcher",
  "Creative Writer",
  "Role Director",
] as const;

export const ok = <T>(data: T): Result<T, never> => ({ status: "ok", data });
const err = (code: string, message: string): Result<never, { generic: { code: string; message: string } }> => ({
  status: "error",
  error: { generic: { code, message } },
});
const errWithDetails = (code: string, message: string, details: JsonValue): Result<never, IpcError> => ({
  status: "error",
  error: { generic: { code, message, details } },
});

/**
 * Mirrors the backend resolver chain onto the DTO: the slotted directory
 * when still mounted+available, else the first mounted+available one
 * (added_at order). Marks `isActive` on every directory of `ws`.
 */
/** Active runs of one workspace as RunningTaskSummaryDto[] — mirrors the
 * backend close preview (tasks joined to runs, active statuses only). */
function activeRunSummaries(workspaceId: string): RunningTaskSummaryDto[] {
  const taskIds = new Set(
    tdState.tasks.filter((t) => t.workspaceId === workspaceId).map((t) => t.id),
  );
  const titleOf = new Map(
    tdState.tasks.filter((t) => t.workspaceId === workspaceId).map((t) => [t.id, t.title] as const),
  );
  return tdState.runs
    .filter(
      (r) =>
        taskIds.has(r.taskId) &&
        (r.status === "running" || r.status === "queued" || r.status === "awaiting_approval"),
    )
    .map((r) => ({
      runId: r.id,
      taskTitle: titleOf.get(r.taskId) ?? r.taskId,
      status: r.status,
    }));
}

function markActiveDirectories(ws: WorkspaceEntryDto): WorkspaceEntryDto {
  const dirs = ws.directories ?? [];
  const mounted = dirs.filter((d) => d.mounted && d.available);
  const active =
    tdState.activeDirectoryId && mounted.some((d) => d.id === tdState.activeDirectoryId)
      ? tdState.activeDirectoryId
      : (mounted[0]?.id ?? null);
  const marked = dirs.map((d) => ({ ...d, isActive: d.id === active }));
  // Keep tdState rows in sync for direct assertions, but return a fresh
  // object: real commands build a new DTO per call, and React Query skips
  // re-renders when a queryFn returns the same reference.
  ws.directories = marked;
  return { ...ws, directories: marked };
}

/** Preset member roles every auto-formed team binds (deterministic). */
const AUTO_FORM_ROLE_IDS = ["role-auto-planner", "role-auto-worker"] as const;

/** Fixed plan copy for the preview double (打磨③b: deterministic dry-run). */
const PREVIEW_RATIONALE = "规划器选择一个 CLI 规划成员与既有 worker Role 组成群聊团队";

/** Deterministic slug: keep letters/digits (CJK included), collapse the rest to `-`. */
const slug = (text: string): string =>
  text
    .toLowerCase()
    .replace(/[^\p{L}\p{N}]+/gu, "-")
    .replace(/^-+|-+$/g, "");

/** Webhook URLs are write-only: DTOs carry protocol+host+last-4 chars only (SPEC D5). */
function maskWebhookUrl(raw: string): string {
  const tail = raw.slice(-4);
  try {
    return `${new URL(raw).origin}/***${tail}`;
  } catch {
    return `***${tail}`;
  }
}

/** Only absolute http(s) URLs are valid webhook endpoints. */
function isValidWebhookUrl(raw: string): boolean {
  try {
    const url = new URL(raw);
    return url.protocol === "http:" || url.protocol === "https:";
  } catch {
    return false;
  }
}

export function testDoubleCommands(): CommandSet {
  const cmds: CommandSet = {
    async createSession() {
      const now = Date.now();
      const s: ConversationDto = {
        id: nextId("s"),
        title: `Session ${tdState.sessions.length + 1}`,
        kind: "chat",
        teamId: null,
        taskId: null,
        scheduleId: null,
        createdAt: now,
        updatedAt: now,
        goal: null,
        mainAgentId: null,
        routeMode: null,
        whiteboardRouteMode: null,
        participantAgents: [],
        todoList: [],
        workspaceId: "__migrated__",
      };
      tdState.sessions.unshift(s);
      return ok(s);
    },
    async listSessions() {
      // Steward sessions never surface in IM session listings (repo layer
      // NOT EXISTS anti-join on steward_sessions — mirrored here).
      return ok(tdState.sessions.filter((s) => !tdState.stewardSessionIds.has(s.id)));
    },
    async resumeSession(sessionId) {
      return tdState.sessions.some((s) => s.id === sessionId)
        ? ok(null)
        : err("store.not_found", `session#${sessionId} not found`);
    },
    async listEvents(sessionId, afterSeq) {
      const all = tdState.events.get(sessionId) ?? [];
      return ok(all.filter((e) => e.seq > afterSeq));
    },
    async rollbackSessionEvents(_sessionId, _toSeq) {
      return ok({ rolledBackCount: 0, containsToolCalls: false });
    },
    async listRollbackPoints(sessionId) {
      const all = tdState.events.get(sessionId) ?? [];
      return ok(
        all
          .filter((e) => {
            if (e.kind !== "message" || e.payload === null || typeof e.payload !== "object" || Array.isArray(e.payload)) return false;
            return (e.payload as Record<string, unknown>)["role"] === "user";
          })
          .map((e) => {
            const payload = e.payload as Record<string, unknown>;
            return {
              seq: e.seq,
              contentPreview: String(payload["content"] ?? "").slice(0, 80),
            };
          }),
      );
    },
    async submitTask(sessionId, input, _quotedEventSeq) {
      const events = tdState.events.get(sessionId) ?? [];
      const seq = (events.at(-1)?.seq ?? 0) + 1;
      events.push({ seq, kind: "message", payload: { role: "user", content: input }, createdAt: Date.now() });
      tdState.events.set(sessionId, events);
      return ok({ finalText: "", steps: 0, truncated: false, sessionId, suspended: false, suspendHandle: null });
    },
    async askSideQuestion(sessionId, question, _memberRoleId, _contextSeq) {
      return ok({
        id: nextId("btw"),
        sessionId,
        answer: `旁问：${question}`,
        steps: 1,
        truncated: false,
        toolCalls: [],
        usage: null,
        cliSessionId: null,
      });
    },
    async askEditorQuestion(request: EditorQaRequestDto) {
      return ok({
        answer: `编辑问答：${request.question}`,
        recalled: request.explicitRecall ? 1 : 0,
        memorySaved: true,
      });
    },
    async cancelEditorQuestion(_requestId) {
      return ok(true);
    },
    async steerSession(_sessionId, _text, _expectedTurnId) {
      return ok({ disposition: "queued", reason: "no_active_turn", turnId: null });
    },
    async enqueueMessage(_sessionId, input) {
      return ok({ id: nextId("q"), text: input, seq: 1, createdAt: Date.now() });
    },
    async listMessageQueue(_sessionId) {
      return ok([]);
    },
    async cancelMessageQueueItem(_id) {
      return ok(null);
    },
    async clearMessageQueue(_sessionId) {
      return ok(0);
    },
    async createTask(title, description) {
      const t: TaskDto = {
        id: nextId("t"),
        sessionId: null,
        title,
        description,
        status: "backlog",
        createdAt: Date.now(),
        updatedAt: Date.now(),
        workspaceId: "__migrated__",
        workspaceLabel: null,
        source: "manual",
        assigneeTeamId: null,
        createdBy: null,
      };
      tdState.tasks.unshift(t);
      return ok(t);
    },
    async listTasks(status, _workspaceId: string | null) {
      return ok(tdState.tasks.filter((t) => status === null || t.status === status));
    },
    async updateTaskStatus(taskId, status) {
      const t = tdState.tasks.find((x) => x.id === taskId);
      if (!t) return err("store.not_found", `task#${taskId} not found`);
      t.status = status;
      t.updatedAt = Date.now();
      return ok(null);
    },
    async deleteTask(taskId) {
      const idx = tdState.tasks.findIndex((t) => t.id === taskId);
      if (idx < 0) return err("task.not_found", `task#${taskId} not found`);
      const removed = tdState.tasks[idx];
      if (removed && removed.status === "running") {
        return err("task.invalid_status", `task#${taskId} is running; cancel it before deleting`);
      }
      tdState.tasks.splice(idx, 1);
      // Mirror the backend cascade: approvals → runs → task.
      const runIds = new Set(tdState.runs.filter((r) => r.taskId === taskId).map((r) => r.id));
      tdState.runs = tdState.runs.filter((r) => r.taskId !== taskId);
      tdState.approvals = tdState.approvals.filter((a) => !runIds.has(a.runId));
      return ok(null);
    },
    async getRun(runId) {
      const r = tdState.runs.find((x) => x.id === runId);
      return r ? ok(r) : err("store.not_found", `run#${runId} not found`);
    },
    async listRunsByTask(taskId) {
      return ok(tdState.runs.filter((r) => r.taskId === taskId));
    },
    async listPendingApprovals(_workspaceId: string | null) {
      return ok([...tdState.approvals]);
    },
    async resolveApproval(approvalId, approved) {
      const idx = tdState.approvals.findIndex((a) => a.id === approvalId);
      if (idx < 0) return err("store.not_found", `approval#${approvalId} not found`);
      if (!approved) tdState.approvals.splice(idx, 1);
      else tdState.approvals.splice(idx, 1); // approved items leave the inbox too
      return ok(null);
    },
    async listProposals(_workspaceId: string | null) {
      return ok([...tdState.proposals]);
    },
    async resolveProposal(proposalId, approved) {
      const idx = tdState.proposals.findIndex((p) => p.id === proposalId);
      if (idx < 0) return err("store.not_found", `proposal#${proposalId} not found`);
      // Resolved proposals leave the pending inbox either way; approving
      // also materializes the planned team (mirror of the Rust path).
      const proposal = tdState.proposals.splice(idx, 1)[0];
      if (approved && proposal) {
        tdState.teams.push({
          id: `team-${proposalId}`,
          name: `auto-${proposal.plan.task.slice(0, 12) || "task"}`,
          topology: proposal.plan.topology,
          memberRoleIds: proposal.plan.members.map((_, i) => `role-${proposalId}-${i}`),
          config: {},
          createdAt: 1,
          updatedAt: 1,
        });
      }
      return ok(null);
    },
    async idleCheck() {
      // The decision table lives in Rust; the double keeps the contract
      // shape (no proposal unless a test seeds one explicitly).
      return ok(null);
    },
    async getIdleProposalSettings() {
      return ok({ ...tdState.idleProposalSettings });
    },
    async setIdleProposalSettings(input: IdleProposalSettingsInput) {
      if (input.timeoutMinutes <= 0) {
        return err("idle_proposal.invalid_timeout", "timeout_minutes must be greater than zero");
      }
      tdState.idleProposalSettings = { ...input };
      return ok(null);
    },
    async listDir(path) {
      console.log("[td] listDir", JSON.stringify(path));
      return ok(listDir(path));
    },
    async readFile(path) {
      const f = tdState.files.get(path);
      return f && !f.isDir ? ok(f.content ?? "") : err("workspace.invalid_path", `not a file: ${path}`);
    },
    async probeSourcePath(target) {
      const seeded = tdState.sourceProbes.get(target);
      if (seeded !== undefined) return ok({ ...seeded });
      if (target.startsWith("http://") || target.startsWith("https://")) {
        return ok({
          kind: "web_url",
          workspaceId: null,
          directoryId: null,
          relativePath: null,
          normalizedTarget: target,
          available: true,
        });
      }
      const f = tdState.files.get(target);
      if (f !== undefined) {
        return ok({
          kind: "external_file",
          workspaceId: null,
          directoryId: null,
          relativePath: null,
          normalizedTarget: target,
          available: true,
        });
      }
      return ok({
        kind: "unavailable",
        workspaceId: null,
        directoryId: null,
        relativePath: null,
        normalizedTarget: null,
        available: false,
      });
    },
    async readExternalFile(absPath) {
      const f = tdState.files.get(absPath);
      if (f !== undefined && !f.isDir) return ok(f.content ?? "");
      return err("source.external_read_failed", `cannot read: ${absPath}`);
    },
    async resolveAuthorization(input) {
      const row = tdState.authorizations.find((a) => a.authorizationId === input.authorizationId);
      if (row === undefined) {
        return err("authorization.not_found", `authorization ${input.authorizationId} not found`);
      }
      if (row.state !== "pending") {
        return err("authorization.already_resolved", `authorization ${input.authorizationId} already resolved`);
      }
      row.state = input.decision === "deny" ? "denied" : input.decision === "grant_session" ? "granted_session" : "granted_once";
      return ok(null);
    },
    async setAgentAuthPolicy(roleId, policy) {
      if (!tdState.roles.some((r) => r.id === roleId)) {
        return err("role.not_found", `role ${roleId} not found`);
      }
      const existing = tdState.agentAuthPolicies.findIndex((p) => p.roleId === roleId);
      if (policy === "unset") {
        if (existing >= 0) tdState.agentAuthPolicies.splice(existing, 1);
      } else {
        const typedPolicy: "authorize" | "deny" =
          policy === "authorize" ? "authorize" : "deny";
        if (existing >= 0) {
          tdState.agentAuthPolicies[existing] = { roleId, policy: typedPolicy };
        } else {
          tdState.agentAuthPolicies.push({ roleId, policy: typedPolicy });
        }
      }
      return ok(null);
    },
    async listPendingAuthorizations(sessionId) {
      return ok(
        tdState.authorizations
          .filter((a) => a.sessionId === sessionId)
          .map((a) => ({ ...a })),
      );
    },
    async getConversationDetail(sessionId) {
      const session = tdState.sessions.find((s) => s.id === sessionId);
      if (session === undefined) {
        return err("session.not_found", `session ${sessionId} not found`);
      }
      const directoryId = tdState.sessionDirectories[sessionId] ?? null;
      const participants = (tdState.conversationParticipants[sessionId] ?? []).map(
        (p: { kind: string; id: string; name: string }) => {
          const policy = tdState.agentAuthPolicies.find((x) => x.roleId === p.id);
          return {
            kind: p.kind,
            id: p.id,
            name: p.name,
            authPolicy: policy?.policy ?? "unset",
          };
        },
      );
      const workspaces = tdState.workspaces;
      const ws = workspaces.find((w) => w.id === session.workspaceId);
      const directory =
        directoryId === null
          ? null
          : (() => {
              const wsd = tdState.workspaceDirectories.find((d) => d.id === directoryId);
              return wsd === undefined
                ? null
                : {
                    id: wsd.id,
                    displayName: wsd.displayName,
                    absPath: wsd.absPath,
                    available: wsd.mounted,
                  };
            })();
      return ok({
        sessionId,
        title: session.title,
        kind: session.kind ?? "chat",
        workspace:
          ws === undefined
            ? null
            : { id: ws.id, label: ws.label ?? ws.rootPath },
        workDirectory: directory,
        participants,
      });
    },
    async writeFile(path, content) {
      const f = tdState.files.get(path);
      if (!f || f.isDir) return err("workspace.invalid_path", `not a file: ${path}`);
      f.content = content;
      f.size = content.length;
      return ok(null);
    },
    async createFile(path, content) {
      tdState.files.set(path, { isDir: false, size: content.length, content });
      return ok(null);
    },
    async createDir(path) {
      tdState.files.set(path, { isDir: true, size: 0, content: null });
      return ok(null);
    },
    async delete(path) {
      tdState.files.delete(path);
      return ok(null);
    },
    async rename(from, to) {
      const e = tdState.files.get(from);
      if (!e) return err("workspace.invalid_path", `not found: ${from}`);
      tdState.files.delete(from);
      tdState.files.set(to, e);
      return ok(null);
    },
    async copy(from, to) {
      const e = tdState.files.get(from);
      if (!e) return err("workspace.invalid_path", `not found: ${from}`);
      tdState.files.set(to, { ...e });
      return ok(null);
    },
    async gitStatus() {
      return ok([]);
    },
    async gitLog(_limit) {
      return ok([]);
    },
    async gitStage(_paths) {
      return ok(null);
    },
    async gitCommit(_message) {
      return ok("deadbeef");
    },
    async gitPush(_remote, _branch) {
      return ok("pushed");
    },
    async gitWorktrees() {
      return ok([]);
    },
    async gitDiff(_path, _staged) {
      return ok("");
    },
    async gitStagedDiff() {
      return ok("");
    },
    async listCommitAgents() {
      return ok([]);
    },
    async aiCommitGenerate(_workspaceId, _roleAgent, _requestId) {
      return ok({ message: "", truncated: false, agentName: "", elapsedMs: 0 });
    },
    async aiCommitCancel(_requestId) {
      return ok(true);
    },
    async getWorkspace() {
      return ok({ root: tdState.workspaceRoot, configured: tdState.workspaceConfigured });
    },
    async setWorkspace(path: string) {
      tdState.workspaceRoot = path;
      tdState.workspaceConfigured = true;
      return ok({ root: tdState.workspaceRoot, configured: true });
    },
    async listWorkspaces() {
      const list = tdState.workspaces ?? [];
      const open = list.find((w) => w.isActive);
      if (open) markActiveDirectories(open);
      return ok(list);
    },
    async addWorkspace(path: string) {
      const entry: WorkspaceEntryDto = {
        id: nextId("ws"),
        rootPath: path,
        colorTag: "paper-yellow",
        createdAt: Date.now(),
        isActive: true,
        directoryPresent: true,
      };
      const existing = tdState.workspaces ?? [];
      tdState.workspaces = existing.map((w) => ({ ...w, isActive: false }));
      tdState.workspaces.push(entry);
      return ok(entry);
    },
    async removeWorkspace(id: string) {
      const existing = tdState.workspaces ?? [];
      tdState.workspaces = existing.filter((w) => w.id !== id);
      const first = tdState.workspaces[0];
      if (first) first.isActive = true;
      const result: RemoveWorkspaceResult = {
        removedId: id,
        newActiveId: first?.id ?? null,
      };
      return ok(result);
    },
    async activateWorkspace(id: string) {
      const existing = tdState.workspaces ?? [];
      const target = existing.find((w) => w.id === id);
      if (!target) return err("workspace.not_found", `workspace #${id} not found`);
      tdState.workspaces = existing.map((w) => ({ ...w, isActive: w.id === id }));
      return ok({ ...target, isActive: true });
    },
    async getActiveWorkspace() {
      const active = (tdState.workspaces ?? []).find((w) => w.isActive);
      return ok(active ?? null);
    },
    async listOrphanSessions() {
      return ok([] as OrphanSessionDto[]);
    },
    async reclaimOrphanSessions(_workspaceId: string) {
      return ok(0);
    },
    async workspaceCreate(name: string, initialPath?: string | null) {
      const trimmed = name.trim();
      if (!trimmed) return err("workspace.invalid_name", "name must not be empty");
      const existing = tdState.workspaces ?? [];
      const id = nextId("ws");
      const dirs: WorkDirectoryDto[] = [];
      if (initialPath) {
        const displayName = initialPath.split(/[\\/]/).filter(Boolean).pop() ?? initialPath;
        dirs.push({
          id: nextId("dir"),
          absPath: initialPath,
          displayName,
          mounted: true,
          addedAt: Date.now(),
          available: true,
          isActive: false,
        });
      }
      const entry: WorkspaceEntryDto = {
        id,
        rootPath: id,
        colorTag: "paper-yellow",
        createdAt: Date.now(),
        isActive: false,
        directoryPresent: dirs.length > 0,
        name: trimmed,
        isOpen: false,
        isFocused: false,
        label: trimmed,
        labelFull: trimmed,
        directories: dirs.length > 0 ? dirs : undefined,
      };
      tdState.workspaces = [...existing, entry];
      return ok(markActiveDirectories(entry));
    },
    async workspaceAddDirectory(path: string) {
      // ADR-0024 Part A-d: requires an open workspace. Empty state → error
      // (frontend prompts the user to create one first).
      const displayName = path.split(/[\\/]/).filter(Boolean).pop() ?? path;
      const existing = tdState.workspaces ?? [];
      const open = existing.find((w) => w.isActive);
      if (!open) {
        return err("workspace.no_open_workspace", `no open workspace — create one first to add: ${path}`);
      }
      const dir: WorkDirectoryDto = {
        id: nextId("dir"),
        absPath: path,
        displayName,
        mounted: true,
        addedAt: Date.now(),
        available: true,
        isActive: false,
      };
      open.directories = [...(open.directories ?? []), dir];
      tdState.activeDirectoryId = dir.id;
      const names = open.directories.map((d) => d.displayName).join("-");
      open.label = names || null;
      open.labelFull = names || null;
      open.directoryPresent = open.directories.some((d) => d.available);
      return ok(markActiveDirectories(open));
    },
    async workspaceRemoveDirectory(workspaceId: string, directoryId: string) {
      const existing = tdState.workspaces ?? [];
      const target = existing.find((w) => w.id === workspaceId);
      if (!target) return err("workspace.not_found", `workspace #${workspaceId} not found`);
      const remaining = (target.directories ?? []).filter((d) => d.id !== directoryId);
      target.directories = remaining;
      const names = remaining.map((d) => d.displayName).join("-");
      target.label = names || null;
      target.labelFull = names || null;
      target.directoryPresent = remaining.some((d) => d.available);
      const workspaceClosed = remaining.length === 0;
      if (tdState.activeDirectoryId === directoryId) tdState.activeDirectoryId = null;
      if (workspaceClosed) target.isActive = false;
      const result: RemoveDirectoryResultDto = { workspaceClosed };
      return ok(result);
    },
    async workspaceMountDirectory(workspaceId: string, directoryId: string) {
      const dir = (tdState.workspaces ?? [])
        .find((w) => w.id === workspaceId)
        ?.directories?.find((d) => d.id === directoryId);
      if (!dir) return err("workspace.directory_not_found", `directory #${directoryId} not found`);
      dir.mounted = true;
      if (dir.available) tdState.activeDirectoryId = directoryId;
      return ok(null);
    },
    async workspaceUnmountDirectory(workspaceId: string, directoryId: string) {
      const dir = (tdState.workspaces ?? [])
        .find((w) => w.id === workspaceId)
        ?.directories?.find((d) => d.id === directoryId);
      if (!dir) return err("workspace.directory_not_found", `directory #${directoryId} not found`);
      dir.mounted = false;
      if (tdState.activeDirectoryId === directoryId) tdState.activeDirectoryId = null;
      return ok(null);
    },
    async workspaceReorderDirectories(workspaceId: string, directoryIds: string[]) {
      const target = (tdState.workspaces ?? []).find((w) => w.id === workspaceId);
      if (!target) return err("workspace.not_found", `workspace #${workspaceId} not found`);
      const dirs = target.directories ?? [];
      const byId = new Map(dirs.map((d) => [d.id, d]));
      const reordered = directoryIds
        .map((id) => byId.get(id))
        .filter((d): d is WorkDirectoryDto => d !== undefined);
      if (reordered.length !== dirs.length) {
        return err("workspace.invalid_order", "directory order does not match the workspace's directories");
      }
      target.directories = reordered;
      return ok(null);
    },
    async workspaceClose(workspaceId: string, force: boolean | null) {
      // Mirror backend: idempotent close — the registry row and its
      // directories stay intact, only the open state is dropped. Without
      // force an open workspace with active runs refuses.
      const target = (tdState.workspaces ?? []).find((w) => w.id === workspaceId);
      if (!target) return err("workspace.not_found", `workspace #${workspaceId} not found`);
      const wasOpen = target.isActive === true;
      if (wasOpen && force !== true) {
        const running = activeRunSummaries(workspaceId);
        if (running.length > 0) {
          return err(
            "workspace.close_needs_confirm",
            `workspace #${workspaceId} has running tasks`,
          );
        }
      }
      if (wasOpen) {
        target.isActive = false;
        target.isFocused = false;
        tdState.activeDirectoryId = null;
      }
      return ok(wasOpen);
    },
    async workspaceClosePreview(workspaceId: string) {
      return ok(activeRunSummaries(workspaceId));
    },
    async workspaceSwitch(id: string) {
      const existing = tdState.workspaces ?? [];
      const target = existing.find((w) => w.id === id);
      if (!target) return err("workspace.not_found", `workspace #${id} not found`);
      for (const w of existing) {
        w.isActive = w.id === id;
        w.isFocused = w.id === id;
        w.isOpen = w.id === id ? true : w.isOpen;
      }
      return ok(markActiveDirectories(target));
    },
    async workspaceGetOpen() {
      console.log("[td] workspaceGetOpen, workspaces:", (tdState.workspaces ?? []).length);
      const open = (tdState.workspaces ?? []).find((w) => w.isActive);
      return ok(open ? markActiveDirectories(open) : null);
    },
    async workspaceFocusDirectory(workspaceId: string, directoryId: string) {
      const open = (tdState.workspaces ?? []).find((w) => w.isActive);
      if (!open || open.id !== workspaceId)
        return err("workspace.not_found", `workspace #${workspaceId} not found`);
      const dir = (open.directories ?? []).find((d) => d.id === directoryId && d.mounted);
      if (!dir)
        return err("workspace.directory_not_found", `directory #${directoryId} not found`);
      if (!dir.available)
        return err("workspace.directory_missing", `directory #${directoryId} missing on disk`);
      tdState.activeDirectoryId = directoryId;
      return ok(markActiveDirectories(open));
    },
    async pinWorkspace(_id: string) {
      return ok(null);
    },
    async unpinWorkspace(_id: string) {
      return ok(null);
    },
    async removeRecentWorkspace(_workspaceId: string) {
      return ok(null);
    },
    async clearRecentWorkspaces() {
      return ok(null);
    },
    async getLayoutSnapshot() {
      return ok(null as LayoutSnapshotDto | null);
    },
    async setLayoutSnapshot(_mode: string, _splitWorkspaceIds: [string, string] | null) {
      return ok(null);
    },
    async getRecentWorkspaces(limit: number) {
      if (tdState.recentWorkspaces !== null) {
        return ok(tdState.recentWorkspaces.slice(0, limit).map((r) => ({ ...r })));
      }
      // Derived fallback mirrors the Rust derivation: label from directory
      // display names, pinned/anomaly passed through from the workspace rows.
      const derived = tdState.workspaces.map((w) => {
        const names = (w.directories ?? []).map((d) => d.displayName).join("-");
        const label = names || w.label || null;
        return {
          workspaceId: w.id,
          lastUsedAt: w.createdAt,
          isPinned: w.isPinned ?? false,
          label,
          labelFull: label,
          anomaly: w.anomaly ?? false,
        } satisfies RecentWorkspaceDto;
      });
      return ok(derived.slice(0, limit));
    },
    async crossWorkspaceSearch(_query: string, _matchContent: boolean) {
      return ok({ groups: [], skippedWorkspaceIds: [] } as CrossSearchOutcomeDto);
    },
    async crossWorkspaceReference(_sourceWorkspaceId: string, _filePath: string) {
      return ok({
        sourceWorkspaceId: "",
        sourceRelativePath: "",
        contentSnapshot: "",
      } as FileReferenceDto);
    },
    async crossWorkspaceCompare(_workspaceA: string, _fileA: string, _workspaceB: string, _fileB: string) {
      return ok({
        workspaceAId: "",
        workspaceBId: "",
        fileAPath: "",
        fileBPath: "",
        contentA: "",
        contentB: "",
        isIdentical: true,
      } as DiffResultDto);
    },
    async detectIsolationViolations() {
      return ok([] as IsolationViolationDto[]);
    },
    async createSchedule(name, cronExpr, taskTitle, taskDescription) {
      const s: ScheduleDto = {
        id: nextId("sched"),
        name,
        cronExpr,
        taskTitle,
        taskDescription,
        enabled: true,
        targetKind: "task",
        agent: null,
        teamId: null,
        sessionMode: "per_trigger",
        sessionId: null,
        autoDispatch: true,
        lastTriggeredAt: null,
        nextTriggerAt: null,
        workspaceId: "__migrated__",
        workspaceLabel: null,
      };
      tdState.schedules.unshift(s);
      return ok(s);
    },
    async listSchedules(_workspaceId: string | null) {
      return ok([...tdState.schedules]);
    },
    async toggleSchedule(scheduleId, enabled) {
      const s = tdState.schedules.find((x) => x.id === scheduleId);
      if (!s) return err("store.not_found", `schedule#${scheduleId} not found`);
      s.enabled = enabled;
      return ok(null);
    },
    async deleteSchedule(scheduleId) {
      const idx = tdState.schedules.findIndex((x) => x.id === scheduleId);
      if (idx < 0) return err("store.not_found", `schedule#${scheduleId} not found`);
      tdState.schedules.splice(idx, 1);
      return ok(null);
    },
    async upsertProvider(provider: ProviderInput) {
      const settings = {
        models: (provider.settings.models ?? []).map((m) => ({
          id: m.id,
          capabilities: [...m.capabilities],
        })),
        defaultModel: provider.settings.defaultModel ?? null,
        temperature: provider.settings.temperature ?? null,
        topP: provider.settings.topP ?? null,
        maxTokens: provider.settings.maxTokens ?? null,
        priority: provider.settings.priority ?? null,
        enabled: provider.settings.enabled ?? true,
      };
      const existing = provider.id !== null
        ? tdState.providers.find((p) => p.id === provider.id)
        : tdState.providers.find((p) => p.name === provider.name);
      if (existing) {
        existing.name = provider.name;
        existing.protocol = provider.protocol;
        existing.baseUrl = provider.baseUrl;
        existing.capabilities = [...provider.capabilities];
        existing.isMaster = provider.isMaster;
        if (provider.apiKey !== null) existing.hasKey = true;
        existing.settings = settings;
      } else {
        tdState.providers.push({
          id: provider.id ?? nextId("prov"),
          name: provider.name,
          protocol: provider.protocol,
          baseUrl: provider.baseUrl,
          hasKey: provider.apiKey !== null,
          capabilities: [...provider.capabilities],
          isMaster: provider.isMaster,
          settings,
        });
      }
      return ok(null);
    },
    async listProviders() {
      return ok([...tdState.providers]);
    },
    async deleteProvider(providerId) {
      const idx = tdState.providers.findIndex((p) => p.id === providerId);
      if (idx < 0) return err("provider.not_found", `provider#${providerId} not found`);
      tdState.providers.splice(idx, 1);
      return ok(null);
    },
    async testProviderConnection(input) {
      if (!isValidWebhookUrl(input.baseUrl)) {
        return ok({ ok: false, latencyMs: 0, error: "invalid base url" });
      }
      return ok({ ok: true, latencyMs: 42, error: null });
    },
    async listProviderModels() {
      // Test double: a fixed catalog; tests override it to drive the picker.
      return ok({ models: [...tdState.providerModels], error: null });
    },
    async setSensitiveTools(patterns) {
      tdState.sensitiveTools = [...patterns];
      return ok(null);
    },
    async getSensitiveTools() {
      return ok(tdState.sensitiveTools === null ? null : [...tdState.sensitiveTools]);
    },
    async setOnlineAuthorized(authorized) {
      tdState.onlineAuthorized = authorized;
      return ok(null);
    },
    async getOnlineAuthorized() {
      return ok(tdState.onlineAuthorized);
    },
    async getEvolutionSettings() {
      if (tdState.evolutionSettings) {
        return ok({ ...tdState.evolutionSettings });
      }
      return ok({
        onlineLearning: {
          authorized: tdState.onlineAuthorized,
          allowlist: [
            "github.com",
            "raw.githubusercontent.com",
            "deepseek.com",
            "shikigami.dev",
            "t3.codes",
            "1code.dev",
            "aoagents.dev",
            "parallelcode.app",
            "agor.live",
          ],
        },
        refine: {
          triggerFailures: 3,
          minEditStrategy: "prompt_note" as const,
          evidenceThreshold: 0.8,
          rollbackEnabled: true,
        },
        skillCreation: { enabled: false, format: "skill_md" as const },
        memoryPolicy: {
          retentionDays: 90,
          retrieval: "keyword" as const,
          embeddingProviderId: null,
          embeddingModel: null,
          embeddingTopK: 40,
          hybridRrfK: 60,
          minSimilarity: 0.25,
        },
      });
    },
    async setEvolutionSettings(settings) {
      tdState.evolutionSettings = { ...settings };
      tdState.onlineAuthorized = settings.onlineLearning.authorized;
      return ok(null);
    },
    async listAgentProfiles() {
      return ok([...tdState.agentProfiles]);
    },
    async upsertAgentProfile(profile: AgentProfileInput) {
      const now = Date.now();
      // `name` is the idempotency key: an existing profile is updated in place.
      const existing = tdState.agentProfiles.find((p) => p.name === profile.name);
      if (existing) {
        existing.flavor = profile.flavor;
        existing.command = profile.command;
        existing.args = [...profile.args];
        existing.env = { ...profile.env };
        existing.workingDir = profile.workingDir;
        existing.enabled = profile.enabled;
        existing.modelId = profile.modelId ?? null;
        existing.updatedAt = now;
        return ok({ ...existing });
      }
      const created = {
        id: nextId("agent"),
        name: profile.name,
        adapter: "cli",
        flavor: profile.flavor,
        command: profile.command,
        args: [...profile.args],
        env: { ...profile.env },
        workingDir: profile.workingDir,
        enabled: profile.enabled,
        modelId: profile.modelId ?? null,
        createdAt: now,
        updatedAt: now,
      };
      tdState.agentProfiles.push(created);
      return ok({ ...created });
    },
    async deleteAgentProfile(profileId) {
      const idx = tdState.agentProfiles.findIndex((p) => p.id === profileId);
      if (idx < 0) return err("store.not_found", `agentProfile#${profileId} not found`);
      tdState.agentProfiles.splice(idx, 1);
      return ok(null);
    },
    async checkCliAgent(_profileId) {
      return ok({ ok: true, versionLine: "fake-cli 1.0.0", error: null });
    },
    async checkCommandAvailable(_command: string) {
      return ok({ ok: true, path: "/usr/bin/fake", error: null });
    },
    async listRoles() {
      return ok([...tdState.roles]);
    },
    async upsertRole(role: RoleInput) {
      if (role.name.trim().length === 0) {
        return err("role.invalid", "role name must not be empty");
      }
      const now = Date.now();
      // `name` is the idempotency key: an existing role is updated in place.
      const existing = tdState.roles.find((r) => r.name === role.name);
      if (existing) {
        existing.providerId = role.providerId;
        existing.providerIds = [...(role.providerIds ?? [])];
        existing.systemPromptOverride = role.systemPromptOverride;
        existing.toolAllowlist = [...role.toolAllowlist];
        existing.requiredCapabilities = [...(role.requiredCapabilities ?? [])];
        existing.temperature = role.temperature;
        existing.maxTokens = role.maxTokens;
        existing.params = role.params;
        existing.updatedAt = now;
        return ok({ ...existing });
      }
      const created: RoleDto = {
        id: nextId("role"),
        name: role.name,
        providerId: role.providerId,
        providerIds: [...(role.providerIds ?? [])],
        systemPromptOverride: role.systemPromptOverride,
        toolAllowlist: [...role.toolAllowlist],
        requiredCapabilities: [...(role.requiredCapabilities ?? [])],
        temperature: role.temperature,
        maxTokens: role.maxTokens,
        params: role.params,
        builtin: false,
        generated: false,
        ephemeral: false,
        source: null,
        createdAt: now,
        updatedAt: now,
      };
      tdState.roles.push(created);
      return ok({ ...created });
    },
    async deleteRole(roleId) {
      const idx = tdState.roles.findIndex((r) => r.id === roleId);
      if (idx < 0) return err("role.not_found", `role#${roleId} not found`);
      const removed = tdState.roles[idx];
      if (removed?.builtin) {
        return err("role.builtin_protected", `role#${roleId} is built-in`);
      }
      tdState.roles.splice(idx, 1);
      return ok(null);
    },
    async seedBuiltinRoles() {
      // Deterministic double: the full preset catalog lands once.
      const names = PRESET_ROLE_NAMES.filter(
        (n) => !tdState.roles.some((r) => r.name === n),
      );
      const now = Date.now();
      for (const name of names) {
        tdState.roles.push({
          id: nextId("role"),
          name,
          providerId: null,
          providerIds: [],
          systemPromptOverride: `Preset prompt for ${name}.`,
          toolAllowlist: [],
          requiredCapabilities: ["reasoning"],
          temperature: null,
          maxTokens: null,
          params: { preset: true, description: `${name} preset role` },
          builtin: true,
          generated: false,
          ephemeral: false,
          source: null,
          createdAt: now,
          updatedAt: now,
        });
      }
      return ok({ inserted: names.length, updated: 0, skipped: PRESET_ROLE_NAMES.length - names.length });
    },
    async generateRole(description, binding) {
      const trimmed = description.trim();
      if (trimmed.length === 0) {
        return err("role.director_invalid", "description must not be empty");
      }
      const targetId =
        binding.bindingMode === "provider" ? binding.providerId : binding.agentProfileId;
      if (!targetId) {
        return err("role.no_binding", "role director has no self-binding configured");
      }
      const now = Date.now();
      const created: RoleDto = {
        id: nextId("role"),
        name: `directed-${tdState.roles.length + 1}`,
        providerId: null,
        providerIds: [],
        systemPromptOverride: `Generated for: ${trimmed}`,
        toolAllowlist: [],
        requiredCapabilities: ["reasoning"],
        temperature: null,
        maxTokens: null,
        params: { description: trimmed },
        builtin: false,
        generated: true,
        ephemeral: false,
        source: { description: trimmed, model: "openai_compatible", generatedAt: now },
        createdAt: now,
        updatedAt: now,
      };
      tdState.roles.push(created);
      return ok({ ...created });
    },
    async getRoleDirectorBinding() {
      return ok(tdState.roleDirectorBinding ? { ...tdState.roleDirectorBinding } : null);
    },
    async setRoleDirectorBinding(binding) {
      tdState.roleDirectorBinding = { ...binding };
      return ok(null);
    },
    async getRoutingRules() {
      return ok({ ...tdState.routingRules });
    },
    async setRoutingRules(rules) {
      tdState.routingRules = {
        preferLocal: rules.preferLocal ?? false,
        capabilityOverrides: { ...(rules.capabilityOverrides ?? {}) },
      };
      return ok(null);
    },
    async routeCapability(request) {
      const required = request.requiredCapabilities;
      const covering = tdState.providers.filter((p) =>
        required.every((cap) =>
          p.settings.models?.some((m) => m.capabilities.includes(cap)),
        ),
      );
      if (covering.length === 0 && tdState.roles.length === 0) {
        return err("route.no_capability", `no provider covers: ${required.join(", ")}`);
      }
      if (covering.length === 0) {
        return err("route.no_capability", `no provider covers: ${required.join(", ")}`);
      }
      const now = Date.now();
      const role: RoleDto = {
        id: nextId("temp-role"),
        name: `temp-${required.join("-")}-ab12cd34`,
        providerId: covering[0]?.id ?? null,
        providerIds: covering.map((p) => p.id),
        systemPromptOverride: null,
        toolAllowlist: [],
        requiredCapabilities: [...required],
        temperature: null,
        maxTokens: null,
        params: {},
        builtin: false,
        generated: false,
        ephemeral: true,
        source: null,
        createdAt: now,
        updatedAt: now,
      };
      return ok({ role, createdTemp: true });
    },
    async listTeams() {
      return ok([...tdState.teams]);
    },
    async upsertTeam(team: TeamInput) {
      if (team.name.trim().length === 0) {
        return err("team.invalid", "team name must not be empty");
      }
      if (team.memberRoleIds.length === 0) {
        return err("team.member_missing", "team needs at least one member role");
      }
      const missing = team.memberRoleIds.filter((id) => !tdState.roles.some((r) => r.id === id));
      if (missing.length > 0) {
        return errWithDetails(
          "team.member_missing",
          `unknown member roles: ${missing.join(", ")}`,
          { missing },
        );
      }
      const now = Date.now();
      // `name` is the idempotency key: an existing team is updated in place.
      const existing = tdState.teams.find((t) => t.name === team.name);
      if (existing) {
        existing.topology = team.topology;
        existing.memberRoleIds = [...team.memberRoleIds];
        existing.config = team.config;
        existing.updatedAt = now;
        return ok({ ...existing });
      }
      const created: TeamDto = {
        id: nextId("team"),
        name: team.name,
        topology: team.topology,
        memberRoleIds: [...team.memberRoleIds],
        config: team.config,
        createdAt: now,
        updatedAt: now,
      };
      tdState.teams.push(created);
      return ok({ ...created });
    },
    async deleteTeam(teamId) {
      const idx = tdState.teams.findIndex((t) => t.id === teamId);
      if (idx < 0) return err("team.not_found", `team#${teamId} not found`);
      tdState.teams.splice(idx, 1);
      return ok(null);
    },
    async listWhiteboardNotes(sessionId) {
      const notes = tdState.whiteboardNotes
        .filter((n) => n.sessionId === sessionId)
        .sort((a, b) => a.seq - b.seq);
      return ok(notes);
    },
    async formTeam(task, _sessionId) {
      const trimmed = task.trim();
      if (trimmed.length === 0) {
        return err("task.invalid", "task text must not be empty");
      }
      const now = Date.now();
      // Mirror the real former: the two preset member roles exist before the team row.
      for (const roleId of AUTO_FORM_ROLE_IDS) {
        if (!tdState.roles.some((r) => r.id === roleId)) {
          tdState.roles.push({
            id: roleId,
            name: `auto-${roleId === AUTO_FORM_ROLE_IDS[0] ? "planner" : "worker"}`,
            providerId: null,
            providerIds: [],
            systemPromptOverride: null,
            toolAllowlist: [],
            requiredCapabilities: [],
            temperature: null,
            maxTokens: null,
            params: {},
            builtin: false,
            generated: false,
            ephemeral: false,
            source: null,
            createdAt: now,
            updatedAt: now,
          });
        }
      }
      const n = tdState.teams.filter((t) => t.id.startsWith("auto-team-")).length + 1;
      const created: TeamDto = {
        id: `auto-team-${n}`,
        name: `auto-${slug(trimmed).slice(0, 12)}-${n}`,
        topology: "group_chat",
        memberRoleIds: [...AUTO_FORM_ROLE_IDS],
        config: { max_rounds: 6 },
        createdAt: now,
        updatedAt: now,
      };
      tdState.teams.push(created);
      return ok({ ...created });
    },
    async previewTeam(task) {
      const trimmed = task.trim();
      if (trimmed.length === 0) {
        return err("task.invalid", "task text must not be empty");
      }
      // Deterministic dry-run: same text always yields the same plan, and the
      // members mirror what form_team will actually build (打磨③b).
      const plan: TeamPlanDto = {
        topology: "group_chat",
        members: [
          { kind: "cli_profile", refId: "agent-auto-planner", name: "auto-planner", willCreateRole: true },
          { kind: "role", refId: AUTO_FORM_ROLE_IDS[1] ?? "role-auto-worker", name: "auto-worker", willCreateRole: false },
        ],
        maxRounds: 6,
        required: ["planner"],
        rationale: PREVIEW_RATIONALE,
      };
      return ok(plan);
    },
    async runTeamOnTask(taskId, teamId) {
      const task = tdState.tasks.find((t) => t.id === taskId);
      if (task === undefined) return err("task.not_found", `task#${taskId} not found`);
      if (!tdState.teams.some((t) => t.id === teamId)) {
        return err("team.not_found", `team#${teamId} not found`);
      }
      const run: RunDto = {
        id: nextId("run"),
        taskId,
        sessionId: task.sessionId ?? nextId("s"),
        status: "succeeded",
        heartbeatAt: Date.now(),
        kind: "team",
        cancelable: false,
      };
      tdState.runs.push(run);
      return ok(run);
    },
    async stewardConfirmTaskDispatch(taskId, teamId, confirmed) {
      if (!confirmed) return ok(null);
      const task = tdState.tasks.find((t) => t.id === taskId);
      if (task === undefined) return err("task.not_found", `task#${taskId} not found`);
      if (!tdState.teams.some((t) => t.id === teamId)) {
        return err("team.not_found", `team#${teamId} not found`);
      }
      const run: RunDto = {
        id: nextId("run"),
        taskId,
        sessionId: task.sessionId ?? nextId("s"),
        status: "succeeded",
        heartbeatAt: Date.now(),
        kind: "team",
        cancelable: false,
      };
      tdState.runs.push(run);
      task.assigneeTeamId = teamId;
      task.updatedAt = Date.now();
      return ok(run);
    },
    async stewardConfirmConversationMessage(pendingId, confirmed) {
      if (!confirmed) return ok(null);
      if (pendingId.trim().length === 0) {
        return err(
          "steward.conversation_message_not_pending",
          "pending message not found or already resolved",
        );
      }
      return ok({
        id: nextId("q"),
        text: "test double",
        seq: 1,
        createdAt: Date.now(),
      });
    },
    async runTeamSession(_sessionId, _teamId, _task) {
      return ok({ finalOutput: "team ok", converged: true, rounds: 1 });
    },
    async listIntegrations() {
      return ok([...tdState.integrations]);
    },
    async listMcpServers() {
      return ok([]);
    },
    async upsertMcpServer(input: McpServerInput) {
      const server: McpServerDto = {
        id: input.id ?? nextId("mcp"),
        name: input.name,
        transport: input.transport,
        enabled: input.enabled,
        approvalState: "pending",
        toolsHash: null,
        createdAt: Date.now(),
        updatedAt: Date.now(),
      };
      return ok(server);
    },
    async deleteMcpServer(_id: string) {
      return ok(null);
    },
    async setMcpServerEnabled(_id: string, _enabled: boolean) {
      return ok(null);
    },
    async approveMcpServer(_id: string) {
      return ok(null);
    },
    async listMcpTools(_serverId: string) {
      const tools: McpToolDto[] = [];
      return ok(tools);
    },
    async upsertIntegration(input: IntegrationInput) {
      if (!isValidWebhookUrl(input.webhookUrl)) {
        return err("integration.invalid", `webhook url is not a valid http(s) url: ${input.name}`);
      }
      const now = Date.now();
      // `name` is the idempotency key: an existing integration is updated in place.
      const existing = tdState.integrations.find((i) => i.name === input.name);
      if (existing) {
        existing.kind = input.kind;
        existing.webhookUrlMasked = maskWebhookUrl(input.webhookUrl);
        existing.events = [...input.events];
        existing.enabled = input.enabled;
        existing.updatedAt = now;
        return ok({ ...existing });
      }
      const created: IntegrationDto = {
        id: nextId("integ"),
        name: input.name,
        kind: input.kind,
        webhookUrlMasked: maskWebhookUrl(input.webhookUrl),
        events: [...input.events],
        enabled: input.enabled,
        createdAt: now,
        updatedAt: now,
      };
      tdState.integrations.push(created);
      return ok({ ...created });
    },
    async deleteIntegration(integrationId) {
      const idx = tdState.integrations.findIndex((i) => i.id === integrationId);
      if (idx < 0) return err("integration.not_found", `integration#${integrationId} not found`);
      tdState.integrations.splice(idx, 1);
      return ok(null);
    },
    async testIntegration(integrationId) {
      const integration = tdState.integrations.find((i) => i.id === integrationId);
      if (!integration) return err("integration.not_found", `integration#${integrationId} not found`);
      return ok({ ok: true, error: null });
    },

    async pluginList() {
      return ok<PluginListResultDto>({ plugins: [], skipped: [], failed: [] });
    },
    async pluginInstallFromPath(_path: string) {
      return ok<PluginInfoDto>({
        id: "demo",
        name: "Demo",
        version: "1.0.0",
        apiVersion: 1,
        description: null,
        source: "user",
        dir: "/demo",
        uninstallable: true,
        tools: [],
        hooks: [],
        events: [],
        editor: null,
        hasConfig: false,
        permissions: { fsRead: [], fsWrite: [], network: [], shell: false },
      });
    },
    async pluginUninstall(_pluginId: string) {
      return ok(null);
    },
    async pluginOpenDir() {
      return ok(null);
    },
    async pluginEditorCall(_pluginId: string, _method: string, _params: JsonValue) {
      return err("plugin_not_loaded", "test double: no live plugin process");
    },
    async pluginConfigCall(_pluginId: string, _method: string, _params: JsonValue) {
      return err("plugin_not_loaded", "test double: no live plugin process");
    },
    async appSettingGet(key: string) {
      return ok<string | null>(tdState.appSettings.get(key) ?? null);
    },
    async appSettingSet(key: string, value: string) {
      tdState.appSettings.set(key, value);
      return ok(null);
    },
    async getViewScope(_surface: string) {
      return ok("all");
    },
    async setViewScope(_surface: string, _scope: string) {
      return ok(null);
    },

    async createConversation(input) {
      const now = Date.now();
      const s: ConversationDto = {
        id: nextId("s"),
        title: input.title ?? `Session ${tdState.sessions.length + 1}`,
        kind: input.kind,
        teamId: input.teamId,
        taskId: null,
        scheduleId: null,
        createdAt: now,
        updatedAt: now,
        goal: null,
        mainAgentId: null,
        routeMode: null,
        whiteboardRouteMode: null,
        participantAgents: input.agent ? [{ kind: input.agent.kind, id: input.agent.id, name: input.agent.id }] : [],
        todoList: [],
        workspaceId: input.workspaceId,
      };
      // chat_rich_bind 6.1: record the optional work-directory binding for
      // getConversationDetail round-trips.
      if (input.workDirectoryId !== null && input.workDirectoryId !== undefined) {
        tdState.sessionDirectories[s.id] = input.workDirectoryId;
      }
      tdState.sessions.unshift(s);
      return ok(s);
    },
    async listConversations(kind, workspaceId) {
      // Steward sessions never surface in IM conversation listings (repo
      // layer NOT EXISTS anti-join on steward_sessions — mirrored here).
      const all = tdState.sessions.filter((s) => !tdState.stewardSessionIds.has(s.id));
      const byKind = kind === null ? [...all] : all.filter((s) => s.kind === kind);
      return ok(workspaceId === null ? byKind : byKind.filter((s) => s.workspaceId === workspaceId));
    },
    async getConversation(sessionId) {
      const s = tdState.sessions.find((s) => s.id === sessionId);
      return s
        ? ok({ ...s, workDirectoryId: tdState.sessionDirectories[sessionId] ?? null })
        : err("conversation.not_found", `session#${sessionId} not found`);
    },
    async setConversationAgent(sessionId, agent) {
      const s = tdState.sessions.find((s) => s.id === sessionId);
      if (!s) return err("conversation.not_found", `session#${sessionId} not found`);
      // ADR 0013: 整体替换参与者列表。
      s.participantAgents = agent ? [{ kind: agent.kind, id: agent.id, name: agent.id }] : [];
      s.updatedAt = Date.now();
      return ok(s);
    },
    async listAgentOptions() {
      return ok<import("./bindings.gen").AgentOptionDto[]>([]);
    },
    async updateConversation(sessionId, input: ConversationUpdateInput) {
      const s = tdState.sessions.find((s) => s.id === sessionId);
      if (!s) return err("conversation.not_found", `session#${sessionId} not found`);
      if (input.title !== null) s.title = input.title;
      if (input.goal !== null) s.goal = input.goal;
      s.updatedAt = Date.now();
      return ok(s);
    },
    async addConversationAgent(sessionId, agent) {
      const s = tdState.sessions.find((s) => s.id === sessionId);
      if (!s) return err("conversation.not_found", `session#${sessionId} not found`);
      const ref = { kind: agent.kind, id: agent.id, name: agent.id };
      if (!s.participantAgents.some((a) => a.kind === agent.kind && a.id === agent.id)) {
        s.participantAgents.push(ref);
      }
      if (s.kind === "chat") {
        s.kind = "group";
      }
      s.updatedAt = Date.now();
      return ok(s);
    },
    async removeConversationAgent(sessionId, agent) {
      const s = tdState.sessions.find((s) => s.id === sessionId);
      if (!s) return err("conversation.not_found", `session#${sessionId} not found`);
      if (s.participantAgents.length <= 1) {
        return err("validation", "cannot remove the last participant");
      }
      s.participantAgents = s.participantAgents.filter(
        (a) => !(a.kind === agent.kind && a.id === agent.id),
      );
      if (s.participantAgents.length === 1 && s.kind === "group") {
        s.kind = "chat";
      }
      s.updatedAt = Date.now();
      return ok(s);
    },
    async deleteConversation(sessionId) {
      const idx = tdState.sessions.findIndex((s) => s.id === sessionId);
      if (idx < 0) return err("conversation.not_found", `session#${sessionId} not found`);
      tdState.sessions.splice(idx, 1);
      return ok(null);
    },
    async clearConversations(workspaceId: string | null) {
      const toDelete = tdState.sessions.filter(
        (s) => workspaceId === null || s.workspaceId === workspaceId,
      );
      const count = toDelete.length;
      tdState.sessions = tdState.sessions.filter((s) => !toDelete.includes(s));
      return ok(count);
    },
    async listArchivedConversations() {
      return ok([]);
    },
    async restoreArchivedConversation(sessionId: string) {
      return err("conversation.not_found", `session#${sessionId} not found`);
    },
    async deleteArchivedConversation(_sessionId: string) {
      return ok(null);
    },
    async getAgentDetail(agentKind, agentId) {
      const detail: AgentDetailDto = {
        kind: agentKind,
        id: agentId,
        name: agentId,
        avatarUrl: null,
        role: null,
        responsibility: null,
        boundModel: null,
        provider: null,
        bindingKind: null,
        cliAgentName: null,
        cliAgentFlavor: null,
        cliAgentModel: null,
        enabled: true,
      };
      return ok(detail);
    },
    async submitMessage(sessionId, text, _attachmentIds, _routeTargetAgentIds, _contextInjectionIds, _quotedEventSeq) {
      const events = tdState.events.get(sessionId) ?? [];
      const seq = (events.at(-1)?.seq ?? 0) + 1;
      events.push({ seq, kind: "message", payload: { role: "user", content: text }, createdAt: Date.now() });
      tdState.events.set(sessionId, events);
      return ok({ finalText: "", steps: 0, truncated: false, sessionId, suspended: false, suspendHandle: null });
    },
    async stopConversation(_sessionId) {
      return ok(null);
    },
    async rememberMemory(content, tags, kind, userProfile, _roleId, _sourceSessionId, scope) {
      const entry = {
        id: nextId("mem"),
        content,
        sourceSessionId: null,
        tags,
        kind,
        userProfile,
        createdAt: Date.now(),
        updatedAt: Date.now(),
        roleId: null,
        scope: scope ?? "global",
        workspaceId: null,
        sessionId: null,
      };
      return ok(entry);
    },
    async recallMemory(_query, _tag, _roleId, _limit) {
      return ok<import("./bindings.gen").MemoryEntryDto[]>([]);
    },
    async listMemory(_roleId, _limit, _scope) {
      return ok<import("./bindings.gen").MemoryEntryDto[]>([]);
    },
    async listMemoryGrants(_workspaceId) {
      return ok<import("./bindings.gen").MemoryGrantDto[]>([]);
    },
    async decideMemoryGrant(_grantId, _approve) {
      return ok(true);
    },
    async memoryEmbeddingCoverage() {
      return ok({ active: 0, embedded: 0 });
    },
    async deleteMemory(_id) {
      return ok(true);
    },
    async revokePreference(_preferenceId) {
      return ok(null);
    },
    async evolutionReloadFrontend(_artifactDir) {
      return ok(null);
    },
    async listActiveRuns() {
      return ok<import("./bindings.gen").RunDto[]>([]);
    },
    async cancelRun(_runId) {
      return ok(null);
    },
    async saveAttachment(_sessionId, name, _mime, _dataBase64) {
      const now = Date.now();
      return ok({
        id: nextId("att"),
        sessionId: _sessionId,
        seq: null,
        kind: "file",
        name,
        mime: _mime,
        relPath: `.nuomi/attachments/${_sessionId}/${now}`,
        sizeBytes: 0,
        sha256: "",
        createdAt: now,
      });
    },
    async listAttachments(_sessionId) {
      return ok<import("./bindings.gen").AttachmentDto[]>([]);
    },
    async deleteAttachment(_attachmentId) {
      return ok(null);
    },
    async upsertSchedule(input: ScheduleInput) {
      const s = {
        id: nextId("sch"),
        name: input.name,
        cronExpr: input.cronExpr,
        taskTitle: input.taskTitle,
        taskDescription: input.taskDescription,
        enabled: true,
        targetKind: input.targetKind,
        agent: input.agent ? { kind: input.agent.kind, id: input.agent.id, name: "" } : null,
        teamId: input.teamId,
        sessionMode: input.sessionMode,
        sessionId: input.sessionId,
        autoDispatch: input.autoDispatch,
        lastTriggeredAt: null,
        nextTriggerAt: null,
      };
      tdState.schedules.unshift(s as unknown as ScheduleDto);
      return ok(s as unknown as ScheduleDto);
    },
    async updateSchedule(scheduleId: string, input: ScheduleInput) {
      const s = {
        id: scheduleId,
        name: input.name,
        cronExpr: input.cronExpr,
        taskTitle: input.taskTitle,
        taskDescription: input.taskDescription,
        enabled: true,
        targetKind: input.targetKind,
        agent: input.agent ? { kind: input.agent.kind, id: input.agent.id, name: "" } : null,
        teamId: input.teamId,
        sessionMode: input.sessionMode,
        sessionId: input.sessionId,
        autoDispatch: input.autoDispatch,
        lastTriggeredAt: null,
        nextTriggerAt: null,
      };
      return ok(s as unknown as ScheduleDto);
    },

    async injectContext(sessionId, input: ContextInjectionInput) {
      const s = tdState.sessions.find((s) => s.id === sessionId);
      if (!s) return err("conversation.not_found", `session#${sessionId} not found`);
      const injection: ContextInjectionDto = {
        id: nextId("inj"),
        sessionId,
        type: input.type,
        refId: input.refId,
        text: input.text,
        status: "pending",
        createdAt: Date.now(),
      };
      return ok(injection);
    },
    async listInjectableSessions() {
      const sessions: InjectableSessionDto[] = tdState.sessions.map((s) => ({
        id: s.id,
        title: s.title,
        kind: s.kind,
        updatedAt: s.updatedAt,
      }));
      return ok(sessions);
    },
    async listInjectableRules() {
      const rules: InjectableRuleDto[] = tdState.roles.map((r) => ({
        id: r.id,
        name: r.name,
        systemPrompt: r.systemPromptOverride,
      }));
      return ok(rules);
    },
    async transcribeAudio(_audioBase64, _modelSource) {
      return ok("");
    },
    async listAsrModels() {
      const models: AsrModelDto[] = [
        { id: "builtin-whisper", name: "内置 Whisper", provider: "builtin", builtin: true },
      ];
      return ok(models);
    },

    async journalRollback(_seq) {
      return ok(null);
    },
    async nuomiHeartbeat() {
      return;
    },

    async stewardCreateSession(title) {
      const now = Date.now();
      const s: StewardSessionDto = {
        id: nextId("ss"),
        stewardId: "steward",
        title,
        goal: null,
        createdAt: now,
        updatedAt: now,
      };
      return ok(s);
    },
    async stewardListSessions() {
      return ok([]);
    },
    async stewardEnsureSingletonSession() {
      const now = Date.now();
      const s: StewardSessionDto = {
        id: nextId("ss"),
        stewardId: "steward",
        title: "管家会话",
        goal: null,
        createdAt: now,
        updatedAt: now,
      };
      return ok(s);
    },
    async stewardListSessionMessages(_sessionId, _limit) {
      const msgs: StewardMessageDto[] = [];
      return ok(msgs);
    },
    async stewardSendMessage(_sessionId, _text, _attachmentIds) {
      return ok({ type: "text" as const, content: "test double" });
    },
    async stewardSaveAttachment(_sessionId, name, mime, _base64) {
      const now = Date.now();
      const att: StewardAttachmentDto = {
        id: nextId("att"),
        sessionId: _sessionId,
        seq: null,
        kind: mime.startsWith("image/") ? "image" : "file",
        name,
        mime,
        relPath: `.nuomi/attachments/${_sessionId}/deadbeef.bin`,
        sizeBytes: 0,
        sha256: "deadbeef",
        createdAt: now,
      };
      return ok(att);
    },
    async stewardGetContextUsage(_sessionId) {
      const usage: StewardContextUsageDto = {
        sections: [
          { name: "SystemPrompt", tokens: 120 },
          { name: "History", tokens: 80 },
          { name: "ToolResults", tokens: 40 },
        ],
        totalTokens: 240,
        budgetTokens: 32768,
        pruneRecords: [],
        cacheHitRatio: null,
        cacheReadTokens: 0,
        cacheWriteTokens: 0,
        cacheSampledCalls: 0,
      };
      return ok(usage);
    },
    async stewardOptimizePrompt(_sessionId, draft) {
      const result: StewardPromptOptimizeResultDto = {
        optimized: `[优化] ${draft}`,
      };
      return ok(result);
    },
    async getContextUsage(_sessionId) {
      const usage: ContextUsageDto = {
        sections: [
          { name: "SystemPrompt", tokens: 120 },
          { name: "History", tokens: 80 },
          { name: "ToolResults", tokens: 40 },
        ],
        totalTokens: 240,
        budgetTokens: 32768,
        pruneRecords: [],
        cacheHitRatio: null,
        cacheReadTokens: 0,
        cacheWriteTokens: 0,
        cacheSampledCalls: 0,
      };
      return ok(usage);
    },
    async optimizePrompt(_sessionId, draft) {
      const result: PromptOptimizeResultDto = {
        optimized: `[优化] ${draft}`,
      };
      return ok(result);
    },
    async stewardGetAttachmentLimit() {
      // Mirror the backend default (app_settings override absent in tests).
      return ok(10 * 1024 * 1024);
    },
    async stewardGetSettings(_sessionId) {
      const settings: StewardSettingsDto = {
        soul: { content: null, maxLength: 16000 },
        binding: { mode: "none", providerId: null, modelId: null, agentProfileId: null },
        runStatus: { state: "idle", label: "idle" },
        todoList: [],
        messageStats: { total: 0, clearedAt: null },
      };
      return ok(settings);
    },
    async stewardUpdateSoul(_sessionId, _content) {
      return ok(null);
    },
    async stewardUpdateBinding(_sessionId, _mode, _providerId, _modelId, _agentProfileId) {
      return ok(null);
    },
    async stewardClearMessages(_sessionId) {
      return ok(null);
    },
    async stewardBatchDeleteMessages(_sessionId, _messageIds) {
      return ok(null);
    },
    async stewardGetAppSnapshot() {
      const snap: AppStateSnapshotDto = {
        providers: [],
        roles: [],
        teams: [],
        agentProfiles: [],
        sessions: [],
        recentEvents: [],
        memoryEntries: [],
        promptVersions: [],
        evolutionCycles: [],
      };
      return ok(snap);
    },

    async stewardProposeConfigChange(_target: ConfigTargetInput, _intent: string) {
      const proposal: ConfigProposalDto = {
        proposalId: nextId("proposal"),
        targetType: "role",
        targetId: "td",
        diffPreview: "--- before\n+++ after\n",
        createdAt: Date.now(),
      };
      return ok(proposal);
    },
    async stewardConfirmConfigChange(_proposalId: string) {
      const result: ConfigChangeResultDto = {
        proposalId: "td",
        snapshotId: nextId("snapshot"),
        targetType: "role",
        targetId: "td",
      };
      return ok(result);
    },
    async stewardCancelConfigChange(_sessionId: string, _proposalId: string) {
      return ok(null);
    },
    async stewardRollbackConfigChange(_snapshotId: string) {
      return ok(null);
    },

    async stewardGetDevTeam() {
      const team: DevTeamDto = {
        teamId: "steward_dev_team",
        stewardId: "steward",
        createdAt: Date.now(),
        bindings: [],
      };
      return ok(team);
    },
    async stewardSetDevRoleBinding(_binding: DevRoleBindingInput) {
      return ok(null);
    },
    async stewardListCycleTasks(_cycleId: string) {
      return ok([] as EvolutionTaskDto[]);
    },

    async stewardCleanseData(_scope: CleanseScopeInput, _rules: CleanseRulesInput) {
      const report: CleanseReportDto = {
        poolId: nextId("pool"),
        inputCount: 0,
        outputCount: 0,
        durationMs: 0,
        uncoveredKinds: [],
      };
      return ok(report);
    },
    async stewardListDataPools() {
      return ok([] as EvolutionDataPoolDto[]);
    },
    async stewardTriggerEvolution(_instruction: string) {
      return ok({
        id: 'cycle-test',
        triggerSource: 'user',
        triggerContext: '',
        phase: 'cleanse',
        status: 'running',
        createdAt: 0,
      } as EvolutionCycleDto);
    },
    async stewardListCycles(_status: string | null) {
      return ok([] as EvolutionCycleDto[]);
    },
    async stewardGetCycle(_cycleId: string) {
      return ok({
        cycle: {
          id: 'cycle-test',
          triggerSource: 'user',
          triggerContext: '',
          phase: 'cleanse',
          status: 'running',
          createdAt: 0,
        },
        tasks: [],
        artifacts: [],
      } as CycleDetailDto);
    },
    async stewardCancelCycle(_cycleId: string) {
      return ok(null);
    },
    async stewardListArtifacts(_cycleId: string | null, _status: string | null) {
      return ok([] as EvolutionArtifactDto[]);
    },
    async stewardGetArtifact(_artifactId: string) {
      return ok({
        id: 'artifact-test',
        taskId: 'task-test',
        producedByRole: 'steward',
        artifactType: 'research_report',
        content: {},
        status: 'pending_review',
        createdAt: 0,
      } as EvolutionArtifactDto);
    },
    async stewardResolveGate(_artifactId: string, _decision: GateDecisionDto) {
      return ok({
        kind: 'merged',
        rollbackHandle: 'config:test',
      } as ResolveOutcomeDto);
    },
    async stewardResolveGateBatch(_cycleId: string, _decision: GateDecisionDto) {
      return ok([] as ResolveOutcomeDto[]);
    },
    async stewardListGatePending() {
      return ok([] as EvolutionArtifactDto[]);
    },
    async stewardListEvents(
      _aggregateId: string | null,
      _kindPrefix: string | null,
      _limit: number | null,
    ) {
      return ok([] as StewardEventDto[]);
    },
    async stewardSetOnlineAuthorization(_authorized: boolean) {
      return ok(null);
    },
    async sandboxRunCode(request) {
      const limits = request.limits ?? {
        timeoutSecs: 120,
        cpuPercent: null,
        memoryMb: null,
        networkEnabled: false,
      };
      const now = Date.now();
      const task = {
        id: nextId("sbx"),
        taskType: "run_code",
        runtime: request.runtime,
        status: "succeeded",
        source: request.source,
        submitter: "workbench",
        authorizedDirs: request.authorizedDirs,
        limits,
        stdout: "",
        stderr: "",
        stdoutRef: null,
        stderrRef: null,
        stdoutTruncated: false,
        stderrTruncated: false,
        artifactRef: null,
        artifactRetryable: false,
        exitInfo: "exit 0",
        durationMs: 10,
        usage: { cpuTimeMs: 120, peakMemoryMb: 64 },
        createdAt: now,
        finishedAt: now,
      };
      tdState.sandboxTasks.unshift(task);
      return ok(task);
    },
    async sandboxBuildApp(request) {
      const limits = request.limits ?? {
        timeoutSecs: 120,
        cpuPercent: null,
        memoryMb: null,
        networkEnabled: false,
      };
      const mounted = (tdState.workspaces.find((w) => w.isActive) ?? tdState.workspaces[0])
        ?.directories?.filter((d) => d.mounted) ?? [];
      if (mounted.length === 0) {
        return err(
          "sandbox.dir_not_authorized",
          "the active workspace has no mounted work directories to build against",
        );
      }
      const now = Date.now();
      const task = {
        id: nextId("sbx"),
        taskType: "build_app",
        runtime: request.runtime,
        status: "succeeded",
        source: request.source,
        submitter: "workbench",
        authorizedDirs: mounted.map((d) => d.absPath),
        limits,
        stdout: "",
        stderr: "",
        stdoutRef: null,
        stderrRef: null,
        stdoutTruncated: false,
        stderrTruncated: false,
        artifactRef: null,
        artifactRetryable: false,
        exitInfo: "exit 0",
        durationMs: 10,
        usage: { cpuTimeMs: 900, peakMemoryMb: 256 },
        createdAt: now,
        finishedAt: now,
      };
      tdState.sandboxTasks.unshift(task);
      return ok(task);
    },
    async sandboxRunWorkbenchTarget(request) {
      const limits = request.limits ?? {
        timeoutSecs: 120,
        cpuPercent: null,
        memoryMb: null,
        networkEnabled: false,
      };
      const mounted =
        (tdState.workspaces.find((w) => w.isActive) ?? tdState.workspaces[0])
          ?.directories?.filter((d) => d.mounted) ?? [];
      if (mounted.length === 0) {
        return err("sandbox.dir_not_authorized", "no mounted work directories");
      }
      const now = Date.now();
      const task = {
        id: nextId("sbx"),
        taskType: request.isProject ? "build_app" : "run_code",
        runtime: request.runtime,
        status: "succeeded",
        source: request.isProject ? "" : `// ${request.targetPath}`,
        submitter: "workbench",
        authorizedDirs: mounted.map((d) => d.absPath),
        limits,
        stdout: "",
        stderr: "",
        stdoutRef: null,
        stderrRef: null,
        stdoutTruncated: false,
        stderrTruncated: false,
        artifactRef: null,
        artifactRetryable: false,
        exitInfo: "exit 0",
        durationMs: 10,
        usage: null,
        createdAt: now,
        finishedAt: now,
      };
      tdState.sandboxTasks.unshift(task);
      return ok(task);
    },
    async sandboxListTasks(limit) {
      const cap = Math.min(limit ?? 50, 200);
      return ok(tdState.sandboxTasks.slice(0, cap));
    },
    async sandboxGetTask(taskId) {
      const task = tdState.sandboxTasks.find((t) => t.id === taskId);
      return task
        ? ok(task)
        : err("sandbox.task_not_found", `no sandbox task ${taskId}`);
    },
    async sandboxCancelTask(taskId) {
      const task = tdState.sandboxTasks.find((t) => t.id === taskId);
      if (!task) return err("sandbox.task_not_found", `no sandbox task ${taskId}`);
      const terminal = ["succeeded", "failed", "timed_out", "cancelled"];
      if (!terminal.includes(task.status)) {
        task.status = "cancelled";
        task.finishedAt = Date.now();
        task.exitInfo = "cancelled by user";
      }
      return ok(null);
    },
    async sandboxRetryArtifact(taskId) {
      const task = tdState.sandboxTasks.find((t) => t.id === taskId);
      if (!task) return err("sandbox.task_not_found", `no sandbox task ${taskId}`);
      if (task.artifactRetryable) {
        task.artifactRetryable = false;
        task.artifactRef = `C:\\sandbox\\${task.id}\\out.zip`;
      }
      return ok(task);
    },
    async sandboxListRuntimes() {
      return ok(tdState.sandboxRuntimes);
    },
    async evolutionDryRunPreview(request) {
      return ok({
        tier: request.tier ?? "L0",
        diffs: [],
        affectedComponents: [],
        summary: "dry-run preview skeleton (test-double)",
      });
    },
    // Terminal commands (ADR-0024 Part B): test-double stubs — no real pty.
    async terminalCreate(_cwd?: string | null) {
      return ok({ id: `term-${Date.now()}`, cwd: _cwd ?? "/home", cwd_source: "explicit" as const });
    },
    async terminalWrite(_id: string, _data: string) {
      return ok(null);
    },
    async terminalResize(_id: string, _cols: number, _rows: number) {
      return ok(null);
    },
    async terminalKill(_id: string) {
      return ok(null);
    },
    async resolveHomeDir() {
      return ok("/home");
    },
    async getSandboxEndpointInfo() {
      return ok({ url: "http://127.0.0.1:8819", source: "default" as const });
    },
    async productList(_kind?: string | null, _workspaceId?: string | null, _sessionId?: string | null) {
      return ok([]);
    },
    async productRead(_productId: number) {
      return ok("");
    },
    async lspGetConfigs() {
      return ok([]);
    },
    async lspSetConfig(_config: unknown) {
      return ok(null);
    },
    async lspGetStatuses() {
      return ok([]);
    },
    async lspRedetect(_language: string) {
      return ok(null);
    },
    async lspConfigSource(_language: string) {
      return ok({ language: _language, source: "default" });
    },
    async lspStart(_language: string, _rootUri: string) {
      return ok(null);
    },
    async lspStop(_language: string) {
      return ok(null);
    },
    async lspRestart(_language: string, _rootUri: string) {
      return ok(null);
    },
    async lspLogTail(_n: number) {
      return ok([] as string[]);
    },
    async lspInstall(_language: string) {
      return ok({
        serverId: "basedpyright",
        version: "global",
        command: "basedpyright-langserver",
        args: ["--stdio"],
      });
    },
    async lspInstallStatus() {
      return ok([] as string[]);
    },
    async lspReferencesStream(
      _language: string,
      _rootUri: string,
      _uri: string,
      _req: unknown,
      onMessage: { onmessage?: (msg: LspRefStreamMessageDto) => void },
    ) {
      onMessage.onmessage?.({
        kind: "batch",
        source: "lsp",
        precision: "precise",
        items: [
          { uri: "file:///C:/ws/a.ts", range: { start: { line: 0, character: 0 }, end: { line: 0, character: 3 } } },
        ],
      });
      onMessage.onmessage?.({ kind: "done", total: 1 });
      return ok(null);
    },
    async lspIndex(_language: string, _rootUri: string) {
      return ok({ language: "typescript", documents: 42 });
    },
    async lspPluginsList() {
      return ok([] as LspPluginSummaryDto[]);
    },
    async lspPrepareCallHierarchy(_language: string, _rootUri: string, _uri: string, _req: { id: number; seq: number; line: number; character: number }) {
      return ok([] as LspCallHierarchyItemDto[]);
    },
    async lspIncomingCalls(_language: string, _rootUri: string, _uri: string, _req: { id: number; seq: number; line: number; character: number }, _item: unknown) {
      return ok([] as LspIncomingCallDto[]);
    },
    async lspOutgoingCalls(_language: string, _rootUri: string, _uri: string, _req: { id: number; seq: number; line: number; character: number }, _item: unknown) {
      return ok([] as LspOutgoingCallDto[]);
    },
    async lspOpenVirtual(_language: string, _rootUri: string, _uri: string) {
      return ok({ outcome: "notResolved" } as LspVirtualOpenDto);
    },
    async lspPrepareTypeHierarchy(_language: string, _rootUri: string, _uri: string, _req: { id: number; seq: number; line: number; character: number }) {
      return ok([] as LspCallHierarchyItemDto[]);
    },
    async lspSupertypes(_language: string, _rootUri: string, _uri: string, _req: { id: number; seq: number; line: number; character: number }, _item: unknown) {
      return ok([] as LspCallHierarchyItemDto[]);
    },
    async lspSubtypes(_language: string, _rootUri: string, _uri: string, _req: { id: number; seq: number; line: number; character: number }, _item: unknown) {
      return ok([] as LspCallHierarchyItemDto[]);
    },
    async lspCancel(_id: number) {
      return ok(null);
    },
    async lspCompletion(_language: string, _rootUri: string, _uri: string, _req: { id: number; seq: number; line: number; character: number }) {
      return ok(null);
    },
    async lspHover(_language: string, _rootUri: string, _uri: string, _req: { id: number; seq: number; line: number; character: number }) {
      return ok([] as LspHoverDto[]);
    },
    async lspClassFileContents(_language: string, _rootUri: string, _uri: string) {
      // Virtual class-file documents (jdt://) resolve to their source text.
      return ok("public class VirtualSource {\n}\n");
    },
    async lspDefinition(_language: string, _rootUri: string, _uri: string, _req: { id: number; seq: number; line: number; character: number }) {
      return ok(null as LspNavLocationsDto | null);
    },
    async lspDeclaration(_language: string, _rootUri: string, _uri: string, _req: { id: number; seq: number; line: number; character: number }) {
      return ok(null as LspNavLocationsDto | null);
    },
    async lspReferences(_language: string, _rootUri: string, _uri: string, _req: { id: number; seq: number; line: number; character: number }) {
      return ok({ source: "lsp", precision: "precise", items: [] } as LspNavLocationsDto);
    },
    async lspSignatureHelp(_language: string, _rootUri: string, _uri: string, _req: { id: number; seq: number; line: number; character: number }) {
      return ok(null);
    },
    async lspFormatting(_language: string, _rootUri: string, _uri: string, _req: { id: number; seq: number }) {
      return ok(null);
    },
    async lspDocumentSymbols(_language: string, _rootUri: string, _uri: string, _req: { id: number; seq: number }) {
      return ok({ source: "lsp", precision: "precise", items: [] } as LspNavDocSymbolsDto);
    },
    async lspPrepareRename(_language: string, _rootUri: string, _uri: string, _req: { id: number; seq: number; line: number; character: number }) {
      return ok(null);
    },
    async lspRename(_language: string, _rootUri: string, _uri: string, _req: { id: number; seq: number; line: number; character: number; newName: string }) {
      return ok(null);
    },
    async lspWorkspaceSymbols(_language: string, _rootUri: string, _req: { id: number; query: string }) {
      return ok({ source: "lsp", precision: "precise", items: [] } as LspNavWsSymbolsDto);
    },
    async lspTypeDefinition(_language: string, _rootUri: string, _uri: string, _req: { id: number; seq: number; line: number; character: number }) {
      return ok(null as LspNavLocationsDto | null);
    },
    async lspImplementation(_language: string, _rootUri: string, _uri: string, _req: { id: number; seq: number; line: number; character: number }) {
      return ok(null as LspNavLocationsDto | null);
    },
    async lspCodeAction(_language: string, _rootUri: string, _uri: string, _req: { id: number; seq: number; line: number; character: number; diagnostics: unknown }) {
      return ok([]);
    },
    async lspDidOpen(_language: string, _rootUri: string, _uri: string, _languageId: string, _seq: number, _text: string) {
      return ok(null);
    },
    async lspDidChange(_language: string, _rootUri: string, _uri: string, _seq: number, _changes: { range?: [number, number, number, number] | null; text: string }[]) {
      return ok(null);
    },
    async lspDidClose(_language: string, _rootUri: string, _uri: string) {
      return ok(null);
    },
    async lspDidSave(_language: string, _rootUri: string, _uri: string, _text: string) {
      return ok(null);
    },
    async sdkListConfigs() {
      return ok([]);
    },
    async sdkListBuilds() {
      return ok([]);
    },
  };
  return cmds;
}
