import type { ChatEntry } from "./useSessionStream";

export type TraceItemKind = "reasoning" | "tool_call" | "tool_result";
export type TraceItemStatus = "running" | "done" | "error";

/** Normalized intermediate item rendered by the timeline (reasoning, tool call, tool result). */
export interface TraceItem {
  key: string;
  kind: TraceItemKind;
  status: TraceItemStatus;
  tool?: string;
  target?: string;
  argsJson?: string;
  /** Full reasoning / tool result text. */
  text?: string;
  /** One-line preview (reasoning summary or first result line). */
  summary?: string;
  durationMs?: number;
  error?: boolean;
}

export interface TraceSummary {
  reasoningCount: number;
  reasoningMs: number;
  reasoningRunning: boolean;
  toolCallCount: number;
  resultCount: number;
  failCount: number;
  running: boolean;
}

export type ChatRow =
  | { kind: "message"; entry: ChatEntry; traceId: string | null; traceItems: TraceItem[] }
  | { kind: "orphan_trace"; traceId: string; traceItems: TraceItem[] };

export function isTraceEntry(entry: ChatEntry): boolean {
  return entry.kind === "thought" || entry.kind === "tool_call" || entry.kind === "tool_result";
}

export function firstLine(text: string | undefined): string {
  if (!text) return "";
  const idx = text.indexOf("\n");
  return (idx >= 0 ? text.slice(0, idx) : text).trim();
}

export function truncateText(text: string, max: number): string {
  const trimmed = text.trim();
  return trimmed.length > max ? `${trimmed.slice(0, max)}…` : trimmed;
}

export function formatTraceDuration(ms: number | undefined): string {
  return `${((ms ?? 0) / 1000).toFixed(1)}s`;
}

/** First string-valued argument as a short target summary. */
export function toolTargetSummary(argsJson: string | undefined): string | null {
  if (argsJson === undefined) return null;
  try {
    const parsed: unknown = JSON.parse(argsJson);
    if (typeof parsed !== "object" || parsed === null) return null;
    for (const value of Object.values(parsed as Record<string, unknown>)) {
      if (typeof value === "string" && value.trim().length > 0) {
        return truncateText(value, 24);
      }
    }
  } catch {
    // malformed args: no target summary
  }
  return null;
}

export function prettyArgs(argsJson: string | undefined): string {
  if (argsJson === undefined) return "{}";
  try {
    return JSON.stringify(JSON.parse(argsJson), null, 2);
  } catch {
    return argsJson;
  }
}

export function compactArgs(argsJson: string | undefined): string {
  if (argsJson === undefined) return "{}";
  try {
    return JSON.stringify(JSON.parse(argsJson));
  } catch {
    return argsJson;
  }
}

/** Converts a batch of raw intermediate entries into display items. */
export function intermediateEntriesToTraceItems(
  entries: ChatEntry[],
  keyPrefix: string,
  options: { markUnmatchedRunning: boolean },
): TraceItem[] {
  const items: TraceItem[] = [];
  const pending: { item: TraceItem; callId?: string }[] = [];
  for (const entry of entries) {
    if (entry.kind === "thought") {
      const text = entry.content ?? "";
      items.push({
        key: `${keyPrefix}:${entry.id}`,
        kind: "reasoning",
        status: "done",
        text,
        summary: entry.summary ?? truncateText(firstLine(text), 90),
        durationMs: entry.durationMs,
      });
      continue;
    }
    if (entry.kind === "tool_call") {
      const item: TraceItem = {
        key: `${keyPrefix}:${entry.id}`,
        kind: "tool_call",
        status: options.markUnmatchedRunning ? "running" : "done",
        tool: entry.tool,
        target: toolTargetSummary(entry.argsJson) ?? undefined,
        argsJson: entry.argsJson,
      };
      items.push(item);
      pending.push({ item, callId: entry.callId });
      continue;
    }
    if (entry.kind === "tool_result") {
      let match = -1;
      if (entry.callId !== undefined) {
        match = pending.findIndex((p) => p.callId !== undefined && p.callId === entry.callId);
      }
      if (match < 0 && entry.tool !== undefined) {
        match = pending.findIndex((p) => p.item.tool === entry.tool);
      }
      if (match < 0 && pending.length > 0) match = 0;
      const matched = match >= 0 ? pending.splice(match, 1)[0] : undefined;
      if (matched !== undefined) matched.item.status = "done";
      const text = entry.content ?? "";
      items.push({
        key: `${keyPrefix}:${entry.id}`,
        kind: "tool_result",
        status: entry.error ? "error" : "done",
        error: entry.error === true,
        tool: entry.tool ?? matched?.item.tool,
        text,
        summary: truncateText(firstLine(text), 60),
      });
    }
  }
  if (options.markUnmatchedRunning && items.length > 0) {
    const last = items[items.length - 1]!;
    if (last.kind === "reasoning" && last.status === "done") last.status = "running";
  }
  return items;
}

export function summarizeTrace(items: TraceItem[]): TraceSummary {
  let reasoningCount = 0;
  let reasoningMs = 0;
  let reasoningRunning = false;
  let toolCallCount = 0;
  let resultCount = 0;
  let failCount = 0;
  let running = false;
  for (const item of items) {
    const isRunning = item.status === "running";
    if (isRunning) running = true;
    if (item.error === true) failCount += 1;
    if (item.kind === "reasoning") {
      reasoningCount += 1;
      if (isRunning) reasoningRunning = true;
      else reasoningMs += item.durationMs ?? 0;
    } else if (item.kind === "tool_call") {
      toolCallCount += 1;
    } else {
      resultCount += 1;
    }
  }
  return { reasoningCount, reasoningMs, reasoningRunning, toolCallCount, resultCount, failCount, running };
}

export function traceTotalDurationMs(items: TraceItem[]): number {
  return items.reduce((total, item) => total + (item.durationMs ?? 0), 0);
}

/**
 * Groups the entry stream into message rows with their immediately-preceding
 * intermediate items. Unclaimed trailing intermediates become an orphan trace
 * row unless suppressed (active turn owns them via the status capsule).
 */
export function buildChatRows(
  entries: ChatEntry[],
  options: { suppressTrailingTrace?: boolean } = {},
): ChatRow[] {
  const rows: ChatRow[] = [];
  let buffer: ChatEntry[] = [];
  const flushOrphan = (suffix: string): void => {
    if (buffer.length === 0) return;
    const traceId = `trace-orphan-${suffix}`;
    rows.push({
      kind: "orphan_trace",
      traceId,
      traceItems: intermediateEntriesToTraceItems(buffer, traceId, { markUnmatchedRunning: false }),
    });
    buffer = [];
  };
  for (const entry of entries) {
    if (isTraceEntry(entry)) {
      buffer.push(entry);
      continue;
    }
    if (entry.kind === "message" && entry.role === "assistant") {
      // Tool-call loop steps persist an assistant row with empty content
      // alongside tool calls; skip it so intermediate items keep accruing
      // until the visible final answer bubble.
      if ((entry.text ?? "").trim() === "") continue;
      const traceId = buffer.length > 0 ? `trace-${entry.id}` : null;
      const traceItems =
        traceId !== null
          ? intermediateEntriesToTraceItems(buffer, traceId, { markUnmatchedRunning: false })
          : [];
      rows.push({ kind: "message", entry, traceId, traceItems });
      buffer = [];
      continue;
    }
    if (buffer.length > 0) {
      if (options.suppressTrailingTrace === true) buffer = [];
      else flushOrphan(entry.id);
    }
    rows.push({ kind: "message", entry, traceId: null, traceItems: [] });
  }
  if (buffer.length > 0 && options.suppressTrailingTrace !== true) {
    flushOrphan(`tail-${buffer[0]!.id}`);
  }
  return rows;
}

export function traceDomKey(traceId: string): string {
  return traceId.replace(/[^a-zA-Z0-9_-]/g, "-");
}
