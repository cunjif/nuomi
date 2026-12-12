import type { WorkspaceEntryDto, WorkDirectoryDto } from "../../lib/ipc/bindings.gen";
import { UNASSIGNED_DIR_KEY, terminalDirKey, type TerminalInstance } from "../../lib/store/uiStore";

/**
 * Pure selectors for the terminal bottom nav (ADR-0024 Part B extension).
 *
 * Terminals live in one flat per-workspace array and are grouped by their
 * `dirId`; these helpers keep that grouping in one place so the nav, the tab
 * strip and the terminal area can never disagree about what "this directory's
 * terminals" means.
 */

/**
 * Every work directory of the open workspace — including unmounted and
 * unavailable rows. The nav must list them all so a stale directory's
 * restored tabs stay reachable.
 */
export function dirsOfWorkspace(open: WorkspaceEntryDto | null): WorkDirectoryDto[] {
  return open?.directories ?? [];
}

/** Terminals belonging to one directory (`null` → the unassigned group). */
export function terminalsOfDir(
  terminals: TerminalInstance[],
  dirId: string | null,
): TerminalInstance[] {
  const key = terminalDirKey(dirId);
  return terminals.filter((t) => terminalDirKey(t.dirId) === key);
}

/**
 * The focused terminal of one directory: the remembered tab when it still
 * exists, otherwise the last one (mirrors the old "fall back to the last
 * tab" behaviour after a close).
 */
export function activeTerminalOfDir(
  terminals: TerminalInstance[],
  activeTerminalByDir: Record<string, string | null>,
  dirId: string | null,
): TerminalInstance | null {
  const dirTerminals = terminalsOfDir(terminals, dirId);
  if (dirTerminals.length === 0) return null;
  const wanted = activeTerminalByDir[terminalDirKey(dirId)];
  return dirTerminals.find((t) => t.id === wanted) ?? dirTerminals[dirTerminals.length - 1] ?? null;
}

/** Terminal count per directory key, for the nav badges. */
export function countByDir(terminals: TerminalInstance[]): Record<string, number> {
  const counts: Record<string, number> = {};
  for (const t of terminals) {
    const key = terminalDirKey(t.dirId);
    counts[key] = (counts[key] ?? 0) + 1;
  }
  return counts;
}

/**
 * Directory selected when a workspace opens or the selection went stale:
 * the focused directory, else the first mounted+available one, else the
 * first row, else `null` (no work directories at all).
 */
export function defaultDirId(open: WorkspaceEntryDto | null): string | null {
  const dirs = dirsOfWorkspace(open);
  if (dirs.length === 0) return null;
  return (
    dirs.find((d) => d.isActive)?.id ??
    dirs.find((d) => d.mounted && d.available)?.id ??
    dirs[0]?.id ??
    null
  );
}

/**
 * Resolves where a new terminal should start for a chosen directory.
 * `cwd === null` means "not a usable directory" — the caller falls back to
 * `resolveTerminalCwd` (workspace root / home) and binds the terminal as
 * unassigned.
 */
export function resolveDirTarget(
  open: WorkspaceEntryDto | null,
  dirId: string | null,
): { dirId: string | null; cwd: string | null } {
  if (dirId === null || dirId === UNASSIGNED_DIR_KEY) {
    return { dirId: null, cwd: null };
  }
  const dir = dirsOfWorkspace(open).find((d) => d.id === dirId);
  if (dir === undefined || !dir.available) return { dirId: null, cwd: null };
  return { dirId: dir.id, cwd: dir.absPath };
}
