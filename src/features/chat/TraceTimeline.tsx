import type { KeyboardEvent, ReactNode } from "react";
import { useId, useState } from "react";
import { useTranslation } from "react-i18next";
import { Icon, type IconName } from "../../components/ui/Icon/Icon";
import {
  compactArgs,
  firstLine,
  formatTraceDuration,
  prettyArgs,
  truncateText,
  type TraceItem,
} from "./traceModel";

export interface TraceTimelineProps {
  items: TraceItem[];
  compact?: boolean;
}

function kindIcon(item: TraceItem): IconName {
  if (item.kind === "reasoning") return "sparkles";
  if (item.kind === "tool_call") return "tool";
  return item.error === true ? "warning" : "check";
}

function kindLabel(item: TraceItem, t: (key: string) => string): string {
  if (item.kind === "reasoning") return t("chat.trace.kind.reasoning");
  if (item.kind === "tool_call") return t("chat.trace.kind.toolCall");
  return item.error === true ? t("chat.trace.kind.failure") : t("chat.trace.kind.toolResult");
}

function traceItemTitle(item: TraceItem, t: (key: string, opts?: Record<string, string>) => string): string {
  if (item.kind === "reasoning") {
    if (item.status === "running") return t("chat.trace.item.thinkingRunning");
    if (item.durationMs !== undefined) {
      return t("chat.trace.item.thinkingDuration", { duration: formatTraceDuration(item.durationMs) });
    }
    return t("chat.trace.item.thinking");
  }
  if (item.kind === "tool_call") {
    const name = item.tool ?? t("chat.trace.kind.toolCall");
    return item.target ? `${name} · ${item.target}` : name;
  }
  const name = item.tool ?? t("chat.trace.kind.toolResult");
  return item.summary ? `${name} · ${item.summary}` : name;
}

function traceItemPreview(item: TraceItem, t: (key: string) => string): string {
  if (item.status === "running") {
    return item.kind === "reasoning" ? (item.summary ?? "") : t("chat.trace.item.executing");
  }
  if (item.kind === "reasoning") {
    return item.summary ?? truncateText(firstLine(item.text), 120);
  }
  if (item.kind === "tool_call") return compactArgs(item.argsJson);
  const rest = (item.text ?? "").split("\n").slice(1).join("\n").trim();
  return rest.length > 0 ? truncateText(rest.replace(/\n/g, " "), 120) : "";
}

interface TraceTimelineRowProps {
  item: TraceItem;
  compact: boolean;
  isLast: boolean;
}

function TraceTimelineRow({ item, compact, isLast }: TraceTimelineRowProps): ReactNode {
  const { t } = useTranslation();
  const [expanded, setExpanded] = useState(false);
  const detailId = useId();
  const running = item.status === "running";
  const title = traceItemTitle(item, t);
  const preview = traceItemPreview(item, t);
  const meta = running
    ? t("chat.trace.item.running")
    : item.durationMs !== undefined
      ? formatTraceDuration(item.durationMs)
      : "";
  const nodeTone =
    item.error === true
      ? "border-state-danger/55 text-state-danger"
      : item.kind === "reasoning"
        ? "border-ink-accent/55 text-ink-accent"
        : item.kind === "tool_result"
          ? "border-state-ok/50 text-state-ok"
          : "text-ink";
  const badgeTone =
    item.error === true
      ? "border-state-danger/60 text-state-danger"
      : item.kind === "reasoning"
        ? "border-ink-accent/60 text-ink-accent"
        : item.kind === "tool_result"
          ? "border-state-ok/55 text-state-ok"
          : "border-ink-muted/60 text-ink-muted";
  const detail =
    item.kind === "tool_call" ? (
      <pre className="m-0 whitespace-pre-wrap break-words font-mono text-[11px]">{prettyArgs(item.argsJson)}</pre>
    ) : item.kind === "reasoning" ? (
      <div className="whitespace-pre-wrap break-words">{item.text ?? item.summary ?? ""}</div>
    ) : (
      <pre className="m-0 whitespace-pre-wrap break-words font-mono text-[11px]">{item.text ?? ""}</pre>
    );
  return (
    <li
      className={`relative flex gap-1.5 ${isLast ? "pb-0.5" : compact ? "pb-2" : "pb-2.5"}`}
      data-trace-kind={item.kind}
      data-trace-status={item.status}
    >
      {!isLast && (
        <span
          aria-hidden="true"
          className="absolute bottom-0 left-[8.5px] top-[18px] border-l border-dashed border-divider"
        />
      )}
      <span
        aria-hidden="true"
        className={`relative z-[1] flex size-[18px] shrink-0 items-center justify-center rounded-full border bg-surface-overlay ${nodeTone}`}
      >
        <Icon name={kindIcon(item)} size={12} strokeWidth={1.7} />
        {running && (
          <span className="absolute -inset-[3px] rounded-full border border-current opacity-55 motion-safe:animate-pulse" />
        )}
      </span>
      <div className="min-w-0 flex-1">
        <button
          type="button"
          disabled={running}
          aria-expanded={expanded}
          aria-controls={detailId}
          data-trace-item-head="true"
          onClick={() => setExpanded((prev) => !prev)}
          className="flex w-full cursor-default items-center gap-1.5 rounded-md border-0 bg-transparent px-0.5 py-px text-left text-[12.5px] text-ink hover:bg-surface-overlay/60 focus-visible:ring-2 focus-visible:ring-ink-accent disabled:cursor-default disabled:opacity-100 disabled:hover:bg-transparent"
        >
          <span
            className={`shrink-0 rounded-full border border-dashed px-1.5 text-[10px] leading-[15px] ${badgeTone}`}
          >
            {kindLabel(item, t)}
          </span>
          <span className="min-w-0 truncate font-semibold">{title}</span>
          {meta !== "" && (
            <span
              className={`ml-auto shrink-0 text-[10.5px] ${
                running ? "font-semibold text-ink-accent" : "font-mono text-ink-muted"
              }`}
            >
              {meta}
            </span>
          )}
          {!running && (
            <span
              aria-hidden="true"
              className={`flex shrink-0 text-ink-muted transition-transform ${
                expanded ? "rotate-180" : ""
              }`}
            >
              <Icon name="chevron-down" size={12} />
            </span>
          )}
        </button>
        {preview !== "" && (
          <p
            className={`mx-0.5 mt-0.5 mb-0 leading-relaxed text-ink-muted ${
              compact ? "line-clamp-1 text-[11.5px]" : "line-clamp-2 text-xs"
            }`}
          >
            {preview}
          </p>
        )}
        <div
          id={detailId}
          data-trace-item-detail="true"
          className={`${expanded ? "" : "hidden"} mt-1.5 mb-1 ml-0.5 max-h-[220px] overflow-auto rounded-md border border-dashed border-divider bg-surface-overlay px-2.5 py-2 text-[11.5px] leading-relaxed text-ink`}
        >
          {detail}
        </div>
      </div>
    </li>
  );
}

/** Timeline of intermediate reasoning / tool events. Shared by the status
 *  capsule and the floating chip panel (compact variant). */
export function TraceTimeline({ items, compact = false }: TraceTimelineProps): ReactNode {
  const { t } = useTranslation();
  const onKeyDown = (e: KeyboardEvent<HTMLDivElement>): void => {
    if (!["ArrowDown", "ArrowUp", "Home", "End"].includes(e.key)) return;
    const target = e.target;
    if (!(target instanceof HTMLElement) || !target.matches("[data-trace-item-head]")) return;
    const heads = Array.from(
      e.currentTarget.querySelectorAll<HTMLButtonElement>("[data-trace-item-head]:not([disabled])"),
    );
    const idx = heads.indexOf(target as HTMLButtonElement);
    if (idx < 0 || heads.length === 0) return;
    let next = idx;
    if (e.key === "ArrowDown") next = Math.min(heads.length - 1, idx + 1);
    else if (e.key === "ArrowUp") next = Math.max(0, idx - 1);
    else if (e.key === "Home") next = 0;
    else next = heads.length - 1;
    e.preventDefault();
    heads[next]?.focus();
  };
  if (items.length === 0) return null;
  return (
    <div onKeyDown={onKeyDown} data-testid="trace-timeline" data-compact={compact ? "true" : undefined}>
      <ol className="m-0 list-none p-0" aria-label={t("chat.trace.timelineLabel")}>
        {items.map((item, index) => (
          <TraceTimelineRow
            key={item.key}
            item={item}
            compact={compact}
            isLast={index === items.length - 1}
          />
        ))}
      </ol>
    </div>
  );
}
