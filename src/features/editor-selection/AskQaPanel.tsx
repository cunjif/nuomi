import type { ReactNode } from "react";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { ipc } from "../../lib/ipc/client";
import { describeError } from "../../i18n";
import { toast } from "../../lib/store/toastStore";
import { useDomainEvents } from "../../lib/events/useDomainEvents";
import { sessionChannel, type DomainEvent } from "../../lib/events/types";
import { asRecord, asString } from "../../lib/events/payload";
import {
  EDITOR_QA_ROLE_ID,
  isRoleReady,
  readAgentProfileId,
  readModelId,
} from "../../lib/conversation/roleReady";
import { useUiStore } from "../../lib/store/uiStore";
import type { EditorQaRequestDto } from "../../lib/ipc/bindings.gen";
import { RoleBindingPanel } from "../settings/RoleBindingPanel";
import type { EditorSelectionContext } from "./types";
import { isExplicitRecallQuestion, selectionLocationLabel } from "./selectionMessage";

interface QaMessage {
  id: string;
  role: "user" | "assistant";
  text: string;
  streaming?: boolean;
  /** null/absent = recall not triggered; number = recalled hit count. */
  recalled?: number | null;
  memorySaved?: boolean;
  stopped?: boolean;
  failed?: boolean;
}

interface AskQaPanelProps {
  workspaceId: string;
  context: EditorSelectionContext;
  editorColumnRef: { current: HTMLDivElement | null };
  onClose: () => void;
}

let qaIdSeq = 0;
function newId(prefix: string): string {
  qaIdSeq += 1;
  const c = globalThis.crypto;
  if (c !== undefined && typeof c.randomUUID === "function") {
    return prefix + "-" + c.randomUUID();
  }
  return prefix + "-" + String(Date.now()) + "-" + String(qaIdSeq);
}

function patchMessage(
  list: QaMessage[],
  id: string,
  fn: (message: QaMessage) => QaMessage,
): QaMessage[] {
  let changed = false;
  const next = list.map((m) => {
    if (m.id !== id) return m;
    changed = true;
    return fn(m);
  });
  return changed ? next : list;
}

function clamp(value: number, min: number, max: number): number {
  return Math.max(min, Math.min(max, value));
}

export function AskQaPanel({
  workspaceId,
  context,
  editorColumnRef,
  onClose,
}: AskQaPanelProps): ReactNode {
  const { t } = useTranslation();
  const qc = useQueryClient();
  const [threadId] = useState<string>(() => newId("editor-qa"));
  const [messages, setMessages] = useState<QaMessage[]>([]);
  const [input, setInput] = useState("");
  const [recall, setRecall] = useState(false);
  const [streaming, setStreaming] = useState(false);
  const [contextCollapsed, setContextCollapsed] = useState(false);
  const [settingsOpen, setSettingsOpen] = useState(false);
  const [pos, setPos] = useState<{ left: number; top: number } | null>(null);
  const panelRef = useRef<HTMLDivElement | null>(null);
  const messagesRef = useRef<HTMLDivElement | null>(null);
  const inputRef = useRef<HTMLTextAreaElement | null>(null);
  const requestIdRef = useRef<string | null>(null);
  const stopRequestedRef = useRef(false);

  const rolesQuery = useQuery({
    queryKey: ["roles"],
    queryFn: () => ipc.listRoles(),
    staleTime: 15_000,
  });
  const qaRole = (rolesQuery.data ?? []).find((r) => r.id === EDITOR_QA_ROLE_ID) ?? null;
  const configured = qaRole !== null && isRoleReady(qaRole);
  const agentLabel = useMemo(() => {
    if (qaRole === null) return "";
    const profile = readAgentProfileId(qaRole.params);
    if (profile !== null) return "CLI · " + profile;
    const model = readModelId(qaRole.params);
    return "Provider · " + (model ?? qaRole.providerId ?? "default");
  }, [qaRole]);

  const onBatch = useCallback((batch: DomainEvent[]) => {
    for (const ev of batch) {
      if (ev.type !== "editor_qa.delta") continue;
      const payload = asRecord(ev.payload);
      if (payload === null) continue;
      const activeRequestId = requestIdRef.current;
      if (activeRequestId === null || asString(payload.requestId) !== activeRequestId) continue;
      const delta = asString(payload.text);
      if (delta === "") continue;
      setMessages((prev) => {
        if (prev.length === 0) return prev;
        const last = prev[prev.length - 1];
        if (last === undefined || last.role !== "assistant" || last.streaming !== true) return prev;
        const next = prev.slice();
        next[next.length - 1] = { ...last, text: last.text + delta };
        return next;
      });
    }
  }, []);
  useDomainEvents([sessionChannel(threadId)], onBatch);

  const askMut = useMutation({
    mutationFn: (vars: { request: EditorQaRequestDto }) => ipc.askEditorQuestion(vars.request),
    onSuccess: (result, vars) => {
      requestIdRef.current = null;
      stopRequestedRef.current = false;
      setStreaming(false);
      setMessages((prev) => patchAssistant(prev, vars.request.requestId, result));
    },
    onError: (error, vars) => {
      const wasStopped = stopRequestedRef.current;
      requestIdRef.current = null;
      stopRequestedRef.current = false;
      setStreaming(false);
      if (wasStopped) {
        setMessages((prev) =>
          patchAssistantStopped(prev, vars.request.requestId),
        );
        return;
      }
      const message = describeError(error);
      setMessages((prev) =>
        patchAssistantFailed(prev, vars.request.requestId, t("editor.selectionAi.sendFailed", { error: message })),
      );
      toast.error(t("editor.selectionAi.sendFailed", { error: message }));
    },
  });

  // The assistant message id equals its requestId; keeps patching simple.
  function patchAssistant(list: QaMessage[], id: string, result: { answer: string; recalled: number; memorySaved: boolean }): QaMessage[] {
    return patchMessage(list, id, (m) => ({
      ...m,
      text: result.answer,
      streaming: false,
      recalled: result.recalled,
      memorySaved: result.memorySaved,
      failed: false,
      stopped: false,
    }));
  }
  function patchAssistantStopped(list: QaMessage[], id: string): QaMessage[] {
    return patchMessage(list, id, (m) => ({
      ...m,
      streaming: false,
      stopped: true,
      text: m.text.trim() === "" ? t("editor.selectionAi.stopped") : m.text,
    }));
  }
  function patchAssistantFailed(list: QaMessage[], id: string, message: string): QaMessage[] {
    return patchMessage(list, id, (m) => ({
      ...m,
      streaming: false,
      failed: true,
      text: message,
    }));
  }

  const openSettings = useCallback((): void => {
    if (rolesQuery.isLoading) return;
    if (qaRole !== null) {
      setSettingsOpen(true);
      return;
    }
    const store = useUiStore.getState();
    store.setSettingsInitialTab("roles");
    store.setView("settings");
    onClose();
  }, [qaRole, onClose, rolesQuery.isLoading]);

  const handleClose = useCallback((): void => {
    const rid = requestIdRef.current;
    if (rid !== null) {
      // Mark before cancelling: the mutation's onError fires after unmount
      // and must treat the cancellation as a user stop, not a failure toast.
      stopRequestedRef.current = true;
      void ipc.cancelEditorQuestion(rid).catch(() => undefined);
    }
    requestIdRef.current = null;
    onClose();
  }, [onClose]);

  useEffect(() => {
    const onKey = (e: KeyboardEvent): void => {
      if (e.key !== "Escape") return;
      if (settingsOpen) {
        e.preventDefault();
        e.stopPropagation();
        setSettingsOpen(false);
        return;
      }
      // If a new selection bar is currently showing, let Esc close that layer
      // first; the next Esc closes the Q&A window.
      if (document.querySelector("[data-editor-selection-bar]") !== null) return;
      e.preventDefault();
      e.stopPropagation();
      handleClose();
    };
    document.addEventListener("keydown", onKey);
    return () => document.removeEventListener("keydown", onKey);
  }, [settingsOpen, handleClose]);

  useEffect(
    () => () => {
      const rid = requestIdRef.current;
      if (rid !== null) {
        stopRequestedRef.current = true;
        void ipc.cancelEditorQuestion(rid).catch(() => undefined);
      }
    },
    [],
  );

  useEffect(() => {
    if (configured) inputRef.current?.focus();
  }, [configured]);

  const reposition = useCallback((): void => {
    const panel = panelRef.current;
    if (panel === null) return;
    const hostEl = editorColumnRef.current;
    const host = hostEl !== null
      ? hostEl.getBoundingClientRect()
      : {
          top: 8,
          left: 8,
          right: window.innerWidth - 8,
          bottom: window.innerHeight - 8,
          width: window.innerWidth - 16,
          height: window.innerHeight - 16,
        };
    const hostStyle = hostEl !== null ? window.getComputedStyle(hostEl) : null;
    const paddingLeft = hostStyle !== null ? Number.parseFloat(hostStyle.paddingLeft) || 0 : 0;
    const paddingRight = hostStyle !== null ? Number.parseFloat(hostStyle.paddingRight) || 0 : 0;
    const contentLeft = host.left + paddingLeft;
    const contentRight = host.right - paddingRight;
    const panelRect = panel.getBoundingClientRect();
    const width = panelRect.width > 0 ? panelRect.width : 420;
    const height = panelRect.height > 0 ? panelRect.height : 480;
    const anchor = context.rect;
    let left = anchor.left + anchor.width / 2 - width / 2;
    left = clamp(left, contentLeft + 10, Math.max(contentLeft + 10, contentRight - width - 10));
    let top = anchor.top - height - 12;
    if (top < host.top + 10) {
      const below = anchor.bottom + 12;
      if (below + height <= host.bottom - 10) {
        top = below;
      } else {
        top = clamp(anchor.top - 24, host.top + 10, Math.max(host.top + 10, host.bottom - height - 10));
      }
    }
    const nextLeft = Math.round(left);
    const nextTop = Math.round(top);
    setPos((prev) =>
      prev !== null && prev.left === nextLeft && prev.top === nextTop
        ? prev
        : { left: nextLeft, top: nextTop },
    );
  }, [context, editorColumnRef]);

  useLayoutEffect(() => {
    reposition();
  }, [reposition]);

  useEffect(() => {
    const onResize = (): void => reposition();
    window.addEventListener("resize", onResize);
    return () => window.removeEventListener("resize", onResize);
  }, [reposition]);

  useEffect(() => {
    const el = messagesRef.current;
    if (el !== null) el.scrollTop = el.scrollHeight;
  }, [messages]);

  const stop = useCallback((): void => {
    const rid = requestIdRef.current;
    if (rid === null) return;
    stopRequestedRef.current = true;
    void ipc.cancelEditorQuestion(rid).catch(() => undefined);
  }, []);

  const sendQuestion = useCallback(
    (raw: string): void => {
      const question = raw.trim();
      if (question === "" || streaming || !configured || requestIdRef.current !== null) return;
      const history = messages
        .filter((m) => m.streaming !== true && m.failed !== true && m.text.trim() !== "")
        .map((m) => ({ role: m.role, content: m.text }));
      const explicitRecall = recall || isExplicitRecallQuestion(question);
      const requestId = newId("editor-qa-req");
      requestIdRef.current = requestId;
      stopRequestedRef.current = false;
      setStreaming(true);
      const userMessage: QaMessage = { id: newId("editor-qa-msg"), role: "user", text: question };
      const assistantMessage: QaMessage = {
        id: requestId,
        role: "assistant",
        text: "",
        streaming: true,
        recalled: null,
      };
      setMessages((prev) => [...prev, userMessage, assistantMessage]);
      setInput("");
      const request: EditorQaRequestDto = {
        requestId,
        threadId,
        workspaceId,
        selection: {
          filePath: context.filePath,
          language: context.language.trim() !== "" ? context.language : null,
          startLine: context.startLine,
          endLine: context.endLine,
          text: context.text,
        },
        question,
        history,
        explicitRecall,
      };
      askMut.mutate({ request });
    },
    [askMut, configured, context, messages, recall, streaming, threadId, workspaceId],
  );

  const showEmpty = messages.length === 0;
  const loc = selectionLocationLabel(context);

  const panel = (
    <div
      ref={panelRef}
      data-editor-qa-panel="true"
      role="dialog"
      aria-label={t("editor.selectionAi.qaTitleShort")}
      className="fixed z-40 flex w-[420px] flex-col overflow-hidden rounded-[14px_6px_16px_8px] border border-dashed border-ink-muted/60 bg-surface-raised shadow-xl"
      style={{
        width: 420,
        height: "clamp(340px, 56vh, 520px)",
        left: pos?.left ?? 0,
        top: pos?.top ?? 0,
        visibility: pos === null ? "hidden" : "visible",
      }}
    >
      <header className="flex shrink-0 items-start justify-between gap-2 border-b border-dashed border-ink-muted/30 bg-surface-overlay/55 px-3 py-2">
        <div className="min-w-0">
          <div className="flex flex-wrap items-center gap-1.5">
            <span className="text-sm font-semibold text-ink">{t("editor.selectionAi.qaTitleShort")}</span>
            <span
              className={
                configured
                  ? "rounded border border-ink-accent/40 px-1.5 py-0.5 text-[10px] text-ink-accent"
                  : "rounded border border-state-warn/40 px-1.5 py-0.5 text-[10px] text-state-warn"
              }
            >
              {configured ? agentLabel : t("editor.selectionAi.unconfiguredBadge")}
            </span>
          </div>
          <p className="mt-0.5 text-[10px] text-ink-muted">{t("editor.selectionAi.qaSub")}</p>
        </div>
        <div className="flex shrink-0 items-center gap-0.5">
          <button
            type="button"
            onClick={openSettings}
            title={t("editor.selectionAi.qaConfigure")}
            aria-label={t("editor.selectionAi.qaConfigure")}
            className="rounded p-1 text-ink-muted hover:bg-surface-overlay hover:text-ink focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ink-accent"
          >
            <svg className="h-3.5 w-3.5" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.4" strokeLinecap="round" aria-hidden="true">
              <circle cx="8" cy="8" r="2.2" />
              <path d="M8 1.6v1.9M8 12.5v1.9M1.6 8h1.9M12.5 8h1.9M3.5 3.5l1.3 1.3M11.2 11.2l1.3 1.3M12.5 3.5l-1.3 1.3M4.8 11.2l-1.3 1.3" />
            </svg>
          </button>
          <button
            type="button"
            onClick={handleClose}
            title={t("editor.selectionAi.closeAria")}
            aria-label={t("editor.selectionAi.closeAria")}
            className="rounded p-1 text-ink-muted hover:bg-surface-overlay hover:text-ink focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ink-accent"
          >
            <svg className="h-3.5 w-3.5" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.4" strokeLinecap="round" aria-hidden="true">
              <path d="M4 4l8 8M12 4l-8 8" />
            </svg>
          </button>
        </div>
      </header>

      <div className="mx-3 mt-2 shrink-0 rounded border-l-[3px] border-ink-accent/60 bg-surface-overlay/70 px-2 py-1">
        <div className="flex items-center gap-1.5 overflow-hidden font-mono text-[10px] text-ink-muted">
          <span className="min-w-0 truncate" title={context.filePath}>{context.filePath}</span>
          {loc !== "" && <span className="shrink-0">· {loc}</span>}
          <span className="flex-1" />
          <button
            type="button"
            onClick={() => setContextCollapsed((v) => !v)}
            className="shrink-0 text-[10px] text-ink-muted hover:text-ink-accent hover:underline focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ink-accent"
          >
            {contextCollapsed ? t("editor.selectionAi.expand") : t("editor.selectionAi.collapse")}
          </button>
        </div>
        {!contextCollapsed && (
          <pre className="mt-1 max-h-[62px] overflow-auto whitespace-pre bg-transparent font-mono text-[10px] leading-relaxed text-ink">
            {context.text}
          </pre>
        )}
      </div>

      <div ref={messagesRef} className="min-h-0 flex-1 space-y-2 overflow-y-auto px-3 py-2">
        {showEmpty ? (
          <div className="mx-auto flex h-full max-w-[300px] flex-col items-center justify-center gap-1.5 py-3 text-center text-xs text-ink-muted">
            <div className="flex h-8 w-8 items-center justify-center rounded-full border border-dashed border-ink-muted/50 bg-surface-overlay font-scribble text-base text-ink-accent">
              ?
            </div>
            {rolesQuery.isLoading ? (
              <p>{t("editor.selectionAi.loadingConfig")}</p>
            ) : !configured ? (
              <>
                <div className="text-sm font-semibold text-ink">{t("editor.selectionAi.unconfiguredTitle")}</div>
                <p>{t("editor.selectionAi.unconfiguredBody")}</p>
                <button
                  type="button"
                  onClick={openSettings}
                  className="pixel-fill-accent mt-1 rounded px-2.5 py-1 text-xs text-surface focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ink-accent"
                >
                  {t("editor.selectionAi.qaConfigure")}
                </button>
              </>
            ) : (
              <>
                <div className="text-sm font-semibold text-ink">{t("editor.selectionAi.emptyTitle")}</div>
                <p>{t("editor.selectionAi.emptyBody")}</p>
                <div className="mt-1 flex flex-wrap justify-center gap-1.5">
                  <SuggestionButton label={t("editor.selectionAi.suggestExplain")} onClick={() => sendQuestion(t("editor.selectionAi.suggestExplain"))} />
                  <SuggestionButton label={t("editor.selectionAi.suggestIssue")} onClick={() => sendQuestion(t("editor.selectionAi.suggestIssue"))} />
                  <SuggestionButton label={t("editor.selectionAi.suggestContext")} onClick={() => sendQuestion(t("editor.selectionAi.suggestContext"))} />
                </div>
              </>
            )}
          </div>
        ) : (
          messages.map((m) => {
            if (m.role === "user") {
              return (
                <div key={m.id} className="ml-auto flex max-w-[92%] flex-col items-end gap-0.5">
                  <div className="whitespace-pre-wrap break-words rounded-[10px_4px_12px_6px] border border-ink-accent/35 bg-ink-accent/10 px-2.5 py-1.5 text-xs leading-relaxed text-ink">
                    {m.text}
                  </div>
                  <span className="px-1 text-[10px] text-ink-muted">{t("editor.selectionAi.you")}</span>
                </div>
              );
            }
            return (
              <div key={m.id} className="flex max-w-[96%] flex-col items-start gap-0.5">
                {typeof m.recalled === "number" && m.recalled > 0 && (
                  <div className="rounded border border-dashed border-ink-accent/40 bg-ink-accent/5 px-1.5 py-0.5 text-[10px] text-ink-accent">
                    {t("editor.selectionAi.recalledNote", { count: m.recalled })}
                  </div>
                )}
                <div
                  className={
                    "whitespace-pre-wrap break-words rounded-[10px_4px_12px_6px] border px-2.5 py-1.5 text-xs leading-relaxed " +
                    (m.failed === true
                      ? "border-state-danger/50 bg-state-danger/10 text-state-danger"
                      : "border-ink-muted/30 bg-surface text-ink")
                  }
                >
                  {m.text}
                  {m.streaming === true && (
                    <span aria-hidden="true" className="ml-0.5 inline-block h-3 w-1.5 animate-pulse bg-ink-accent align-[-1px]" />
                  )}
                </div>
                <div className="flex items-center gap-1.5 px-1 text-[10px] text-ink-muted">
                  {m.streaming === true && <span>{t("editor.selectionAi.streaming")}</span>}
                  {m.stopped === true && <span>{t("editor.selectionAi.stopped")}</span>}
                  {m.memorySaved === true && (
                    <span className="rounded border border-dashed border-state-ok/40 px-1 text-[9.5px] text-state-ok">
                      {t("editor.selectionAi.memorySaved")}
                    </span>
                  )}
                </div>
              </div>
            );
          })
        )}
      </div>

      <div className="flex shrink-0 flex-col gap-1.5 border-t border-dashed border-ink-muted/30 px-3 py-2">
        <div className="flex items-center justify-between gap-2">
          <button
            type="button"
            disabled={!configured || streaming}
            aria-pressed={recall}
            onClick={() => setRecall((v) => !v)}
            title={t("editor.selectionAi.recallTitle")}
            className={
              "inline-flex items-center gap-1 rounded border border-dashed px-1.5 py-0.5 text-[10px] focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ink-accent disabled:opacity-50 " +
              (recall
                ? "border-ink-accent/55 bg-ink-accent/10 text-ink-accent"
                : "border-ink-muted/40 bg-surface text-ink-muted")
            }
          >
            <svg className="h-3.5 w-3.5" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.4" strokeLinejoin="round" aria-hidden="true">
              <path d="M8 2.2 9.4 6.1 13.3 7.5 9.4 8.9 8 12.8 6.6 8.9 2.7 7.5 6.6 6.1z" />
            </svg>
            {recall ? t("editor.selectionAi.recallOn") : t("editor.selectionAi.recallOff")}
          </button>
          <span className="text-[10px] text-ink-muted">
            {recall ? t("editor.selectionAi.recallHintOn") : t("editor.selectionAi.recallHintOff")}
          </span>
        </div>
        <div className="flex items-end gap-1.5">
          <textarea
            ref={inputRef}
            rows={2}
            value={input}
            disabled={!configured || streaming}
            onChange={(e) => setInput(e.target.value)}
            onKeyDown={(e) => {
              if (e.nativeEvent.isComposing) return;
              if (e.key === "Enter" && !e.shiftKey) {
                e.preventDefault();
                sendQuestion(input);
              }
            }}
            placeholder={
              configured
                ? t("editor.selectionAi.inputPlaceholder")
                : t("editor.selectionAi.inputPlaceholderUnconfigured")
            }
            aria-label={t("editor.selectionAi.inputAria")}
            className="max-h-24 min-h-[42px] flex-1 resize-none rounded-[8px_3px_9px_4px] border border-dashed border-ink-muted/60 bg-surface px-2 py-1 text-xs text-ink placeholder:text-ink-muted focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ink-accent disabled:opacity-50"
          />
          <button
            type="button"
            onClick={() => (streaming ? stop() : sendQuestion(input))}
            disabled={!streaming && (!configured || input.trim() === "")}
            className={
              "shrink-0 rounded-[8px_3px_9px_4px] px-3 py-1.5 text-xs focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ink-accent disabled:opacity-50 " +
              (streaming
                ? "border border-state-danger bg-state-danger text-surface"
                : "pixel-fill-accent text-surface")
            }
          >
            {streaming ? t("editor.selectionAi.stop") : t("editor.selectionAi.send")}
          </button>
        </div>
        <p className="text-[10px] leading-tight text-ink-muted">{t("editor.selectionAi.footnote")}</p>
      </div>
    </div>
  );

  return (
    <>
      {createPortal(panel, document.body)}
      {settingsOpen && qaRole !== null && (
        <RoleBindingPanel
          initialRole={qaRole}
          onClose={() => {
            setSettingsOpen(false);
            void qc.invalidateQueries({ queryKey: ["roles"] });
          }}
        />
      )}
    </>
  );
}

function SuggestionButton({ label, onClick }: { label: string; onClick: () => void }): ReactNode {
  return (
    <button
      type="button"
      onClick={onClick}
      className="rounded-[255px_10px_225px_10px/10px_225px_10px_255px] border border-ink-muted/40 bg-surface px-2 py-1 text-[11px] text-ink hover:bg-surface-overlay focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ink-accent"
    >
      {label}
    </button>
  );
}
