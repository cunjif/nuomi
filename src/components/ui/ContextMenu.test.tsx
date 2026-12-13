import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { ContextMenu, type ContextMenuItem } from "./ContextMenu";

function items(onSelect = vi.fn()): ContextMenuItem[] {
  return [
    { type: "item", id: "alpha", label: "Alpha", shortcut: "Ctrl+A", onSelect },
    { type: "item", id: "beta", label: "Beta", disabled: true, onSelect: vi.fn() },
    { type: "item", id: "gamma", label: "Gamma", danger: true, onSelect: vi.fn() },
  ];
}

describe("ContextMenu", () => {
  it("renders shortcut hints and skips disabled rows during keyboard navigation", async () => {
    const onSelect = vi.fn();
    render(
      <ContextMenu open x={10} y={10} items={items(onSelect)} onClose={() => {}} />,
    );

    const alpha = screen.getByRole("menuitem", { name: /Alpha/ });
    expect(alpha).toHaveTextContent("Ctrl+A");
    await waitFor(() => expect(alpha).toHaveFocus());

    fireEvent.keyDown(alpha, { key: "ArrowDown" });
    expect(screen.getByRole("menuitem", { name: /Gamma/ })).toHaveFocus();
    fireEvent.keyDown(screen.getByRole("menuitem", { name: /Gamma/ }), { key: "Home" });
    expect(alpha).toHaveFocus();
  });

  it("does not run disabled items and closes on Escape", () => {
    const onClose = vi.fn();
    const onSelect = vi.fn();
    render(
      <ContextMenu open x={10} y={10} items={items(onSelect)} onClose={onClose} />,
    );

    fireEvent.click(screen.getByRole("menuitem", { name: /Beta/ }));
    expect(onSelect).not.toHaveBeenCalled();

    fireEvent.keyDown(screen.getByRole("menu"), { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);
  });
});
