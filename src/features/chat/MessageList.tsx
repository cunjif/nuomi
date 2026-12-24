import type { ReactNode } from "react";
import { useEffect, useState } from "react";
import { useVirtualizer } from "@tanstack/react-virtual";
import { useStickToBottom } from "../../components/ui/useStickToBottom";
import { Bubble } from "./Bubble";
import { SpeakerAside } from "./SpeakerAside";
import { TraceChip } from "./TraceChip";
import { AuthorizationBubble } from "./AuthorizationBubble";
import { buildChatRows, traceDomKey, type ChatRow } from "./traceModel";
import type { AuthorizationRequest } from "./useAuthorizationStream";
import type { ChatEntry } from "./useSessionStream";

/** Top padding of the scroll container. The Agent-detail `···` button is
 *  an embedded in-flow row above the scroller (ConversationView), not an
 *  overlay — no headroom is needed. */
const SCROLL_PT = "pt-1";

interface MessageListProps {
  entries: ChatEntry[];
  streamingId: string | null;
  /** Rendered INSIDE the scroll container after the messages — the agent
   * turn row (status pill / turn notice). Living in the scroll flow is
   * what keeps it above the composer: it can never overflow into the
   * composer's band the way an absolutely-positioned or h-full-sibling
   * pill could. */
  footer?: ReactNode;
  /** Swaps when the footer content changes (pill ↔ notice ↔ none) —
   * re-triggers stick-to-bottom so the new row scrolls into view. */
  footerKey?: string | null;
  /** Bound Role Agent display name (conversation participantAgents[0]). */
  agentName?: string | null;
  /** Palette seed for the agent avatar (participantAgents[0].id). */
  agentSeed?: string | null;
  /** Called when the user clicks the reply button on a message. */
  onQuote?: (seq: number) => void;
  /** Called when the user clicks a quote preview inside a message. */
  onQuoteClick?: (seq: number) => void;
  /** Called when the user clicks "rollback to here" on a user message. */
  onRollback?: (seq: number) => void;
  /** BTW side question anchored at a message (ADR-0047). */
  onBtw?: (seq: number) => void;
  /** Authorization requests rendered in the flow after the messages
   * (chat_rich_bind 5.4.1-3a — in-bubble authorization). */
  authorizations?: AuthorizationRequest[];
  /** Controlled clock for the timeout-reminder derivation (tests). */
  authorizationNow?: number;
  /** Refresh hook after a resolution lands (invalidates the stream). */
  onAuthorizationResolved?: () => void;
  /** Active turn owns unclaimed trailing intermediates via the status capsule. */
  suppressTrailingTrace?: boolean;
}

/** Plain list below the threshold; virtualized above it (AC11). */
const VIRTUALIZE_THRESHOLD = 100;

/** User-side classifier for role-gap grouping: tool traffic belongs to
 *  the agent side, so only user messages flip the speaker. */
function rowMessageSide(row: ChatRow | undefined): "user" | "agent" | null {
  if (row === undefined || row.kind !== "message" || row.entry.kind !== "message") return null;
  return row.entry.role === "user" ? "user" : "agent";
}

/** A message row opens a gap when the previous message row spoke as the
 *  other side (user ↔ agent) — WeChat-style breathing room between parties. */
function opensRowRoleGap(rows: ChatRow[], index: number): boolean {
  const side = rowMessageSide(rows[index]);
  if (side === null) return false;
  for (let i = index - 1; i >= 0; i -= 1) {
    const prevSide = rowMessageSide(rows[i]);
    if (prevSide !== null) return prevSide !== side;
  }
  return false;
}

export function MessageList({ entries, streamingId, footer, footerKey, agentName, agentSeed, onQuote, onQuoteClick, onRollback, onBtw, authorizations, authorizationNow, onAuthorizationResolved, suppressTrailingTrace = false }: MessageListProps): ReactNode {
  const virtualized = entries.length > VIRTUALIZE_THRESHOLD;
  const { scrollRef, scrollToBottomIfStuck } = useStickToBottom({ rebindKey: virtualized });
  const rows = buildChatRows(entries, { suppressTrailingTrace });

  // WeChat-style bubble toolbar: at most one bubble's toolbar is open at a
  // time; the id tracks which entry owns it.
  const [toolbarEntryId, setToolbarEntryId] = useState<string | null>(null);
  const [openTraceId, setOpenTraceId] = useState<string | null>(null);

  // Clicking anywhere outside a message row closes the open toolbar.
  useEffect(() => {
    if (toolbarEntryId === null) return;
    const onDocMouseDown = (e: MouseEvent) => {
      if ((e.target as HTMLElement).closest("[data-entry-id]") === null) {
        setToolbarEntryId(null);
      }
    };
    document.addEventListener("mousedown", onDocMouseDown);
    return () => document.removeEventListener("mousedown", onDocMouseDown);
  }, [toolbarEntryId]);

  // Only one trace chip panel is open at a time; clicks outside any trace
  // wrap (and Esc) collapse it and return focus to the chip.
  useEffect(() => {
    if (openTraceId === null) return;
    const onDocMouseDown = (e: MouseEvent) => {
      const target = e.target as HTMLElement | null;
      if (target === null || target.closest("[data-trace-wrap]") !== null) return;
      setOpenTraceId(null);
    };
    document.addEventListener("mousedown", onDocMouseDown);
    return () => document.removeEventListener("mousedown", onDocMouseDown);
  }, [openTraceId]);

  useEffect(() => {
    if (openTraceId === null) return;
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      const chip = document.getElementById(`trace-chip-${traceDomKey(openTraceId)}`);
      setOpenTraceId(null);
      chip?.focus();
    };
    document.addEventListener("keydown", onKeyDown);
    return () => document.removeEventListener("keydown", onKeyDown);
  }, [openTraceId]);

  // Snap to the latest message whenever the list grows or the streaming
  // bubble updates — but only while the user is following the tail.
  const lastText = entries[entries.length - 1]?.text ?? "";
  useEffect(() => {
    scrollToBottomIfStuck();
  }, [rows.length, lastText, streamingId, virtualized, footerKey, scrollToBottomIfStuck]);

  const virtualizer = useVirtualizer({
    count: rows.length,
    getScrollElement: () => scrollRef.current,
    estimateSize: () => 56,
    overscan: 10,
    enabled: virtualized,
  });

  const handleTraceToggle = (traceId: string, nextOpen: boolean): void => {
    setOpenTraceId(nextOpen ? traceId : null);
  };

  const renderRowContent = (row: ChatRow, rowIndex: number): ReactNode => {
    if (row.kind === "orphan_trace") {
      return (
        <div className="flex gap-2 px-3 py-1">
          <SpeakerAside name={agentName ?? "assistant"} seed={agentSeed} />
          <div className="flex min-w-0 max-w-[80%] flex-col items-start">
            <TraceChip
              traceId={row.traceId}
              items={row.traceItems}
              open={openTraceId === row.traceId}
              onToggle={handleTraceToggle}
            />
          </div>
        </div>
      );
    }
    const entry = row.entry;
    return (
      <Bubble
        entry={entry}
        streaming={entry.id === streamingId}
        agentName={agentName}
        agentSeed={agentSeed}
        onQuote={onQuote}
        onQuoteClick={onQuoteClick}
        onRollback={onRollback}
        onBtw={onBtw}
        toolbarOpen={toolbarEntryId === entry.id}
        onToolbarToggle={() => setToolbarEntryId((prev) => (prev === entry.id ? null : entry.id))}
        onToolbarClose={() => setToolbarEntryId(null)}
        roleGap={opensRowRoleGap(rows, rowIndex)}
        trace={row.traceId !== null ? { traceId: row.traceId, items: row.traceItems } : null}
        traceOpen={row.traceId !== null && openTraceId === row.traceId}
        onTraceToggle={handleTraceToggle}
      />
    );
  };

  if (!virtualized) {
    return (
      <div ref={scrollRef} data-testid="message-scroll" className={`min-h-0 h-full overflow-y-auto ${SCROLL_PT} pb-2`}>
        {rows.map((row, index) => (
          <div
            key={row.kind === "message" ? row.entry.id : row.traceId}
            data-entry-id={row.kind === "message" ? row.entry.id : undefined}
          >
            {renderRowContent(row, index)}
          </div>
        ))}
        {(authorizations ?? []).map((request) => (
          <AuthorizationBubble
            key={request.authorizationId}
            request={request}
            now={authorizationNow}
            onResolve={onAuthorizationResolved}
          />
        ))}
        {footer}
      </div>
    );
  }
  return (
    <div ref={scrollRef} data-testid="message-scroll" className={`min-h-0 h-full overflow-y-auto ${SCROLL_PT} pb-2`}>
      <div style={{ height: virtualizer.getTotalSize(), position: "relative" }}>
        {virtualizer.getVirtualItems().map((item) => {
          const row = rows[item.index];
          if (row === undefined) return null;
          return (
            <div
              key={row.kind === "message" ? row.entry.id : row.traceId}
              data-entry-id={row.kind === "message" ? row.entry.id : undefined}
              style={{
                position: "absolute",
                top: 0,
                left: 0,
                width: "100%",
                transform: `translateY(${item.start}px)`,
              }}
            >
              {renderRowContent(row, item.index)}
            </div>
          );
        })}
      </div>
      {footer}
    </div>
  );
}
