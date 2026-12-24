import type { ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { Icon } from "../../components/ui/Icon/Icon";
import { TraceTimeline } from "./TraceTimeline";
import {
  formatTraceDuration,
  summarizeTrace,
  traceDomKey,
  traceTotalDurationMs,
  type TraceItem,
} from "./traceModel";

export interface TraceChipProps {
  traceId: string;
  items: TraceItem[];
  open: boolean;
  onToggle: (traceId: string, nextOpen: boolean) => void;
}

/**
 * Collapsed summary chip floating above an assistant bubble. Grayed pill;
 * clicking expands the shared TraceTimeline in-flow between chip and bubble.
 */
export function TraceChip({ traceId, items, open, onToggle }: TraceChipProps): ReactNode {
  const { t } = useTranslation();
  if (items.length === 0) return null;
  const summary = summarizeTrace(items);
  const parts: string[] = [];
  if (summary.reasoningCount > 0) {
    if (summary.reasoningMs > 0) {
      parts.push(t("chat.trace.chip.reasoned", { duration: formatTraceDuration(summary.reasoningMs) }));
    } else if (summary.reasoningRunning) {
      parts.push(t("chat.trace.chip.reasoning"));
    } else {
      parts.push(t("chat.trace.chip.reasonedNoDuration"));
    }
  }
  if (summary.toolCallCount > 0) {
    parts.push(t("chat.trace.chip.tools", { count: summary.toolCallCount }));
  }
  if (parts.length === 0) parts.push(t("chat.trace.chip.fallback"));
  if (summary.running && !summary.reasoningRunning) parts.push(t("chat.trace.chip.running"));
  const joined = parts.join(" · ");
  const failText = summary.failCount > 0 ? t("chat.trace.chip.failures", { count: summary.failCount }) : "";
  const ariaSummary = failText === "" ? joined : `${joined} · ${failText}`;
  const domKey = traceDomKey(traceId);
  const panelId = `trace-panel-${domKey}`;
  const chipId = `trace-chip-${domKey}`;
  const ariaLabel = open
    ? t("chat.trace.chip.collapseAria", { summary: ariaSummary })
    : t("chat.trace.chip.expandAria", { summary: ariaSummary });
  const lead = summary.running ? (
    <span aria-hidden="true" className="size-1.5 shrink-0 rounded-full bg-ink-muted motion-safe:animate-pulse" />
  ) : (
    <span aria-hidden="true" className="flex shrink-0 text-ink-muted">
      <Icon name="sparkles" size={12} strokeWidth={1.7} />
    </span>
  );
  return (
    <div className="flex min-w-0 max-w-full flex-col items-start" data-trace-wrap={traceId}>
      <button
        id={chipId}
        type="button"
        data-testid="trace-chip"
        aria-expanded={open}
        aria-controls={panelId}
        aria-label={ariaLabel}
        onClick={() => onToggle(traceId, !open)}
        className={`relative z-10 -mb-[7px] ml-2.5 inline-flex h-6 max-w-full items-center gap-1.5 rounded-full border px-2.5 text-[11px] transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ink-accent ${
          open
            ? "border-ink-muted/45 bg-surface-overlay/45 text-ink"
            : "border-ink-muted/30 bg-surface-raised/70 text-ink-muted hover:bg-surface-overlay/45 hover:text-ink"
        }`}
      >
        {lead}
        <span className="min-w-0 truncate">{joined}</span>
        {failText !== "" && <span className="shrink-0 font-semibold text-state-danger/75">· {failText}</span>}
        <span
          aria-hidden="true"
          className={`flex shrink-0 transition-transform ${open ? "rotate-180" : ""}`}
        >
          <Icon name="chevron-down" size={11} />
        </span>
      </button>
      {open && (
        <div
          id={panelId}
          role="region"
          aria-label={t("chat.trace.panel.title")}
          data-testid="trace-panel"
          className="mt-2.5 mb-2 max-h-[360px] w-[540px] max-w-full animate-draw-in overflow-auto rounded-lg border border-divider bg-surface-raised px-3 py-2 shadow-sm"
        >
          <div className="mb-1.5 flex items-baseline gap-1.5 border-b border-dashed border-divider px-0.5 pb-1.5 text-[11px] text-ink-muted">
            <span className="font-semibold tracking-wide text-ink">{t("chat.trace.panel.title")}</span>
            <span className="ml-auto font-mono text-[10px]">
              {t("chat.trace.panel.meta", {
                count: items.length,
                duration: formatTraceDuration(traceTotalDurationMs(items)),
              })}
            </span>
          </div>
          <TraceTimeline items={items} />
        </div>
      )}
    </div>
  );
}
