/**
 * Ephemeral UI state only (typescript-react rule: never duplicate IPC data
 * here — server data lives in TanStack Query).
 */
import { create } from "zustand";
import { ipc } from "../ipc/client";
import { measureAsync } from "../perf/metrics";
import type { RunningTaskSummaryDto } from "../ipc/bindings.gen";

export type View = "chat" | "board" | "trace" | "git" | "sandbox" | "approvals" | "scheduler" | "settings" | "plugins" | "steward" | "plugin-config";

/**
 * Which surface owns the main content area: the conversation view (whatever
 * `view` selects) or the workbench (file editor). Mutually exclusive —
 * opening a workspace file flips to "workbench", Alt+H toggles back to "chat".
 */
export type ActiveArea = "chat" | "workbench" | "terminal";

/**
 * The five hand-drawn themes. `paper-light`/`eink-paper`/`grid-notebook` are
 * the light family (no `.dark` class); `chalkboard-dark`/`high-contrast` are
 * the dark family and toggle `.dark` on <html> so legacy `.dark`-scoped rules
 * still apply.
 */
export type Theme = "paper-light" | "eink-paper" | "grid-notebook" | "chalkboard-dark" | "high-contrast";

/** Stable display/cycle order for the 5 themes (eink-paper: design.md §2). */
export const THEME_ORDER: ReadonlyArray<Theme> = [
  "paper-light",
  "eink-paper",
  "grid-notebook",
  "chalkboard-dark",
  "high-contrast",
];

/** Next theme when cycling (used by the legacy toggle affordance + command palette). */
export function nextTheme(theme: Theme): Theme {
  const idx = THEME_ORDER.indexOf(theme);
  return THEME_ORDER[(idx + 1) % THEME_ORDER.length] ?? theme;
}

/** localStorage key shared with the FOUC-prevention inline script in index.html. */
export const THEME_STORAGE_KEY = "nuomi.theme";

/**
 * Resolution order: stored preference → prefers-color-scheme → dark fallback.
 * Legacy `"light"`/`"dark"` values stored before the 4-theme migration are
 * mapped forward (review §9.6). Must stay in lockstep with the inline script
 * in index.html (FOUC defense).
 */
export function resolveInitialTheme(): Theme {
  try {
    const stored = localStorage.getItem(THEME_STORAGE_KEY);
    if (stored === "paper-light" || stored === "eink-paper" || stored === "grid-notebook" || stored === "chalkboard-dark" || stored === "high-contrast") {
      return stored;
    }
    // Backward-compatible migration of the old two-value scheme.
    if (stored === "light") return "paper-light";
    if (stored === "dark") return "chalkboard-dark";
  } catch {
    // Storage unavailable (private mode / jsdom restrictions) — fall through.
  }
  if (typeof window.matchMedia === "function" && window.matchMedia("(prefers-color-scheme: light)").matches) {
    return "paper-light";
  }
  return "chalkboard-dark";
}

/** localStorage key for the left/right panel layout (width/collapsed/hidden). */
export const PANEL_LAYOUT_STORAGE_KEY = "nuomi.panelLayout";

/** Panel width bounds (px). Default mirrors the retired `w-56` fixed width. */
export const PANEL_MIN_WIDTH = 180;
export const PANEL_MAX_WIDTH = 480;
export const PANEL_DEFAULT_WIDTH = 224;

/** Three-state layout of a dockable side panel: resizable width, collapsible
 * to its icon dock, or fully hidden (dock included — restored via AreaNav). */
export interface PanelLayoutState {
  width: number;
  collapsed: boolean;
  hidden: boolean;
}

const DEFAULT_PANEL_LAYOUT: PanelLayoutState = {
  width: PANEL_DEFAULT_WIDTH,
  collapsed: false,
  hidden: false,
};

export function clampPanelWidth(width: number): number {
  return Math.min(PANEL_MAX_WIDTH, Math.max(PANEL_MIN_WIDTH, Math.round(width)));
}

/** Validates one stored panel entry; anything malformed falls back to defaults. */
function readStoredPanel(raw: unknown): PanelLayoutState | null {
  if (raw === null || typeof raw !== "object") return null;
  const candidate = raw as Partial<PanelLayoutState>;
  if (typeof candidate.width !== "number" || typeof candidate.collapsed !== "boolean" || typeof candidate.hidden !== "boolean") {
    return null;
  }
  return {
    width: clampPanelWidth(candidate.width),
    collapsed: candidate.collapsed,
    hidden: candidate.hidden,
  };
}

/** Reads the persisted panel layout (best-effort; storage failures and
 * corrupted JSON both fall back to the expanded defaults). */
export function resolveInitialPanelLayout(): { leftPanel: PanelLayoutState; rightPanel: PanelLayoutState } {
  try {
    const raw = localStorage.getItem(PANEL_LAYOUT_STORAGE_KEY);
    if (!raw) return { leftPanel: DEFAULT_PANEL_LAYOUT, rightPanel: DEFAULT_PANEL_LAYOUT };
    const parsed: unknown = JSON.parse(raw);
    if (parsed === null || typeof parsed !== "object") {
      return { leftPanel: DEFAULT_PANEL_LAYOUT, rightPanel: DEFAULT_PANEL_LAYOUT };
    }
    const candidate = parsed as { left?: unknown; right?: unknown };
    return {
      leftPanel: readStoredPanel(candidate.left) ?? DEFAULT_PANEL_LAYOUT,
      rightPanel: readStoredPanel(candidate.right) ?? DEFAULT_PANEL_LAYOUT,
    };
  } catch {
    return { leftPanel: DEFAULT_PANEL_LAYOUT, rightPanel: DEFAULT_PANEL_LAYOUT };
  }
}

/** Best-effort write; a failed write only costs cross-restart restoration. */
function persistPanelLayout(leftPanel: PanelLayoutState, rightPanel: PanelLayoutState): void {
  try {
    localStorage.setItem(PANEL_LAYOUT_STORAGE_KEY, JSON.stringify({ left: leftPanel, right: rightPanel }));
  } catch {
    // Storage unavailable (private mode / jsdom restrictions) — ignore.
  }
}

/** Per-workspace editor state bucket (ADR 0017). Keyed by workspace id in
 * `editorByWorkspace`. Each workspace owns an independent set of open files,
 * selection, clipboard, dirtiness, and cross-workspace edit references. */
interface WorkspaceEditorState {
  openFiles: string[];
  activeFile: string | null;
  selectedPaths: string[];
  lastSelectedPath: string | null;
  clipboardPaths: string[];
  clipboardMode: "copy" | "cut" | null;
  dirtyPaths: Record<string, boolean>;
  /** Cross-workspace edit refs (ADR 0017): key = local tab path (relative to
   * this workspace), value = where the file actually lives. Reads/writes go
   * to the source workspace; the local path is only the tab label. */
  crossRefs: Record<string, { sourceWorkspaceId: string; sourcePath: string }>;
}

/**
 * workbench_enhance spec 5.2 — one editable temp-workspace file. Memory-only
 * session state: the original external file content + the user's draft +
 * a dirty flag. Destroyed on workspace switch / app exit; never persisted.
 */
export interface TempFileEntry {
  absPath: string;
  name: string;
  content: string;
  draft: string;
  dirty: boolean;
  /** Read-only viewer (external files opened via source navigation). */
  readOnly?: boolean;
  /** True when the tab was opened as an SDK / dependency source target. */
  library?: boolean;
  /**
   * Monaco language id for the viewer. Set explicitly for virtual library
   * documents (jdt:// class sources) whose URI/name carries no usable
   * extension; otherwise derived from the tab name.
   */
  language?: string;
}

/**
 * ADR-0031: one navigation-history position (VSCode navigateBack/Forward).
 * `line`/`col` are 1-based Monaco positions; `workspaceId` pins the entry to
 * the workspace whose editor bucket hosts `path` (single-open model).
 */
export interface JumpEntry {
  workspaceId: string;
  path: string;
  line: number;
  col: number;
  /** True when `path` is an absolute external-library path (temp tab). */
  external?: boolean;
}

/** Navigation-history stack depth cap (VSCode keeps ~100; 50 is plenty). */
const JUMP_STACK_MAX = 50;

function pushJumpStack(stack: JumpEntry[], entry: JumpEntry): JumpEntry[] {
  const next = [...stack, entry];
  return next.length > JUMP_STACK_MAX ? next.slice(next.length - JUMP_STACK_MAX) : next;
}

/** Best-effort active-run probe for the guarded close (backend truth).
 * Any failure resolves to an empty list — the backend's NeedConfirm
 * refusal remains the backstop, so a failed probe just skips the dialog. */
async function previewRunningTasks(workspaceId: string): Promise<RunningTaskSummaryDto[]> {
  try {
    return await ipc.workspaceClosePreview(workspaceId);
  } catch {
    return [];
  }
}

/** Empty editor bucket for a freshly opened workspace. */
function emptyEditorState(): WorkspaceEditorState {
  return {
    openFiles: [],
    activeFile: null,
    selectedPaths: [],
    lastSelectedPath: null,
    clipboardPaths: [],
    clipboardMode: null,
    dirtyPaths: {},
    crossRefs: {},
  };
}

/** app_settings key holding the file-tree expansion JSON blob. One record
 * for every bucket — written on each toggle, read once at mount (P2-N). */
export const TREE_EXPANDED_SETTINGS_KEY = "workbench.tree.expanded";

/**
 * app_settings key holding the persisted terminal-session blob (one record
 * for every workspace: its terminals, per-directory active tab and the
 * selected work directory). Written debounced on every bucket change, read
 * once per app run. `backendId` / `initialCommand` are deliberately NOT
 * persisted: a PTY handle dies with the process, and replaying a run/build
 * command on restore would re-execute it.
 */
export const TERMINAL_SESSIONS_SETTINGS_KEY = "terminal.sessions.v1";

/**
 * Pseudo-directory key for terminals that belong to no work directory —
 * started in `$HOME`, at an explicit path, or whose directory was removed.
 * Frontend-only grouping key: it is never written to `work_directories`.
 */
export const UNASSIGNED_DIR_KEY = "__unassigned__";

/** Bucket key for a terminal's owning directory (`null` → unassigned). */
export function terminalDirKey(dirId: string | null): string {
  return dirId ?? UNASSIGNED_DIR_KEY;
}

/**
 * File-tree expansion buckets (P2-N). Key = `<workspaceId>::<dirId>` where
 * `dirId` is the focused work directory's id (the FileTree root points at
 * it), plus the special `<workspaceId>::products` bucket for the Products
 * node. Values are expanded paths relative to that tree root (the Products
 * sentinel value is `::products`, which no real relative path collides
 * with). Persisted as one JSON blob in app_settings so expansion survives
 * area/view switches, workspace switches, focus-directory switches and app
 * restarts; both FileTree hosts (workbench sidebar + terminal area) share
 * the buckets.
 */
export function treeBucketKey(workspaceId: string, dirId: string): string {
  return `${workspaceId}::${dirId}`;
}

/** Layout mode for the main content area (split retired with ADR-0021). */
export type LayoutMode = "single" | "overview";

/** A terminal instance in the per-workspace terminal tab strip (ADR-0024). */
export interface TerminalInstance {
  id: string;
  title: string;
  createdAt: number;
  /** Working directory fixed at creation time; absent on legacy instances. */
  cwd?: string;
  cwdSource?: "workspace" | "home" | "explicit";
  /** Command to execute once the terminal PTY is ready (e.g. "python main.py"). */
  initialCommand?: string;
  /**
   * Backend (PTY) id returned by `terminalCreate`. `id` above is the frontend
   * tab key, so killing the process must use this — passing the tab key to
   * `terminalKill` fails with `terminal.not_found` and leaks the shell.
   */
  backendId?: string;
  /**
   * Owning work directory (`WorkDirectoryDto.id`). `null` = unassigned —
   * the terminal started in `$HOME`, at an explicit path, or its directory
   * was removed. Terminals are grouped by this field for the bottom nav.
   */
  dirId: string | null;
  /**
   * Hydrated from the persisted session blob. Restored terminals carry no
   * `backendId` and no `initialCommand`, and mount lazily (a shell is only
   * spawned the first time the user actually visits the tab).
   */
  restored?: boolean;
  /**
   * cwd the PTY actually started in. The backend falls back to `$HOME` for
   * sensitive/missing targets, so the tab badge prefers this over `cwd`.
   * Display-only: never persisted, never a mount dependency.
   */
  resolvedCwd?: string;
}

/**
 * One workspace's terminal state. `activeTerminalByDir` keeps the focused
 * tab per work directory so switching directories and coming back restores
 * exactly the tab the user left on (key = `terminalDirKey(dirId)`).
 */
export interface TerminalBucket {
  terminals: TerminalInstance[];
  /** Selected work directory in the bottom nav; `null` = not chosen yet. */
  activeDirId: string | null;
  /** Active terminal id per directory key (`terminalDirKey(dirId)`). */
  activeTerminalByDir: Record<string, string | null>;
}

/** Empty bucket for a workspace that has no terminals yet. */
export function emptyTerminalBucket(): TerminalBucket {
  return { terminals: [], activeDirId: null, activeTerminalByDir: {} };
}

interface PersistedTerminal {
  id: string;
  title: string;
  createdAt: number;
  dirId: string | null;
  cwd?: string;
  cwdSource?: "workspace" | "home" | "explicit";
}

interface PersistedBucket {
  activeDirId: string | null;
  activeTerminalByDir: Record<string, string | null>;
  terminals: PersistedTerminal[];
}

interface PersistedTerminalSessions {
  version: 1;
  workspaces: Record<string, PersistedBucket>;
}

/**
 * Serialises every workspace bucket for app_settings. `backendId` (a live
 * PTY handle) and `initialCommand` (re-running a build/run command on
 * restore would execute it twice) are deliberately dropped.
 */
function serializeTerminalSessions(
  all: Record<string, TerminalBucket>,
): PersistedTerminalSessions {
  const workspaces: Record<string, PersistedBucket> = {};
  for (const [wsId, bucket] of Object.entries(all)) {
    workspaces[wsId] = {
      activeDirId: bucket.activeDirId,
      activeTerminalByDir: bucket.activeTerminalByDir,
      terminals: bucket.terminals.map((t) => ({
        id: t.id,
        title: t.title,
        createdAt: t.createdAt,
        dirId: t.dirId,
        ...(t.cwd !== undefined ? { cwd: t.cwd } : {}),
        ...(t.cwdSource !== undefined ? { cwdSource: t.cwdSource } : {}),
      })),
    };
  }
  return { version: 1, workspaces };
}

/** Parses the persisted blob; `null` means unusable (version/JSON mismatch). */
function parseTerminalSessions(raw: string): Record<string, TerminalBucket> | null {
  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch {
    return null;
  }
  if (parsed === null || typeof parsed !== "object") return null;
  if ((parsed as { version?: unknown }).version !== 1) return null;
  const workspaces = (parsed as { workspaces?: unknown }).workspaces;
  if (workspaces === null || typeof workspaces !== "object") return null;

  const result: Record<string, TerminalBucket> = {};
  for (const [wsId, value] of Object.entries(workspaces as Record<string, unknown>)) {
    if (value === null || typeof value !== "object") continue;
    const bucket = value as Record<string, unknown>;
    if (!Array.isArray(bucket.terminals)) continue;

    const terminals: TerminalInstance[] = [];
    for (const entry of bucket.terminals) {
      if (entry === null || typeof entry !== "object") continue;
      const t = entry as Record<string, unknown>;
      if (typeof t.id !== "string" || typeof t.title !== "string") continue;
      if (typeof t.createdAt !== "number") continue;
      const cwdSource =
        t.cwdSource === "workspace" || t.cwdSource === "home" || t.cwdSource === "explicit"
          ? t.cwdSource
          : undefined;
      terminals.push({
        id: t.id,
        title: t.title,
        createdAt: t.createdAt,
        dirId: typeof t.dirId === "string" ? t.dirId : null,
        ...(typeof t.cwd === "string" ? { cwd: t.cwd } : {}),
        ...(cwdSource !== undefined ? { cwdSource } : {}),
        // Restored terminals start without a PTY and never replay a command.
        restored: true,
      });
    }
    if (terminals.length === 0) continue;

    const activeTerminalByDir: Record<string, string | null> = {};
    const rawActive = bucket.activeTerminalByDir;
    if (rawActive !== null && typeof rawActive === "object") {
      for (const [key, id] of Object.entries(rawActive as Record<string, unknown>)) {
        if (typeof id === "string") activeTerminalByDir[key] = id;
      }
    }
    const knownIds = new Set(terminals.map((t) => t.id));
    for (const [key, id] of Object.entries(activeTerminalByDir)) {
      if (id !== null && !knownIds.has(id)) activeTerminalByDir[key] = null;
    }

    result[wsId] = {
      terminals,
      activeDirId: typeof bucket.activeDirId === "string" ? bucket.activeDirId : null,
      activeTerminalByDir,
    };
  }
  return result;
}

/** Debounce handle for the terminal-session write (one timer per process). */
let terminalPersistTimer: ReturnType<typeof setTimeout> | null = null;
/** In-flight hydration promise: callers arriving while the blob loads await it. */
let terminalHydrationPromise: Promise<void> | null = null;

/**
 * A workspace-level action (switch away / close) intercepted by the unsaved
 * edits guard: the action is parked here while the guard dialog asks the
 * user to discard or cancel. `dirtyFiles` is snapshotted at request time so
 * the dialog shows exactly what would be lost. For a switch,
 * `workspaceId` is the workspace being LEFT (the dirty bucket) and
 * `targetWorkspaceId` is the destination; for a close they are the same.
 * `runningTasks` only applies to closes (switching never kills runs) —
 * the backend's active runs with task titles, snapshotted via
 * `workspaceClosePreview`.
 */
export interface PendingWorkspaceAction {
  kind: "switch" | "close";
  workspaceId: string;
  targetWorkspaceId: string;
  /** Workspace label for dialog copy (the workspace carrying the edits). */
  workspaceLabel: string;
  dirtyFiles: string[];
  /** Active runs that keep running in the background after a close. */
  runningTasks: RunningTaskSummaryDto[];
  /**
   * Session to open after a parked switch completes (set by
   * `openConversation` when the picked conversation belongs to another
   * workspace). Absent for plain workspace-bar switches.
   */
  targetSessionId?: string;
}

interface UiState {
  view: View;
  activeArea: ActiveArea;
  theme: Theme;
  selectedSessionId: string | null;
  /** One-shot message queued for a specific chat session by an editor action. */
  pendingSessionSend: { sessionId: string; text: string } | null;
  /** One-shot message queued for the steward chat by an editor action. */
  pendingStewardSend: string | null;
  /**
   * Open chat session ids in strip order: index 0 is the longest-opened tab,
   * the tail is the most recently opened one. Append-only — activating a tab
   * never reorders (ephemeral UI state, not persisted).
   */
  openSessionIds: string[];
  /** Per-workspace editor state buckets (ADR 0017). Keyed by workspace id. */
  editorByWorkspace: Record<string, WorkspaceEditorState>;
  runDrawerTaskId: string | null;
  /**
   * Parked workspace switch/close intercepted by the unsaved-edits guard
   * (non-null → the guard dialog is showing). Ephemeral UI state.
   */
  pendingWorkspaceAction: PendingWorkspaceAction | null;
  /**
   * ADR-0024 Part A-f: when `openDirectory` hits `NoOpenWorkspace`, the path
   * is parked here so the Shell can show a "create workspace" dialog with the
   * directory pre-filled. Null = no create dialog pending.
   */
  pendingCreateWorkspaceDir: string | null;
  /**
   * The single open workspace id (ADR-0021 single-open); null = empty state.
   * Also the pointer for the workbench's editor bucket.
   */
  activeWorkspaceId: string | null;
  /**
   * chat_rich_bind spec 5.3.1-1b — per-workspace last-activated chat tab
   * (memory only, never persisted across restarts). Written on the
   * `activateChatTab` sync path (activation happens inside its owning
   * workspace's context, so the bucket is always correct); read by the
   * ChatTabBar switch effect to restore the remembered tab.
   */
  lastActiveSessionByWorkspace: Record<string, string>;
  /**
   * chat_rich_bind spec 5.2.1-6 / D10 — one-shot temp file tab for opening
   * a file OUTSIDE every mounted work directory. Pure memory state: never
   * written to work_directories or any persistence; destroyed on workspace
   * switch and app exit.
   *
   * Backwards-compatible view over `tempFileTabs`/`activeTempFile` (the
   * active tab's {absPath, name} or null). New code should prefer the
   * multi-tab actions below.
   */
  tempFileTab: { absPath: string; name: string } | null;
  /**
   * workbench_enhance spec 5.2 — multi-tab temp workspace state. Each
   * entry is an in-memory editable copy of an external file. Destroyed on
   * workspace switch and app exit; never persisted.
   */
  tempFileTabs: TempFileEntry[];
  /** Active temp file absPath (null when no temp tab is focused). */
  activeTempFile: string | null;
  /**
   * ADR-0024 Part B: per-workspace terminal instances (multi-tab). Each
   * workspace owns an independent set of terminals, grouped by work
   * directory in the bottom nav. Keyed by workspace id.
   */
  terminalByWorkspace: Record<string, TerminalBucket>;
  /**
   * P2-N: file-tree expansion buckets keyed by `treeBucketKey`
   * (`<workspaceId>::<dirId>` / `<workspaceId>::products`). Persisted to
   * app_settings as one JSON blob (see `toggleTreeDir`).
   */
  expandedByDir: Record<string, string[]>;
  /** One-shot request to reveal a workspace file in the tree (set by the
   * editor context menu; FileTree consumes and clears it). */
  revealRequest: { workspaceId: string; path: string } | null;
  /**
   * P2-N: guards the one-shot app_settings hydration — the first FileTree
   * mount reads the blob into `expandedByDir`; later mounts keep memory
   * state (which is newer than the blob).
   */
  treeExpandedHydrated: boolean;
  /**
   * Guards the one-shot terminal-session hydration — the terminal area reads
   * the persisted blob once per app run; later mounts keep memory state.
   */
  terminalHydrated: boolean;
  /**
   * ADR-0031: cross-tab navigation history (VSCode navigateBack/Forward).
   * `back` holds jump origins (where a navigation started); `forward` holds
   * positions parked by a jumpBack. Memory-only ephemeral state — not
   * persisted across restarts, not cleared on workspace switch (VSCode
   * keeps history across file switches too).
   */
  jumpBackStack: JumpEntry[];
  jumpForwardStack: JumpEntry[];
  /**
   * ADR-0024 Part B: remembers the previous area when toggling to terminal
   * via Alt+`, so Alt+` again switches back. Null = no previous area recorded.
   */
  previousArea: ActiveArea | null;
  /**
   * Current layout mode for the main content area (split retired with
   * ADR-0021 single-open; the type no longer admits "split").
   */
  layoutMode: LayoutMode;
  /** Left rail (nav + conversation list) layout; persisted to localStorage. */
  leftPanel: PanelLayoutState;
  /** Explorer sidebar (workbench) layout; persisted to localStorage. */
  rightPanel: PanelLayoutState;
  /** Patches one panel's layout (width is clamped) and persists both. */
  setLeftPanel: (patch: Partial<PanelLayoutState>) => void;
  setRightPanel: (patch: Partial<PanelLayoutState>) => void;
  /** Conversation list workspace filter ("all" = cross-workspace aggregation). */
  conversationWorkspaceFilter: "all" | string;
  setConversationWorkspaceFilter: (filter: "all" | string) => void;
  setView: (view: View) => void;
  pluginConfigId: string | null;
  setPluginConfigId: (id: string | null) => void;
  setActiveArea: (area: ActiveArea) => void;
  settingsInitialTab: string | null;
  setSettingsInitialTab: (tab: string | null) => void;
  setTheme: (theme: Theme) => void;
  selectSession: (sessionId: string | null) => void;
  /**
   * Opens a conversation from any surface: switches to the chat panel,
   * activates the conversation's workspace (through the unsaved-edits guard)
   * when it differs from the open workspace, then selects the session.
   */
  openConversation: (
    sessionId: string,
    workspaceId?: string | null,
    workspaceLabel?: string,
  ) => Promise<void>;
  /** Queue a one-shot message for ChatView to send after it activates the session. */
  queuePendingSessionSend: (sessionId: string, text: string) => void;
  /** Atomically consume a queued chat message; returns null when none matches. */
  consumePendingSessionSend: (sessionId: string) => string | null;
  /** Queue a one-shot message for StewardChat to send after it mounts. */
  queuePendingStewardSend: (text: string) => void;
  /** Atomically consume the queued steward message. */
  consumePendingStewardSend: () => string | null;
  /**
   * Opens a chat tab: if id exists, activate in place (no reorder); else append
   * to the tail of the strip (oldest-opened leftmost) + activate.
   */
  openChatTab: (sessionId: string) => void;
  /** Closes a chat tab: remove from openSessionIds (does not delete backend data). Activates neighbor if closing active. */
  closeChatTab: (sessionId: string) => void;
  /**
   * Activates a chat tab: sets selectedSessionId only. The tab keeps its slot
   * in openSessionIds, so clicking a chip never shuffles the strip.
   */
  activateChatTab: (sessionId: string) => void;
  /** Opens the one-shot temp file tab (read-only absolute-path viewer). */
  openTempFile: (absPath: string, name: string) => void;
  /** Closes the temp file tab (no-op when absent). */
  closeTempFile: () => void;
  /** Opens or focuses a temp file tab (de-dup by absPath). workbench_enhance 5.2. */
  openTempFileTab: (
    absPath: string,
    name: string,
    content: string,
    opts?: { readOnly?: boolean; library?: boolean; language?: string },
  ) => void;
  /**
   * Nested library navigation: renames/recontents a read-only library tab in
   * place (same tab slot; title and content follow the jump target).
   */
  replaceTempFileTab: (
    fromAbsPath: string,
    toAbsPath: string,
    name: string,
    content: string,
    opts?: { language?: string },
  ) => void;
  /** Pending line reveal for an external library tab (0-based line). */
  pendingTempJump: { absPath: string; line: number } | null;
  /** Requests a reveal in an external tab; the tab consumes it on mount/focus. */
  requestTempJump: (absPath: string, line: number) => void;
  /** Consumes the pending jump when it targets `absPath` (null otherwise). */
  consumeTempJump: (absPath: string) => number | null;
  /** Closes a temp file tab by absPath (caller confirms dirty before calling). */
  closeTempFileTab: (absPath: string) => void;
  /** Focuses a temp file tab by absPath. */
  focusTempFileTab: (absPath: string) => void;
  /** Updates the edit draft for a temp file tab and sets dirty. */
  updateTempFileDraft: (absPath: string, draft: string) => void;
  /** Clears the dirty flag after a successful save. */
  clearTempFileDirty: (absPath: string) => void;
  /** Returns all temp file tabs. */
  getTempFileTabs: () => TempFileEntry[];
  /** Returns the active temp file entry or null. */
  getActiveTempFile: () => TempFileEntry | null;
  /** Opens a file in the given workspace's editor bucket (ADR 0017). */
  openFile: (path: string, workspaceId: string) => void;
  /** Opens a product (by id) as a read-only tab. Uses `product:<id>:<label>`
   *  as the synthetic path so MonacoTab can detect it and call productRead. */
  openProduct: (productId: number, label: string, workspaceId: string) => void;
  /** Closes one file in the given workspace's editor bucket. */
  closeFile: (path: string, workspaceId: string) => void;
  /** Closes several files atomically (close others / close all). */
  closeFiles: (paths: string[], workspaceId: string) => void;
  /** Sets the active file within the given workspace's bucket. */
  setActiveFile: (path: string, workspaceId: string) => void;
  setSelectedPaths: (paths: string[], workspaceId: string) => void;
  toggleSelected: (path: string, workspaceId: string) => void;
  selectRange: (from: string, to: string, visiblePaths: string[], workspaceId: string) => void;
  clearSelection: (workspaceId: string) => void;
  setClipboard: (paths: string[], mode: "copy" | "cut", workspaceId: string) => void;
  clearClipboard: (workspaceId: string) => void;
  setRunDrawerTask: (taskId: string | null) => void;
  markDirty: (path: string, dirty: boolean, workspaceId: string) => void;
  /**
   * ADR-0031: record a jump origin before a navigation (VSCode
   * navigateBack). Clears the forward stack — a fresh jump truncates the
   * redo branch.
   */
  recordJumpOrigin: (origin: JumpEntry) => void;
  /** ADR-0031: push a jump origin WITHOUT clearing the forward stack (used by jumpForward). */
  recordJumpBackKeepForward: (origin: JumpEntry) => void;
  /** ADR-0031: pop the newest jump origin (null when empty). */
  popJumpOrigin: () => JumpEntry | null;
  /** ADR-0031: park the current position so jumpForward can restore it later. */
  recordJumpForward: (entry: JumpEntry) => void;
  /** ADR-0031: pop the newest forward position (null when empty). */
  popJumpForward: () => JumpEntry | null;
  /** Records a cross-workspace edit ref (ADR 0017): the tab at `localPath`
   *  in `workspaceId` actually lives at `sourcePath` in `sourceWorkspaceId`. */
  registerCrossRef: (
    workspaceId: string,
    localPath: string,
    sourceWorkspaceId: string,
    sourcePath: string,
  ) => void;
  /** Looks up the cross-workspace ref for a tab, if any. */
  crossRefFor: (workspaceId: string, path: string) => { sourceWorkspaceId: string; sourcePath: string } | null;
  /** Sets the open workspace id (called after IPC open/switch succeeds). */
  setActiveWorkspaceId: (id: string | null) => void;
  /**
   * Flips the local active-workspace pointer. Per-workspace editor state
   * lives in `editorByWorkspace` buckets, so switching only flips
   * `activeWorkspaceId` — each workspace's tabs/selection are independently
   * preserved (ADR 0017).
   */
  switchWorkspace: (workspaceId: string) => void;
  /**
   * Opens a directory under the two-level model (ADR-0021 + ADR-0024):
   * open workspace → the directory joins it and auto-focuses; **no open
   * workspace → parks the path in `pendingCreateWorkspaceDir`** so the Shell
   * shows a "create workspace" dialog (the user names the new workspace,
   * optionally pre-filling this directory as its initial directory).
   */
  openDirectory: (path: string) => Promise<void>;
  /**
   * Creates a named workspace (ADR-0024 Part A). Optionally mounts an initial
   * directory. The new workspace is **not** auto-opened — call
   * `switchToWorkspace` afterwards to open it.
   */
  createWorkspace: (name: string, initialPath?: string) => Promise<string>;
  /** Clears the pending-create-workspace prompt (cancel / dismiss). */
  clearPendingCreateWorkspaceDir: () => void;
  /** ADR-0024 Part B: add a terminal to a workspace's bucket. */
  addTerminal: (workspaceId: string, terminal: TerminalInstance) => void;
  /** ADR-0024 Part B: remove a terminal from a workspace's bucket. */
  removeTerminal: (workspaceId: string, terminalId: string) => void;
  /** ADR-0024 Part B: set the active terminal in a workspace's bucket. */
  setActiveTerminal: (workspaceId: string, terminalId: string) => void;
  /** ADR-0024 Part B: record the PTY id once `terminalCreate` resolves. */
  setTerminalBackendId: (
    workspaceId: string,
    terminalId: string,
    backendId: string,
  ) => void;
  /**
   * Records the cwd the backend actually started the PTY in. `terminalCreate`
   * may fall back to `$HOME` (sensitive/missing target), so the tab badge
   * prefers this over the requested `cwd`. Kept in a separate field on
   * purpose: `cwd` is a TerminalView mount dependency, and overwriting it
   * would tear down the running PTY.
   */
  setTerminalResolvedCwd: (
    workspaceId: string,
    terminalId: string,
    resolvedCwd: string,
  ) => void;
  /**
   * ADR-0024 Part B: move `draggedId` into `targetId`'s position (drag
   * reorder). Pure display-order change: `activeTerminalId`, PTY ids and cwd
   * bindings are untouched, so a dragged terminal never restarts.
   */
  reorderTerminal: (
    workspaceId: string,
    draggedId: string,
    targetId: string,
  ) => void;
  /**
   * ADR-0024 Part B: rename a terminal tab. A blank/whitespace-only title is
   * ignored (the previous name is kept); PTY id + cwd are untouched.
   */
  renameTerminal: (
    workspaceId: string,
    terminalId: string,
    title: string,
  ) => void;
  /**
   * Selects the work directory shown in the terminal bottom nav. Pure
   * frontend view switch — it never calls `workspaceFocusDirectory`, so the
   * FileTree root / sandbox root are untouched.
   */
  setActiveTerminalDir: (workspaceId: string, dirId: string | null) => void;
  /**
   * Drops every terminal belonging to one work directory (the directory was
   * removed). Callers kill the PTYs first; this only clears the bucket.
   */
  removeTerminalsOfDir: (workspaceId: string, dirId: string | null) => void;
  /**
   * One-shot read of the persisted terminal-session blob into
   * `terminalByWorkspace` (memory wins: an existing bucket is never
   * overwritten). Restored terminals are stripped of `backendId` and
   * `initialCommand` and marked `restored`.
   */
  hydrateTerminalSessions: () => Promise<void>;
  /**
   * Debounced best-effort write of the whole terminal-session blob to
   * app_settings. A failed write only costs cross-restart restoration.
   */
  persistTerminalSessions: () => void;
  /**
   * Switches to another workspace (single-open transition): the backend
   * saves the outgoing snapshot, closes it and opens the target. Editor
   * buckets stay in memory (ADR 0017), so switching back restores state.
   * Calls IPC workspaceSwitch.
   */
  switchToWorkspace: (id: string) => Promise<void>;
  /**
   * Guarded switch: same as switchToWorkspace, but when the workspace being
   * LEFT has unsaved editor edits the action is parked in
   * `pendingWorkspaceAction` instead (the guard dialog asks the user to
   * discard or cancel). Returns true when the switch was executed (or is
   * in flight), false when it was parked behind the guard.
   */
  requestSwitchToWorkspace: (id: string, label?: string) => boolean;
  /**
   * Guarded close: same as the direct close, but when the workspace being
   * CLOSED has unsaved editor edits OR active backend runs, the action is
   * parked in `pendingWorkspaceAction` instead. Resolves to true when the
   * close was executed, false when it was parked behind the guard.
   */
  requestCloseWorkspace: (id: string, label?: string) => Promise<boolean>;
  /** Discards the pending action's dirty marks and executes it. */
  confirmPendingWorkspaceAction: () => Promise<void>;
  /** Drops the pending action without executing it. */
  cancelPendingWorkspaceAction: () => void;
  /** Unsaved file paths of one workspace's editor bucket (true entries only). */
  dirtyFilesOf: (workspaceId: string) => string[];
  /**
   * Closes a workspace over IPC (v2 semantics, ADR-0021: drops the open
   * state only — registry row and directories stay) and re-syncs the
   * active-workspace mirror. `force` skips the backend's active-run
   * refusal (the confirm path passes true). Shared by the direct and
   * guarded close paths.
   */
  closeWorkspaceViaIpc: (workspaceId: string, force?: boolean) => Promise<void>;
  /** Sets the layout mode and persists via IPC. */
  setLayoutMode: (mode: LayoutMode) => Promise<void>;
  /**
   * P2-N: toggles one expanded path within a tree bucket and persists the
   * whole blob to app_settings (best-effort — a failed write only costs
   * cross-restart restoration, never the in-memory state).
   */
  toggleTreeDir: (bucketKey: string, path: string) => void;
  /** Expands every ancestor of a path (best-effort reveal). */
  expandTreePaths: (bucketKey: string, paths: string[]) => void;
  /** Parks a reveal request for FileTree to consume. */
  requestReveal: (workspaceId: string, path: string) => void;
  clearRevealRequest: () => void;
  /**
   * P2-N: reads the persisted expansion blob from app_settings into
   * `expandedByDir` (once per app run; corrupted JSON is dropped).
   */
  hydrateTreeExpanded: () => Promise<void>;
  /** Syncs the open-workspace mirror from the backend (call on startup). */
  syncOpenWorkspace: () => Promise<void>;
}

export const useUiStore = create<UiState>((set, get) => ({
  view: "chat",
  pluginConfigId: null,
  activeArea: "chat",
  theme: resolveInitialTheme(),
  selectedSessionId: null,
  pendingSessionSend: null,
  pendingStewardSend: null,
  openSessionIds: [],
  editorByWorkspace: {},
  runDrawerTaskId: null,
  pendingWorkspaceAction: null,
  pendingCreateWorkspaceDir: null,
  activeWorkspaceId: null,
  lastActiveSessionByWorkspace: {},
  tempFileTab: null,
  tempFileTabs: [],
  activeTempFile: null,
  terminalByWorkspace: {},
  expandedByDir: {},
  revealRequest: null,
  treeExpandedHydrated: false,
  terminalHydrated: false,
  jumpBackStack: [],
  jumpForwardStack: [],
  previousArea: null,
  layoutMode: "single",
  ...resolveInitialPanelLayout(),
  setLeftPanel: (patch) => {
    const prev = get().leftPanel;
    const leftPanel: PanelLayoutState = { ...prev, ...patch, width: clampPanelWidth(patch.width ?? prev.width) };
    set({ leftPanel });
    persistPanelLayout(leftPanel, get().rightPanel);
  },
  setRightPanel: (patch) => {
    const prev = get().rightPanel;
    const rightPanel: PanelLayoutState = { ...prev, ...patch, width: clampPanelWidth(patch.width ?? prev.width) };
    set({ rightPanel });
    persistPanelLayout(get().leftPanel, rightPanel);
  },
  conversationWorkspaceFilter: "all",
  setConversationWorkspaceFilter: (filter) => set({ conversationWorkspaceFilter: filter }),
  /**
   * Switch the view surface. Also releases the main area from the workbench:
   * `activeArea === "workbench"` short-circuits `renderView` in Shell, so a
   * bare view change while a file is open would silently do nothing. The
   * workbench is an *area*, not a view — no caller that sets a view wants
   * to stay in it.
   */
  setView: (view) => set({ view, activeArea: "chat" }),
  setPluginConfigId: (pluginConfigId) => set({ pluginConfigId }),
  setActiveArea: (activeArea) => set({ activeArea }),
  settingsInitialTab: null,
  setSettingsInitialTab: (settingsInitialTab) => set({ settingsInitialTab }),
  // Pure state flip only — DOM class + persistence side effects live in useTheme.
  setTheme: (theme) => set({ theme }),
  selectSession: (sessionId) =>
    set((s) => {
      if (sessionId === null) return { selectedSessionId: null, activeArea: "chat" };
      // Already-open session: activate in place, no reorder. Otherwise open a
      // new tab at the tail (see openChatTab for the strip ordering contract).
      const openSessionIds = s.openSessionIds.includes(sessionId)
        ? s.openSessionIds
        : [...s.openSessionIds, sessionId];
      return { selectedSessionId: sessionId, activeArea: "chat", openSessionIds };
    }),
  openConversation: async (sessionId, workspaceId = null, workspaceLabel) => {
    const targetWorkspaceId =
      workspaceId !== null && workspaceId !== "__migrated__" ? workspaceId : null;
    const active = get().activeWorkspaceId;
    if (targetWorkspaceId !== null && active !== targetWorkspaceId) {
      const dirtyFiles = active !== null ? get().dirtyFilesOf(active) : [];
      if (active !== null && dirtyFiles.length > 0) {
        // Park the whole jump until the guard resolves: switching the view
        // first would unmount the dirty editor before the user decides.
        set({
          pendingWorkspaceAction: {
            kind: "switch",
            workspaceId: active,
            targetWorkspaceId,
            workspaceLabel: workspaceLabel ?? active,
            dirtyFiles,
            runningTasks: [],
            targetSessionId: sessionId,
          },
        });
        return;
      }
      get().setView("chat");
      if (get().layoutMode !== "single") {
        void get().setLayoutMode("single");
      }
      try {
        await get().switchToWorkspace(targetWorkspaceId);
      } catch {
        // Target workspace could not be opened (e.g. removed meanwhile):
        // stay put instead of showing a conversation out of context.
        return;
      }
      if (get().activeWorkspaceId === targetWorkspaceId) {
        get().selectSession(sessionId);
      }
      return;
    }
    get().setView("chat");
    if (get().layoutMode !== "single") {
      void get().setLayoutMode("single");
    }
    get().selectSession(sessionId);
  },
  queuePendingSessionSend: (sessionId, text) =>
    set({ pendingSessionSend: { sessionId, text } }),
  consumePendingSessionSend: (sessionId) => {
    let text: string | null = null;
    set((s) => {
      if (s.pendingSessionSend === null || s.pendingSessionSend.sessionId !== sessionId) return s;
      text = s.pendingSessionSend.text;
      return { pendingSessionSend: null };
    });
    return text;
  },
  queuePendingStewardSend: (text) => set({ pendingStewardSend: text }),
  consumePendingStewardSend: () => {
    let text: string | null = null;
    set((s) => {
      if (s.pendingStewardSend === null) return s;
      text = s.pendingStewardSend;
      return { pendingStewardSend: null };
    });
    return text;
  },
  openChatTab: (sessionId) =>
    set((s) => {
      // Already-open session: activate in place, no reorder. Otherwise open a
      // new tab at the tail.
      const openSessionIds = s.openSessionIds.includes(sessionId)
        ? s.openSessionIds
        : [...s.openSessionIds, sessionId];
      return { openSessionIds, selectedSessionId: sessionId };
    }),
  closeChatTab: (sessionId) =>
    set((s) => {
      const openSessionIds = s.openSessionIds.filter((id) => id !== sessionId);
      if (s.selectedSessionId !== sessionId) return { openSessionIds };
      // Closing active tab: prefer right neighbor, else left, else null.
      const closedIdx = s.openSessionIds.indexOf(sessionId);
      const nextActive = openSessionIds[closedIdx] ?? openSessionIds[closedIdx - 1] ?? null;
      return { openSessionIds, selectedSessionId: nextActive };
    }),
  activateChatTab: (sessionId) =>
    set((s) => {
      if (!s.openSessionIds.includes(sessionId)) return s;
      // Activation never reorders: the chip keeps the slot it was opened in.
      // Per-workspace memory rides the same sync path (spec 5.3.1-1b): the
      // activation happens inside its workspace's context, so bucketing by
      // the currently active workspace is naturally correct.
      const lastActiveSessionByWorkspace =
        s.activeWorkspaceId !== null
          ? { ...s.lastActiveSessionByWorkspace, [s.activeWorkspaceId]: sessionId }
          : s.lastActiveSessionByWorkspace;
      return { selectedSessionId: sessionId, lastActiveSessionByWorkspace };
    }),
  openTempFile: (absPath, name) =>
    set({
      tempFileTab: { absPath, name },
      tempFileTabs: [{ absPath, name, content: "", draft: "", dirty: false, readOnly: true }],
      activeTempFile: absPath,
      activeArea: "workbench",
    }),
  closeTempFile: () =>
    set({ tempFileTab: null, tempFileTabs: [], activeTempFile: null, pendingTempJump: null }),
  openTempFileTab: (absPath, name, content, opts) =>
    set((s) => {
      const readOnly = opts?.readOnly === true;
      const library = opts?.library === true;
      const language = opts?.language;
      const existing = s.tempFileTabs.find((t) => t.absPath === absPath);
      if (existing !== undefined) {
        const patch = {
          ...(readOnly && existing.readOnly !== true ? { readOnly: true } : {}),
          ...(library && existing.library !== true ? { library: true } : {}),
          ...(language !== undefined && existing.language !== language ? { language } : {}),
        };
        return {
          ...s,
          tempFileTabs: Object.keys(patch).length > 0
            ? s.tempFileTabs.map((t) => (t.absPath === absPath ? { ...t, ...patch } : t))
            : s.tempFileTabs,
          activeTempFile: absPath,
          tempFileTab: { absPath, name },
          activeArea: "workbench",
        };
      }
      const entry: TempFileEntry = {
        absPath,
        name,
        content,
        draft: content,
        dirty: false,
        ...(readOnly ? { readOnly: true } : {}),
        ...(library ? { library: true } : {}),
        ...(language !== undefined ? { language } : {}),
      };
      return {
        tempFileTabs: [...s.tempFileTabs, entry],
        activeTempFile: absPath,
        tempFileTab: { absPath, name },
        activeArea: "workbench",
      };
    }),
  replaceTempFileTab: (fromAbsPath, toAbsPath, name, content, opts) =>
    set((s) => {
      const index = s.tempFileTabs.findIndex((t) => t.absPath === fromAbsPath);
      if (index === -1) return s;
      const previous = s.tempFileTabs[index];
      if (previous === undefined) return s;
      const entry: TempFileEntry = {
        ...previous,
        absPath: toAbsPath,
        name,
        content,
        draft: content,
        dirty: false,
        ...(opts?.language !== undefined ? { language: opts.language } : {}),
      };
      const tempFileTabs = [...s.tempFileTabs];
      tempFileTabs[index] = entry;
      return {
        tempFileTabs,
        activeTempFile: toAbsPath,
        tempFileTab: { absPath: toAbsPath, name },
        activeArea: "workbench",
      };
    }),
  pendingTempJump: null,
  requestTempJump: (absPath, line) => set({ pendingTempJump: { absPath, line } }),
  consumeTempJump: (absPath) => {
    const pending = get().pendingTempJump;
    if (pending === null || pending.absPath !== absPath) return null;
    set({ pendingTempJump: null });
    return pending.line;
  },
  closeTempFileTab: (absPath) =>
    set((s) => {
      const remaining = s.tempFileTabs.filter((t) => t.absPath !== absPath);
      const activeTempFile =
        s.activeTempFile === absPath ? (remaining[remaining.length - 1]?.absPath ?? null) : s.activeTempFile;
      const tempFileTab = activeTempFile !== null ? (remaining.find((t) => t.absPath === activeTempFile) ?? null) : null;
      const compat = tempFileTab !== null ? { absPath: tempFileTab.absPath, name: tempFileTab.name } : null;
      const pendingTempJump =
        s.pendingTempJump !== null && s.pendingTempJump.absPath === absPath
          ? null
          : s.pendingTempJump;
      return { tempFileTabs: remaining, activeTempFile, tempFileTab: compat, pendingTempJump };
    }),
  focusTempFileTab: (absPath) =>
    set((s) => {
      const entry = s.tempFileTabs.find((t) => t.absPath === absPath);
      if (entry === undefined) return s;
      return {
        activeTempFile: absPath,
        tempFileTab: { absPath: entry.absPath, name: entry.name },
        activeArea: "workbench",
      };
    }),
  updateTempFileDraft: (absPath, draft) =>
    set((s) => ({
      tempFileTabs: s.tempFileTabs.map((t) =>
        t.absPath === absPath ? { ...t, draft, dirty: draft !== t.content } : t,
      ),
    })),
  clearTempFileDirty: (absPath) =>
    set((s) => ({
      tempFileTabs: s.tempFileTabs.map((t) =>
        t.absPath === absPath ? { ...t, content: t.draft, dirty: false } : t,
      ),
    })),
  getTempFileTabs: () => get().tempFileTabs,
  getActiveTempFile: () => {
    const s = get();
    return s.activeTempFile !== null ? (s.tempFileTabs.find((t) => t.absPath === s.activeTempFile) ?? null) : null;
  },
  openFile: (path, workspaceId) =>
    set((s) => {
      const bucket = s.editorByWorkspace[workspaceId] ?? emptyEditorState();
      const openFiles = bucket.openFiles.includes(path)
        ? bucket.openFiles
        : [...bucket.openFiles, path];
      return {
        editorByWorkspace: {
          ...s.editorByWorkspace,
          [workspaceId]: { ...bucket, openFiles, activeFile: path },
        },
        // A workspace file becomes the visible editor; keep external temp
        // tabs in memory but drop their active slot (jump history can restore).
        activeTempFile: null,
        tempFileTab: null,
        activeArea: "workbench",
      };
    }),
  openProduct: (productId, label, workspaceId) =>
    set((s) => {
      const path = `product:${productId}:${label}`;
      const bucket = s.editorByWorkspace[workspaceId] ?? emptyEditorState();
      const openFiles = bucket.openFiles.includes(path)
        ? bucket.openFiles
        : [...bucket.openFiles, path];
      return {
        editorByWorkspace: {
          ...s.editorByWorkspace,
          [workspaceId]: { ...bucket, openFiles, activeFile: path },
        },
        activeTempFile: null,
        tempFileTab: null,
        activeArea: "workbench",
      };
    }),
  closeFiles: (paths, workspaceId) =>
    set((s) => {
      const bucket = s.editorByWorkspace[workspaceId];
      if (!bucket || paths.length === 0) return s;
      const closing = new Set(paths);
      const openFiles = bucket.openFiles.filter((p) => !closing.has(p));
      const dirtyPaths = { ...bucket.dirtyPaths };
      for (const path of paths) delete dirtyPaths[path];
      const activeFile =
        bucket.activeFile !== null && closing.has(bucket.activeFile)
          ? (openFiles.at(-1) ?? null)
          : bucket.activeFile;
      return {
        editorByWorkspace: {
          ...s.editorByWorkspace,
          [workspaceId]: { ...bucket, openFiles, dirtyPaths, activeFile },
        },
      };
    }),
  closeFile: (path, workspaceId) => get().closeFiles([path], workspaceId),
  setActiveFile: (path, workspaceId) =>
    set((s) => {
      const bucket = s.editorByWorkspace[workspaceId] ?? emptyEditorState();
      return {
        editorByWorkspace: {
          ...s.editorByWorkspace,
          [workspaceId]: { ...bucket, activeFile: path },
        },
        // A workspace tab click makes the file editor visible; library temp
        // tabs stay in memory and are reachable from the tab strip.
        activeTempFile: null,
        tempFileTab: null,
      };
    }),
  setSelectedPaths: (paths, workspaceId) =>
    set((s) => {
      const bucket = s.editorByWorkspace[workspaceId] ?? emptyEditorState();
      return {
        editorByWorkspace: {
          ...s.editorByWorkspace,
          [workspaceId]: {
            ...bucket,
            selectedPaths: paths,
            lastSelectedPath: paths.length > 0 ? (paths[paths.length - 1] ?? null) : null,
          },
        },
      };
    }),
  toggleSelected: (path, workspaceId) =>
    set((s) => {
      const bucket = s.editorByWorkspace[workspaceId] ?? emptyEditorState();
      const selectedPaths = bucket.selectedPaths.includes(path)
        ? bucket.selectedPaths.filter((p) => p !== path)
        : [...bucket.selectedPaths, path];
      return {
        editorByWorkspace: {
          ...s.editorByWorkspace,
          [workspaceId]: { ...bucket, selectedPaths, lastSelectedPath: path },
        },
      };
    }),
  selectRange: (from, to, visiblePaths, workspaceId) =>
    set((s) => {
      const bucket = s.editorByWorkspace[workspaceId] ?? emptyEditorState();
      const fromIdx = visiblePaths.indexOf(from);
      const toIdx = visiblePaths.indexOf(to);
      if (fromIdx === -1 || toIdx === -1) {
        return {
          editorByWorkspace: {
            ...s.editorByWorkspace,
            [workspaceId]: { ...bucket, selectedPaths: [to] },
          },
        };
      }
      const [lo, hi] = fromIdx <= toIdx ? [fromIdx, toIdx] : [toIdx, fromIdx];
      return {
        editorByWorkspace: {
          ...s.editorByWorkspace,
          [workspaceId]: { ...bucket, selectedPaths: visiblePaths.slice(lo, hi + 1) },
        },
      };
    }),
  clearSelection: (workspaceId) =>
    set((s) => {
      const bucket = s.editorByWorkspace[workspaceId];
      if (!bucket) return s;
      return {
        editorByWorkspace: {
          ...s.editorByWorkspace,
          [workspaceId]: { ...bucket, selectedPaths: [], lastSelectedPath: null },
        },
      };
    }),
  setClipboard: (paths, mode, workspaceId) =>
    set((s) => {
      const bucket = s.editorByWorkspace[workspaceId] ?? emptyEditorState();
      return {
        editorByWorkspace: {
          ...s.editorByWorkspace,
          [workspaceId]: { ...bucket, clipboardPaths: paths, clipboardMode: mode },
        },
      };
    }),
  clearClipboard: (workspaceId) =>
    set((s) => {
      const bucket = s.editorByWorkspace[workspaceId];
      if (!bucket) return s;
      return {
        editorByWorkspace: {
          ...s.editorByWorkspace,
          [workspaceId]: { ...bucket, clipboardPaths: [], clipboardMode: null },
        },
      };
    }),
  setRunDrawerTask: (taskId) => set({ runDrawerTaskId: taskId }),
  // No-op when the flag already matches so per-keystroke onChange calls don't
  // churn subscribers.
  markDirty: (path, dirty, workspaceId) =>
    set((s) => {
      const bucket = s.editorByWorkspace[workspaceId] ?? emptyEditorState();
      if ((bucket.dirtyPaths[path] ?? false) === dirty) return s;
      const dirtyPaths = { ...bucket.dirtyPaths };
      if (dirty) dirtyPaths[path] = true;
      else delete dirtyPaths[path];
      return {
        editorByWorkspace: {
          ...s.editorByWorkspace,
          [workspaceId]: { ...bucket, dirtyPaths },
        },
      };
    }),
  recordJumpOrigin: (origin) =>
    set((s) => ({ jumpBackStack: pushJumpStack(s.jumpBackStack, origin), jumpForwardStack: [] })),
  recordJumpBackKeepForward: (origin) =>
    set((s) => ({ jumpBackStack: pushJumpStack(s.jumpBackStack, origin) })),
  popJumpOrigin: () => {
    const back = get().jumpBackStack;
    if (back.length === 0) return null;
    const target = back[back.length - 1];
    set({ jumpBackStack: back.slice(0, -1) });
    return target ?? null;
  },
  recordJumpForward: (entry) => set((s) => ({ jumpForwardStack: pushJumpStack(s.jumpForwardStack, entry) })),
  popJumpForward: () => {
    const forward = get().jumpForwardStack;
    if (forward.length === 0) return null;
    const target = forward[forward.length - 1];
    set({ jumpForwardStack: forward.slice(0, -1) });
    return target ?? null;
  },
  registerCrossRef: (workspaceId, localPath, sourceWorkspaceId, sourcePath) =>
    set((s) => {
      const bucket = s.editorByWorkspace[workspaceId] ?? emptyEditorState();
      return {
        editorByWorkspace: {
          ...s.editorByWorkspace,
          [workspaceId]: {
            ...bucket,
            crossRefs: {
              ...bucket.crossRefs,
              [localPath]: { sourceWorkspaceId, sourcePath },
            },
          },
        },
      };
    }),
  crossRefFor: (workspaceId, path) => {
    const bucket = get().editorByWorkspace[workspaceId];
    return bucket?.crossRefs[path] ?? null;
  },
  setActiveWorkspaceId: (id) => set({ activeWorkspaceId: id, tempFileTab: null, tempFileTabs: [], activeTempFile: null }),
  switchWorkspace: (workspaceId) => set({ activeWorkspaceId: workspaceId, tempFileTab: null, tempFileTabs: [], activeTempFile: null, pendingTempJump: null }),
  openDirectory: async (path) => {
    try {
      const entry = await measureAsync(
        "workspace.add_directory",
        () => ipc.workspaceAddDirectory(path),
        { path },
      );
      set({ activeWorkspaceId: entry.id, tempFileTab: null, tempFileTabs: [], activeTempFile: null, pendingTempJump: null });
    } catch (e: unknown) {
      // ADR-0024 Part A-d: no open workspace → park the path so the Shell
      // shows a "create workspace" dialog with this directory pre-filled.
      if (e instanceof Error && e.message.includes("no_open_workspace")) {
        set({ pendingCreateWorkspaceDir: path });
        return;
      }
      throw e;
    }
  },
  createWorkspace: async (name, initialPath) => {
    const entry = await measureAsync(
      "workspace.create",
      () => ipc.workspaceCreate(name, initialPath),
      { name },
    );
    return entry.id;
  },
  clearPendingCreateWorkspaceDir: () => set({ pendingCreateWorkspaceDir: null }),
  addTerminal: (workspaceId, terminal) => {
    const bucket = get().terminalByWorkspace[workspaceId] ?? emptyTerminalBucket();
    const key = terminalDirKey(terminal.dirId);
    set({
      terminalByWorkspace: {
        ...get().terminalByWorkspace,
        [workspaceId]: {
          ...bucket,
          terminals: [...bucket.terminals, terminal],
          // First terminal of a workspace also picks its directory.
          activeDirId: bucket.activeDirId ?? terminal.dirId,
          activeTerminalByDir: { ...bucket.activeTerminalByDir, [key]: terminal.id },
        },
      },
    });
    get().persistTerminalSessions();
  },
  removeTerminal: (workspaceId, terminalId) => {
    const bucket = get().terminalByWorkspace[workspaceId];
    if (!bucket) return;
    const removed = bucket.terminals.find((t) => t.id === terminalId);
    if (removed === undefined) return;
    const key = terminalDirKey(removed.dirId);
    const remaining = bucket.terminals.filter((t) => t.id !== terminalId);
    const activeTerminalByDir = { ...bucket.activeTerminalByDir };
    if (activeTerminalByDir[key] === terminalId) {
      const siblings = remaining.filter((t) => terminalDirKey(t.dirId) === key);
      activeTerminalByDir[key] = siblings[siblings.length - 1]?.id ?? null;
    }
    set({
      terminalByWorkspace: {
        ...get().terminalByWorkspace,
        [workspaceId]: { ...bucket, terminals: remaining, activeTerminalByDir },
      },
    });
    get().persistTerminalSessions();
  },
  setActiveTerminal: (workspaceId, terminalId) => {
    const bucket = get().terminalByWorkspace[workspaceId];
    if (!bucket) return;
    const target = bucket.terminals.find((t) => t.id === terminalId);
    if (target === undefined) return;
    const key = terminalDirKey(target.dirId);
    set({
      terminalByWorkspace: {
        ...get().terminalByWorkspace,
        [workspaceId]: {
          ...bucket,
          activeTerminalByDir: { ...bucket.activeTerminalByDir, [key]: terminalId },
        },
      },
    });
    get().persistTerminalSessions();
  },
  setTerminalBackendId: (workspaceId, terminalId, backendId) => {
    const bucket = get().terminalByWorkspace[workspaceId];
    if (!bucket) return;
    // backendId is a live PTY handle — never persisted, so no write here.
    set({
      terminalByWorkspace: {
        ...get().terminalByWorkspace,
        [workspaceId]: {
          ...bucket,
          terminals: bucket.terminals.map((t) =>
            t.id === terminalId ? { ...t, backendId } : t,
          ),
        },
      },
    });
  },
  setTerminalResolvedCwd: (workspaceId, terminalId, resolvedCwd) => {
    const bucket = get().terminalByWorkspace[workspaceId];
    if (!bucket) return;
    const target = bucket.terminals.find((t) => t.id === terminalId);
    if (target === undefined || target.resolvedCwd === resolvedCwd) return;
    // Display-only derived value: never persisted (a restored terminal spawns
    // a fresh shell and re-resolves its own cwd).
    set({
      terminalByWorkspace: {
        ...get().terminalByWorkspace,
        [workspaceId]: {
          ...bucket,
          terminals: bucket.terminals.map((t) =>
            t.id === terminalId ? { ...t, resolvedCwd } : t,
          ),
        },
      },
    });
  },
  renameTerminal: (workspaceId, terminalId, title) => {
    const name = title.trim();
    if (name === "") return;
    const bucket = get().terminalByWorkspace[workspaceId];
    if (!bucket) return;
    set({
      terminalByWorkspace: {
        ...get().terminalByWorkspace,
        [workspaceId]: {
          ...bucket,
          terminals: bucket.terminals.map((t) =>
            t.id === terminalId ? { ...t, title: name } : t,
          ),
        },
      },
    });
    get().persistTerminalSessions();
  },
  reorderTerminal: (workspaceId, draggedId, targetId) => {
    const bucket = get().terminalByWorkspace[workspaceId];
    if (!bucket) return;
    const from = bucket.terminals.findIndex((t) => t.id === draggedId);
    const to = bucket.terminals.findIndex((t) => t.id === targetId);
    if (from < 0 || to < 0 || from === to) return;
    const terminals = [...bucket.terminals];
    const moved = terminals.splice(from, 1)[0];
    if (moved === undefined) return;
    terminals.splice(to, 0, moved);
    set({
      terminalByWorkspace: {
        ...get().terminalByWorkspace,
        [workspaceId]: { ...bucket, terminals },
      },
    });
    get().persistTerminalSessions();
  },
  setActiveTerminalDir: (workspaceId, dirId) => {
    const bucket = get().terminalByWorkspace[workspaceId];
    if (!bucket) return;
    set({
      terminalByWorkspace: {
        ...get().terminalByWorkspace,
        [workspaceId]: { ...bucket, activeDirId: dirId },
      },
    });
    get().persistTerminalSessions();
  },
  removeTerminalsOfDir: (workspaceId, dirId) => {
    const bucket = get().terminalByWorkspace[workspaceId];
    if (!bucket) return;
    const key = terminalDirKey(dirId);
    const terminals = bucket.terminals.filter((t) => terminalDirKey(t.dirId) !== key);
    if (terminals.length === bucket.terminals.length) return;
    const activeTerminalByDir = { ...bucket.activeTerminalByDir };
    delete activeTerminalByDir[key];
    set({
      terminalByWorkspace: {
        ...get().terminalByWorkspace,
        [workspaceId]: {
          terminals,
          activeDirId: bucket.activeDirId === dirId ? null : bucket.activeDirId,
          activeTerminalByDir,
        },
      },
    });
    get().persistTerminalSessions();
  },
  hydrateTerminalSessions: async () => {
    if (get().terminalHydrated) {
      // First caller is still loading the persisted blob: wait for it so no
      // caller can create a bucket (which hydration would skip) mid-flight.
      if (terminalHydrationPromise !== null) await terminalHydrationPromise;
      return;
    }
    set({ terminalHydrated: true });
    const run = (async (): Promise<void> => {
      try {
        const raw = await ipc.appSettingGet(TERMINAL_SESSIONS_SETTINGS_KEY);
        if (raw === null) return;
        const parsed = parseTerminalSessions(raw);
        if (parsed === null) return;
        // Memory wins: a bucket already present in this run is newer than the blob.
        const merged = { ...get().terminalByWorkspace };
        for (const [wsId, bucket] of Object.entries(parsed)) {
          if (merged[wsId] === undefined) merged[wsId] = bucket;
        }
        set({ terminalByWorkspace: merged });
      } catch {
        // Corrupted/unavailable blob: start from the in-memory (empty) state.
      }
    })();
    terminalHydrationPromise = run;
    try {
      await run;
    } finally {
      if (terminalHydrationPromise === run) terminalHydrationPromise = null;
    }
  },
  persistTerminalSessions: () => {
    if (terminalPersistTimer !== null) clearTimeout(terminalPersistTimer);
    terminalPersistTimer = setTimeout(() => {
      terminalPersistTimer = null;
      const write = (): void => {
        const blob = serializeTerminalSessions(get().terminalByWorkspace);
        void ipc.appSettingSet(TERMINAL_SESSIONS_SETTINGS_KEY, JSON.stringify(blob)).catch(() => {
          // Best-effort persistence: memory state stays authoritative.
        });
      };
      // Never overwrite the persisted blob while hydration is still loading
      // it; wait for the merged memory state before serializing.
      const pending = terminalHydrationPromise;
      if (pending !== null) {
        void pending.then(write);
        return;
      }
      write();
    }, 300);
  },
  switchToWorkspace: async (id) => {
    await measureAsync(
      "workspace.switch",
      () => ipc.workspaceSwitch(id),
      { workspaceId: id },
    );
    set({ activeWorkspaceId: id, tempFileTab: null, tempFileTabs: [], activeTempFile: null });
  },
  // Unsaved-edits guard (workspace-level actions): editor dirty state is a
  // FRONTEND ephemeral fact (uiStore buckets — the backend deliberately
  // never persists it, see find_dirty_files in workspace_open_set), so the
  // guard lives here. MonacoTab unmounts on switch/close and reloads from
  // disk, which silently discards unsaved input — the guard makes that an
  // explicit choice. Switch guards the workspace being LEFT; close guards
  // the workspace being CLOSED (defensively also for non-active ones).
  requestSwitchToWorkspace: (id, label) => {
    const active = get().activeWorkspaceId;
    const dirtyFiles = active !== null ? get().dirtyFilesOf(active) : [];
    if (dirtyFiles.length > 0 && active !== null && active !== id) {
      set({
        pendingWorkspaceAction: {
          kind: "switch",
          workspaceId: active,
          targetWorkspaceId: id,
          workspaceLabel: label ?? active,
          dirtyFiles,
          runningTasks: [],
        },
      });
      return false;
    }
    void get().switchToWorkspace(id);
    return true;
  },
  // Guarded close, two probes: unsaved edits are a local ephemeral fact
  // (bucket dirtyPaths — checked synchronously); active runs are backend
  // truth (workspaceClosePreview, checked when the bucket is clean). Either
  // probe non-empty parks the action; the confirm path force-closes.
  requestCloseWorkspace: async (id, label) => {
    const dirtyFiles = get().dirtyFilesOf(id);
    if (dirtyFiles.length > 0) {
      const runningTasks = await previewRunningTasks(id);
      set({
        pendingWorkspaceAction: {
          kind: "close",
          workspaceId: id,
          targetWorkspaceId: id,
          workspaceLabel: label ?? id,
          dirtyFiles,
          runningTasks,
        },
      });
      return false;
    }
    const runningTasks = await previewRunningTasks(id);
    if (runningTasks.length > 0) {
      set({
        pendingWorkspaceAction: {
          kind: "close",
          workspaceId: id,
          targetWorkspaceId: id,
          workspaceLabel: label ?? id,
          dirtyFiles,
          runningTasks,
        },
      });
      return false;
    }
    void get()
      .closeWorkspaceViaIpc(id)
      .catch(() => { /* close failures surface via open-state sync */ });
    return true;
  },
  confirmPendingWorkspaceAction: async () => {
    const pending = get().pendingWorkspaceAction;
    if (pending === null) return;
    // The user explicitly discarded the edits: drop the dirty marks so the
    // stale flags don't mislead a later guard for the same bucket.
    const bucket = get().editorByWorkspace[pending.workspaceId];
    if (bucket !== undefined) {
      set({
        editorByWorkspace: {
          ...get().editorByWorkspace,
          [pending.workspaceId]: { ...bucket, dirtyPaths: {} },
        },
      });
    }
    set({ pendingWorkspaceAction: null });
    if (pending.kind === "switch") {
      await get().switchToWorkspace(pending.targetWorkspaceId);
      if (
        pending.targetSessionId !== undefined &&
        get().activeWorkspaceId === pending.targetWorkspaceId
      ) {
        get().setView("chat");
        if (get().layoutMode !== "single") {
          void get().setLayoutMode("single");
        }
        get().selectSession(pending.targetSessionId);
      }
    } else {
      // Confirmed through the guard: force past the backend's active-run
      // refusal (the runs keep going in the background either way).
      await get().closeWorkspaceViaIpc(pending.workspaceId, true).catch(() => {
        /* close failures surface via open-state sync */
      });
    }
  },
  cancelPendingWorkspaceAction: () => set({ pendingWorkspaceAction: null }),
  dirtyFilesOf: (workspaceId) => {
    const dirtyPaths = get().editorByWorkspace[workspaceId]?.dirtyPaths ?? {};
    return Object.keys(dirtyPaths).filter((p) => dirtyPaths[p] === true);
  },
  closeWorkspaceViaIpc: async (workspaceId, force = false) => {
    await ipc.workspaceClose(workspaceId, force);
    await get().syncOpenWorkspace();
  },
  setLayoutMode: async (mode) => {
    set({ layoutMode: mode });
    await ipc.setLayoutSnapshot(mode, null);
  },
  toggleTreeDir: (bucketKey, path) => {
    const current = get().expandedByDir[bucketKey] ?? [];
    const expanded = current.includes(path)
      ? current.filter((p) => p !== path)
      : [...current, path];
    const expandedByDir = { ...get().expandedByDir, [bucketKey]: expanded };
    set({ expandedByDir });
    void ipc.appSettingSet(TREE_EXPANDED_SETTINGS_KEY, JSON.stringify(expandedByDir)).catch(() => {
      // Best-effort persistence: memory state stays authoritative.
    });
  },
  expandTreePaths: (bucketKey, paths) => {
    const current = get().expandedByDir[bucketKey] ?? [];
    const merged = Array.from(new Set([...current, ...paths]));
    if (merged.length === current.length) return;
    const expandedByDir = { ...get().expandedByDir, [bucketKey]: merged };
    set({ expandedByDir });
    void ipc.appSettingSet(TREE_EXPANDED_SETTINGS_KEY, JSON.stringify(expandedByDir)).catch(() => {
      // Best-effort persistence: memory state stays authoritative.
    });
  },
  requestReveal: (workspaceId, path) => {
    set({ revealRequest: { workspaceId, path } });
  },
  clearRevealRequest: () => {
    set({ revealRequest: null });
  },
  hydrateTreeExpanded: async () => {
    if (get().treeExpandedHydrated) return;
    set({ treeExpandedHydrated: true });
    try {
      const raw = await ipc.appSettingGet(TREE_EXPANDED_SETTINGS_KEY);
      if (raw === null) return;
      const parsed: unknown = JSON.parse(raw);
      if (parsed === null || typeof parsed !== "object") return;
      const restored: Record<string, string[]> = {};
      for (const [key, value] of Object.entries(parsed as Record<string, unknown>)) {
        if (Array.isArray(value) && value.every((p) => typeof p === "string")) {
          restored[key] = value;
        }
      }
      set({ expandedByDir: restored });
    } catch {
      // Corrupted blob: start from the default (all collapsed).
    }
  },
  syncOpenWorkspace: async () => {
    const open = await ipc.workspaceGetOpen();
    set({ activeWorkspaceId: open?.id ?? null });
  },
}));
