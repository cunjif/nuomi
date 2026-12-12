import type { ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { Icon } from "../../components/ui/Icon/Icon";
import { UNASSIGNED_DIR_KEY, useUiStore } from "../../lib/store/uiStore";
import { useOpenWorkspace } from "../../lib/store/workspaceQueries";
import { countByDir, dirsOfWorkspace } from "./terminalDirs";

/**
 * Bottom work-directory nav for the terminal area (ADR-0024 Part B
 * extension): one button per work directory of the open workspace, plus an
 * "unassigned" group when terminals exist outside every directory (started
 * in $HOME, at an explicit path, or their directory was removed).
 *
 * Clicking a button switches which directory's terminal set the tab strip
 * shows. This is a pure frontend view switch — it deliberately does NOT call
 * `workspaceFocusDirectory`, so the FileTree root / sandbox root never move
 * just because a terminal tab was clicked.
 *
 * Height (h-7 / 28px) matches the tab strip width contract: the bar lives
 * inside the terminal column, so it is exactly as wide as the tabs above it
 * and never eats into the explorer sidebar's bottom edge.
 */
export function TerminalDirNav({ workspaceId }: { workspaceId: string }): ReactNode {
  const { t } = useTranslation();
  // `data` is `undefined` until the query resolves; normalise to null so the
  // pure selectors (typed `WorkspaceEntryDto | null`) stay happy.
  const open = useOpenWorkspace().data ?? null;
  const bucket = useUiStore((s) => s.terminalByWorkspace[workspaceId]);
  const setActiveTerminalDir = useUiStore((s) => s.setActiveTerminalDir);

  // A mismatch means a workspace switch is in flight — hide until it settles
  // (same contract as WorkspaceBottomBar).
  if (open === null || open.id !== workspaceId) return null;

  const terminals = bucket?.terminals ?? [];
  const counts = countByDir(terminals);
  const activeDirId = bucket?.activeDirId ?? null;
  const dirs = dirsOfWorkspace(open);
  const unassignedCount = counts[UNASSIGNED_DIR_KEY] ?? 0;

  const itemClass = (active: boolean): string =>
    `flex h-[22px] shrink-0 items-center gap-1.5 border px-2.5 text-[11px] transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ink-accent ${
      active
        ? "border-ink-accent bg-ink-accent/10 text-ink-accent"
        : "border-dashed border-ink-muted/50 text-ink-muted hover:bg-surface-overlay hover:text-ink"
    }`;

  const badgeClass = (count: number): string =>
    `rounded-full bg-surface-overlay px-1.5 text-[9px] ${count === 0 ? "opacity-50" : ""}`;

  return (
    <nav
      role="tablist"
      aria-label={t("terminal.dirNavLabel")}
      className="flex h-7 shrink-0 items-center gap-1.5 overflow-x-auto border-t border-ink-muted/30 bg-surface px-2"
    >
      {dirs.map((dir) => {
        const active = dir.id === activeDirId;
        const count = counts[dir.id] ?? 0;
        return (
          <button
            key={dir.id}
            type="button"
            role="tab"
            aria-selected={active}
            title={dir.absPath}
            onClick={() => setActiveTerminalDir(workspaceId, dir.id)}
            className={itemClass(active)}
          >
            <Icon name="folder" size={12} className="shrink-0" />
            <span className="max-w-32 truncate">{dir.displayName}</span>
            {!dir.available && (
              <span className="text-state-warn" title={t("workspace.directoryMissing")}>
                !
              </span>
            )}
            <span className={badgeClass(count)}>{count}</span>
          </button>
        );
      })}
      {unassignedCount > 0 && (
        <button
          type="button"
          role="tab"
          aria-selected={activeDirId === UNASSIGNED_DIR_KEY}
          title={t("terminal.dirUnassignedHint")}
          onClick={() => setActiveTerminalDir(workspaceId, UNASSIGNED_DIR_KEY)}
          className={itemClass(activeDirId === UNASSIGNED_DIR_KEY)}
        >
          <Icon name="folder" size={12} className="shrink-0" />
          <span className="truncate">{t("terminal.dirUnassigned")}</span>
          <span className={badgeClass(unassignedCount)}>{unassignedCount}</span>
        </button>
      )}
    </nav>
  );
}
