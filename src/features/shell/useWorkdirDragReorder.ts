import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  type CSSProperties,
  type PointerEvent as ReactPointerEvent,
  type RefObject,
} from "react";

/**
 * Drag / keyboard reorder state machine for the vertical work-directory list.
 *
 * Motion model (prototypes/workdir-drag-reorder):
 * - pointerdown is silent until the pointer moves > 4px (threshold);
 * - the source row stays in flow as a dashed slot while a portaled ghost
 *   follows the pointer (position updated imperatively via rAF);
 * - siblings are FLIP-shifted with transforms only — DOM order is untouched
 *   until drop, so pointer capture survives the whole drag;
 * - drop reorders immediately (visual positions already match the final
 *   layout, so there is no jump) while the ghost flies into the slot and fades.
 * - Esc / pointercancel flies the ghost home and commits nothing.
 * - ArrowUp / ArrowDown on the focused handle moves a row with the same FLIP
 *   transition and persists the order.
 * - prefers-reduced-motion: reduce collapses every duration to 0.
 */

export const WORKDIR_DRAG_THRESHOLD = 4;
export const WORKDIR_SHIFT_MS = 180;
export const WORKDIR_GHOST_FLY_MS = 160;
export const WORKDIR_GHOST_RETURN_MS = 140;
export const WORKDIR_LANDING_MS = 240;
const EDGE_PX = 12;
const SCROLL_STEP = 8;
const EASE_SOFT = "cubic-bezier(0.2, 0.8, 0.2, 1)";

export interface WorkdirDragVisual {
  id: string;
  fromIndex: number;
  insertIndex: number;
  stride: number;
}

export interface WorkdirGhost {
  id: string;
  left: number;
  top: number;
  width: number;
  height: number;
}

export interface WorkdirMoveAnnouncement {
  index: number;
  total: number;
  nonce: number;
}

interface DragItem {
  el: HTMLElement;
  id: string;
  offsetTop: number;
  height: number;
}

interface DragSession {
  id: string;
  fromIndex: number;
  pointerId: number | undefined;
  startX: number;
  startY: number;
  pointerX: number;
  pointerY: number;
  active: boolean;
  list: HTMLDivElement;
  items: DragItem[];
  idCount: number;
  stride: number;
  insertIndex: number;
  grabOffsetY: number;
  ghost: WorkdirGhost | null;
  ghostMoveRaf: number | null;
  autoScrollRaf: number | null;
  releaseCapture: (() => void) | null;
}

export interface UseWorkdirDragReorderOptions {
  listRef: RefObject<HTMLDivElement>;
  /** Current displayed order of the mounted directory ids. */
  ids: string[];
  /** Called on drop / keyboard move; `toIndex` is the final index in `ids`. */
  onCommit: (draggedId: string, toIndex: number) => void;
}

export interface WorkdirDragReorderApi {
  drag: WorkdirDragVisual | null;
  ghost: WorkdirGhost | null;
  ghostRef: RefObject<HTMLDivElement>;
  landingId: string | null;
  lastMove: WorkdirMoveAnnouncement | null;
  startPointerDrag: (e: ReactPointerEvent<HTMLElement>, id: string) => void;
  keyboardMove: (id: string, delta: -1 | 1) => void;
  rowStyle: (index: number) => CSSProperties | undefined;
}

function prefersReducedMotion(): boolean {
  return (
    typeof window !== "undefined" &&
    typeof window.matchMedia === "function" &&
    window.matchMedia("(prefers-reduced-motion: reduce)").matches
  );
}

function motionMs(ms: number): number {
  return prefersReducedMotion() ? 0 : ms;
}

function measureItems(list: HTMLDivElement): DragItem[] {
  const els = Array.from(list.querySelectorAll<HTMLElement>("[data-workdir-id]"));
  return els.map((el, index) => {
    const rectHeight = el.getBoundingClientRect().height;
    const height = el.offsetHeight || rectHeight || 30;
    // jsdom reports offsetTop 0 for every row; synthesize a slot layout so the
    // pure geometry math stays exercised in tests.
    const offsetTop = el.offsetTop || index * (height + 2);
    return { el, id: el.dataset.workdirId ?? "", offsetTop, height };
  });
}

function computeInsert(session: DragSession, pointerY: number): number {
  const listRect = session.list.getBoundingClientRect();
  const contentBase = listRect.top - session.list.scrollTop;
  let count = 0;
  for (const item of session.items) {
    if (item.id === session.id) continue;
    const top = contentBase + item.offsetTop;
    if (top + item.height / 2 < pointerY) count += 1;
  }
  return Math.max(0, Math.min(Math.max(0, session.idCount - 1), count));
}

function shiftFor(drag: WorkdirDragVisual, index: number): number {
  if (index === drag.fromIndex) return (drag.insertIndex - drag.fromIndex) * drag.stride;
  if (drag.fromIndex < drag.insertIndex && index > drag.fromIndex && index <= drag.insertIndex) {
    return -drag.stride;
  }
  if (drag.insertIndex < drag.fromIndex && index >= drag.insertIndex && index < drag.fromIndex) {
    return drag.stride;
  }
  return 0;
}

export function useWorkdirDragReorder({
  listRef,
  ids,
  onCommit,
}: UseWorkdirDragReorderOptions): WorkdirDragReorderApi {
  const [drag, setDrag] = useState<WorkdirDragVisual | null>(null);
  const [ghost, setGhost] = useState<WorkdirGhost | null>(null);
  const [landingId, setLandingId] = useState<string | null>(null);
  const [lastMove, setLastMove] = useState<WorkdirMoveAnnouncement | null>(null);

  const idsRef = useRef(ids);
  idsRef.current = ids;
  const onCommitRef = useRef(onCommit);
  onCommitRef.current = onCommit;

  const sessionRef = useRef<DragSession | null>(null);
  const detachRef = useRef<(() => void) | null>(null);
  const ghostRef = useRef<HTMLDivElement>(null);
  const ghostTimerRef = useRef<number | null>(null);
  const landingTimerRef = useRef<number | null>(null);
  const flipRef = useRef<{ tops: Map<string, number>; id: string } | null>(null);

  const clearGhostTimer = useCallback((): void => {
    if (ghostTimerRef.current !== null) {
      window.clearTimeout(ghostTimerRef.current);
      ghostTimerRef.current = null;
    }
  }, []);

  const triggerLanding = useCallback((id: string): void => {
    if (landingTimerRef.current !== null) {
      window.clearTimeout(landingTimerRef.current);
    }
    setLandingId(id);
    landingTimerRef.current = window.setTimeout(() => {
      landingTimerRef.current = null;
      setLandingId((cur) => (cur === id ? null : cur));
    }, motionMs(WORKDIR_LANDING_MS) + 20);
  }, []);

  const announceMove = useCallback((index: number, total: number): void => {
    setLastMove((prev) => ({ index, total, nonce: (prev?.nonce ?? 0) + 1 }));
  }, []);

  const flyGhost = useCallback(
    (
      g: WorkdirGhost,
      targetTop: number,
      durationRaw: number,
      settleRaw: number,
      onDone?: () => void,
    ): void => {
      const duration = motionMs(durationRaw);
      const settle = motionMs(settleRaw);
      clearGhostTimer();
      const el = ghostRef.current;
      if (el === null || duration <= 0) {
        onDone?.();
        setGhost(null);
        return;
      }
      el.style.transition = `transform ${duration}ms ${EASE_SOFT}`;
      el.style.transform = `translate3d(0, ${targetTop - g.top}px, 0)`;
      el.classList.remove("lifted");
      el.classList.add("flying");
      ghostTimerRef.current = window.setTimeout(() => {
        ghostTimerRef.current = null;
        onDone?.();
        setGhost(null);
      }, Math.max(duration, settle) + 16);
    },
    [clearGhostTimer],
  );

  const startPointerDrag = useCallback(
    (e: ReactPointerEvent<HTMLElement>, id: string): void => {
      if (typeof e.button === "number" && e.button !== 0) return;
      if (sessionRef.current !== null) return;
      const list = listRef.current;
      if (list === null) return;
      const idsNow = idsRef.current;
      const fromIndex = idsNow.indexOf(id);
      if (fromIndex < 0) return;
      e.preventDefault();
      e.stopPropagation();

      const items = measureItems(list);
      const source = items[fromIndex];
      if (source === undefined) return;
      const first = items[0];
      const second = items[1];
      const strideRaw =
        first !== undefined && second !== undefined
          ? second.offsetTop - first.offsetTop
          : source.height + 2;
      const stride = strideRaw > 0 ? strideRaw : source.height + 2;

      let release: (() => void) | null = null;
      try {
        e.currentTarget.setPointerCapture?.(e.pointerId);
        release = () => {
          try {
            e.currentTarget.releasePointerCapture?.(e.pointerId);
          } catch {
            /* capture already gone */
          }
        };
      } catch {
        /* pointer capture unavailable */
      }

      const session: DragSession = {
        id,
        fromIndex,
        pointerId: e.pointerId,
        startX: e.clientX,
        startY: e.clientY,
        pointerX: e.clientX,
        pointerY: e.clientY,
        active: false,
        list,
        items,
        idCount: idsNow.length,
        stride,
        insertIndex: fromIndex,
        grabOffsetY: 0,
        ghost: null,
        ghostMoveRaf: null,
        autoScrollRaf: null,
        releaseCapture: release,
      };
      sessionRef.current = session;

      const updateGhostPosition = (): void => {
        const el = ghostRef.current;
        const g = session.ghost;
        if (el === null || g === null) return;
        el.style.transform = `translate3d(0, ${session.pointerY - session.grabOffsetY - g.top}px, 0)`;
      };

      const scheduleGhost = (): void => {
        if (session.ghostMoveRaf !== null) return;
        session.ghostMoveRaf = window.requestAnimationFrame(() => {
          session.ghostMoveRaf = null;
          if (sessionRef.current === session) updateGhostPosition();
        });
      };

      const stopAutoScroll = (): void => {
        if (session.autoScrollRaf !== null) {
          window.cancelAnimationFrame(session.autoScrollRaf);
          session.autoScrollRaf = null;
        }
      };

      const autoScrollTick = (): void => {
        if (sessionRef.current !== session || !session.active) {
          session.autoScrollRaf = null;
          return;
        }
        const lr = list.getBoundingClientRect();
        let delta = 0;
        if (session.pointerY < lr.top + EDGE_PX && list.scrollTop > 0) {
          delta = -SCROLL_STEP;
        } else if (
          session.pointerY > lr.bottom - EDGE_PX &&
          list.scrollTop + list.clientHeight < list.scrollHeight
        ) {
          delta = SCROLL_STEP;
        }
        if (delta !== 0) {
          list.scrollTop += delta;
          const next = computeInsert(session, session.pointerY);
          if (next !== session.insertIndex) {
            session.insertIndex = next;
            setDrag({
              id: session.id,
              fromIndex: session.fromIndex,
              insertIndex: next,
              stride: session.stride,
            });
          }
        }
        session.autoScrollRaf = window.requestAnimationFrame(autoScrollTick);
      };

      const activate = (): void => {
        if (session.active) return;
        session.active = true;
        const listRect = list.getBoundingClientRect();
        const top = listRect.top - list.scrollTop + source.offsetTop;
        const rect = source.el.getBoundingClientRect();
        session.grabOffsetY = session.startY - top;
        const g: WorkdirGhost = {
          id: session.id,
          left: rect.left || listRect.left || 0,
          top,
          width: rect.width || listRect.width || 0,
          height: rect.height || source.height,
        };
        session.ghost = g;
        session.insertIndex = session.fromIndex;
        setDrag({
          id: session.id,
          fromIndex: session.fromIndex,
          insertIndex: session.fromIndex,
          stride: session.stride,
        });
        setGhost(g);
        if (session.autoScrollRaf === null) {
          session.autoScrollRaf = window.requestAnimationFrame(autoScrollTick);
        }
      };

      const cleanup = (): void => {
        window.removeEventListener("pointermove", onMove);
        window.removeEventListener("pointerup", onUp);
        window.removeEventListener("pointercancel", onCancelEvt);
        window.removeEventListener("keydown", onKeyDownEvt, true);
        if (session.ghostMoveRaf !== null) {
          window.cancelAnimationFrame(session.ghostMoveRaf);
          session.ghostMoveRaf = null;
        }
        stopAutoScroll();
        session.releaseCapture?.();
        session.releaseCapture = null;
        if (sessionRef.current === session) sessionRef.current = null;
        if (detachRef.current === cleanup) detachRef.current = null;
      };

      const onMove = (ev: PointerEvent): void => {
        if (
          session.pointerId !== undefined &&
          ev.pointerId !== undefined &&
          ev.pointerId !== session.pointerId
        ) {
          return;
        }
        session.pointerX = ev.clientX;
        session.pointerY = ev.clientY;
        if (!session.active) {
          const dist = Math.hypot(ev.clientX - session.startX, ev.clientY - session.startY);
          if (dist < WORKDIR_DRAG_THRESHOLD) return;
          activate();
        }
        if (ev.cancelable) ev.preventDefault();
        scheduleGhost();
        const next = computeInsert(session, ev.clientY);
        if (next !== session.insertIndex) {
          session.insertIndex = next;
          setDrag({
            id: session.id,
            fromIndex: session.fromIndex,
            insertIndex: next,
            stride: session.stride,
          });
        }
      };

      const onUp = (ev: PointerEvent): void => {
        if (
          session.pointerId !== undefined &&
          ev.pointerId !== undefined &&
          ev.pointerId !== session.pointerId
        ) {
          return;
        }
        if (!session.active) {
          cleanup();
          setDrag(null);
          setGhost(null);
          return;
        }
        session.pointerY = ev.clientY;
        const to = computeInsert(session, ev.clientY);
        const from = session.fromIndex;
        const g = session.ghost;
        cleanup();
        if (g === null) {
          setDrag(null);
          setGhost(null);
          return;
        }
        if (to !== from) {
          const targetTop = g.top + (to - from) * session.stride;
          setDrag(null);
          triggerLanding(session.id);
          announceMove(to, session.idCount);
          onCommitRef.current(session.id, to);
          flyGhost(g, targetTop, WORKDIR_GHOST_FLY_MS, 0);
        } else {
          setDrag({
            id: session.id,
            fromIndex: from,
            insertIndex: from,
            stride: session.stride,
          });
          flyGhost(g, g.top, WORKDIR_GHOST_RETURN_MS, WORKDIR_SHIFT_MS, () => {
            setDrag(null);
          });
        }
      };

      const onCancelEvt = (): void => {
        cleanup();
        if (!session.active) {
          setDrag(null);
          setGhost(null);
          return;
        }
        const from = session.fromIndex;
        const g = session.ghost;
        if (g === null) {
          setDrag(null);
          setGhost(null);
          return;
        }
        session.insertIndex = from;
        setDrag({
          id: session.id,
          fromIndex: from,
          insertIndex: from,
          stride: session.stride,
        });
        flyGhost(g, g.top, WORKDIR_GHOST_RETURN_MS, WORKDIR_SHIFT_MS, () => {
          setDrag(null);
        });
      };

      const onKeyDownEvt = (ev: KeyboardEvent): void => {
        if (ev.key !== "Escape") return;
        ev.preventDefault();
        onCancelEvt();
      };

      window.addEventListener("pointermove", onMove, { passive: false });
      window.addEventListener("pointerup", onUp);
      window.addEventListener("pointercancel", onCancelEvt);
      window.addEventListener("keydown", onKeyDownEvt, true);
      detachRef.current = cleanup;
    },
    [announceMove, flyGhost, listRef, triggerLanding],
  );

  const keyboardMove = useCallback(
    (id: string, delta: -1 | 1): void => {
      if (sessionRef.current !== null) return;
      const list = listRef.current;
      if (list === null) return;
      const idsNow = idsRef.current;
      const from = idsNow.indexOf(id);
      const to = Math.max(0, Math.min(idsNow.length - 1, from + delta));
      if (from < 0 || to === from) return;
      const reduced = prefersReducedMotion();
      const tops = new Map<string, number>();
      if (!reduced) {
        list.querySelectorAll<HTMLElement>("[data-workdir-id]").forEach((el) => {
          const rowId = el.dataset.workdirId;
          if (rowId !== undefined) tops.set(rowId, el.getBoundingClientRect().top);
        });
      }
      flipRef.current = reduced ? null : { tops, id };
      triggerLanding(id);
      announceMove(to, idsNow.length);
      onCommitRef.current(id, to);
    },
    [announceMove, listRef, triggerLanding],
  );

  // FLIP settle for keyboard reorders once the parent reflects the new order.
  useLayoutEffect(() => {
    const flip = flipRef.current;
    if (flip === null) return;
    flipRef.current = null;
    const list = listRef.current;
    if (list === null || !idsRef.current.includes(flip.id)) return;
    const rows = Array.from(list.querySelectorAll<HTMLElement>("[data-workdir-id]"));
    const changed: HTMLElement[] = [];
    if (!prefersReducedMotion()) {
      for (const el of rows) {
        const rowId = el.dataset.workdirId;
        if (rowId === undefined) continue;
        const prev = flip.tops.get(rowId);
        if (prev === undefined) continue;
        const dy = prev - el.getBoundingClientRect().top;
        if (dy === 0) continue;
        el.style.transition = "none";
        el.style.transform = `translateY(${dy}px)`;
        changed.push(el);
      }
      if (changed.length > 0) {
        void list.offsetHeight;
        window.requestAnimationFrame(() => {
          for (const el of changed) {
            el.style.transition = `transform ${WORKDIR_SHIFT_MS}ms ${EASE_SOFT}`;
            el.style.transform = "";
          }
          window.setTimeout(() => {
            for (const el of changed) {
              el.style.transition = "";
              el.style.transform = "";
            }
          }, WORKDIR_SHIFT_MS + 30);
        });
      }
    }
    const movedRow = list.querySelector<HTMLElement>(
      `[data-workdir-id="${flip.id}"]`,
    );
    movedRow?.querySelector<HTMLElement>("[data-workdir-handle]")?.focus();
  }, [ids, listRef]);

  // Ghost mount: apply initial pointer offset and trigger the 120ms lift.
  useEffect(() => {
    if (ghost === null) return;
    const el = ghostRef.current;
    if (el === null) return;
    const session = sessionRef.current;
    const delta =
      session !== null && session.ghost !== null && session.ghost.id === ghost.id
        ? session.pointerY - session.grabOffsetY - ghost.top
        : 0;
    el.style.transition = "";
    el.style.transform = `translate3d(0, ${delta}px, 0)`;
    el.classList.remove("lifted", "flying");
    el.dataset.ghostId = ghost.id;
    const raf = window.requestAnimationFrame(() => {
      const cur = ghostRef.current;
      if (cur !== null && cur.dataset.ghostId === ghost.id) cur.classList.add("lifted");
    });
    return () => window.cancelAnimationFrame(raf);
  }, [ghost]);

  useEffect(() => {
    return () => {
      detachRef.current?.();
      if (ghostTimerRef.current !== null) window.clearTimeout(ghostTimerRef.current);
      if (landingTimerRef.current !== null) window.clearTimeout(landingTimerRef.current);
    };
  }, []);

  const rowStyle = (index: number): CSSProperties | undefined => {
    if (drag === null) return undefined;
    const shift = shiftFor(drag, index);
    const reduced = prefersReducedMotion();
    return {
      transform: shift === 0 ? undefined : `translateY(${shift}px)`,
      transition: reduced ? undefined : `transform ${WORKDIR_SHIFT_MS}ms ${EASE_SOFT}`,
    };
  };

  return {
    drag,
    ghost,
    ghostRef,
    landingId,
    lastMove,
    startPointerDrag,
    keyboardMove,
    rowStyle,
  };
}
