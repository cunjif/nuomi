import { ipc } from "../../lib/ipc/client";
import type { WorkspaceEntryDto } from "../../lib/ipc/bindings.gen";
import type { TerminalInstance } from "../../lib/store/uiStore";
import { defaultDirId, resolveDirTarget, terminalsOfDir } from "./terminalDirs";
import { resolveTerminalCwd } from "./resolveTerminalCwd";
import { nextTerminalTitle } from "./terminalTitle";

/**
 * Single home for spawning a terminal instance.
 *
 * Every creation site (tab strip [+], empty state, file-tree "run", toolbar
 * run/build) goes through here so the directory binding, the cwd resolution
 * and the tab-key generation can never drift apart.
 */

let terminalSeq = 0;

/**
 * Frontend tab key. The sequence suffix keeps two terminals created in the
 * same millisecond from colliding — restored tabs plus a fast double-click
 * used to be able to produce duplicate keys.
 */
function newTerminalId(): string {
  terminalSeq += 1;
  return `term-${Date.now()}-${terminalSeq}`;
}

export interface CreateTerminalOptions {
  workspaceId: string;
  /**
   * Target work directory. `undefined` = the workspace's focused/first
   * directory; `null` = deliberately unassigned (start in the fallback cwd).
   */
  dirId?: string | null;
  /** Existing terminals of the target directory (title de-duplication). */
  existing?: TerminalInstance[];
  /** Explicit title (run/build entries pass their action label). */
  title?: string;
  /** Command executed once the PTY is ready. Never persisted. */
  initialCommand?: string;
}

export async function createTerminalInstance(
  opts: CreateTerminalOptions,
): Promise<TerminalInstance> {
  let open: WorkspaceEntryDto | null = null;
  try {
    open = await ipc.workspaceGetOpen();
  } catch {
    // No open workspace — the legacy cwd probe below still resolves a dir.
  }

  const wantedDirId = opts.dirId === undefined ? defaultDirId(open) : opts.dirId;
  const target = resolveDirTarget(open, wantedDirId);

  let cwd: string;
  let cwdSource: TerminalInstance["cwdSource"];
  if (target.cwd !== null) {
    cwd = target.cwd;
    cwdSource = "workspace";
  } else {
    const fallback = await resolveTerminalCwd(opts.workspaceId);
    cwd = fallback.cwd;
    cwdSource = fallback.source;
  }

  const siblings = terminalsOfDir(opts.existing ?? [], target.dirId);

  return {
    id: newTerminalId(),
    title: opts.title ?? nextTerminalTitle(siblings),
    createdAt: Date.now(),
    cwd,
    cwdSource,
    dirId: target.dirId,
    ...(opts.initialCommand !== undefined ? { initialCommand: opts.initialCommand } : {}),
  };
}
