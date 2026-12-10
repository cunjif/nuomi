/**
 * BTW side-question panel (ADR-0047 P0-6).
 *
 * A side question never enters the conversation: the answer lives in this
 * panel only, the audit row is a `btw` / `steward.btw` event, and the
 * transcript/queue are untouched. Streaming deltas arrive on the session
 * channel (`session.btw_delta` / `steward.btw_delta`).
 */
import { useCallback, useEffect, useRef, useState, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { useMutation } from "@tanstack/react-query";
import { ipc } from "../../lib/ipc/client";
import { sessionChannel, type DomainEvent } from "../../lib/events/types";
import { useDomainEvents } from "../../lib/events/useDomainEvents";
import { asRecord, asString } from "../../lib/events/payload";
import { toast } from "../../lib/store/toastStore";

export interface BtwMember {
  id: string;
  name: string;
}

/** One side-question exchange inside the panel (never persisted as a turn). */
interface BtwExchange {
  question: string;
  answer: string;
  streamed: string;
}

function patchLast(
  list: BtwExchange[],
  fn: (exchange: BtwExchange) => BtwExchange,
): BtwExchange[] {
  const last = list[list.length - 1];
  if (last === undefined) return list;
  const next = list.slice();
  next[next.length - 1] = fn(last);
  return next;
}

interface BtwPanelProps {
  sessionId: string;
  /** Group-chat participants; more than one requires an explicit choice. */
  members?: BtwMember[];
  initialQuestion?: string;
  /** Bubble anchor: history stops at this event seq (inclusive). */
  contextSeq?: number;
  /** Text of the anchored bubble, shown so the user sees what they asked about. */
  contextText?: string;
  /** Promote an exchange to a real user turn (ADR-0047 P2). */
  onPromote?: (exchange: BtwExchangeSummary) => Promise<void>;
  /** Create a backlog task from an exchange (ADR-0047 P2). */
  onDispatchTask?: (exchange: BtwExchangeSummary) => Promise<void>;
  onClose: () => void;
}

export interface BtwExchangeSummary {
  question: string;
  answer: string;
}

function describeError(error: unknown): string {
  if (error instanceof Error) return error.message;
  if (typeof error === "object" && error !== null && "message" in error) {
    return String((error as { message: unknown }).message);
  }
  return String(error);
}

export function BtwPanel({
  sessionId,
  members,
  initialQuestion,
  contextSeq,
  contextText,
  onPromote,
  onDispatchTask,
  onClose,
}: BtwPanelProps): ReactNode {
  const { t } = useTranslation();
  const [question, setQuestion] = useState(initialQuestion ?? "");
  const [memberId, setMemberId] = useState<string | null>(
    members !== undefined && members.length === 1 ? (members[0]?.id ?? null) : null,
  );
  /** Panel-local thread: every side question and its answer (ADR-0047 P2). */
  const [exchanges, setExchanges] = useState<BtwExchange[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [action, setAction] = useState<"promote" | "task" | null>(null);
  const scrollRef = useRef<HTMLDivElement | null>(null);
  const btwIdRef = useRef<string | null>(null);
  const inputRef = useRef<HTMLTextAreaElement | null>(null);
  /** `/btw <question>` auto-sends once; a manual ask never re-triggers it. */
  const autoSentRef = useRef(false);

  useEffect(() => {
    inputRef.current?.focus();
  }, []);

  const onBatch = useCallback((batch: DomainEvent[]) => {
    for (const ev of batch) {
      if (ev.type !== "session.btw_delta" && ev.type !== "steward.btw_delta" &&
          ev.type !== "session.btw_done" && ev.type !== "steward.btw_done") {
        continue;
      }
      const p = asRecord(ev.payload);
      if (p === null) continue;
      const incoming = asString(p.btwId);
      if (btwIdRef.current !== null && incoming !== "" && incoming !== btwIdRef.current) {
        continue;
      }
      if (ev.type === "session.btw_delta" || ev.type === "steward.btw_delta") {
        const text = asString(p.text);
        if (text !== "") {
          setExchanges((prev) =>
            patchLast(prev, (ex) => ({ ...ex, streamed: ex.streamed + text })),
          );
        }
      } else {
        const done = asString(p.answer);
        if (done !== "") {
          setExchanges((prev) => patchLast(prev, (ex) => ({ ...ex, answer: done })));
        }
      }
    }
  }, []);
  useDomainEvents([sessionChannel(sessionId)], onBatch);

  const askMut = useMutation({
    mutationFn: (text: string) =>
      ipc.askSideQuestion(sessionId, text, memberId, contextSeq ?? null),
    onMutate: (text) => {
      setQuestion("");
      setExchanges((prev) => [...prev, { question: text, answer: "", streamed: "" }]);
      btwIdRef.current = null;
      setError(null);
    },
    onSuccess: (result) => {
      btwIdRef.current = result.id;
      setExchanges((prev) => patchLast(prev, (ex) => ({ ...ex, answer: result.answer })));
    },
    onError: (e) => setError(describeError(e)),
  });

  const canAsk =
    question.trim().length > 0 &&
    !askMut.isPending &&
    (members === undefined || members.length <= 1 || memberId !== null);

  const mutateRef = useRef(askMut.mutate);
  mutateRef.current = askMut.mutate;

  // `/btw <question>` already carries the question: send it immediately
  // instead of parking it in the input. A group chat still needs the member
  // choice first, so that case waits for the picker.
  useEffect(() => {
    const initial = (initialQuestion ?? "").trim();
    if (initial === "" || autoSentRef.current) return;
    if (members !== undefined && members.length > 1 && memberId === null) return;
    autoSentRef.current = true;
    mutateRef.current(initial);
  }, [initialQuestion, members, memberId]);

  const submit = (): void => {
    if (!canAsk) return;
    mutateRef.current(question.trim());
  };

  const runAction = (kind: "promote" | "task", exchange: BtwExchangeSummary): void => {
    const handler = kind === "promote" ? onPromote : onDispatchTask;
    if (handler === undefined || action !== null) return;
    setAction(kind);
    setError(null);
    void handler(exchange)
      .then(() => {
        toast.success(t(kind === "promote" ? "btw.promoted" : "btw.taskCreated"));
      })
      .catch((e) => setError(describeError(e)))
      .finally(() => setAction(null));
  };

  useEffect(() => {
    const el = scrollRef.current;
    if (el !== null) el.scrollTop = el.scrollHeight;
  }, [exchanges]);

  return (
    <div
      className="fixed inset-0 z-40 flex justify-end bg-surface-scrim/40"
      role="presentation"
      onClick={onClose}
    >
      <aside
        role="dialog"
        aria-modal="true"
        aria-label={t("btw.title")}
        className="flex h-full w-full max-w-md flex-col border-l border-ink-muted/40 bg-surface-raised shadow-xl"
        onClick={(e) => e.stopPropagation()}
        onKeyDown={(e) => {
          if (e.key === "Escape") onClose();
        }}
      >
        <header className="flex items-center justify-between border-b border-ink-muted/30 px-4 py-2">
          <div>
            <h3 className="text-sm font-semibold text-ink">{t("btw.title")}</h3>
            <p className="text-xs text-ink-muted">{t("btw.readOnlyHint")}</p>
          </div>
          <button
            type="button"
            onClick={onClose}
            aria-label={t("btw.close")}
            className="rounded px-2 py-1 text-xs text-ink-muted hover:bg-surface-overlay"
          >
            {t("common.close")}
          </button>
        </header>

        <div ref={scrollRef} className="min-h-0 flex-1 space-y-3 overflow-y-auto px-4 py-3">
          {contextSeq !== undefined && (
            <div className="rounded border-l-2 border-ink-accent/60 bg-surface-overlay/50 px-2 py-1.5">
              <div className="mb-0.5 text-[10px] uppercase tracking-wide text-ink-muted">
                {t("btw.contextFrom")}
              </div>
              <p className="max-h-24 overflow-y-auto whitespace-pre-wrap text-xs text-ink-muted">
                {contextText !== undefined && contextText !== ""
                  ? contextText
                  : t("btw.contextHint")}
              </p>
            </div>
          )}
          {exchanges.length === 0 && (
            <p className="text-xs text-ink-muted">{t("btw.emptyQuestion")}</p>
          )}
          {members !== undefined && members.length > 1 && (
            <label className="block text-xs text-ink-muted">
              {t("btw.memberLabel")}
              <select
                value={memberId ?? ""}
                onChange={(e) => setMemberId(e.target.value === "" ? null : e.target.value)}
                className="mt-1 w-full rounded border border-ink-muted/40 bg-surface px-2 py-1 text-sm text-ink"
              >
                <option value="">{t("btw.memberPlaceholder")}</option>
                {members.map((m) => (
                  <option key={m.id} value={m.id}>
                    {m.name}
                  </option>
                ))}
              </select>
            </label>
          )}

          {exchanges.map((ex, index) => {
            const isLast = index === exchanges.length - 1;
            const live = isLast && askMut.isPending && ex.answer === "";
            return (
              <div key={index} className="space-y-2">
                <p className="rounded bg-surface-overlay/60 px-3 py-2 text-sm text-ink">
                  {ex.question}
                </p>
                {(ex.answer !== "" || ex.streamed !== "") && (
                  <div className="whitespace-pre-wrap rounded border border-ink-muted/30 bg-surface px-3 py-2 text-sm text-ink">
                    {ex.answer !== "" ? ex.answer : ex.streamed}
                    {live && <span className="ml-0.5 animate-pulse text-ink-accent">▍</span>}
                  </div>
                )}
                {live && ex.streamed === "" && (
                  <p className="text-xs text-ink-muted">{t("btw.thinking")}</p>
                )}
                {ex.answer !== "" && (onPromote !== undefined || onDispatchTask !== undefined) && (
                  <div className="flex justify-end gap-2">
                    {onPromote !== undefined && (
                      <button
                        type="button"
                        disabled={action !== null}
                        onClick={() => runAction("promote", { question: ex.question, answer: ex.answer })}
                        className="rounded border border-ink-muted/40 px-2 py-0.5 text-[11px] text-ink-muted hover:bg-surface disabled:opacity-50"
                      >
                        {action === "promote" ? t("common.processing") : t("btw.promote")}
                      </button>
                    )}
                    {onDispatchTask !== undefined && (
                      <button
                        type="button"
                        disabled={action !== null}
                        onClick={() => runAction("task", { question: ex.question, answer: ex.answer })}
                        className="rounded border border-ink-muted/40 px-2 py-0.5 text-[11px] text-ink-muted hover:bg-surface disabled:opacity-50"
                      >
                        {action === "task" ? t("common.processing") : t("btw.dispatchTask")}
                      </button>
                    )}
                  </div>
                )}
              </div>
            );
          })}
          {error !== null && (
            <p className="rounded border border-state-danger/40 px-3 py-2 text-xs text-state-danger">
              {t("btw.failed")}：{error}
            </p>
          )}
        </div>

        <footer className="border-t border-ink-muted/30 p-3">
          <textarea
            ref={inputRef}
            value={question}
            onChange={(e) => setQuestion(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter" && (e.ctrlKey || e.metaKey)) {
                e.preventDefault();
                submit();
              }
            }}
            rows={3}
            placeholder={t("btw.placeholder")}
            className="w-full resize-none rounded border border-ink-muted/40 bg-surface px-2 py-1.5 text-sm text-ink placeholder:text-ink-muted focus-visible:ring-2 focus-visible:ring-ink-accent"
          />
          <div className="mt-2 flex items-center justify-between">
            <span className="text-[11px] text-ink-muted">{t("btw.submitHint")}</span>
            <button
              type="button"
              disabled={!canAsk}
              onClick={submit}
              className="pixel-fill-accent px-3 py-1 text-sm text-surface disabled:opacity-50"
            >
              {askMut.isPending ? t("common.processing") : t("btw.send")}
            </button>
          </div>
        </footer>
      </aside>
    </div>
  );
}
