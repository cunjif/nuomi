import type { KeyboardEvent as ReactKeyboardEvent, ReactNode } from "react";
import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { Icon } from "./Icon/Icon";
import type { IconName } from "./Icon/Icon";

export type ContextMenuItem =
  | { type: "separator" }
  | {
      type: "item";
      id: string;
      label: string;
      icon?: IconName;
      /** Right-aligned keyboard hint (e.g. "Ctrl+C", "F12"). */
      shortcut?: string;
      disabled?: boolean;
      danger?: boolean;
      onSelect: () => void;
    };

export interface ContextMenuProps {
  open: boolean;
  x: number;
  y: number;
  items: ContextMenuItem[];
  onClose: () => void;
}

/**
 * Hand-drawn context menu (review §6.2). Portals to document.body and
 * positions at (x, y) with viewport-boundary flip. Closes on Esc, outside
 * click, or scroll. Menu items render as a sketch-styled list; separators
 * are dashed dividers.
 */
export function ContextMenu({ open, x, y, items, onClose }: ContextMenuProps): ReactNode {
  const ref = useRef<HTMLDivElement>(null);
  const itemRefs = useRef<Array<HTMLButtonElement | null>>([]);
  const wasOpenRef = useRef(false);
  const [pos, setPos] = useState({ left: x, top: y });

  useLayoutEffect(() => {
    if (!open || !ref.current) return;
    const rect = ref.current.getBoundingClientRect();
    let left = x;
    let top = y;
    if (left + rect.width > window.innerWidth - 4) left = window.innerWidth - rect.width - 4;
    if (top + rect.height > window.innerHeight - 4) top = window.innerHeight - rect.height - 4;
    if (left < 4) left = 4;
    if (top < 4) top = 4;
    setPos({ left, top });
  }, [open, x, y]);

  useEffect(() => {
    if (!open) return;
    const onKey = (e: KeyboardEvent): void => {
      if (e.key === "Escape") onClose();
    };
    const onPointer = (e: PointerEvent): void => {
      if (ref.current && !ref.current.contains(e.target as Node)) onClose();
    };
    const onScroll = (): void => onClose();
    window.addEventListener("keydown", onKey);
    window.addEventListener("pointerdown", onPointer, true);
    window.addEventListener("scroll", onScroll, true);
    return () => {
      window.removeEventListener("keydown", onKey);
      window.removeEventListener("pointerdown", onPointer, true);
      window.removeEventListener("scroll", onScroll, true);
    };
  }, [open, onClose]);

  // Focus the first enabled item once per open. `items` is rebuilt by callers
  // on every render, so the transition guard keeps a parent re-render from
  // stealing focus back to the top while the menu is open.
  useEffect(() => {
    if (!open) {
      wasOpenRef.current = false;
      return;
    }
    if (wasOpenRef.current) return;
    wasOpenRef.current = true;
    const first = itemRefs.current.find((el) => el !== null && el !== undefined && !el.disabled);
    first?.focus({ preventScroll: true });
  }, [open, items]);

  const handleKeyDown = (event: ReactKeyboardEvent<HTMLDivElement>): void => {
    // Escape is handled by the window-level listener installed while open;
    // handling it here too would call onClose twice (the key event bubbles).
    if (event.key === "Tab") {
      onClose();
      return;
    }
    if (event.key !== "ArrowDown" && event.key !== "ArrowUp" && event.key !== "Home" && event.key !== "End") {
      return;
    }
    const buttons = itemRefs.current.filter(
      (el): el is HTMLButtonElement => el !== null && el !== undefined && !el.disabled,
    );
    if (buttons.length === 0) return;
    event.preventDefault();
    const current = document.activeElement;
    const index = current instanceof HTMLButtonElement ? buttons.indexOf(current) : -1;
    if (event.key === "Home") {
      buttons[0]?.focus();
    } else if (event.key === "End") {
      buttons[buttons.length - 1]?.focus();
    } else if (event.key === "ArrowDown") {
      buttons[(index + 1) % buttons.length]?.focus();
    } else {
      buttons[index <= 0 ? buttons.length - 1 : index - 1]?.focus();
    }
  };

  if (!open) return null;

  // Drop refs from the previous item list; ref callbacks below repopulate
  // them during this commit (stale buttons would break keyboard navigation).
  itemRefs.current.length = 0;

  return createPortal(
    <div
      ref={ref}
      role="menu"
      style={{ left: pos.left, top: pos.top }}
      onKeyDown={handleKeyDown}
      className="sketch-card fixed z-50 min-w-[160px] animate-draw-in bg-surface-raised p-1 shadow-sketch-lg"
    >
      {items.map((item, idx) =>
        item.type === "separator" ? (
          <div key={`sep-${idx}`} className="my-1 border-t border-dashed border-ink-muted/30" />
        ) : (
          <button
            key={item.id}
            ref={(el) => {
              itemRefs.current[idx] = el;
            }}
            type="button"
            role="menuitem"
            disabled={item.disabled}
            onClick={() => {
              if (item.disabled) return;
              item.onSelect();
              onClose();
            }}
            className={`flex w-full items-center gap-2 rounded px-2 py-1 text-left text-sm focus-visible:ring-2 focus-visible:ring-ink-accent ${
              item.disabled
                ? "cursor-not-allowed text-ink-muted/40"
                : item.danger
                  ? "text-state-danger hover:bg-state-danger/10"
                  : "text-ink hover:bg-surface-overlay"
            }`}
          >
            {item.icon && <Icon name={item.icon} size={14} />}
            <span className="flex-1 truncate">{item.label}</span>
            {item.shortcut !== undefined && (
              <span className="shrink-0 pl-3 font-mono text-[10px] text-ink-muted">{item.shortcut}</span>
            )}
          </button>
        ),
      )}
    </div>,
    document.body,
  );
}
