import { describe, expect, it } from "vitest";
import type { ChatEntry } from "./useSessionStream";
import {
  buildChatRows,
  intermediateEntriesToTraceItems,
  summarizeTrace,
  toolTargetSummary,
  traceDomKey,
} from "./traceModel";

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

describe("traceModel — intermediate entries → timeline items", () => {
  it("maps thought / tool_call / tool_result and pairs call → result", () => {
    const items = intermediateEntriesToTraceItems(
      [
        thought("t1", "先检查状态机", 1200),
        call("c1", "read_file", { path: "src/a.ts" }),
        result("r1", "line1\nline2", { tool: "read_file" }),
      ],
      "tr",
      { markUnmatchedRunning: true },
    );
    expect(items).toHaveLength(3);
    expect(items[0]).toMatchObject({ kind: "reasoning", status: "done", durationMs: 1200, summary: "先检查状态机" });
    expect(items[1]).toMatchObject({ kind: "tool_call", status: "done", tool: "read_file", target: "src/a.ts" });
    expect(items[2]).toMatchObject({ kind: "tool_result", status: "done", error: false, tool: "read_file", summary: "line1" });
  });

  it("marks unmatched tool calls running for live capsule traces and done for history", () => {
    const live = intermediateEntriesToTraceItems([call("c1", "grep")], "tr", { markUnmatchedRunning: true });
    expect(live[0]?.status).toBe("running");
    const history = intermediateEntriesToTraceItems([call("c1", "grep")], "tr", { markUnmatchedRunning: false });
    expect(history[0]?.status).toBe("done");
  });

  it("flags failed tool results and falls back to the pending call", () => {
    const items = intermediateEntriesToTraceItems(
      [call("c1", "exec_command", { cmd: "npm test" }), result("r1", "boom", { error: true, callId: "call-1" })],
      "tr",
      { markUnmatchedRunning: true },
    );
    expect(items[0]?.status).toBe("done");
    expect(items[1]).toMatchObject({ status: "error", error: true, tool: "exec_command", summary: "boom" });
  });

  it("summarizes reasoning duration, tool/result counts, failures and running state", () => {
    const items = intermediateEntriesToTraceItems(
      [
        thought("t1", "a", 1500),
        call("c1", "read_file"),
        result("r1", "ok"),
        call("c2", "exec_command"),
        result("r2", "failed", { error: true }),
      ],
      "tr",
      { markUnmatchedRunning: false },
    );
    expect(summarizeTrace(items)).toEqual({
      reasoningCount: 1,
      reasoningMs: 1500,
      reasoningRunning: false,
      toolCallCount: 2,
      resultCount: 2,
      failCount: 1,
      running: false,
    });
  });

  it("extracts the first string argument as the tool target and sanitizes DOM keys", () => {
    expect(toolTargetSummary(JSON.stringify({ path: "src/main.ts", limit: 10 }))).toBe("src/main.ts");
    expect(toolTargetSummary("{bad json")).toBeNull();
    expect(traceDomKey("trace-__streaming__:live-c0")).toBe("trace-__streaming__-live-c0");
  });
});

describe("traceModel — grouping entries under message rows", () => {
  it("attaches intermediates to the next assistant message and hides them as standalone rows", () => {
    const rows = buildChatRows([
      msg("m1", "user", "question"),
      thought("t1", "thinking", 800),
      call("c1", "read_file", { path: "src/a.ts" }),
      result("r1", "ok"),
      msg("m2", "assistant", "answer"),
    ]);
    expect(rows).toHaveLength(2);
    expect(rows[1]).toMatchObject({ kind: "message", traceId: "trace-m2" });
    if (rows[1]?.kind === "message") {
      expect(rows[1].traceItems).toHaveLength(3);
    }
  });

  it("emits an orphan trace row for unclaimed trailing items unless suppressed", () => {
    const entries = [msg("m1", "user", "q"), call("c1", "read_file")];
    const withTail = buildChatRows(entries);
    expect(withTail).toHaveLength(2);
    expect(withTail[1]).toMatchObject({ kind: "orphan_trace", traceId: "trace-orphan-tail-c1" });

    const suppressed = buildChatRows(entries, { suppressTrailingTrace: true });
    expect(suppressed).toHaveLength(1);
    expect(suppressed[0]).toMatchObject({ kind: "message", traceId: null });
  });

  it("keeps accruing intermediates across empty tool-step assistant rows", () => {
    const rows = buildChatRows([
      msg("m1", "user", "q"),
      thought("t1", "step 1", 500),
      call("c1", "read_file"),
      msg("mid", "assistant", ""),
      result("r1", "ok"),
      thought("t2", "step 2", 400),
      msg("m2", "assistant", "final answer"),
    ]);
    expect(rows).toHaveLength(2);
    const finalRow = rows[1];
    expect(finalRow).toMatchObject({ kind: "message", traceId: "trace-m2" });
    if (finalRow?.kind === "message") {
      expect(finalRow.traceItems).toHaveLength(4);
      expect(finalRow.entry.text).toBe("final answer");
    }
  });

  it("flushes buffered intermediates before a following user message", () => {
    const rows = buildChatRows([msg("m1", "user", "q1"), call("c1", "read_file"), msg("m2", "user", "q2")]);
    expect(rows.map((r) => r.kind)).toEqual(["message", "orphan_trace", "message"]);
    const middle = rows[1];
    expect(middle?.kind).toBe("orphan_trace");
    if (middle?.kind === "orphan_trace") expect(middle.traceId).toBe("trace-orphan-m2");
  });
});
