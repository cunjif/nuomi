/**
 * TerminalArea (ADR-0024 Part B, layout B2): the terminal area — mirrors the
 * workbench layout but replaces the Monaco editor column with xterm.js
 * terminals. The right aside (EditorToolbar + FileTree + WorkspaceBottomBar)
 * is shared with the workbench so the workspace directory panel is identical.
 *
 *   ┌──────────────────────────────┬──────────────┐
 *   │ TerminalTabs（当前目录的 tab） │ EditorToolbar │
 *   │ xterm.js（flex-1）             │ FileTree      │
 *   │ TerminalDirNav（底部目录导航） │ WorkspaceBottomBar │
 *   └──────────────────────────────┴──────────────┘
 *
 * Both the tab strip and the directory nav live INSIDE the terminal column,
 * so they share its width and never eat into the explorer sidebar's bottom
 * edge (the aside keeps its full height).
 *
 * Keep-alive: every terminal that already owns a PTY stays mounted across tab
 * and directory switches — the inactive ones are hidden with
 * `visibility: hidden` (layout preserved) instead of being unmounted, so a
 * running dev server keeps running. Terminals restored from the persisted
 * session mount lazily the first time their tab becomes visible.
 */
import type { ReactNode } from "react";
import { useEffect } from "react";
import { useTranslation } from "react-i18next";
import { ipc } from "../../lib/ipc/client";
import { useOpenWorkspace } from "../../lib/store/workspaceQueries";
import { useUiStore } from "../../lib/store/uiStore";
import { FileTree } from "../shell/FileTree";
import { WorkspaceBottomBar } from "../shell/WorkspaceBottomBar";
import { EditorToolbar } from "../shell/EditorArea";
import { TerminalTabs } from "./TerminalTabs";
import { TerminalView } from "./TerminalView";
import { TerminalDirNav } from "./TerminalDirNav";
import { createTerminalInstance } from "./createTerminal";
import {
  activeTerminalOfDir,
  defaultDirId,
  dirsOfWorkspace,
  terminalsOfDir,
} from "./terminalDirs";

export function TerminalArea({ workspaceId }: { workspaceId: string }): ReactNode {
  const { t } = useTranslation();
  const bucket = useUiStore((s) => s.terminalByWorkspace[workspaceId]);
  const addTerminal = useUiStore((s) => s.addTerminal);
  const setTerminalBackendId = useUiStore((s) => s.setTerminalBackendId);
  const setTerminalResolvedCwd = useUiStore((s) => s.setTerminalResolvedCwd);
  const setActiveTerminalDir = useUiStore((s) => s.setActiveTerminalDir);
  const removeTerminalsOfDir = useUiStore((s) => s.removeTerminalsOfDir);
  const hydrateTerminalSessions = useUiStore((s) => s.hydrateTerminalSessions);
  // `data` is `undefined` until the query resolves; normalise to null so the
  // pure selectors (typed `WorkspaceEntryDto | null`) stay happy.
  const open = useOpenWorkspace().data ?? null;

  // One-shot: read the persisted session blob into the store.
  useEffect(() => {
    void hydrateTerminalSessions();
  }, [hydrateTerminalSessions]);

  const terminals = bucket?.terminals ?? [];
  const activeDirId = bucket?.activeDirId ?? defaultDirId(open);
  const dirTerminals = terminalsOfDir(terminals, activeDirId);
  const activeTerminal = activeTerminalOfDir(
    terminals,
    bucket?.activeTerminalByDir ?? {},
    activeDirId,
  );

  // First visit / freshly opened workspace: persist the derived default so
  // the nav highlight and the tab strip agree on the same directory.
  useEffect(() => {
    if (bucket === undefined || bucket.activeDirId !== null) return;
    const fallback = defaultDirId(open);
    if (fallback !== null) setActiveTerminalDir(workspaceId, fallback);
  }, [bucket, open, setActiveTerminalDir, workspaceId]);

  // A work directory was removed elsewhere: kill its PTYs and drop the tabs
  // so no ghost tab can point at a directory that no longer exists.
  useEffect(() => {
    if (open === null || open.id !== workspaceId) return;
    const known = new Set(dirsOfWorkspace(open).map((d) => d.id));
    const stale = new Set(
      terminals
        .map((term) => term.dirId)
        .filter((id): id is string => id !== null && !known.has(id)),
    );
    if (stale.size === 0) return;
    for (const dirId of stale) {
      for (const term of terminals) {
        if (term.dirId === dirId && term.backendId !== undefined) {
          void ipc.terminalKill(term.backendId).catch(() => undefined);
        }
      }
      removeTerminalsOfDir(workspaceId, dirId);
    }
  }, [open, terminals, removeTerminalsOfDir, workspaceId]);

  const handleNew = async (): Promise<void> => {
    const instance = await createTerminalInstance({
      workspaceId,
      dirId: activeDirId,
      existing: terminals,
    });
    addTerminal(workspaceId, instance);
  };

  // Keep-alive set: live PTYs stay mounted; a restored tab mounts the first
  // time it becomes the visible one (then owns a PTY and stays mounted).
  const mountedTerminals = terminals.filter(
    (term) => term.backendId !== undefined || term.id === activeTerminal?.id,
  );

  return (
    <section aria-label={t("terminal.areaLabel")} className="flex h-full min-h-0 flex-1 flex-col bg-surface-raised">
      <div className="flex min-h-0 flex-1">
        {/* Terminal column: tabs / viewport / directory nav share one width. */}
        <div className="relative flex min-h-0 min-w-0 flex-1 flex-col bg-surface">
          <TerminalTabs workspaceId={workspaceId} dirId={activeDirId} />
          <div className="relative flex min-h-0 flex-1 flex-col">
            {dirTerminals.length === 0 && (
              <div className="flex min-h-0 flex-1 flex-col items-center justify-center gap-2 p-6 text-sm text-ink-muted">
                <p>{t("terminal.dirEmpty")}</p>
                <button
                  type="button"
                  onClick={handleNew}
                  className="flex items-center gap-1 rounded border border-dashed border-ink-muted/40 px-3 py-1 text-xs text-ink-muted hover:bg-surface-overlay hover:text-ink-accent"
                >
                  {t("terminal.new")}
                </button>
              </div>
            )}
            {mountedTerminals.map((term) => {
              const isActive = term.id === activeTerminal?.id;
              return (
                <div
                  key={term.id}
                  className={
                    isActive
                      ? "absolute inset-0 z-10 flex flex-col"
                      : "pointer-events-none invisible absolute inset-0 z-0 flex flex-col"
                  }
                >
                  <TerminalView
                    terminalId={term.id}
                    cwd={term.cwd}
                    initialCommand={term.initialCommand}
                    visible={isActive}
                    onBackendReady={(backendId, resolvedCwd) => {
                      setTerminalBackendId(workspaceId, term.id, backendId);
                      setTerminalResolvedCwd(workspaceId, term.id, resolvedCwd);
                    }}
                  />
                </div>
              );
            })}
          </div>
          <TerminalDirNav workspaceId={workspaceId} />
        </div>
        {/* Shared right aside (identical to the workbench). */}
        <aside
          aria-label={t("files.treeLabel")}
          className="flex w-56 shrink-0 flex-col border-l border-ink-muted/30 bg-surface"
        >
          <EditorToolbar />
          <div className="min-h-0 flex-1 overflow-y-auto p-2">
            <FileTree workspaceId={workspaceId} />
          </div>
          <WorkspaceBottomBar workspaceId={workspaceId} />
        </aside>
      </div>
    </section>
  );
}
