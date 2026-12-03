/**
 * Mouse back/forward side buttons → ADR-0031 jump history.
 *
 * Bound once at the window (capture) rather than per editor: Chromium keeps
 * the WebView's own history navigation behind these buttons, so the handler
 * must preventDefault even when the pointer is outside the editor. One
 * press emits mousedown → mouseup → auxclick; the 150 ms debounce collapses
 * the pair into a single navigation.
 */
import { jumpBack, jumpForward } from "./editor-ext/indexer/workspace-index";

/** Chromium's button numbers for the mouse back/forward side keys. */
const MOUSE_BACK = 3;
const MOUSE_FORWARD = 4;
const DEDUPE_MS = 150;

function isSideButton(event: MouseEvent): boolean {
  return event.button === MOUSE_BACK || event.button === MOUSE_FORWARD;
}

/**
 * Installs the window listeners and returns their cleanup. Safe to call
 * before any editor exists: the jump functions are no-ops on empty history,
 * and the WebView history is still suppressed.
 */
export function bindJumpHistoryMouseNavigation(target: Window = window): () => void {
  let lastHandled = 0;

  const suppress = (event: MouseEvent): void => {
    if (!isSideButton(event)) return;
    event.preventDefault();
    event.stopPropagation();
  };

  const navigate = (event: MouseEvent): void => {
    if (!isSideButton(event)) return;
    event.preventDefault();
    event.stopPropagation();
    const now = Date.now();
    if (now - lastHandled < DEDUPE_MS) return;
    lastHandled = now;
    if (event.button === MOUSE_BACK) jumpBack();
    else jumpForward();
  };

  target.addEventListener("mousedown", suppress, true);
  target.addEventListener("mouseup", navigate, true);
  target.addEventListener("auxclick", navigate, true);
  return () => {
    target.removeEventListener("mousedown", suppress, true);
    target.removeEventListener("mouseup", navigate, true);
    target.removeEventListener("auxclick", navigate, true);
  };
}
