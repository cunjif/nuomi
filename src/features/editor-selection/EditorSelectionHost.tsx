import type { ReactNode } from "react";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { useQueryClient } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { describeError } from "../../i18n";
import type { RoleDto } from "../../lib/ipc/bindings.gen";
import { toast } from "../../lib/store/toastStore";
import { EditorSelectionReporterContext, type EditorSelectionReporter } from "./editorSelectionContext";
import type { EditorSelectionContext, SelectionRect, SelectionSurface } from "./types";
import {
  clearBrowserSelection,
  createRoleConversationAndQueue,
  describeRoleBinding,
  findBoundConversations,
  listSelectableRoles,
  queueToExistingConversation,
  queueToSteward,
  resolveSelectionTargetContext,
  type BoundConversationTarget,
  type SelectionTargetContext,
} from "./selectionActions";
import { AskQaPanel } from "./AskQaPanel";

interface EditorSelectionHostProps {
  workspaceId: string;
  editorColumnRef: { current: HTMLDivElement | null };
  children: ReactNode;
}

type PickerState =
  | { kind: "sessions"; items: BoundConversationTarget[] }
  | { kind: "roles"; items: RoleDto[] };

interface TargetCache {
  ctx: SelectionTargetContext;
  conversations: BoundConversationTarget[];
  loadedAt: number;
}

interface QaState {
  key: number;
  ctx: EditorSelectionContext;
}

function unionRect(range: Range): SelectionRect | null {
  const rects = range.getClientRects();
  let box: { top: number; left: number; right: number; bottom: number } | null = null;
  for (let i = 0; i < rects.length; i += 1) {
    const r = rects.item(i);
    if (r === null) continue;
    if (r.width === 0 && r.height === 0) continue;
    if (box === null) {
      box = { top: r.top, left: r.left, right: r.right, bottom: r.bottom };
    } else {
      box.top = Math.min(box.top, r.top);
      box.left = Math.min(box.left, r.left);
      box.right = Math.max(box.right, r.right);
      box.bottom = Math.max(box.bottom, r.bottom);
    }
  }
  if (box === null) {
    const br = range.getBoundingClientRect();
    if (br.width === 0 && br.height === 0) return null;
    box = { top: br.top, left: br.left, right: br.right, bottom: br.bottom };
  }
  const width = box.right - box.left;
  const height = box.bottom - box.top;
  if (width === 0 && height === 0) return null;
  return { ...box, width, height };
}

function parseSurface(raw: string | null): SelectionSurface {
  if (raw === "wysiwyg" || raw === "preview" || raw === "temp") return raw;
  return "preview";
}

function surfaceInfo(surface: HTMLElement): { filePath: string; language: string; surface: SelectionSurface } {
  return {
    filePath: surface.getAttribute("data-selection-file") ?? "",
    language: surface.getAttribute("data-selection-language") ?? "text",
    surface: parseSurface(surface.getAttribute("data-editor-selection-surface")),
  };
}

function captureDomSelection(column: HTMLElement): EditorSelectionContext | null {
  const active = document.activeElement;
  if (active instanceof HTMLTextAreaElement) {
    const surface = active.closest("[data-editor-selection-surface]");
    if (surface instanceof HTMLElement && column.contains(surface)) {
      const start = active.selectionStart;
      const end = active.selectionEnd;
      if (start !== end) {
        const text = active.value.slice(start, end);
        if (text.trim() !== "") {
          const rect = active.getBoundingClientRect();
          const width = Math.min(320, Math.max(120, rect.width - 24));
          const left = rect.left + 12;
          const info = surfaceInfo(surface);
          return {
            text,
            filePath: info.filePath,
            language: info.language,
            startLine: null,
            endLine: null,
            surface: info.surface,
            rect: {
              top: rect.top,
              left,
              right: left + width,
              bottom: rect.top + Math.max(18, Math.min(rect.height, 48)),
              width,
              height: Math.max(18, Math.min(rect.height, 48)),
            },
          };
        }
      }
    }
  }
  const sel = window.getSelection();
  if (sel === null || sel.rangeCount === 0 || sel.isCollapsed) return null;
  const text = sel.toString();
  if (text.trim() === "") return null;
  const range = sel.getRangeAt(0);
  const startNode = range.startContainer;
  const startEl = startNode.nodeType === Node.TEXT_NODE ? startNode.parentElement : startNode instanceof Element ? startNode : null;
  if (startEl === null) return null;
  const surface = startEl.closest("[data-editor-selection-surface]");
  if (!(surface instanceof HTMLElement) || !column.contains(surface)) return null;
  // Ignore a browser selection left over in another surface while focus is
  // actually in Monaco or a different editor surface.
  const activeEl = active instanceof Element ? active : null;
  if (activeEl !== null) {
    if (activeEl.closest(".monaco-editor") !== null) return null;
    const activeSurface = activeEl.closest("[data-editor-selection-surface]");
    if (activeSurface !== null && activeSurface !== surface) return null;
  }
  const endNode = range.endContainer;
  const endEl = endNode.nodeType === Node.TEXT_NODE ? endNode.parentElement : endNode instanceof Element ? endNode : null;
  if (endEl === null || !surface.contains(endEl)) return null;
  const rect = unionRect(range);
  if (rect === null) return null;
  const info = surfaceInfo(surface);
  return {
    text,
    filePath: info.filePath,
    language: info.language,
    startLine: null,
    endLine: null,
    surface: info.surface,
    rect,
  };
}

function clamp(value: number, min: number, max: number): number {
  return Math.max(min, Math.min(max, value));
}

export function EditorSelectionHost({
  workspaceId,
  editorColumnRef,
  children,
}: EditorSelectionHostProps): ReactNode {
  const { t } = useTranslation();
  const qc = useQueryClient();
  const [monaco, setMonaco] = useState<{ surfaceId: string; ctx: EditorSelectionContext } | null>(null);
  const [dom, setDom] = useState<EditorSelectionContext | null>(null);
  const [dismissed, setDismissed] = useState(false);
  const [picker, setPicker] = useState<PickerState | null>(null);
  const [targets, setTargets] = useState<TargetCache | null>(null);
  const [qa, setQa] = useState<QaState | null>(null);
  const [barLayout, setBarLayout] = useState<{ below: boolean; arrowX: number }>({ below: false, arrowX: 0 });
  const activeSurfaceRef = useRef<string | null>(null);
  const floatingRef = useRef<HTMLDivElement | null>(null);
  const cardRef = useRef<HTMLDivElement | null>(null);
  const domTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const qaSeqRef = useRef(0);

  const activeSelection = monaco !== null ? monaco.ctx : dom;
  const activeSelectionRef = useRef<EditorSelectionContext | null>(activeSelection);
  activeSelectionRef.current = activeSelection;
  const pickerRef = useRef<PickerState | null>(picker);
  pickerRef.current = picker;

  const reporter = useMemo<EditorSelectionReporter>(
    () => ({
      report: (surfaceId, context) => {
        if (context === null) {
          if (activeSurfaceRef.current === surfaceId) {
            activeSurfaceRef.current = null;
            setMonaco(null);
          }
          return;
        }
        activeSurfaceRef.current = surfaceId;
        setMonaco({ surfaceId, ctx: context });
        setDom(null);
        setDismissed(false);
      },
    }),
    [],
  );

  const refreshDom = useCallback((): void => {
    const column = editorColumnRef.current;
    if (column === null) {
      setDom(null);
      return;
    }
    const ctx = captureDomSelection(column);
    if (ctx !== null) {
      // A fresh DOM selection supersedes any stale Monaco snapshot (e.g. a
      // selection left behind while selecting in a split preview pane).
      activeSurfaceRef.current = null;
      setMonaco(null);
      setDom(ctx);
      setDismissed(false);
    } else {
      setDom(null);
    }
  }, [editorColumnRef]);

  useEffect(() => {
    const schedule = (): void => {
      if (domTimerRef.current !== null) clearTimeout(domTimerRef.current);
      domTimerRef.current = setTimeout(() => {
        domTimerRef.current = null;
        refreshDom();
      }, 90);
    };
    const onMouseUp = (e: MouseEvent): void => {
      const target = e.target instanceof Element ? e.target : null;
      if (target !== null && target.closest("[data-editor-qa-panel]") !== null) return;
      schedule();
    };
    const onKeyUp = (e: KeyboardEvent): void => {
      if (e.key.startsWith("Arrow") || e.key === "Shift") schedule();
    };
    document.addEventListener("selectionchange", schedule);
    document.addEventListener("mouseup", onMouseUp);
    document.addEventListener("keyup", onKeyUp);
    return () => {
      document.removeEventListener("selectionchange", schedule);
      document.removeEventListener("mouseup", onMouseUp);
      document.removeEventListener("keyup", onKeyUp);
      if (domTimerRef.current !== null) clearTimeout(domTimerRef.current);
    };
  }, [refreshDom]);

  useEffect(() => {
    const column = editorColumnRef.current;
    if (column === null) return;
    const onScroll = (e: Event): void => {
      const target = e.target instanceof Node ? e.target : null;
      if (floatingRef.current !== null && target !== null && floatingRef.current.contains(target)) return;
      setPicker(null);
      setDismissed(true);
    };
    column.addEventListener("scroll", onScroll, true);
    return () => column.removeEventListener("scroll", onScroll, true);
  }, [editorColumnRef]);

  useEffect(() => {
    const onPointerDown = (e: PointerEvent): void => {
      const target = e.target instanceof Node ? e.target : null;
      if (floatingRef.current !== null && target !== null && floatingRef.current.contains(target)) return;
      if (pickerRef.current !== null) setPicker(null);
      setDismissed(true);
    };
    document.addEventListener("pointerdown", onPointerDown, true);
    return () => document.removeEventListener("pointerdown", onPointerDown, true);
  }, []);

  useEffect(() => {
    if (activeSelection === null) {
      setPicker(null);
    }
  }, [activeSelection]);

  const refreshTargets = useCallback(async (): Promise<TargetCache | null> => {
    try {
      const ctx = await resolveSelectionTargetContext(workspaceId);
      const conversations = await findBoundConversations(ctx);
      const cache: TargetCache = { ctx, conversations, loadedAt: Date.now() };
      setTargets(cache);
      return cache;
    } catch {
      return null;
    }
  }, [workspaceId]);

  useEffect(() => {
    void refreshTargets();
  }, [refreshTargets]);

  useEffect(() => {
    if (activeSelection === null) return;
    if (targets === null || Date.now() - targets.loadedAt > 10_000) {
      void refreshTargets();
    }
  }, [activeSelection, targets, refreshTargets]);

  const closeSelectionUi = useCallback((): void => {
    setPicker(null);
    setDismissed(true);
  }, []);

  const sendToExisting = useCallback(
    (conversation: BoundConversationTarget, selection: EditorSelectionContext): void => {
      try {
        queueToExistingConversation(conversation.id, selection);
        closeSelectionUi();
        clearBrowserSelection();
        void qc.invalidateQueries({ queryKey: ["conversations"] });
      } catch (error) {
        toast.error(t("editor.selectionAi.actionFailed", { error: describeError(error) }));
      }
    },
    [closeSelectionUi, qc, t],
  );

  const createNewWithRole = useCallback(
    async (role: RoleDto, selection: EditorSelectionContext): Promise<void> => {
      try {
        let cached = targets;
        if (cached === null) {
          cached = await refreshTargets();
        }
        if (cached === null) {
          toast.error(t("editor.selectionAi.loadFailed"));
          return;
        }
        await createRoleConversationAndQueue(role, cached.ctx, selection);
        closeSelectionUi();
        clearBrowserSelection();
        void qc.invalidateQueries({ queryKey: ["conversations"] });
        void refreshTargets();
      } catch (error) {
        toast.error(t("editor.selectionAi.actionFailed", { error: describeError(error) }));
      }
    },
    [closeSelectionUi, qc, refreshTargets, t, targets],
  );

  const handleAsk = useCallback((): void => {
    const sel = activeSelectionRef.current;
    if (sel === null) return;
    qaSeqRef.current += 1;
    setPicker(null);
    setDismissed(true);
    setQa({ key: qaSeqRef.current, ctx: sel });
    // The panel snapshots the selection; clear live selection state so a
    // stale Monaco/DOM snapshot cannot reappear as a floating bar.
    activeSurfaceRef.current = null;
    setMonaco(null);
    setDom(null);
    clearBrowserSelection();
  }, []);

  const handleSendRole = useCallback(async (): Promise<void> => {
    const sel = activeSelectionRef.current;
    if (sel === null) return;
    let cached = targets;
    if (cached === null || Date.now() - cached.loadedAt > 5_000) {
      cached = await refreshTargets();
    }
    if (cached === null) {
      toast.error(t("editor.selectionAi.loadFailed"));
      return;
    }
    const list = cached.conversations;
    if (list.length === 0) {
      toast.info(t("editor.selectionAi.noBound"));
      return;
    }
    if (list.length === 1) {
      const only = list[0];
      if (only !== undefined) sendToExisting(only, sel);
      return;
    }
    setPicker({ kind: "sessions", items: list });
  }, [refreshTargets, sendToExisting, t, targets]);

  const handleNewRole = useCallback(async (): Promise<void> => {
    const sel = activeSelectionRef.current;
    if (sel === null) return;
    try {
      const roles = await listSelectableRoles();
      if (roles.length === 0) {
        toast.info(t("editor.selectionAi.noRoles"));
        return;
      }
      if (roles.length === 1) {
        const only = roles[0];
        if (only !== undefined) await createNewWithRole(only, sel);
        return;
      }
      setPicker({ kind: "roles", items: roles });
    } catch (error) {
      toast.error(t("editor.selectionAi.actionFailed", { error: describeError(error) }));
    }
  }, [createNewWithRole, t]);

  const handleSendSteward = useCallback((): void => {
    const sel = activeSelectionRef.current;
    if (sel === null) return;
    try {
      queueToSteward(sel);
      closeSelectionUi();
      clearBrowserSelection();
    } catch (error) {
      toast.error(t("editor.selectionAi.actionFailed", { error: describeError(error) }));
    }
  }, [closeSelectionUi, t]);

  const choosePickerItem = useCallback(
    (index: number): void => {
      const current = pickerRef.current;
      const sel = activeSelectionRef.current;
      if (current === null || sel === null) return;
      if (current.kind === "sessions") {
        const conv = current.items[index];
        if (conv !== undefined) sendToExisting(conv, sel);
      } else {
        const role = current.items[index];
        if (role !== undefined) void createNewWithRole(role, sel);
      }
    },
    [createNewWithRole, sendToExisting],
  );

  const backFromPicker = useCallback((): void => {
    setPicker(null);
    requestAnimationFrame(() => {
      const first = floatingRef.current?.querySelector<HTMLElement>("[data-action]");
      first?.focus({ preventScroll: true });
    });
  }, []);

  const updateBarPosition = useCallback((): void => {
    const floating = floatingRef.current;
    const card = cardRef.current;
    const column = editorColumnRef.current;
    const sel = activeSelectionRef.current;
    if (floating === null || card === null || column === null || sel === null) return;
    const host = column.getBoundingClientRect();
    const hostStyle = window.getComputedStyle(column);
    const paddingLeft = Number.parseFloat(hostStyle.paddingLeft) || 0;
    const paddingRight = Number.parseFloat(hostStyle.paddingRight) || 0;
    const contentLeft = host.left + paddingLeft;
    const contentRight = host.right - paddingRight;
    const cardRect = card.getBoundingClientRect();
    const s = sel.rect;
    const gap = 10;
    let left = s.left + s.width / 2 - cardRect.width / 2;
    left = clamp(left, contentLeft + 8, Math.max(contentLeft + 8, contentRight - cardRect.width - 8));
    let top = s.top - cardRect.height - gap;
    let below = false;
    if (top < host.top + 8) {
      below = true;
      top = s.bottom + gap;
      if (top + cardRect.height > host.bottom - 8) {
        top = clamp(host.bottom - cardRect.height - 8, host.top + 8, Math.max(host.top + 8, host.bottom - cardRect.height - 8));
        below = top >= s.bottom;
      }
    }
    floating.style.left = Math.round(left) + "px";
    floating.style.top = Math.round(top) + "px";
    const arrowX = Math.round(clamp(s.left + s.width / 2 - left, 16, Math.max(16, cardRect.width - 16)));
    setBarLayout((prev) => (prev.below === below && prev.arrowX === arrowX ? prev : { below, arrowX }));
  }, [editorColumnRef]);

  const showBar = activeSelection !== null && !dismissed;

  useLayoutEffect(() => {
    if (showBar) updateBarPosition();
  }, [showBar, activeSelection, picker, updateBarPosition]);

  useEffect(() => {
    const onResize = (): void => updateBarPosition();
    window.addEventListener("resize", onResize);
    return () => window.removeEventListener("resize", onResize);
  }, [updateBarPosition]);

  useEffect(() => {
    if (picker === null) return;
    const first = floatingRef.current?.querySelector<HTMLElement>("[data-picker-index='0']");
    first?.focus({ preventScroll: true });
  }, [picker]);

  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent): void => {
      const target = e.target instanceof Element ? e.target : null;
      if (
        target !== null &&
        (target.closest("[data-editor-qa-panel]") !== null ||
          target.closest("[aria-modal='true']") !== null)
      ) {
        return;
      }
      const active = document.activeElement instanceof HTMLElement ? document.activeElement : null;
      const inBar = active !== null && floatingRef.current !== null && floatingRef.current.contains(active);
      // Focus inside the editor column (Monaco's hidden textarea, WYSIWYG
      // blocks) is an editor surface, not a foreign form input: Esc/Tab must
      // still operate the selection bar there.
      const column = editorColumnRef.current;
      const inEditor = column !== null && active !== null && column.contains(active);
      const isTyping =
        active !== null &&
        !inEditor &&
        (active.tagName === "INPUT" ||
          active.tagName === "TEXTAREA" ||
          active.tagName === "SELECT" ||
          active.isContentEditable);
      if (e.key === "Escape") {
        if (pickerRef.current !== null) {
          e.preventDefault();
          backFromPicker();
          return;
        }
        if (activeSelectionRef.current !== null && !dismissed && !isTyping) {
          e.preventDefault();
          setDismissed(true);
          return;
        }
      }
      if (!showBar) return;
      if (picker !== null) {
        if (inBar && (e.key === "ArrowDown" || e.key === "ArrowUp")) {
          const items = floatingRef.current !== null
            ? Array.from(floatingRef.current.querySelectorAll<HTMLElement>("[data-picker-index]"))
            : [];
          if (items.length === 0) return;
          e.preventDefault();
          const current = active !== null ? items.indexOf(active) : -1;
          const next = e.key === "ArrowDown"
            ? (current + 1 + items.length) % items.length
            : current <= 0
              ? items.length - 1
              : current - 1;
          items[next]?.focus({ preventScroll: true });
        }
        return;
      }
      if (!inBar && e.key === "Tab" && !e.shiftKey && !isTyping) {
        const first = floatingRef.current?.querySelector<HTMLButtonElement>("[data-action]");
        if (first !== undefined && first !== null) {
          e.preventDefault();
          first.focus({ preventScroll: true });
        }
        return;
      }
      if (inBar && (e.key === "ArrowRight" || e.key === "ArrowDown" || e.key === "ArrowLeft" || e.key === "ArrowUp")) {
        const buttons = floatingRef.current !== null
          ? Array.from(floatingRef.current.querySelectorAll<HTMLButtonElement>("[data-action]"))
          : [];
        if (buttons.length === 0) return;
        e.preventDefault();
        const current = active !== null ? buttons.indexOf(active as HTMLButtonElement) : -1;
        const forward = e.key === "ArrowRight" || e.key === "ArrowDown";
        let next: number;
        if (current < 0) {
          next = forward ? 0 : buttons.length - 1;
        } else {
          next = forward ? (current + 1) % buttons.length : (current - 1 + buttons.length) % buttons.length;
        }
        buttons[next]?.focus({ preventScroll: true });
      }
    };
    document.addEventListener("keydown", onKeyDown);
    return () => document.removeEventListener("keydown", onKeyDown);
  }, [backFromPicker, dismissed, editorColumnRef, picker, showBar]);

  const noBound = targets !== null && targets.conversations.length === 0;
  const pickerTitle = picker === null
    ? ""
    : picker.kind === "sessions"
      ? t("editor.selectionAi.pickSessionTitle")
      : t("editor.selectionAi.pickRoleTitle");
  const pickerSub = picker === null
    ? ""
    : picker.kind === "sessions"
      ? t("editor.selectionAi.pickSessionSub", {
          name: targets?.ctx.workDirectoryName ?? t("editor.selectionAi.currentDir"),
        })
      : t("editor.selectionAi.pickRoleSub");

  const floating = showBar
    ? createPortal(
        <div ref={floatingRef} className="fixed z-40" style={{ left: 0, top: 0 }} data-editor-selection-bar="true">
          <div
            ref={cardRef}
            className="relative rounded-[12px_5px_14px_6px] border border-dashed border-ink-muted/60 bg-surface-raised p-1 shadow-[4px_4px_0_rgba(0,0,0,0.18)]"
            onMouseDown={(e) => e.preventDefault()}
          >
            {picker === null ? (
              <div
                role="toolbar"
                aria-label={t("editor.selectionAi.toolbarLabel")}
                className="flex items-center gap-0.5 whitespace-nowrap"
              >
                <button
                  type="button"
                  data-action="qa"
                  title={t("editor.selectionAi.qaTitle")}
                  onClick={handleAsk}
                  className="flex items-center gap-1 rounded-[5px] bg-ink-accent/10 px-2 py-1 text-xs font-semibold text-ink-accent hover:bg-ink-accent/20 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ink-accent"
                >
                  <IconChat />
                  {t("editor.selectionAi.qaButton")}
                </button>
                <span aria-hidden="true" className="mx-0.5 h-4 border-l border-dashed border-ink-muted/30" />
                <button
                  type="button"
                  data-action="role"
                  aria-disabled={noBound}
                  title={noBound ? t("editor.selectionAi.sendRoleDisabled") : t("editor.selectionAi.sendRoleTitle")}
                  onClick={() => void handleSendRole()}
                  className={
                    "flex items-center gap-1 rounded-[5px] px-2 py-1 text-xs focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ink-accent " +
                    (noBound
                      ? "cursor-not-allowed text-ink-muted/60"
                      : "text-ink hover:bg-surface-overlay")
                  }
                >
                  <IconSend />
                  {t("editor.selectionAi.sendRole")}
                </button>
                <button
                  type="button"
                  data-action="new-role"
                  title={t("editor.selectionAi.newRoleTitle")}
                  onClick={() => void handleNewRole()}
                  className="flex items-center gap-1 rounded-[5px] px-2 py-1 text-xs text-ink hover:bg-surface-overlay focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ink-accent"
                >
                  <IconNew />
                  {t("editor.selectionAi.newRole")}
                </button>
                <button
                  type="button"
                  data-action="steward"
                  title={t("editor.selectionAi.sendStewardTitle")}
                  onClick={handleSendSteward}
                  className="flex items-center gap-1 rounded-[5px] px-2 py-1 text-xs text-ink hover:bg-surface-overlay focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ink-accent"
                >
                  <IconSpark />
                  {t("editor.selectionAi.sendSteward")}
                </button>
              </div>
            ) : (
              <div
                className="min-w-[300px] max-w-[390px] p-1"
                role="listbox"
                aria-label={pickerTitle}
              >
                <div className="mb-1 flex items-center gap-1.5 border-b border-dashed border-ink-muted/30 px-1 pb-1">
                  <button
                    type="button"
                    onClick={backFromPicker}
                    aria-label={t("editor.selectionAi.back")}
                    className="rounded px-1 py-0.5 text-[11px] text-ink-muted hover:bg-surface-overlay hover:text-ink focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ink-accent"
                  >
                    ‹ {t("editor.selectionAi.back")}
                  </button>
                  <span className="min-w-0 flex-1 truncate text-xs font-semibold text-ink">{pickerTitle}</span>
                </div>
                <p className="px-1 pb-1 text-[10.5px] text-ink-muted">{pickerSub}</p>
                {picker.kind === "sessions"
                  ? picker.items.map((conv, index) => (
                      <button
                        key={conv.id}
                        type="button"
                        role="option"
                        aria-selected={false}
                        data-picker-index={index}
                        onClick={() => choosePickerItem(index)}
                        className="flex w-full items-center gap-2 rounded-[5px] px-1.5 py-1 text-left hover:bg-surface-overlay focus:bg-surface-overlay focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ink-accent"
                      >
                        <span className="min-w-0 flex-1">
                          <span className="block truncate text-xs text-ink">{conv.title}</span>
                          <span className="block truncate text-[10.5px] text-ink-muted">RoleAgent · {conv.roleNames}</span>
                        </span>
                        <span className="shrink-0 rounded border border-ink-muted/40 px-1 py-0.5 text-[9.5px] text-ink-muted">
                          {t("editor.selectionAi.boundBadge")}
                        </span>
                      </button>
                    ))
                  : picker.items.map((role, index) => (
                      <button
                        key={role.id}
                        type="button"
                        role="option"
                        aria-selected={false}
                        data-picker-index={index}
                        onClick={() => choosePickerItem(index)}
                        className="flex w-full items-center gap-2 rounded-[5px] px-1.5 py-1 text-left hover:bg-surface-overlay focus:bg-surface-overlay focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ink-accent"
                      >
                        <span className="min-w-0 flex-1">
                          <span className="block truncate text-xs text-ink">{role.name}</span>
                          <span className="block truncate text-[10.5px] text-ink-muted">{describeRoleBinding(role)}</span>
                        </span>
                        <span className="shrink-0 rounded border border-ink-muted/40 px-1 py-0.5 text-[9.5px] text-ink-muted">
                          {t("editor.selectionAi.roleBadge")}
                        </span>
                      </button>
                    ))}
              </div>
            )}
            <span
              aria-hidden="true"
              className={
                "absolute h-2.5 w-2.5 rotate-45 bg-surface-raised " +
                (barLayout.below
                  ? "-top-[6px] border-l border-t border-dashed border-ink-muted/60"
                  : "-bottom-[6px] border-b border-r border-dashed border-ink-muted/60")
              }
              style={{ left: barLayout.arrowX - 5 }}
            />
          </div>
        </div>,
        document.body,
      )
    : null;

  return (
    <EditorSelectionReporterContext.Provider value={reporter}>
      {children}
      {floating}
      {qa !== null && (
        <AskQaPanel
          key={qa.key}
          workspaceId={workspaceId}
          context={qa.ctx}
          editorColumnRef={editorColumnRef}
          onClose={() => setQa(null)}
        />
      )}
    </EditorSelectionReporterContext.Provider>
  );
}

function IconChat(): ReactNode {
  return (
    <svg className="h-3.5 w-3.5" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.4" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
      <path d="M3 3.5h10v7H7.2L4.5 13v-2.5H3z" />
      <path d="M6.2 6.6c0-.8.6-1.4 1.8-1.4s1.8.6 1.8 1.4c0 1.1-1.8 1.1-1.8 2.2" />
      <circle cx="8" cy="9.7" r="0.4" fill="currentColor" stroke="none" />
    </svg>
  );
}

function IconSend(): ReactNode {
  return (
    <svg className="h-3.5 w-3.5" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.4" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
      <path d="M2.5 7.5 13.5 2.5 9.5 13.5 7 9.2z" />
      <path d="M7 9.2 13.5 2.5" />
    </svg>
  );
}

function IconNew(): ReactNode {
  return (
    <svg className="h-3.5 w-3.5" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.4" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
      <rect x="2.5" y="2.5" width="11" height="11" rx="2" />
      <path d="M8 5.4v5.2M5.4 8h5.2" />
    </svg>
  );
}

function IconSpark(): ReactNode {
  return (
    <svg className="h-3.5 w-3.5" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.4" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
      <path d="M8 2.2 9.6 6.4 13.8 8 9.6 9.6 8 13.8 6.4 9.6 2.2 8 6.4 6.4z" />
    </svg>
  );
}
