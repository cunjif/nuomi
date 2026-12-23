import { useState, useCallback, useEffect } from "react";
import type { ReactNode } from "react";
import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useStickToBottom } from "../../components/ui/useStickToBottom";
import { ipc } from "../../lib/ipc/client";
import { toast } from "../../lib/store/toastStore";
import { useUiStore } from "../../lib/store/uiStore";
import { useTranslation } from "react-i18next";
import { Icon } from "../../components/ui/Icon/Icon";
import type { StewardReplyDto } from "../../lib/ipc/bindings.gen";
import { StewardSettingsPanel } from "./StewardSettingsPanel";
import { StewardComposer } from "./StewardComposer";
import { BtwPanel } from "../btw/BtwPanel";
import { StandaloneStewardBridge } from "./StewardRuntime";
import {
  useStewardStore,
  type StewardLiveTurn,
  type StewardChatMessage,
} from "../../lib/store/stewardStore";

export function StewardChat(): ReactNode {
  const { t } = useTranslation();
  const currentSessionId = useStewardStore((s) => s.sessionId);
  const messages = useStewardStore((s) => s.messages);
  const ensureError = useStewardStore((s) => s.ensureError);
  const live = useStewardStore((s) => s.live);
  const sending = useStewardStore((s) => s.sending);
  const contextUsageVersion = useStewardStore((s) => s.contextUsageVersion);
  const sendText = useStewardStore((s) => s.sendMessage);
  const reloadMessages = useStewardStore((s) => s.reloadMessages);
  const [panelOpen, setPanelOpen] = useState(false);
  // ADR-0047: BTW side question panel (read-only, never persisted as a turn).
  // An anchor pins the question to one bubble; empty object = global ask.
  const [btw, setBtw] = useState<{ contextSeq?: number; contextText?: string } | null>(null);
  const qc = useQueryClient();
  const { scrollRef, scrollToBottomIfStuck } = useStickToBottom();

  // Bootstrap the singleton session once; the store (and Shell-level bridge)
  // keeps messages/live turn alive across view switches.
  useEffect(() => {
    void useStewardStore.getState().init();
  }, []);

  // Refresh the context usage indicator after any completed turn — including
  // turns that finished while the steward view was unmounted.
  useEffect(() => {
    if (contextUsageVersion === 0) return;
    void qc.invalidateQueries({ queryKey: ["contextUsage"] });
  }, [contextUsageVersion, qc]);

  const handleResend = useCallback(
    (text: string) => {
      void sendText(text, []);
    },
    [sendText],
  );
  const pendingStewardSend = useUiStore((s) => s.pendingStewardSend);

  // Editor Tab selection action: consume the one-shot message once the
  // singleton session is ready, then run the normal streaming send path.
  useEffect(() => {
    // Wait for the current turn to finish before consuming: consuming while
    // a send is in flight would drop the message (sendMessage returns false).
    if (pendingStewardSend === null || currentSessionId === null || sending) return;
    const text = useUiStore.getState().consumePendingStewardSend();
    if (text !== null) void sendText(text, []);
  }, [pendingStewardSend, currentSessionId, sending, sendText]);

  // Snap to the latest content whenever the list grows or the live turn
  // updates (stream deltas, tool state) — but only while the user is
  // following the tail. Covers the resend path: the degraded commit and
  // the next live turn both arrive through these dependencies.
  const liveText = live?.authoritativeText ?? live?.streamText ?? "";
  const liveTool = live?.activeTool ?? null;
  useEffect(() => {
    scrollToBottomIfStuck();
  }, [messages.length, liveText, liveTool, sending, scrollToBottomIfStuck]);

  return (
    <>
      <StandaloneStewardBridge />
    <div className="flex h-full">
      <div className="flex min-h-0 flex-1 flex-col">
        <div className="flex shrink-0 items-center justify-end border-b border-ink-muted/20 px-3 py-1">
          <button
            type="button"
            aria-label="管家设置"
            className="rounded p-1 text-ink-muted hover:bg-surface hover:text-ink"
            onClick={() => setPanelOpen(true)}
          >
            <Icon name="more" size={16} />
          </button>
        </div>
        <div ref={scrollRef} className="min-h-0 flex-1 overflow-y-auto p-4">
          {currentSessionId === null ? (
            <div className="flex h-full items-center justify-center text-sm text-ink-muted">
              {ensureError
                ? "会话历史暂时不可用，可继续发送新消息"
                : "管家正在就绪..."}
            </div>
          ) : messages.length === 0 && live === null ? (
            <div className="flex h-full items-center justify-center text-sm text-ink-muted">
              向管家发送消息，例如"诊断应用状态"、"触发进化"等
            </div>
          ) : (
            <div className="space-y-3">
              {messages.map((msg, i) => (
                <MessageBubble
                  key={i}
                  msg={msg}
                  sessionId={currentSessionId}
                  onResend={handleResend}
                  busy={sending}
                  onBtw={
                    msg.seq !== undefined
                      ? () => setBtw({ contextSeq: msg.seq, contextText: msg.text })
                      : undefined
                  }
                />
              ))}
              {live !== null && (
                <>
                  <MessageBubble msg={{ role: "user", text: live.userText }} />
                  <LiveStewardBubble live={live} pending={sending} />
                </>
              )}
            </div>
          )}
        </div>
        <div className="flex items-center justify-end px-3 pt-1">
          <button
            type="button"
            onClick={() => setBtw({})}
            className="rounded px-2 py-0.5 text-xs text-ink-muted hover:bg-surface-overlay"
          >
            {t("btw.open")}
          </button>
        </div>
        <StewardComposer
          sessionId={currentSessionId}
          disabled={sending}
          onSend={sendText}
        />
        {btw !== null && currentSessionId !== null && (
          <BtwPanel
            sessionId={currentSessionId}
            contextSeq={btw.contextSeq}
            contextText={btw.contextText}
            onPromote={async ({ question }) => {
              await ipc.stewardSendMessage(currentSessionId, question);
              await reloadMessages(currentSessionId);
            }}
            onDispatchTask={async ({ question, answer }) => {
              const title = question.replace(/\s+/g, " ").trim().slice(0, 60) || "BTW";
              await ipc.createTask(title, `${question}\n\n---\n${answer}`);
              void qc.invalidateQueries({ queryKey: ["tasks"] });
            }}
            onClose={() => setBtw(null)}
          />
        )}
      </div>
      {currentSessionId && (
        <StewardSettingsPanel
          sessionId={currentSessionId}
          open={panelOpen}
          onClose={() => setPanelOpen(false)}
        />
      )}
    </div>
    </>
  );
}

function MessageBubble({
  msg,
  sessionId,
  onResend,
  busy,
  onBtw,
}: {
  msg: StewardChatMessage;
  sessionId?: string;
  onResend?: (text: string) => void;
  busy?: boolean;
  /** Opens the side-question panel anchored at this message (ADR-0047). */
  onBtw?: () => void;
}): ReactNode {
  const { t } = useTranslation();
  if (msg.role === "user") {
    return (
      <div className="flex justify-end">
        <div className="max-w-[80%] rounded bg-surface-overlay px-3 py-2 text-sm text-ink">
          {msg.text}
          {onBtw !== undefined && (
            <div className="mt-1 text-right">
              <button
                type="button"
                className="rounded px-1 py-0.5 text-[11px] text-ink-muted hover:bg-surface"
                onClick={onBtw}
              >
                {t("chat.btw")}
              </button>
            </div>
          )}
        </div>
      </div>
    );
  }
  const reply = msg.reply;
  if (reply && reply.type === "config_proposal" && sessionId !== undefined) {
    return <ConfigProposalBubble reply={reply} sessionId={sessionId} />;
  }
  if (reply && reply.type === "task_dispatch_pending") {
    return <TaskDispatchBubble reply={reply} />;
  }
  return (
    <div className="flex justify-start">
      <div
        className={`max-w-[80%] whitespace-pre-wrap rounded px-3 py-2 text-sm text-ink ${
          msg.failed === true
            ? "border border-dashed border-state-danger bg-state-danger/10"
            : "bg-surface-raised"
        }`}
      >
        {msg.text}
        {onBtw !== undefined && (
          <div className="mt-1 text-right">
            <button
              type="button"
              className="rounded px-1 py-0.5 text-[11px] text-ink-muted hover:bg-surface"
              onClick={onBtw}
            >
              {t("chat.btw")}
            </button>
          </div>
        )}
        {msg.failed === true && msg.resendText !== undefined && onResend !== undefined && (
          <div className="mt-2">
            <button
              type="button"
              className="rounded border border-ink-muted/40 px-2 py-0.5 text-xs text-ink-muted hover:bg-surface disabled:opacity-50"
              onClick={() => onResend(msg.resendText ?? "")}
              disabled={busy}
            >
              重发
            </button>
          </div>
        )}
      </div>
    </div>
  );
}

/** Live (in-flight) steward bubble: streaming → tool call → authoritative takeover. */function LiveStewardBubble({ live, pending }: { live: StewardLiveTurn; pending: boolean }): ReactNode {
  const text = live.authoritativeText ?? live.streamText;
  return (
    <div className="flex justify-start">
      <div className="max-w-[80%] rounded bg-surface-raised px-3 py-2 text-sm text-ink">
        {text.length > 0 ? (
          <>
            <span className="whitespace-pre-wrap">{text}</span>
            {live.authoritativeText === null && <span className="animate-pulse">▍</span>}
          </>
        ) : live.activeTool !== null ? (
          <span className="text-ink-muted">正在调用工具 {live.activeTool}...</span>
        ) : pending ? (
          <span className="text-ink-muted">思考中...</span>
        ) : null}
      </div>
    </div>
  );
}

function ConfigProposalBubble({
  reply,
  sessionId,
}: {
  reply: Extract<StewardReplyDto, { type: "config_proposal" }>;
  sessionId: string;
}): ReactNode {
  const qc = useQueryClient();
  const [resolution, setResolution] = useState<"pending" | "confirmed" | "cancelled">("pending");
  const confirmMut = useMutation({
    mutationFn: () => ipc.stewardConfirmConfigChange(reply.proposal_id),
    onSuccess: () => {
      setResolution("confirmed");
      toast.success("配置变更已确认");
      void qc.invalidateQueries({ queryKey: ["steward"] });
    },
    onError: (e) => toast.error(`确认失败: ${e}`),
  });
  const cancelMut = useMutation({
    mutationFn: () => ipc.stewardCancelConfigChange(sessionId, reply.proposal_id),
    onSuccess: () => {
      setResolution("cancelled");
      toast.success("已取消配置变更");
      void qc.invalidateQueries({ queryKey: ["steward"] });
    },
    onError: (e) => toast.error(`取消失败: ${e}`),
  });
  const busy = confirmMut.isPending || cancelMut.isPending;
  return (
    <div className="flex justify-start">
      <div className="max-w-[80%] rounded bg-surface-raised p-3">
        <p className="mb-2 text-sm font-medium text-ink">配置变更建议</p>
        <pre className="mb-3 max-h-60 overflow-auto rounded bg-surface px-2 py-1 text-xs text-ink-muted">
          {reply.diff}
        </pre>
        {resolution === "pending" ? (
          <div className="flex gap-2">
            <button
              className="rounded bg-ink-accent px-3 py-1 text-xs text-surface disabled:opacity-50"
              onClick={() => confirmMut.mutate()}
              disabled={busy}
            >
              {confirmMut.isPending ? "确认中..." : "确认变更"}
            </button>
            <button
              className="rounded border border-ink-muted/40 px-3 py-1 text-xs text-ink-muted hover:bg-surface disabled:opacity-50"
              onClick={() => cancelMut.mutate()}
              disabled={busy}
            >
              {cancelMut.isPending ? "取消中..." : "取消"}
            </button>
          </div>
        ) : (
          <p className="text-xs text-ink-muted">
            {resolution === "confirmed" ? "已确认生效" : "已取消，配置保持不变"}
          </p>
        )}
      </div>
    </div>
  );
}

function TaskDispatchBubble({
  reply,
}: {
  reply: Extract<StewardReplyDto, { type: "task_dispatch_pending" }>;
}): ReactNode {
  const qc = useQueryClient();
  const [resolution, setResolution] = useState<"pending" | "confirmed" | "declined">("pending");
  const confirmMut = useMutation({
    mutationFn: (confirmed: boolean) =>
      ipc.stewardConfirmTaskDispatch(reply.task_id, reply.team_id, confirmed),
    onSuccess: (run) => {
      setResolution(run === null ? "declined" : "confirmed");
      toast.success(run === null ? "已拒绝派发" : "团队运行已启动");
      void qc.invalidateQueries({ queryKey: ["tasks"] });
      void qc.invalidateQueries({ queryKey: ["runs"] });
    },
    onError: (e) => toast.error(`派发失败: ${e}`),
  });
  const busy = confirmMut.isPending;
  return (
    <div className="flex justify-start">
      <div className="max-w-[80%] rounded bg-surface-raised p-3">
        <p className="mb-2 text-sm font-medium text-ink">任务派发确认</p>
        <p className="mb-3 text-xs text-ink-muted">
          将任务 <span className="font-mono text-ink">{reply.task_id}</span> 派发给团队{" "}
          <span className="font-mono text-ink">{reply.team_id}</span> 执行。
        </p>
        {resolution === "pending" ? (
          <div className="flex gap-2">
            <button
              className="rounded bg-ink-accent px-3 py-1 text-xs text-surface disabled:opacity-50"
              onClick={() => confirmMut.mutate(true)}
              disabled={busy}
            >
              {confirmMut.isPending ? "启动中..." : "确认派发"}
            </button>
            <button
              className="rounded border border-ink-muted/40 px-3 py-1 text-xs text-ink-muted hover:bg-surface disabled:opacity-50"
              onClick={() => confirmMut.mutate(false)}
              disabled={busy}
            >
              拒绝
            </button>
          </div>
        ) : (
          <p className="text-xs text-ink-muted">
            {resolution === "confirmed" ? "已确认，团队运行已启动" : "已拒绝本次派发"}
          </p>
        )}
      </div>
    </div>
  );
}
