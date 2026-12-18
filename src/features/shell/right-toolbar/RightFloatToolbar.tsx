import type { KeyboardEvent as ReactKeyboardEvent, ReactNode } from "react";
import { useCallback, useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { Icon } from "../../../components/ui/Icon/Icon";
import { useClickOutside } from "../../../components/ui/useClickOutside";
import { describeError } from "../../../i18n";
import { useActiveOutline } from "../../../lib/editor-ext/activeOutline";
import { findBoundConversationsForDirectory, type BoundConversationTarget } from "../../../lib/conversation/boundConversations";
import { formatRelativeTime, type RelativeTimeLocale } from "../../../lib/format/relativeTime";
import { toast } from "../../../lib/store/toastStore";
import { useUiStore } from "../../../lib/store/uiStore";
import { NewConversationDialog } from "../../conversation/new/NewConversationDialog";
import { createTerminalInstance } from "../../terminal/createTerminal";
import { activeTerminalOfDir, terminalsOfDir } from "../../terminal/terminalDirs";
import { useWorkDirectoryOps } from "../useWorkDirectoryOps";
import { useToolbarTargets, type ToolbarInvalidReason, type ToolbarSurface } from "./useToolbarTargets";

type PopoverState =
  | { kind: "list"; dirId: string; items: BoundConversationTarget[]; activeIndex: number }
  | { kind: "empty"; dirId: string };

const INVALID_REASON_KEYS: Record<ToolbarInvalidReason, string> = {
  missingWorkspace: "rightToolbar.invalid.missingWorkspace",
  resolvingTarget: "rightToolbar.invalid.resolvingTarget",
  resolveFailed: "rightToolbar.invalid.resolveFailed",
  boundUnavailable: "rightToolbar.invalid.boundUnavailable",
  noDirectory: "rightToolbar.invalid.noDirectory",
  focusedUnavailable: "rightToolbar.invalid.focusedUnavailable",
  terminalUnavailable: "rightToolbar.invalid.terminalUnavailable",
};

function toolbarButtonClass(active: boolean, dim: boolean): string {
  const base =
    "flex min-h-11 w-full flex-col items-center justify-center gap-0.5 rounded-[8px_3px_9px_4px] border px-0.5 py-1 text-[10px] leading-none transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ink-accent";
  const state = active
    ? "border-ink-accent/50 bg-ink-accent/10 text-ink-accent"
    : dim
      ? "border-transparent text-ink-muted"
      : "border-transparent text-ink-muted hover:bg-surface-overlay hover:text-ink";
  return base + " " + state + (dim ? " opacity-40" : "");
}

export interface RightFloatToolbarProps {
  workspaceId: string;
  surface: ToolbarSurface;
}

/**
 * Right-edge floating toolbar shared by the three main areas (chat /
 * workbench / terminal). It unifies three context-following jumps — bound
 * RoleAgent conversation, bound working directory, bound terminal — and the
 * active editor's outline (workbench only). The outline data comes from
 * MonacoTab via the activeOutline registry; terminal creation reuses the
 * existing per-directory terminal pipeline (hydrate before touching the
 * bucket so restored sessions are never overwritten).
 */
export function RightFloatToolbar({ workspaceId, surface }: RightFloatToolbarProps): ReactNode {
  const { t, i18n } = useTranslation();
  const timeLocale: RelativeTimeLocale = i18n.language.startsWith("zh") ? "zh-CN" : "en";
  const { resolution, open } = useToolbarTargets(workspaceId, surface);
  const selectedSessionId = useUiStore((s) => s.selectedSessionId);
  const ops = useWorkDirectoryOps(workspaceId);
  const activeOutline = useActiveOutline();
  const outlineSymbols = activeOutline?.symbols ?? [];
  const hasOutline = activeOutline !== null && outlineSymbols.length > 0;
  const outlinePath = activeOutline?.path ?? "";

  const [popover, setPopover] = useState<PopoverState | null>(null);
  const [outlineOpen, setOutlineOpen] = useState(false);
  const [activeSymbolIndex, setActiveSymbolIndex] = useState<number | null>(null);
  const [newConvDirId, setNewConvDirId] = useState<string | null>(null);

  const rootRef = useRef<HTMLDivElement>(null);
  const chatBtnRef = useRef<HTMLButtonElement>(null);
  const outlineBtnRef = useRef<HTMLButtonElement>(null);
  const emptyActionRef = useRef<HTMLButtonElement>(null);
  const candidateRefs = useRef<Array<HTMLButtonElement | null>>([]);
  const outlineItemRefs = useRef<Array<HTMLButtonElement | null>>([]);
  const chatBusyRef = useRef(false);
  const terminalBusyRef = useRef(false);
  const actionSeqRef = useRef(0);

  const invalidReason = resolution.invalidReason;
  const invalid = invalidReason !== null;
  const invalidMessage = invalidReason !== null ? t(INVALID_REASON_KEYS[invalidReason]) : null;
  const targetDir = resolution.dir;
  const dirName = targetDir?.displayName ?? "";
  const targetContextKey =
    surface +
    "|" +
    workspaceId +
    "|" +
    (resolution.dir?.id ?? "") +
    "|" +
    (resolution.invalidReason ?? "") +
    "|" +
    (selectedSessionId ?? "");
  const contextKeyRef = useRef(targetContextKey);
  contextKeyRef.current = targetContextKey;
  const prevContextKeyRef = useRef<string | null>(null);

  /**
   * Every async jump captures one generation. Starting any new toolbar action
   * (or closing a popover / unmounting) supersedes older in-flight work so a
   * stale result cannot reopen a popover, yank the area, or duplicate a
   * terminal.
   */
  const invalidateAsyncActions = useCallback((): number => {
    actionSeqRef.current += 1;
    chatBusyRef.current = false;
    terminalBusyRef.current = false;
    return actionSeqRef.current;
  }, []);

  const isSurfaceActive = useCallback((): boolean => {
    const live = useUiStore.getState();
    return surface === "chat"
      ? live.activeArea === "chat" && live.view === "chat"
      : live.activeArea === surface;
  }, [surface]);

  useEffect(
    () => () => {
      invalidateAsyncActions();
    },
    [invalidateAsyncActions],
  );

  // A target-context change inside the same surface (focused directory,
  // selected session, terminal directory, resolution outcome) invalidates any
  // in-flight lookup so its stale result cannot act on the old target.
  useEffect(() => {
    const previous = prevContextKeyRef.current;
    prevContextKeyRef.current = targetContextKey;
    if (previous === null || previous === targetContextKey) return;
    invalidateAsyncActions();
    setPopover(null);
  }, [invalidateAsyncActions, targetContextKey]);

  useClickOutside([rootRef], {
    enabled: popover !== null || outlineOpen,
    onOutside: () => {
      invalidateAsyncActions();
      setPopover(null);
      setOutlineOpen(false);
    },
  });

  useEffect(() => {
    if (popover === null && !outlineOpen) return undefined;
    const onKey = (e: KeyboardEvent): void => {
      if (e.key !== "Escape") return;
      e.preventDefault();
      invalidateAsyncActions();
      if (popover !== null) {
        setPopover(null);
        chatBtnRef.current?.focus();
      } else {
        setOutlineOpen(false);
        outlineBtnRef.current?.focus();
      }
    };
    document.addEventListener("keydown", onKey);
    return () => document.removeEventListener("keydown", onKey);
  }, [invalidateAsyncActions, popover, outlineOpen]);

  useEffect(() => {
    if (popover === null) return;
    if (popover.kind === "list") {
      candidateRefs.current[popover.activeIndex]?.focus();
    } else {
      emptyActionRef.current?.focus();
    }
  }, [popover]);

  useEffect(() => {
    if (outlineOpen) outlineItemRefs.current[0]?.focus();
  }, [outlineOpen]);

  useEffect(() => {
    setActiveSymbolIndex(null);
  }, [outlinePath]);

  useEffect(() => {
    if (!hasOutline) setOutlineOpen(false);
  }, [hasOutline]);

  /**
   * Re-checks the context captured when an async action started: the target
   * context key (render), the selected session (store), and for the terminal
   * surface the terminal-active directory (store). A mismatch means the user
   * changed the context while the action was awaiting and the result is stale.
   */
  const contextStillCurrent = (
    capturedKey: string,
    capturedSessionId: string | null,
    capturedTerminalDirId: string | null,
  ): boolean => {
    if (contextKeyRef.current !== capturedKey) return false;
    const live = useUiStore.getState();
    if (live.selectedSessionId !== capturedSessionId) return false;
    if (surface === "terminal") {
      const liveDir = live.terminalByWorkspace[workspaceId]?.activeDirId ?? null;
      if (liveDir !== capturedTerminalDirId) return false;
    }
    return true;
  };

  const jumpToConversation = (sessionId: string): void => {
    invalidateAsyncActions();
    setPopover(null);
    setOutlineOpen(false);
    const store = useUiStore.getState();
    store.setView("chat");
    store.selectSession(sessionId);
  };

  const handleJumpChat = async (): Promise<void> => {
    const dir = resolution.dir;
    if (dir === null || resolution.invalidReason !== null) {
      if (invalidMessage !== null) toast.warn(invalidMessage);
      return;
    }
    if (chatBusyRef.current) return;
    const capturedKey = contextKeyRef.current;
    const capturedSessionId = useUiStore.getState().selectedSessionId;
    const requestId = invalidateAsyncActions();
    chatBusyRef.current = true;
    setOutlineOpen(false);
    try {
      const targets = await findBoundConversationsForDirectory(workspaceId, dir.id);
      if (requestId !== actionSeqRef.current) return;
      if (useUiStore.getState().activeWorkspaceId !== workspaceId) return;
      if (!isSurfaceActive()) return;
      if (!contextStillCurrent(capturedKey, capturedSessionId, null)) return;
      if (targets.length === 0) {
        setPopover({ kind: "empty", dirId: dir.id });
        return;
      }
      const first = targets[0];
      if (targets.length === 1 && first !== undefined) {
        jumpToConversation(first.id);
        return;
      }
      const selectedId = useUiStore.getState().selectedSessionId;
      let activeIndex = 0;
      if (selectedId !== null) {
        const idx = targets.findIndex((item) => item.id === selectedId);
        if (idx >= 0) activeIndex = idx;
      }
      setPopover({ kind: "list", dirId: dir.id, items: targets, activeIndex });
    } catch (e) {
      if (requestId !== actionSeqRef.current) return;
      if (!isSurfaceActive()) return;
      if (!contextStillCurrent(capturedKey, capturedSessionId, null)) return;
      toast.error(t("rightToolbar.jumpFailed") + ": " + describeError(e));
    } finally {
      if (requestId === actionSeqRef.current) chatBusyRef.current = false;
    }
  };

  const handleJumpWorkdir = (): void => {
    const dir = resolution.dir;
    if (dir === null || resolution.invalidReason !== null) {
      if (invalidMessage !== null) toast.warn(invalidMessage);
      return;
    }
    invalidateAsyncActions();
    setPopover(null);
    setOutlineOpen(false);
    if (!dir.isActive) ops.focusDir(dir);
    const store = useUiStore.getState();
    store.setActiveArea("workbench");
    if (store.rightPanel.hidden || store.rightPanel.collapsed) {
      store.setRightPanel({ hidden: false, collapsed: false });
    }
  };

  const handleJumpTerminal = async (): Promise<void> => {
    const dir = resolution.dir;
    if (dir === null || resolution.invalidReason !== null) {
      if (invalidMessage !== null) toast.warn(invalidMessage);
      return;
    }
    if (terminalBusyRef.current) return;
    const capturedKey = contextKeyRef.current;
    const capturedSessionId = useUiStore.getState().selectedSessionId;
    const capturedTerminalDirId =
      surface === "terminal"
        ? (useUiStore.getState().terminalByWorkspace[workspaceId]?.activeDirId ?? null)
        : null;
    const requestId = invalidateAsyncActions();
    terminalBusyRef.current = true;
    setPopover(null);
    setOutlineOpen(false);
    try {
      await useUiStore.getState().hydrateTerminalSessions();
      if (requestId !== actionSeqRef.current) return;
      if (useUiStore.getState().activeWorkspaceId !== workspaceId) return;
      if (!isSurfaceActive()) return;
      if (!contextStillCurrent(capturedKey, capturedSessionId, capturedTerminalDirId)) return;
      const store = useUiStore.getState();
      const bucket = store.terminalByWorkspace[workspaceId];
      const existing = bucket?.terminals ?? [];
      if (terminalsOfDir(existing, dir.id).length === 0) {
        const instance = await createTerminalInstance({ workspaceId, dirId: dir.id, existing });
        if (requestId !== actionSeqRef.current) return;
        if (useUiStore.getState().activeWorkspaceId !== workspaceId) return;
        if (!isSurfaceActive()) return;
        if (!contextStillCurrent(capturedKey, capturedSessionId, capturedTerminalDirId)) return;
        const fresh = useUiStore.getState();
        fresh.addTerminal(workspaceId, instance);
        fresh.setActiveTerminalDir(workspaceId, dir.id);
        fresh.setActiveTerminal(workspaceId, instance.id);
      } else {
        store.setActiveTerminalDir(workspaceId, dir.id);
        const active = activeTerminalOfDir(existing, bucket?.activeTerminalByDir ?? {}, dir.id);
        if (active !== null) store.setActiveTerminal(workspaceId, active.id);
      }
      useUiStore.getState().setActiveArea("terminal");
    } catch (e) {
      if (requestId !== actionSeqRef.current) return;
      if (!isSurfaceActive()) return;
      if (!contextStillCurrent(capturedKey, capturedSessionId, capturedTerminalDirId)) return;
      toast.error(t("rightToolbar.jumpTerminalFailed") + ": " + describeError(e));
    } finally {
      if (requestId === actionSeqRef.current) terminalBusyRef.current = false;
    }
  };

  const handleToggleOutline = (): void => {
    if (!hasOutline) {
      toast.info(t("rightToolbar.outlineUnavailable"));
      return;
    }
    invalidateAsyncActions();
    if (outlineOpen) {
      setOutlineOpen(false);
      return;
    }
    setPopover(null);
    setActiveSymbolIndex(null);
    setOutlineOpen(true);
  };

  const handleOutlineJump = (index: number, line: number): void => {
    if (activeOutline === null) return;
    setActiveSymbolIndex(index);
    activeOutline.jumpToLine(line);
  };

  const handleOutlineKeyDown = (e: ReactKeyboardEvent<HTMLDivElement>): void => {
    if (e.key !== "ArrowDown" && e.key !== "ArrowUp") return;
    const items = outlineItemRefs.current.filter(
      (item): item is HTMLButtonElement => item !== null && item.isConnected,
    );
    if (items.length === 0) return;
    e.preventDefault();
    const activeEl = document.activeElement;
    const currentIndex = items.findIndex((item) => item === activeEl);
    const delta = e.key === "ArrowDown" ? 1 : -1;
    const nextIndex =
      currentIndex < 0
        ? e.key === "ArrowDown"
          ? 0
          : items.length - 1
        : (currentIndex + delta + items.length) % items.length;
    items[nextIndex]?.focus();
  };

  const handleCandidateListKeyDown = (e: ReactKeyboardEvent<HTMLDivElement>): void => {
    if (popover === null || popover.kind !== "list") return;
    if (e.key !== "ArrowDown" && e.key !== "ArrowUp") return;
    e.preventDefault();
    const delta = e.key === "ArrowDown" ? 1 : -1;
    const nextIndex = (popover.activeIndex + delta + popover.items.length) % popover.items.length;
    setPopover({ ...popover, activeIndex: nextIndex });
  };

  const handleOpenNewConversation = (dirId: string): void => {
    invalidateAsyncActions();
    setPopover(null);
    setNewConvDirId(dirId);
  };

  const chatTitle = invalidMessage ?? t("rightToolbar.chatHint");
  const workdirTitle = invalidMessage ?? t("rightToolbar.workdirHint");
  const terminalTitle = invalidMessage ?? t("rightToolbar.terminalHint");
  const popoverDirName =
    popover !== null
      ? ((open?.directories ?? []).find((d) => d.id === popover.dirId)?.displayName ??
        (dirName || popover.dirId))
      : "";
  const nowMs = Date.now();

  return (
    <div
      ref={rootRef}
      data-testid="right-float-toolbar"
      data-surface={surface}
      className="absolute right-2 top-1/2 z-[15] -translate-y-1/2"
    >
      {popover !== null && (
        <div
          role="dialog"
          aria-label={popover.kind === "list" ? t("rightToolbar.pickerTitle") : t("rightToolbar.emptyTitle")}
          className="absolute right-full top-1/2 z-30 mr-2.5 max-h-[min(430px,72vh)] w-[276px] -translate-y-1/2 overflow-auto rounded-[12px_4px_14px_5px/5px_14px_4px_12px] border border-ink-muted/60 bg-surface-raised p-2 shadow-lg"
        >
          <div className="mb-1 flex items-center justify-between gap-1.5 border-b border-dashed border-ink-muted/30 px-0.5 pb-1.5 text-[11px] text-ink-muted">
            <span>
              {t("rightToolbar.pickerWorkdir")} ·{" "}
              <b className="font-semibold text-ink">{popoverDirName}</b>
            </span>
            <span>
              {popover.kind === "list"
                ? t("rightToolbar.pickerCount", { count: popover.items.length })
                : t("rightToolbar.pickerEmptyCount")}
            </span>
          </div>
          {popover.kind === "list" ? (
            <div
              role="listbox"
              aria-label={t("rightToolbar.pickerListLabel")}
              className="flex flex-col gap-px"
              onKeyDown={handleCandidateListKeyDown}
            >
              {popover.items.map((item, index) => {
                const current = item.id === selectedSessionId;
                const active = index === popover.activeIndex;
                return (
                  <button
                    key={item.id}
                    ref={(el) => {
                      candidateRefs.current[index] = el;
                    }}
                    type="button"
                    role="option"
                    aria-selected={active}
                    onClick={() => jumpToConversation(item.id)}
                    className={
                      "flex w-full items-center gap-1.5 rounded-[7px_3px_8px_4px] border px-1.5 py-1 text-left transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ink-accent " +
                      (active
                        ? "border-ink-accent/50 bg-surface-overlay"
                        : "border-transparent hover:bg-surface-overlay")
                    }
                  >
                    <span className="flex size-6 shrink-0 items-center justify-center rounded-full bg-ink-accent/15 text-[10.5px] font-semibold text-ink-accent">
                      {item.roleNames.charAt(0) || "R"}
                    </span>
                    <span className="flex min-w-0 flex-1 flex-col gap-px">
                      <span className="flex min-w-0 items-center gap-1 text-xs text-ink">
                        <span className="truncate">{item.title}</span>
                        {current && (
                          <em className="shrink-0 rounded border border-ink-accent px-1 text-[9px] not-italic text-ink-accent">
                            {t("rightToolbar.currentConversation")}
                          </em>
                        )}
                      </span>
                      <span className="truncate text-[10px] text-ink-muted">
                        {item.roleNames} · {formatRelativeTime(item.updatedAt, nowMs, timeLocale)}
                      </span>
                    </span>
                  </button>
                );
              })}
            </div>
          ) : (
            <>
              <p className="px-0.5 py-1 text-xs leading-relaxed text-ink-muted">
                {t("rightToolbar.emptyBody")}
              </p>
              <button
                ref={emptyActionRef}
                type="button"
                onClick={() => handleOpenNewConversation(popover.dirId)}
                className="inline-flex items-center justify-center gap-1.5 rounded-[12px_255px_15px_225px/225px_15px_255px_12px] border-2 border-ink bg-ink px-2 py-0.5 text-xs text-surface transition-[box-shadow,transform] hover:shadow-sketch-sm active:translate-x-px active:translate-y-px focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ink-accent"
              >
                <Icon name="plus" size={12} />
                {t("rightToolbar.newConversation")}
              </button>
            </>
          )}
          <div className="mt-1.5 border-t border-dashed border-ink-muted/30 px-0.5 pt-1 text-[10px] text-ink-muted opacity-85">
            {popover.kind === "list"
              ? t("rightToolbar.pickerFootHint")
              : t("rightToolbar.emptyFootHint")}
          </div>
        </div>
      )}

      {surface === "workbench" && outlineOpen && activeOutline !== null && hasOutline && (
        <div
          role="dialog"
          aria-label={t("rightToolbar.outlineTitle")}
          className="absolute right-full top-1/2 z-30 mr-2.5 flex max-h-[min(520px,74vh)] w-[246px] -translate-y-1/2 flex-col overflow-hidden rounded-[12px_4px_14px_5px/5px_14px_4px_12px] border border-ink-muted/60 bg-surface-raised p-2 shadow-lg"
        >
          <div className="mb-1 flex items-center justify-between gap-1.5 border-b border-dashed border-ink-muted/30 px-0.5 pb-1.5 text-[11px] text-ink-muted">
            <b className="text-xs font-semibold text-ink">{t("rightToolbar.outlineTitle")}</b>
            <span className="max-w-[126px] truncate font-mono text-[10px]" title={activeOutline.path}>
              {activeOutline.path}
            </span>
          </div>
          <div
            role="listbox"
            aria-label={t("rightToolbar.outlineListLabel")}
            className="flex min-h-0 flex-col gap-px overflow-y-auto"
            onKeyDown={handleOutlineKeyDown}
          >
            {outlineSymbols.map((symbol, index) => {
              const line = symbol.range.start.line + 1;
              const current = activeSymbolIndex === index;
              return (
                <button
                  key={symbol.name + "-" + index}
                  ref={(el) => {
                    outlineItemRefs.current[index] = el;
                  }}
                  type="button"
                  role="option"
                  aria-selected={current}
                  onClick={() => handleOutlineJump(index, line)}
                  className={
                    "flex w-full items-center gap-1.5 rounded-[6px_3px_7px_4px] border px-1.5 py-1 text-left text-[11.5px] text-ink focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ink-accent " +
                    (current
                      ? "border-ink-accent/45 bg-surface-overlay"
                      : "border-transparent hover:bg-surface-overlay")
                  }
                >
                  <span className="shrink-0 rounded-[3px] border border-ink-muted/30 px-1 font-mono text-[8.5px] uppercase text-ink-muted">
                    {symbol.kind}
                  </span>
                  <span className="min-w-0 flex-1 truncate">{symbol.name}</span>
                  <span className="shrink-0 font-mono text-[9px] text-ink-muted">L{line}</span>
                </button>
              );
            })}
          </div>
          <div className="mt-1.5 border-t border-dashed border-ink-muted/30 px-0.5 pt-1 text-[10px] text-ink-muted opacity-85">
            {t("rightToolbar.outlineFootHint")}
          </div>
        </div>
      )}

      <div
        role="toolbar"
        aria-label={t("rightToolbar.toolbarLabel")}
        aria-orientation="vertical"
        className="flex w-14 flex-col gap-0.5 rounded-[14px_4px_16px_5px/5px_16px_4px_14px] border border-ink-muted/60 bg-surface-raised p-1 shadow-md"
      >
        <button
          ref={chatBtnRef}
          type="button"
          aria-label={t("rightToolbar.chat")}
          title={chatTitle}
          aria-current={surface === "chat" ? "true" : undefined}
          aria-disabled={invalid || undefined}
          onClick={() => void handleJumpChat()}
          className={toolbarButtonClass(surface === "chat", invalid)}
        >
          <Icon name="chat" size={16} />
          <span>{t("rightToolbar.chat")}</span>
        </button>
        <button
          type="button"
          aria-label={t("rightToolbar.workdir")}
          title={workdirTitle}
          aria-current={surface === "workbench" ? "true" : undefined}
          aria-disabled={invalid || undefined}
          onClick={handleJumpWorkdir}
          className={toolbarButtonClass(surface === "workbench", invalid)}
        >
          <Icon name="folder" size={16} />
          <span>{t("rightToolbar.workdir")}</span>
        </button>
        <button
          type="button"
          aria-label={t("rightToolbar.terminal")}
          title={terminalTitle}
          aria-current={surface === "terminal" ? "true" : undefined}
          aria-disabled={invalid || undefined}
          onClick={() => void handleJumpTerminal()}
          className={toolbarButtonClass(surface === "terminal", invalid)}
        >
          <Icon name="terminal" size={16} />
          <span>{t("rightToolbar.terminal")}</span>
        </button>
        {surface === "workbench" && (
          <>
            <span aria-hidden="true" className="my-0.5 h-px bg-ink-muted/30" />
            <button
              ref={outlineBtnRef}
              type="button"
              aria-label={t("rightToolbar.outline")}
              title={hasOutline ? t("rightToolbar.outlineHint") : t("rightToolbar.outlineUnavailable")}
              aria-pressed={outlineOpen}
              aria-disabled={!hasOutline || undefined}
              onClick={handleToggleOutline}
              className={toolbarButtonClass(outlineOpen && hasOutline, !hasOutline)}
            >
              <Icon name="list" size={16} />
              <span>{t("rightToolbar.outline")}</span>
            </button>
          </>
        )}
      </div>

      {newConvDirId !== null && (
        <NewConversationDialog
          kind="chat"
          initialWorkspaceId={workspaceId}
          initialDirectoryId={newConvDirId}
          onCreated={() => {
            useUiStore.getState().setView("chat");
          }}
          onClose={() => setNewConvDirId(null)}
        />
      )}
    </div>
  );
}
