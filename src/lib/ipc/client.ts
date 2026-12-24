/**
 * Typed IPC client: unwraps specta `Result` into data-or-thrown-error and
 * allows tests to swap the underlying command set (ipc-contract rule:
 * tests never touch the real Tauri runtime).
 */
import {
  commands as production,
  type AgentDetailDto,
  type AgentOptionDto,
  type AgentRefDto,
  type AgentRefInput,
  type AsrModelDto,
  type AttachmentDto,
  type ContextInjectionDto,
  type ContextInjectionInput,
  type ConversationDto,
  type ConversationInput,
  type ConversationUpdateInput,
  type CrossSearchOutcomeDto,
  type DiffResultDto,
  type EventDto,
  type EvolutionSettingsDto,
  type FileReferenceDto,
  type InjectableRuleDto,
  type InjectableSessionDto,
  type IpcError,
  type IsolationViolationDto,
  type JsonValue,
  type LayoutSnapshotDto,
  type OrphanSessionDto,
  type IdleProposalSettingsInput,
  type RecentWorkspaceDto,
  type RemoveWorkspaceResult,
  type Result,
  type RunDto,
  type ScheduleDto,
  type ScheduleInput,
  type SandboxBuildAppRequest,
  type SandboxRunCodeRequest,
  type SandboxRunWorkbenchTargetRequest,
  type SandboxTaskDto,
  type EvolutionDryRunPreviewRequest,
  type EvolutionDryRunDto,
  type EditorQaRequestDto,
  type ProductRecordDto,
  type TodoItemDto,
  type WorkspaceEntryDto,
  type CleanseRulesInput,
  type CleanseScopeInput,
  type ConfigTargetInput,
  type DevRoleBindingInput,
  type GateDecisionDto,
  type BindingModeDto,
  type StewardAttachmentDto,
  type StewardContextUsageDto,
  type StewardContextUsageSectionDto,
  type StewardPruneRecordDto,
  type StewardPromptOptimizeResultDto,
  type RestoreArchivedResult,
  type LspServerConfigDto,
  type LspServerStatusDto,
  type LspContentChangeDto,
  type LspPosReq,
  type LspDocReq,
  type LspRenameReq,
  type LspCodeActionReq,
  type LspWsSymbolReq,
  type LspRefStreamMessageDto,
  type LspInstallReportDto,
  type LspCallHierarchyItemDto,
  type ConfigSourceDto,
} from "./bindings.gen";

/** Structured IPC failure — `code` is stable and maps to i18n keys. */
export class IpcCommandError extends Error {
  readonly code: string;
  readonly details?: unknown;
  constructor(code: string, message: string, details?: unknown) {
    super(message);
    this.name = "IpcCommandError";
    this.code = code;
    this.details = details;
  }
}

type Commands = typeof production;

function unwrap<T>(pending: Promise<Result<T, IpcError>>): Promise<T> {
  return pending.then((r) => {
    if (r.status === "ok") return r.data;
    const e = r.error.generic;
    throw new IpcCommandError(e.code, e.message, e.details);
  });
}

let current: Commands = production;

/** Test-only: replace one or more commands with doubles. Merges over the
 * current set so stacked injections keep earlier doubles intact. */
export function injectIpcCommands(overrides: Partial<Commands>): void {
  current = { ...current, ...overrides };
}

/** Test-only: restore the production command set. */
export function resetIpcCommands(): void {
  current = production;
}

export const ipc = {
  createSession: () => unwrap(current.createSession()),
  listSessions: () => unwrap(current.listSessions()),
  resumeSession: (sessionId: string) => unwrap(current.resumeSession(sessionId)),
  listEvents: (sessionId: string, afterSeq: number) =>
    unwrap(current.listEvents(sessionId, afterSeq)),
  rollbackSessionEvents: (sessionId: string, toSeq: number) =>
    unwrap(current.rollbackSessionEvents(sessionId, toSeq)),
  listRollbackPoints: (sessionId: string) =>
    unwrap(current.listRollbackPoints(sessionId)),
  submitTask: (sessionId: string, input: string, quotedEventSeq?: number | null) =>
    unwrap(current.submitTask(sessionId, input, quotedEventSeq ?? null)),
  askSideQuestion: (
    sessionId: string,
    question: string,
    memberRoleId?: string | null,
    contextSeq?: number | null,
  ) => unwrap(current.askSideQuestion(sessionId, question, memberRoleId ?? null, contextSeq ?? null)),
  askEditorQuestion: (request: EditorQaRequestDto) => unwrap(current.askEditorQuestion(request)),
  cancelEditorQuestion: (requestId: string) => unwrap(current.cancelEditorQuestion(requestId)),
  steerSession: (sessionId: string, text: string, expectedTurnId?: string | null) =>
    unwrap(current.steerSession(sessionId, text, expectedTurnId ?? null)),
  enqueueMessage: (sessionId: string, input: string) =>
    unwrap(current.enqueueMessage(sessionId, input)),
  listMessageQueue: (sessionId: string) =>
    unwrap(current.listMessageQueue(sessionId)),
  cancelMessageQueueItem: (id: string) =>
    unwrap(current.cancelMessageQueueItem(id)),
  clearMessageQueue: (sessionId: string) =>
    unwrap(current.clearMessageQueue(sessionId)),
  createTask: (title: string, description: string) =>
    unwrap(current.createTask(title, description)),
  listTasks: (status: string | null, workspaceId: string | null) => unwrap(current.listTasks(status, workspaceId)),
  updateTaskStatus: (taskId: string, status: string) =>
    unwrap(current.updateTaskStatus(taskId, status)),
  deleteTask: (taskId: string) => unwrap(current.deleteTask(taskId)),
  getRun: (runId: string) => unwrap(current.getRun(runId)),
  listRunsByTask: (taskId: string) => unwrap(current.listRunsByTask(taskId)),
  listPendingApprovals: (workspaceId: string | null) => unwrap(current.listPendingApprovals(workspaceId)),
  resolveApproval: (approvalId: string, approved: boolean) =>
    unwrap(current.resolveApproval(approvalId, approved)),
  listProposals: (workspaceId: string | null) => unwrap(current.listProposals(workspaceId)),
  resolveProposal: (proposalId: string, approved: boolean) =>
    unwrap(current.resolveProposal(proposalId, approved)),
  idleCheck: () => unwrap(current.idleCheck()),
  getIdleProposalSettings: () => unwrap(current.getIdleProposalSettings()),
  setIdleProposalSettings: (input: IdleProposalSettingsInput) =>
    unwrap(current.setIdleProposalSettings(input)),
  listDir: (path: string, workspaceId?: string | null) =>
    unwrap(current.listDir(path, workspaceId ?? null)),
  readFile: (path: string, workspaceId?: string | null) =>
    unwrap(current.readFile(path, workspaceId ?? null)),
  probeSourcePath: (target: string) => unwrap(current.probeSourcePath(target)),
  readExternalFile: (absPath: string) => unwrap(current.readExternalFile(absPath)),
  resolveAuthorization: (input: {
    authorizationId: string;
    decision: "grant_once" | "grant_session" | "deny";
  }) => unwrap(current.resolveAuthorization(input)),
  setAgentAuthPolicy: (roleId: string, policy: "authorize" | "deny" | "unset") =>
    unwrap(current.setAgentAuthPolicy(roleId, policy)),
  listPendingAuthorizations: (sessionId: string) =>
    unwrap(current.listPendingAuthorizations(sessionId)),
  getConversationDetail: (sessionId: string) =>
    unwrap(current.getConversationDetail(sessionId)),
  writeFile: (path: string, content: string, workspaceId?: string | null) =>
    unwrap(current.writeFile(path, content, workspaceId ?? null)),
  createFile: (path: string, content: string, workspaceId?: string | null) =>
    unwrap(current.createFile(path, content, workspaceId ?? null)),
  createDir: (path: string, workspaceId?: string | null) =>
    unwrap(current.createDir(path, workspaceId ?? null)),
  deletePath: (path: string, workspaceId?: string | null) =>
    unwrap(current.delete(path, workspaceId ?? null)),
  renamePath: (from: string, to: string, workspaceId?: string | null) =>
    unwrap(current.rename(from, to, workspaceId ?? null)),
  copyPath: (from: string, to: string, workspaceId?: string | null) =>
    unwrap(current.copy(from, to, workspaceId ?? null)),
  gitStatus: (workspaceId?: string | null) => unwrap(current.gitStatus(workspaceId ?? null)),
  gitLog: (limit: number, workspaceId?: string | null) =>
    unwrap(current.gitLog(limit, workspaceId ?? null)),
  gitStage: (paths: string[], workspaceId?: string | null) =>
    unwrap(current.gitStage(paths, workspaceId ?? null)),
  gitCommit: (message: string, workspaceId?: string | null) =>
    unwrap(current.gitCommit(message, workspaceId ?? null)),
  gitPush: (remote: string, branch: string, workspaceId?: string | null) =>
    unwrap(current.gitPush(remote, branch, workspaceId ?? null)),
  gitWorktrees: (workspaceId?: string | null) => unwrap(current.gitWorktrees(workspaceId ?? null)),
  gitDiff: (path: string, staged: boolean, workspaceId?: string | null) =>
    unwrap(current.gitDiff(path, staged, workspaceId ?? null)),
  gitStagedDiff: (workspaceId?: string | null) =>
    unwrap(current.gitStagedDiff(workspaceId ?? null)),
  listCommitAgents: () => unwrap(current.listCommitAgents()),
  aiCommitGenerate: (
    workspaceId: string | null,
    roleAgent?: { kind: string; id: string },
    requestId?: string,
  ) => unwrap(current.aiCommitGenerate(workspaceId, roleAgent ?? null, requestId ?? null)),
  aiCommitCancel: (requestId: string) => unwrap(current.aiCommitCancel(requestId)),
  getWorkspace: () => unwrap(current.getWorkspace()),
  setWorkspace: (path: string) => unwrap(current.setWorkspace(path)),
  createSchedule: (name: string, cronExpr: string, taskTitle: string, taskDescription: string) =>
    unwrap(current.createSchedule(name, cronExpr, taskTitle, taskDescription)),
  listSchedules: (workspaceId: string | null) => unwrap(current.listSchedules(workspaceId)),
  toggleSchedule: (scheduleId: string, enabled: boolean) =>
    unwrap(current.toggleSchedule(scheduleId, enabled)),
  deleteSchedule: (scheduleId: string) => unwrap(current.deleteSchedule(scheduleId)),
  upsertProvider: (provider: Parameters<Commands["upsertProvider"]>[0]) =>
    unwrap(current.upsertProvider(provider)),
  listProviders: () => unwrap(current.listProviders()),
  deleteProvider: (providerId: string, force: boolean = false) =>
    unwrap(current.deleteProvider(providerId, force)),
  testProviderConnection: (input: Parameters<Commands["testProviderConnection"]>[0]) =>
    unwrap(current.testProviderConnection(input)),
  listProviderModels: (input: Parameters<Commands["listProviderModels"]>[0]) =>
    unwrap(current.listProviderModels(input)),
  setSensitiveTools: (patterns: string[]) => unwrap(current.setSensitiveTools(patterns)),
  getSensitiveTools: () => unwrap(current.getSensitiveTools()),
  setOnlineAuthorized: (authorized: boolean) =>
    unwrap(current.setOnlineAuthorized(authorized)),
  getOnlineAuthorized: () => unwrap(current.getOnlineAuthorized()),
  listAgentProfiles: () => unwrap(current.listAgentProfiles()),
  upsertAgentProfile: (profile: Parameters<Commands["upsertAgentProfile"]>[0]) =>
    unwrap(current.upsertAgentProfile(profile)),
  deleteAgentProfile: (profileId: string) =>
    unwrap(current.deleteAgentProfile(profileId)),
  checkCliAgent: (profileId: string) => unwrap(current.checkCliAgent(profileId)),
  checkCommandAvailable: (command: string) => unwrap(current.checkCommandAvailable(command)),
  listRoles: () => unwrap(current.listRoles()),
  upsertRole: (role: Parameters<Commands["upsertRole"]>[0]) => unwrap(current.upsertRole(role)),
  deleteRole: (roleId: string, force: boolean = false) =>
    unwrap(current.deleteRole(roleId, force)),
  seedBuiltinRoles: () => unwrap(current.seedBuiltinRoles()),
  generateRole: (
    description: string,
    binding: Parameters<Commands["generateRole"]>[1],
  ) => unwrap(current.generateRole(description, binding)),
  getRoleDirectorBinding: () => unwrap(current.getRoleDirectorBinding()),
  setRoleDirectorBinding: (
    binding: Parameters<Commands["setRoleDirectorBinding"]>[0],
  ) => unwrap(current.setRoleDirectorBinding(binding)),
  getRoutingRules: () => unwrap(current.getRoutingRules()),
  setRoutingRules: (rules: Parameters<Commands["setRoutingRules"]>[0]) =>
    unwrap(current.setRoutingRules(rules)),
  routeCapability: (request: Parameters<Commands["routeCapability"]>[0]) =>
    unwrap(current.routeCapability(request)),
  listTeams: () => unwrap(current.listTeams()),
  upsertTeam: (team: Parameters<Commands["upsertTeam"]>[0]) => unwrap(current.upsertTeam(team)),
  deleteTeam: (teamId: string) => unwrap(current.deleteTeam(teamId)),
  listWhiteboardNotes: (sessionId: string) => unwrap(current.listWhiteboardNotes(sessionId)),
  formTeam: (task: string, sessionId: string | null) => unwrap(current.formTeam(task, sessionId)),
  previewTeam: (task: string) => unwrap(current.previewTeam(task)),
  runTeamOnTask: (taskId: string, teamId: string) => unwrap(current.runTeamOnTask(taskId, teamId)),
  stewardConfirmTaskDispatch: (taskId: string, teamId: string, confirmed: boolean) =>
    unwrap(current.stewardConfirmTaskDispatch(taskId, teamId, confirmed)),
  stewardConfirmConversationMessage: (pendingId: string, confirmed: boolean) =>
    unwrap(current.stewardConfirmConversationMessage(pendingId, confirmed)),
  runTeamSession: (sessionId: string, teamId: string, task: string) =>
    unwrap(current.runTeamSession(sessionId, teamId, task)),
  listIntegrations: () => unwrap(current.listIntegrations()),
  listMcpServers: () => unwrap(current.listMcpServers()),
  upsertMcpServer: (input: Parameters<Commands["upsertMcpServer"]>[0]) =>
    unwrap(current.upsertMcpServer(input)),
  deleteMcpServer: (id: string) => unwrap(current.deleteMcpServer(id)),
  setMcpServerEnabled: (id: string, enabled: boolean) =>
    unwrap(current.setMcpServerEnabled(id, enabled)),
  approveMcpServer: (id: string) => unwrap(current.approveMcpServer(id)),
  listMcpTools: (serverId: string) => unwrap(current.listMcpTools(serverId)),
  upsertIntegration: (input: Parameters<Commands["upsertIntegration"]>[0]) =>
    unwrap(current.upsertIntegration(input)),
  deleteIntegration: (integrationId: string) =>
    unwrap(current.deleteIntegration(integrationId)),
  testIntegration: (integrationId: string) =>
    unwrap(current.testIntegration(integrationId)),
  pluginList: () => unwrap(current.pluginList()),
  pluginInstallFromPath: (path: string) => unwrap(current.pluginInstallFromPath(path)),
  pluginUninstall: (pluginId: string) => unwrap(current.pluginUninstall(pluginId)),
  pluginOpenDir: () => unwrap(current.pluginOpenDir()),
  pluginEditorCall: (pluginId: string, method: string, params: JsonValue) =>
    unwrap(current.pluginEditorCall(pluginId, method, params)),
  pluginConfigCall: (pluginId: string, method: string, params: JsonValue) =>
    unwrap(current.pluginConfigCall(pluginId, method, params)),
  appSettingGet: (key: string) => unwrap(current.appSettingGet(key)),
  appSettingSet: (key: string, value: string) => unwrap(current.appSettingSet(key, value)),
  getViewScope: (surface: string) => unwrap(current.getViewScope(surface)),
  setViewScope: (surface: string, scope: string) => unwrap(current.setViewScope(surface, scope)),
  createConversation: (input: ConversationInput) => unwrap(current.createConversation(input)),
  listConversations: (kind: string | null, workspaceId: string | null) =>
    unwrap(current.listConversations(kind, workspaceId)),
  getConversation: (sessionId: string) => unwrap(current.getConversation(sessionId)),
  setConversationAgent: (sessionId: string, agent: AgentRefInput | null) =>
    unwrap(current.setConversationAgent(sessionId, agent)),
  listAgentOptions: () => unwrap(current.listAgentOptions()),
  updateConversation: (sessionId: string, input: ConversationUpdateInput) =>
    unwrap(current.updateConversation(sessionId, input)),
  addConversationAgent: (sessionId: string, agent: AgentRefInput) =>
    unwrap(current.addConversationAgent(sessionId, agent)),
  removeConversationAgent: (sessionId: string, agent: AgentRefInput) =>
    unwrap(current.removeConversationAgent(sessionId, agent)),
  deleteConversation: (sessionId: string) =>
    unwrap(current.deleteConversation(sessionId)),
  clearConversations: (workspaceId: string | null) =>
    unwrap(current.clearConversations(workspaceId)),
  listArchivedConversations: () => unwrap(current.listArchivedConversations()),
  restoreArchivedConversation: (sessionId: string) =>
    unwrap(current.restoreArchivedConversation(sessionId)),
  deleteArchivedConversation: (sessionId: string) =>
    unwrap(current.deleteArchivedConversation(sessionId)),
  getAgentDetail: (agentKind: string, agentId: string) =>
    unwrap(current.getAgentDetail(agentKind, agentId)),
  submitMessage: (
    sessionId: string,
    text: string,
    attachmentIds: string[],
    routeTargetAgentIds?: string[] | null,
    contextInjectionIds?: string[] | null,
    quotedEventSeq?: number | null,
  ) =>
    unwrap(
      current.submitMessage(
        sessionId,
        text,
        attachmentIds,
        routeTargetAgentIds ?? null,
        contextInjectionIds ?? null,
        quotedEventSeq ?? null,
      ),
    ),
  stopConversation: (sessionId: string) => unwrap(current.stopConversation(sessionId)),
  rememberMemory: (
    content: string,
    tags: string[],
    kind: string,
    userProfile: boolean,
    roleId?: string | null,
    sourceSessionId?: string | null,
    scope?: string | null,
  ) =>
    unwrap(
      current.rememberMemory(
        content,
        tags,
        kind,
        userProfile,
        roleId ?? null,
        sourceSessionId ?? null,
        scope ?? null,
      ),
    ),
  recallMemory: (
    query?: string | null,
    tag?: string | null,
    roleId?: string | null,
    limit: number = 20,
  ) =>
    unwrap(
      current.recallMemory(
        query ?? null,
        tag ?? null,
        roleId ?? null,
        limit,
      ),
    ),
  listMemory: (roleId?: string | null, limit: number = 100, scope?: string | null) =>
    unwrap(current.listMemory(roleId ?? null, limit, scope ?? null)),
  listMemoryGrants: (workspaceId?: string | null) =>
    unwrap(current.listMemoryGrants(workspaceId ?? null)),
  decideMemoryGrant: (grantId: string, approve: boolean) =>
    unwrap(current.decideMemoryGrant(grantId, approve)),
  deleteMemory: (id: string) => unwrap(current.deleteMemory(id)),
  memoryEmbeddingCoverage: () => unwrap(current.memoryEmbeddingCoverage()),
  getEvolutionSettings: () => unwrap(current.getEvolutionSettings()),
  setEvolutionSettings: (settings: EvolutionSettingsDto) =>
    unwrap(current.setEvolutionSettings(settings)),
  revokePreference: (preferenceId: string) =>
    unwrap(current.revokePreference(preferenceId)),
  evolutionReloadFrontend: (artifactDir: string) =>
    unwrap(current.evolutionReloadFrontend(artifactDir)),
  listActiveRuns: () => unwrap(current.listActiveRuns()),
  cancelRun: (runId: string) => unwrap(current.cancelRun(runId)),
  saveAttachment: (sessionId: string, name: string, mime: string, dataBase64: string) =>
    unwrap(current.saveAttachment(sessionId, name, mime, dataBase64)),
  listAttachments: (sessionId: string) => unwrap(current.listAttachments(sessionId)),
  deleteAttachment: (attachmentId: string) => unwrap(current.deleteAttachment(attachmentId)),
  upsertSchedule: (input: ScheduleInput) => unwrap(current.upsertSchedule(input)),
  updateSchedule: (scheduleId: string, input: ScheduleInput) =>
    unwrap(current.updateSchedule(scheduleId, input)),
  injectContext: (sessionId: string, input: ContextInjectionInput) =>
    unwrap(current.injectContext(sessionId, input)),
  listInjectableSessions: () => unwrap(current.listInjectableSessions()),
  listInjectableRules: () => unwrap(current.listInjectableRules()),
  transcribeAudio: (audioBase64: string, modelSource?: string | null) =>
    unwrap(current.transcribeAudio(audioBase64, modelSource ?? null)),
  listAsrModels: () => unwrap(current.listAsrModels()),
  listWorkspaces: () => unwrap(current.listWorkspaces()),
  addWorkspace: (path: string) => unwrap(current.addWorkspace(path)),
  removeWorkspace: (id: string) => unwrap(current.removeWorkspace(id)),
  activateWorkspace: (id: string) => unwrap(current.activateWorkspace(id)),
  getActiveWorkspace: () => unwrap(current.getActiveWorkspace()),
  listOrphanSessions: () => unwrap(current.listOrphanSessions()),
  reclaimOrphanSessions: (workspaceId: string) =>
    unwrap(current.reclaimOrphanSessions(workspaceId)),
  workspaceCreate: (name: string, initialPath?: string) =>
    unwrap(current.workspaceCreate(name, initialPath ?? null)),
  workspaceAddDirectory: (path: string) => unwrap(current.workspaceAddDirectory(path)),
  workspaceRemoveDirectory: (workspaceId: string, directoryId: string) =>
    unwrap(current.workspaceRemoveDirectory(workspaceId, directoryId)),
  workspaceMountDirectory: (workspaceId: string, directoryId: string) =>
    unwrap(current.workspaceMountDirectory(workspaceId, directoryId)),
  workspaceUnmountDirectory: (workspaceId: string, directoryId: string) =>
    unwrap(current.workspaceUnmountDirectory(workspaceId, directoryId)),
  workspaceReorderDirectories: (workspaceId: string, directoryIds: string[]) =>
    unwrap(current.workspaceReorderDirectories(workspaceId, directoryIds)),
  workspaceClose: (workspaceId: string, force = false) =>
    unwrap(current.workspaceClose(workspaceId, force)),
  workspaceClosePreview: (workspaceId: string) =>
    unwrap(current.workspaceClosePreview(workspaceId)),
  workspaceSwitch: (workspaceId: string) => unwrap(current.workspaceSwitch(workspaceId)),
  workspaceGetOpen: () => unwrap(current.workspaceGetOpen()),
  terminalCreate: (cwd?: string) => unwrap(current.terminalCreate(cwd ?? null)),
  terminalWrite: (id: string, data: string) => unwrap(current.terminalWrite(id, data)),
  terminalResize: (id: string, cols: number, rows: number) =>
    unwrap(current.terminalResize(id, cols, rows)),
  terminalKill: (id: string) => unwrap(current.terminalKill(id)),
  resolveHomeDir: () => unwrap(current.resolveHomeDir()),
  getSandboxEndpointInfo: () => unwrap(current.getSandboxEndpointInfo()),
  workspaceFocusDirectory: (workspaceId: string, directoryId: string) =>
    unwrap(current.workspaceFocusDirectory(workspaceId, directoryId)),
  pinWorkspace: (id: string) => unwrap(current.pinWorkspace(id)),
  unpinWorkspace: (id: string) => unwrap(current.unpinWorkspace(id)),
  removeRecentWorkspace: (workspaceId: string) =>
    unwrap(current.removeRecentWorkspace(workspaceId)),
  clearRecentWorkspaces: () => unwrap(current.clearRecentWorkspaces()),
  getLayoutSnapshot: () => unwrap(current.getLayoutSnapshot()),
  setLayoutSnapshot: (mode: string, splitWorkspaceIds: [string, string] | null) =>
    unwrap(current.setLayoutSnapshot(mode, splitWorkspaceIds)),
  getRecentWorkspaces: (limit: number) => unwrap(current.getRecentWorkspaces(limit)),
  crossWorkspaceSearch: (query: string, matchContent: boolean) =>
    unwrap(current.crossWorkspaceSearch(query, matchContent)),
  crossWorkspaceReference: (sourceWorkspaceId: string, filePath: string) =>
    unwrap(current.crossWorkspaceReference(sourceWorkspaceId, filePath)),
  crossWorkspaceCompare: (
    workspaceA: string,
    fileA: string,
    workspaceB: string,
    fileB: string,
  ) => unwrap(current.crossWorkspaceCompare(workspaceA, fileA, workspaceB, fileB)),
  detectIsolationViolations: () => unwrap(current.detectIsolationViolations()),

  stewardCreateSession: (title: string) => unwrap(current.stewardCreateSession(title)),
  stewardListSessions: () => unwrap(current.stewardListSessions()),
  stewardEnsureSingletonSession: () => unwrap(current.stewardEnsureSingletonSession()),
  stewardListSessionMessages: (sessionId: string, limit: number) => unwrap(current.stewardListSessionMessages(sessionId, limit)),
  stewardSendMessage: (sessionId: string, text: string, attachmentIds?: string[]) => unwrap(current.stewardSendMessage(sessionId, text, attachmentIds ?? null)),
  stewardSaveAttachment: (sessionId: string, name: string, mime: string, base64: string) => unwrap(current.stewardSaveAttachment(sessionId, name, mime, base64)),
  stewardGetContextUsage: (sessionId: string) => unwrap(current.stewardGetContextUsage(sessionId)),
  stewardOptimizePrompt: (sessionId: string, draft: string) => unwrap(current.stewardOptimizePrompt(sessionId, draft)),
  getContextUsage: (sessionId: string) => unwrap(current.getContextUsage(sessionId)),
  optimizePrompt: (sessionId: string, draft: string) => unwrap(current.optimizePrompt(sessionId, draft)),
  stewardGetAttachmentLimit: () => unwrap(current.stewardGetAttachmentLimit()),
  stewardGetSettings: (sessionId: string) => unwrap(current.stewardGetSettings(sessionId)),
  stewardUpdateSoul: (sessionId: string, content: string) => unwrap(current.stewardUpdateSoul(sessionId, content)),
  stewardUpdateBinding: (sessionId: string, mode: BindingModeDto, providerId: string | null, modelId: string | null, agentProfileId: string | null) => unwrap(current.stewardUpdateBinding(sessionId, mode, providerId, modelId, agentProfileId)),
  stewardClearMessages: (sessionId: string) => unwrap(current.stewardClearMessages(sessionId)),
  stewardBatchDeleteMessages: (sessionId: string, messageIds: string[]) => unwrap(current.stewardBatchDeleteMessages(sessionId, messageIds)),
  stewardGetAppSnapshot: () => unwrap(current.stewardGetAppSnapshot()),
  stewardProposeConfigChange: (target: ConfigTargetInput, intent: string) => unwrap(current.stewardProposeConfigChange(target, intent)),
  stewardConfirmConfigChange: (proposalId: string) => unwrap(current.stewardConfirmConfigChange(proposalId)),
  stewardCancelConfigChange: (sessionId: string, proposalId: string) => unwrap(current.stewardCancelConfigChange(sessionId, proposalId)),
  stewardRollbackConfigChange: (snapshotId: string) => unwrap(current.stewardRollbackConfigChange(snapshotId)),
  stewardGetDevTeam: () => unwrap(current.stewardGetDevTeam()),
  stewardSetDevRoleBinding: (binding: DevRoleBindingInput) => unwrap(current.stewardSetDevRoleBinding(binding)),
  stewardListCycleTasks: (cycleId: string) => unwrap(current.stewardListCycleTasks(cycleId)),
  stewardCleanseData: (scope: CleanseScopeInput, rules: CleanseRulesInput) => unwrap(current.stewardCleanseData(scope, rules)),
  stewardListDataPools: () => unwrap(current.stewardListDataPools()),
  stewardTriggerEvolution: (instruction: string) => unwrap(current.stewardTriggerEvolution(instruction)),
  stewardListCycles: (status: string | null) => unwrap(current.stewardListCycles(status)),
  stewardGetCycle: (cycleId: string) => unwrap(current.stewardGetCycle(cycleId)),
  stewardCancelCycle: (cycleId: string) => unwrap(current.stewardCancelCycle(cycleId)),
  stewardListArtifacts: (cycleId: string | null, status: string | null) => unwrap(current.stewardListArtifacts(cycleId, status)),
  stewardGetArtifact: (artifactId: string) => unwrap(current.stewardGetArtifact(artifactId)),
  stewardResolveGate: (artifactId: string, decision: GateDecisionDto) => unwrap(current.stewardResolveGate(artifactId, decision)),
  stewardResolveGateBatch: (cycleId: string, decision: GateDecisionDto) => unwrap(current.stewardResolveGateBatch(cycleId, decision)),
  stewardListGatePending: () => unwrap(current.stewardListGatePending()),
  stewardListEvents: (aggregateId: string | null, kindPrefix: string | null, limit: number | null) => unwrap(current.stewardListEvents(aggregateId, kindPrefix, limit)),
  stewardSetOnlineAuthorization: (authorized: boolean) => unwrap(current.stewardSetOnlineAuthorization(authorized)),
  sandboxRunCode: (request: SandboxRunCodeRequest) => unwrap(current.sandboxRunCode(request)),
  sandboxBuildApp: (request: SandboxBuildAppRequest) => unwrap(current.sandboxBuildApp(request)),
  sandboxRunWorkbenchTarget: (request: SandboxRunWorkbenchTargetRequest) => unwrap(current.sandboxRunWorkbenchTarget(request)),
  sandboxListTasks: (limit: number | null) => unwrap(current.sandboxListTasks(limit)),
  sandboxGetTask: (taskId: string) => unwrap(current.sandboxGetTask(taskId)),
  sandboxCancelTask: (taskId: string) => unwrap(current.sandboxCancelTask(taskId)),
  sandboxRetryArtifact: (taskId: string) => unwrap(current.sandboxRetryArtifact(taskId)),
  sandboxListRuntimes: () => unwrap(current.sandboxListRuntimes()),
  evolutionDryRunPreview: (request: EvolutionDryRunPreviewRequest) => unwrap(current.evolutionDryRunPreview(request)),
  productList: (kind?: string | null, workspaceId?: string | null, sessionId?: string | null) =>
    unwrap(current.productList(kind ?? null, workspaceId ?? null, sessionId ?? null)),
  productRead: (productId: number) => unwrap(current.productRead(productId)),
  lspGetConfigs: () => unwrap(current.lspGetConfigs()),
  lspSetConfig: (config: LspServerConfigDto) => unwrap(current.lspSetConfig(config)),
  lspGetStatuses: () => unwrap(current.lspGetStatuses()),
  lspRedetect: (language: string) => unwrap(current.lspRedetect(language)),
  lspConfigSource: (language: string) => unwrap(current.lspConfigSource(language)),
  lspStart: (language: string, rootUri: string) => unwrap(current.lspStart(language, rootUri)),
  lspStop: (language: string) => unwrap(current.lspStop(language)),
  lspRestart: (language: string, rootUri: string) => unwrap(current.lspRestart(language, rootUri)),
  lspLogTail: (n: number) => unwrap(current.lspLogTail(n)),
  lspInstall: (language: string) => unwrap(current.lspInstall(language)),
  lspInstallStatus: () => unwrap(current.lspInstallStatus()),
  lspIndex: (language: string, rootUri: string) => unwrap(current.lspIndex(language, rootUri)),
  lspPluginsList: () => unwrap(current.lspPluginsList()),
  sdkListConfigs: () => unwrap(current.sdkListConfigs()),
  sdkListBuilds: () => unwrap(current.sdkListBuilds()),
  lspOpenVirtual: (language: string, rootUri: string, uri: string) =>
    unwrap(current.lspOpenVirtual(language, rootUri, uri)),
  lspPrepareCallHierarchy: (language: string, rootUri: string, uri: string, req: LspPosReq) =>
    unwrap(current.lspPrepareCallHierarchy(language, rootUri, uri, req)),
  lspIncomingCalls: (language: string, rootUri: string, uri: string, req: LspPosReq, item: LspCallHierarchyItemDto) =>
    unwrap(current.lspIncomingCalls(language, rootUri, uri, req, item)),
  lspOutgoingCalls: (language: string, rootUri: string, uri: string, req: LspPosReq, item: LspCallHierarchyItemDto) =>
    unwrap(current.lspOutgoingCalls(language, rootUri, uri, req, item)),
  lspPrepareTypeHierarchy: (language: string, rootUri: string, uri: string, req: LspPosReq) =>
    unwrap(current.lspPrepareTypeHierarchy(language, rootUri, uri, req)),
  lspSupertypes: (language: string, rootUri: string, uri: string, req: LspPosReq, item: LspCallHierarchyItemDto) =>
    unwrap(current.lspSupertypes(language, rootUri, uri, req, item)),
  lspSubtypes: (language: string, rootUri: string, uri: string, req: LspPosReq, item: LspCallHierarchyItemDto) =>
    unwrap(current.lspSubtypes(language, rootUri, uri, req, item)),
  lspReferencesStream: (
    language: string,
    rootUri: string,
    uri: string,
    req: LspPosReq,
    onMessage: import("@tauri-apps/api/core").Channel<LspRefStreamMessageDto>,
  ) => unwrap(current.lspReferencesStream(language, rootUri, uri, req, onMessage)),
  lspCancel: (id: number) => unwrap(current.lspCancel(id)),
  lspCompletion: (language: string, rootUri: string, uri: string, req: LspPosReq) =>
    unwrap(current.lspCompletion(language, rootUri, uri, req)),
  lspHover: (language: string, rootUri: string, uri: string, req: LspPosReq) =>
    unwrap(current.lspHover(language, rootUri, uri, req)),
  lspDefinition: (language: string, rootUri: string, uri: string, req: LspPosReq) =>
    unwrap(current.lspDefinition(language, rootUri, uri, req)),
  lspClassFileContents: (language: string, rootUri: string, uri: string) =>
    unwrap(current.lspClassFileContents(language, rootUri, uri)),
  lspDeclaration: (language: string, rootUri: string, uri: string, req: LspPosReq) =>
    unwrap(current.lspDeclaration(language, rootUri, uri, req)),
  lspReferences: (language: string, rootUri: string, uri: string, req: LspPosReq) =>
    unwrap(current.lspReferences(language, rootUri, uri, req)),
  lspSignatureHelp: (language: string, rootUri: string, uri: string, req: LspPosReq) =>
    unwrap(current.lspSignatureHelp(language, rootUri, uri, req)),
  lspFormatting: (language: string, rootUri: string, uri: string, req: LspDocReq) =>
    unwrap(current.lspFormatting(language, rootUri, uri, req)),
  lspDocumentSymbols: (language: string, rootUri: string, uri: string, req: LspDocReq) =>
    unwrap(current.lspDocumentSymbols(language, rootUri, uri, req)),
  lspPrepareRename: (language: string, rootUri: string, uri: string, req: LspPosReq) =>
    unwrap(current.lspPrepareRename(language, rootUri, uri, req)),
  lspRename: (language: string, rootUri: string, uri: string, req: LspRenameReq) =>
    unwrap(current.lspRename(language, rootUri, uri, req)),
  lspWorkspaceSymbols: (language: string, rootUri: string, req: LspWsSymbolReq) =>
    unwrap(current.lspWorkspaceSymbols(language, rootUri, req)),
  lspTypeDefinition: (language: string, rootUri: string, uri: string, req: LspPosReq) =>
    unwrap(current.lspTypeDefinition(language, rootUri, uri, req)),
  lspImplementation: (language: string, rootUri: string, uri: string, req: LspPosReq) =>
    unwrap(current.lspImplementation(language, rootUri, uri, req)),
  lspCodeAction: (language: string, rootUri: string, uri: string, req: LspCodeActionReq) =>
    unwrap(current.lspCodeAction(language, rootUri, uri, req)),
  lspDidOpen: (language: string, rootUri: string, uri: string, languageId: string, seq: number, text: string) =>
    unwrap(current.lspDidOpen(language, rootUri, uri, languageId, seq, text)),
  lspDidChange: (language: string, rootUri: string, uri: string, seq: number, changes: LspContentChangeDto[]) =>
    unwrap(current.lspDidChange(language, rootUri, uri, seq, changes)),
  lspDidClose: (language: string, rootUri: string, uri: string) =>
    unwrap(current.lspDidClose(language, rootUri, uri)),
  lspDidSave: (language: string, rootUri: string, uri: string, text: string) =>
    unwrap(current.lspDidSave(language, rootUri, uri, text)),
};

export type Ipc = typeof ipc;
export type {
  AgentDetailDto,
  AgentOptionDto,
  AgentRefDto,
  AgentRefInput,
  AsrModelDto,
  AttachmentDto,
  LspCallHierarchyItemDto,
  StewardAttachmentDto,
  StewardContextUsageDto,
  StewardContextUsageSectionDto,
  StewardPruneRecordDto,
  StewardPromptOptimizeResultDto,
  ContextInjectionDto,
  ContextInjectionInput,
  ConversationDto,
  ConversationInput,
  ConversationUpdateInput,
  CrossSearchOutcomeDto,
  DiffResultDto,
  EventDto,
  FileReferenceDto,
  InjectableRuleDto,
  InjectableSessionDto,
  IsolationViolationDto,
  LayoutSnapshotDto,
  OrphanSessionDto,
  RecentWorkspaceDto,
  RunDto,
  ScheduleDto,
  ScheduleInput,
  SandboxBuildAppRequest,
  SandboxRunCodeRequest,
  SandboxRunWorkbenchTargetRequest,
  SandboxTaskDto,
  EvolutionDryRunPreviewRequest,
  EvolutionDryRunDto,
  ProductRecordDto,
  TodoItemDto,
  WorkspaceEntryDto,
  RemoveWorkspaceResult,
  RestoreArchivedResult,
  LspServerConfigDto,
  LspServerStatusDto,
  LspContentChangeDto,
  LspInstallReportDto,
  ConfigSourceDto,
};
