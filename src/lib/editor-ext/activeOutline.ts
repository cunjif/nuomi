import { useSyncExternalStore } from "react";
import type { DocumentSymbol } from "./types";

/**
 * Snapshot of the currently mounted editor tab's symbol outline. MonacoTab
 * owns the symbol pipeline (LSP documentSymbol + regex fallback, including
 * Markdown WYSIWYG) and publishes it here; the shell's right floating toolbar
 * renders the outline flyout and calls jumpToLine without knowing about
 * Monaco. There is exactly one active editor at a time.
 */
export interface ActiveOutlineSnapshot {
  path: string;
  symbols: DocumentSymbol[];
  jumpToLine: (line: number) => void;
}

let snapshot: ActiveOutlineSnapshot | null = null;
const listeners = new Set<() => void>();

function emit(): void {
  for (const listener of listeners) listener();
}

export function publishActiveOutline(next: ActiveOutlineSnapshot): void {
  if (
    snapshot !== null &&
    snapshot.path === next.path &&
    snapshot.symbols === next.symbols &&
    snapshot.jumpToLine === next.jumpToLine
  ) {
    return;
  }
  snapshot = next;
  emit();
}

export function clearActiveOutline(path: string): void {
  if (snapshot === null || snapshot.path !== path) return;
  snapshot = null;
  emit();
}

export function getActiveOutline(): ActiveOutlineSnapshot | null {
  return snapshot;
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

export function useActiveOutline(): ActiveOutlineSnapshot | null {
  return useSyncExternalStore(subscribe, getActiveOutline, getActiveOutline);
}
