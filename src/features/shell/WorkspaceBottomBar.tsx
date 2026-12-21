import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from "react";
import { createPortal } from "react-dom";
import { useTranslation } from "react-i18next";
import { Icon } from "../../components/ui/Icon/Icon";
import { Dialog } from "../../components/ui/Dialog";
import { useClickOutside } from "../../components/ui/useClickOutside";
import type { WorkDirectoryDto } from "../../lib/ipc/bindings.gen";
import { useWorkDirectoryOps } from "./useWorkDirectoryOps";
import { useWorkdirDragReorder } from "./useWorkdirDragReorder";

/**
 * Workspace bottom bar (ADR-0021 two-level model): lives at the bottom of
 * the explorer sidebar and shows the open workspace's *mounted work
 * directories* as a compact vertical panel. Clicking an available row
 * focuses it (the FileTree/sandbox root follows); a stale row (missing on
 * disk) toasts the relocate hint instead (spec 5.5.3-1c). Right-click offers
 * focus/remove; the "+ Add" popover mounts unmounted directories or browses
 * for a new one. Each row also exposes an inline drag handle (pointer drag
 * with lift/slot/settle motion, ArrowUp/ArrowDown keyboard reorder) and a
 * remove button. Directory operations are shared with the collapsed-panel
 * dock via useWorkDirectoryOps — this component owns only its panel UI and
 * optimistic order state.
 */
export function WorkspaceBottomBar({
  workspaceId,
}: {
  workspaceId: string;
}): ReactNode {
  const { t } = useTranslation();
  const ops = useWorkDirectoryOps(workspaceId);
  const [menuForId, setMenuForId] = useState<string | null>(null);
  const [addOpen, setAddOpen] = useState(false);
  const [confirmRemoveId, setConfirmRemoveId] = useState<string | null>(null);
  const [collapsed, setCollapsed] = useState(false);
  const [pendingOrder, setPendingOrder] = useState<string[] | null>(null);
  const rootRef = useRef<HTMLDivElement>(null);
  const listRef = useRef<HTMLDivElement>(null);
  useClickOutside([rootRef], {
    enabled: menuForId !== null || addOpen,
    onOutside: () => {
      setMenuForId(null);
      setAddOpen(false);
    },
  });

  // Optimistic display order: keeps the dropped order visible until the
  // workspace query reflects the persisted one (no snap-back during IPC).
  const orderedMounted = useMemo(() => {
    if (pendingOrder === null) return ops.mountedDirs;
    const byId = new Map(ops.mountedDirs.map((d) => [d.id, d]));
    const next: WorkDirectoryDto[] = [];
    for (const id of pendingOrder) {
      const d = byId.get(id);
      if (d !== undefined) next.push(d);
    }
    for (const d of ops.mountedDirs) {
      if (!pendingOrder.includes(d.id)) next.push(d);
    }
    return next;
  }, [ops.mountedDirs, pendingOrder]);

  useEffect(() => {
    if (pendingOrder === null) return;
    const serverIds = ops.mountedDirs.map((d) => d.id);
    if (
      serverIds.length === pendingOrder.length &&
      serverIds.every((id, i) => id === pendingOrder[i])
    ) {
      setPendingOrder(null);
    }
  }, [ops.mountedDirs, pendingOrder]);

  const commitReorder = useCallback(
    (draggedId: string, toIndex: number): void => {
      const mountedIds = orderedMounted.map((d) => d.id);
      const from = mountedIds.indexOf(draggedId);
      if (from < 0) return;
      const to = Math.max(0, Math.min(mountedIds.length - 1, toIndex));
      if (to === from) return;
      const nextMounted = [...mountedIds];
      nextMounted.splice(from, 1);
      nextMounted.splice(to, 0, draggedId);
      const allDirs = ops.open?.directories ?? [];
      // Refill mounted slots in the full directory list so unmounted
      // directories keep their relative positions.
      let slot = 0;
      const orderedAll = allDirs.map((d) =>
        d.mounted ? (nextMounted[slot++] ?? d.id) : d.id,
      );
      setPendingOrder(nextMounted);
      void ops.reorderDirs(orderedAll).then((ok) => {
        if (!ok) setPendingOrder(null);
      });
    },
    [ops, orderedMounted],
  );

  const dragIds = useMemo(() => orderedMounted.map((d) => d.id), [orderedMounted]);
  const dragApi = useWorkdirDragReorder({
    listRef,
    ids: dragIds,
    onCommit: commitReorder,
  });

  // Render only when the open workspace is this component's host (a mismatch
  // means a switch is in flight — hide until the query settles).
  if (ops.open === null) return null;

  const { unmountedDirs } = ops;

  /**
   * Dirty guard only applies to the *active* directory: the editor can only
   * hold files under it, so removing another directory can never discard
   * unsaved edits (same rule as the collapsed dock).
   */
  const handleRemove = (dir: WorkDirectoryDto): void => {
    setMenuForId(null);
    if (dir.isActive && ops.dirtyActiveFiles.length > 0) {
      setConfirmRemoveId(dir.id);
      return;
    }
    void ops.removeDir(dir);
  };

  const confirmDirtyFiles = confirmRemoveId !== null ? ops.dirtyActiveFiles : [];
  const ghost = dragApi.ghost;
  const ghostDir =
    ghost === null
      ? undefined
      : (ops.open.directories ?? []).find((d) => d.id === ghost.id);
  const announcement =
    dragApi.lastMove === null
      ? ""
      : t("workspace.reorderMoved", {
          index: dragApi.lastMove.index + 1,
          total: dragApi.lastMove.total,
        });

  return (
    <div ref={rootRef} className="relative shrink-0 border-t border-ink-muted/30 bg-surface">
      <div className="flex items-center justify-between px-2 pb-1 pt-1.5">
        <span className="text-[10px] tracking-wide text-ink-muted">
          {t("workspace.workDirs")}
        </span>
        <div className="flex items-center gap-1">
          <button
            type="button"
            onClick={() => setAddOpen((v) => !v)}
            aria-label={t("workspace.addDir")}
            title={t("workspace.addDir")}
            className="rounded border border-dashed border-ink-muted/40 px-1.5 py-0.5 text-[10px] leading-tight text-ink-muted transition-colors hover:bg-surface-overlay hover:text-ink-accent focus-visible:ring-1 focus-visible:ring-ink-accent"
          >
            + {t("common.add")}
          </button>
          <button
            type="button"
            onClick={() => setCollapsed((v) => !v)}
            aria-expanded={!collapsed}
            aria-controls={`workdir-list-${workspaceId}`}
            aria-label={collapsed ? t("workspace.expandDirs") : t("workspace.collapseDirs")}
            title={collapsed ? t("workspace.expandDirs") : t("workspace.collapseDirs")}
            className="flex size-5 items-center justify-center rounded text-ink-muted transition-colors hover:bg-surface-overlay hover:text-ink focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ink-accent"
          >
            <Icon
              name="chevron-down"
              size={12}
              className={`transition-transform motion-reduce:transition-none ${collapsed ? "-rotate-90" : ""}`}
            />
          </button>
        </div>
      </div>
      <span
        key={dragApi.lastMove?.nonce ?? 0}
        className="sr-only"
        role="status"
        aria-live="polite"
      >
        {announcement}
      </span>
      <div
        ref={listRef}
        id={`workdir-list-${workspaceId}`}
        hidden={collapsed}
        className={`relative flex max-h-40 flex-col gap-0.5 overflow-y-auto px-1 pb-1.5 ${
          collapsed ? "hidden" : ""
        }`}
        role="tablist"
        aria-label={t("workspace.workDirs")}
      >
        {orderedMounted.map((dir, index) => {
          const active = dir.isActive;
          const initial = dir.displayName.trim().charAt(0).toUpperCase() || "?";
          const isSource = dragApi.drag?.id === dir.id;
          const isLanding = dragApi.landingId === dir.id;
          return (
            <div
              key={dir.id}
              data-workdir-id={dir.id}
              style={dragApi.rowStyle(index)}
              className={`group relative flex items-center gap-0.5 rounded border transition-colors duration-150 motion-reduce:transition-none ${
                isSource
                  ? "border-dashed border-ink-accent/50 bg-ink-accent/[0.06] [&>*]:opacity-0"
                  : "border-transparent"
              } ${isLanding ? "bg-ink-accent/10" : ""}`}
            >
              <button
                type="button"
                role="tab"
                aria-selected={active}
                onClick={() => ops.focusDir(dir)}
                onContextMenu={(e) => {
                  e.preventDefault();
                  setMenuForId(menuForId === dir.id ? null : dir.id);
                }}
                title={dir.absPath}
                className={`flex min-w-0 flex-1 items-center gap-1.5 rounded border px-1.5 py-1 text-left text-[11px] transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ink-accent ${
                  active
                    ? "border-ink-accent/40 bg-ink-accent/10 text-ink-accent"
                    : dir.available
                      ? "border-transparent text-ink-muted hover:bg-surface-overlay hover:text-ink"
                      : "border-transparent text-ink-muted/60 opacity-60 hover:bg-surface-overlay"
                }`}
              >
                <span
                  aria-hidden="true"
                  className="flex size-[18px] shrink-0 items-center justify-center rounded-full bg-ink-accent/15 text-[9.5px] font-semibold text-ink-accent"
                >
                  {initial}
                </span>
                <span className="min-w-0 flex-1 truncate">{dir.displayName}</span>
                {!dir.available && (
                  <span
                    title={t("workspace.directoryMissing")}
                    className="shrink-0 rounded border border-ink-muted/40 px-1 text-[9px] leading-tight text-ink-muted"
                  >
                    {t("workspace.dirUnavailable")}
                  </span>
                )}
              </button>
              <button
                type="button"
                data-workdir-handle=""
                aria-label={`${t("workspace.dragReorder")} ${dir.displayName}`}
                title={t("workspace.dragReorder")}
                onPointerDown={(e) => {
                  setMenuForId(null);
                  dragApi.startPointerDrag(e, dir.id);
                }}
                onKeyDown={(e) => {
                  if (e.key === "ArrowUp") {
                    e.preventDefault();
                    dragApi.keyboardMove(dir.id, -1);
                  } else if (e.key === "ArrowDown") {
                    e.preventDefault();
                    dragApi.keyboardMove(dir.id, 1);
                  }
                }}
                className="flex size-5 shrink-0 touch-none select-none items-center justify-center rounded text-ink-muted/60 cursor-grab hover:bg-surface-overlay hover:text-ink active:cursor-grabbing focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ink-accent"
              >
                <Icon name="drag-handle" size={11} />
              </button>
              <button
                type="button"
                aria-label={`${t("workspace.removeDir")} ${dir.displayName}`}
                title={t("workspace.removeDir")}
                onClick={() => handleRemove(dir)}
                className="flex size-5 shrink-0 items-center justify-center rounded text-ink-muted/60 hover:bg-surface-overlay hover:text-state-danger focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ink-accent"
              >
                <Icon name="close" size={10} />
              </button>
              {menuForId === dir.id && (
                <div
                  className="absolute bottom-full left-0 z-10 mb-1 rounded border border-ink-muted/40 bg-surface-raised py-0.5 text-xs shadow-lg"
                  onMouseLeave={() => setMenuForId(null)}
                >
                  <button
                    type="button"
                    disabled={dir.isActive}
                    onClick={() => {
                      ops.focusDir(dir);
                      setMenuForId(null);
                    }}
                    className="block w-full px-3 py-1 text-left text-ink-muted hover:bg-surface-overlay hover:text-ink disabled:cursor-not-allowed disabled:opacity-50 disabled:hover:bg-transparent"
                  >
                    {t("workspace.focusDir")}
                  </button>
                  <button
                    type="button"
                    onClick={() => handleRemove(dir)}
                    className="block w-full px-3 py-1 text-left text-ink-muted hover:bg-surface-overlay hover:text-state-danger"
                  >
                    {t("workspace.removeDir")}
                  </button>
                </div>
              )}
            </div>
          );
        })}
      </div>
      {addOpen && (
        <div
          className="absolute bottom-full right-0 z-10 mb-1 min-w-44 rounded border border-ink-muted/40 bg-surface-raised py-1 text-xs shadow-lg"
          onMouseLeave={() => setAddOpen(false)}
        >
          {unmountedDirs.map((dir) => (
            <button
              key={dir.id}
              type="button"
              disabled={!dir.available}
              title={dir.available ? dir.absPath : t("workspace.directoryMissing")}
              onClick={() => {
                void ops.mountDir(dir).then((added) => {
                  if (added) setAddOpen(false);
                });
              }}
              className="block w-full px-3 py-1 text-left text-ink-muted hover:bg-surface-overlay hover:text-ink disabled:cursor-not-allowed disabled:opacity-50 disabled:hover:bg-transparent"
            >
              {dir.displayName}
              {!dir.available && <span className="text-state-warn"> !</span>}
            </button>
          ))}
          <div className="my-1 border-t border-ink-muted/30" />
          <button
            type="button"
            onClick={() => {
              void ops.browseNewDir().then((added) => {
                if (added) setAddOpen(false);
              });
            }}
            className="block w-full px-3 py-1 text-left text-ink-muted hover:bg-surface-overlay hover:text-ink-accent"
          >
            {t("workspace.browseNewDir")}
          </button>
        </div>
      )}
      {ghost !== null &&
        ghostDir !== undefined &&
        createPortal(
          <div
            ref={dragApi.ghostRef}
            data-ghost-id={ghost.id}
            className="group pointer-events-none fixed z-30"
            style={{
              left: ghost.left,
              top: ghost.top,
              width: ghost.width,
              height: ghost.height,
            }}
          >
            <div className="flex h-full w-full items-center gap-1.5 rounded border border-ink-accent/50 bg-surface-raised px-1.5 text-[11px] text-ink shadow-sketch-sm transition-[transform,opacity,box-shadow] duration-[120ms] ease-out group-[.lifted]:scale-[1.02] group-[.lifted]:shadow-sketch-md group-[.flying]:scale-100 group-[.flying]:opacity-0 group-[.flying]:duration-[140ms] motion-reduce:transition-none">
              <span
                aria-hidden="true"
                className="flex size-[18px] shrink-0 items-center justify-center rounded-full bg-ink-accent/15 text-[9.5px] font-semibold text-ink-accent"
              >
                {ghostDir.displayName.trim().charAt(0).toUpperCase() || "?"}
              </span>
              <span className="min-w-0 flex-1 truncate">{ghostDir.displayName}</span>
              {!ghostDir.available && (
                <span className="shrink-0 rounded border border-ink-muted/40 px-1 text-[9px] leading-tight text-ink-muted">
                  {t("workspace.dirUnavailable")}
                </span>
              )}
            </div>
          </div>,
          document.body,
        )}
      <Dialog
        open={confirmRemoveId !== null}
        title={t("workspace.removeDirDirtyTitle")}
        onClose={() => setConfirmRemoveId(null)}
        footer={
          <>
            <button
              type="button"
              onClick={() => setConfirmRemoveId(null)}
              className="rounded px-3 py-1 text-xs text-ink-muted hover:bg-surface-overlay"
            >
              {t("common.cancel")}
            </button>
            <button
              type="button"
              onClick={() => {
                const id = confirmRemoveId;
                setConfirmRemoveId(null);
                const dir = orderedMounted.find((d) => d.id === id);
                if (id !== null && dir !== undefined) void ops.removeDir(dir);
              }}
              className="rounded px-3 py-1 text-xs text-state-danger hover:bg-state-danger/10"
            >
              {t("workspace.removeDirDirtyConfirm")}
            </button>
          </>
        }
      >
        <p className="mb-2">{t("workspace.removeDirDirtyBody")}</p>
        <ul className="max-h-40 overflow-y-auto rounded bg-surface p-2 text-xs text-ink-muted">
          {confirmDirtyFiles.map((p) => (
            <li key={p} className="truncate font-mono">
              {p}
            </li>
          ))}
        </ul>
      </Dialog>
    </div>
  );
}
