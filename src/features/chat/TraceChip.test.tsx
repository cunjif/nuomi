import { useState, type ReactNode } from "react";
import { fireEvent, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { renderWithProviders } from "../../test/helpers";
import { scanRawPaletteClasses } from "../../test/theme-tokens";
import { MessageList } from "./MessageList";
import { TraceChip } from "./TraceChip";
import { TraceTimeline } from "./TraceTimeline";
import type { TraceItem } from "./traceModel";
import type { ChatEntry } from "./useSessionStream";

function msg(id: string, role: "user" | "assistant", text: string): ChatEntry {
  return { id, kind: "message", role, text };
}
function thought(id: string, content: string, durationMs?: number): ChatEntry {
  return { id, kind: "thought", content, durationMs };
}
function call(id: string, tool: string, args?: Record<string, unknown>): ChatEntry {
  return { id, kind: "tool_call", tool, argsJson: JSON.stringify(args ?? {}) };
}
function result(id: string, content: string, extra?: Partial<ChatEntry>): ChatEntry {
  return { id, kind: "tool_result", content, ...extra };
}

function makeItems(): TraceItem[] {
  return [
    { key: "k1", kind: "reasoning", status: "done", text: "完整推理内容", summary: "推理摘要", durationMs: 2100 },
    { key: "k2", kind: "tool_call", status: "done", tool: "read_file", target: "src/a.ts", argsJson: '{"path":"src/a.ts"}' },
    { key: "k3", kind: "tool_result", status: "error", error: true, tool: "read_file", text: "stderr: bad\nmore", summary: "stderr: bad" },
  ];
}

function ControlledChip({ items }: { items: TraceItem[] }): ReactNode {
  const [open, setOpen] = useState(false);
  return (
    <TraceChip
      traceId="t1"
      items={items}
      open={open}
      onToggle={(_traceId, next) => setOpen(next)}
    />
  );
}

describe("TraceChip / TraceTimeline — intermediate trace UI", () => {
  it("renders a muted rounded chip above the bubble and expands the timeline", () => {
    const entries: ChatEntry[] = [
      msg("m1", "user", "问题"),
      thought("t1", "完整推理内容", 1200),
      call("c1", "read_file", { path: "src/a.ts" }),
      result("r1", "ok output"),
      msg("m2", "assistant", "回答"),
    ];
    renderWithProviders(<MessageList entries={entries} streamingId={null} />);
    const chip = screen.getByTestId("trace-chip");
    expect(chip).toHaveAttribute("aria-expanded", "false");
    expect(chip.className).toContain("rounded-full");
    expect(chip.className).toContain("text-ink-muted");
    expect(chip).toHaveTextContent("已思考 1.2s");
    expect(chip).toHaveTextContent("已调用 1 次工具");
    expect(screen.queryByTestId("trace-panel")).toBeNull();

    fireEvent.click(chip);
    expect(screen.getByTestId("trace-panel")).toBeInTheDocument();
    expect(screen.getByText("思考 1.2s")).toBeInTheDocument();
    expect(screen.getByText("read_file · src/a.ts")).toBeInTheDocument();
    const first = document.querySelector<HTMLElement>("[data-trace-item-head]");
    expect(first).not.toBeNull();
    expect(first?.getAttribute("aria-expanded")).toBe("false");
    expect(document.querySelector("[data-trace-item-detail]")?.className).toContain("hidden");
    fireEvent.click(first!);
    expect(first?.getAttribute("aria-expanded")).toBe("true");
    expect(document.querySelector("[data-trace-item-detail]")?.className).not.toContain("hidden");
  });

  it("closes the panel on outside click and Escape, restoring focus to the chip", () => {
    const entries: ChatEntry[] = [
      msg("m1", "user", "问题"),
      call("c1", "read_file", { path: "src/a.ts" }),
      msg("m2", "assistant", "回答"),
    ];
    renderWithProviders(<MessageList entries={entries} streamingId={null} />);
    const chip = screen.getByTestId("trace-chip");
    fireEvent.click(chip);
    expect(screen.getByTestId("trace-panel")).toBeInTheDocument();
    fireEvent.mouseDown(document.body);
    expect(screen.queryByTestId("trace-panel")).toBeNull();

    fireEvent.click(chip);
    expect(screen.getByTestId("trace-panel")).toBeInTheDocument();
    fireEvent.keyDown(document, { key: "Escape" });
    expect(screen.queryByTestId("trace-panel")).toBeNull();
    expect(chip).toHaveFocus();
  });

  it("keeps at most one chip panel open at a time across history messages", () => {
    const entries: ChatEntry[] = [
      msg("m1", "user", "一"),
      call("c1", "read_file", { path: "src/a.ts" }),
      msg("m2", "assistant", "答一"),
      msg("m3", "user", "二"),
      call("c2", "grep", { pattern: "x" }),
      msg("m4", "assistant", "答二"),
    ];
    renderWithProviders(<MessageList entries={entries} streamingId={null} />);
    const chips = screen.getAllByTestId("trace-chip");
    expect(chips).toHaveLength(2);
    fireEvent.click(chips[0]!);
    expect(screen.getByTestId("trace-panel")).toBeInTheDocument();
    expect(screen.getByText("read_file · src/a.ts")).toBeInTheDocument();
    fireEvent.click(chips[1]!);
    expect(screen.getAllByTestId("trace-panel")).toHaveLength(1);
    expect(screen.queryByText("read_file · src/a.ts")).toBeNull();
    expect(screen.getByText(/grep/)).toBeInTheDocument();
  });

  it("shows failure count on the chip and failure badge in the timeline", () => {
    renderWithProviders(<ControlledChip items={makeItems()} />);
    const chip = screen.getByTestId("trace-chip");
    expect(chip).toHaveTextContent("已思考 2.1s");
    expect(chip).toHaveTextContent("已调用 1 次工具");
    expect(chip).toHaveTextContent("1 项失败");
    fireEvent.click(chip);
    expect(screen.getByTestId("trace-panel")).toBeInTheDocument();
    expect(screen.getByText("工具失败")).toBeInTheDocument();
    expect(screen.getByText("read_file · stderr: bad")).toBeInTheDocument();
  });

  it("supports ArrowUp/ArrowDown/Home/End across enabled timeline item heads", () => {
    const items: TraceItem[] = [
      ...makeItems(),
      { key: "k4", kind: "tool_call", status: "running", tool: "grep" },
    ];
    renderWithProviders(<TraceTimeline items={items} />);
    const heads = Array.from(document.querySelectorAll<HTMLButtonElement>("[data-trace-item-head]"));
    expect(heads).toHaveLength(4);
    expect(heads[3]?.disabled).toBe(true);
    heads[0]?.focus();
    fireEvent.keyDown(heads[0]!, { key: "ArrowDown" });
    expect(heads[1]).toHaveFocus();
    fireEvent.keyDown(heads[1]!, { key: "End" });
    expect(heads[2]).toHaveFocus();
    fireEvent.keyDown(heads[2]!, { key: "Home" });
    expect(heads[0]).toHaveFocus();
    fireEvent.keyDown(heads[0]!, { key: "ArrowUp" });
    expect(heads[0]).toHaveFocus();
  });

  it("uses only semantic theme tokens", () => {
    const { container } = renderWithProviders(<ControlledChip items={makeItems()} />);
    fireEvent.click(screen.getByTestId("trace-chip"));
    expect(scanRawPaletteClasses(container)).toEqual([]);
  });
});
