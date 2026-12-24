import { useState, useCallback, useEffect } from "react";
import type { MouseEvent as ReactMouseEvent, ReactNode } from "react";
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
import { ConversationMessagePendingBubble } from "./ConversationMessagePendingBubble";
import { SpeakerAside } from "../chat/SpeakerAside";
import { MarkdownView } from "../chat/MarkdownView";
import {
  BubbleToolbar,
  BTW_ICON,
  makeCopyAction,
  type BubbleToolbarAction,
} from "../chat/BubbleToolbar";
import {
  useStewardStore,
  type StewardLiveTurn,
  type StewardChatMessage,
} from "../../lib/store/stewardStore";

export function StewardChat(): ReactNode {
  const { t } = useTranslation();
  const stewardName = t("shell.navSteward");
  const currentSessionId = useStewardStore((s) => s.sessionId);
  const messages = useStewardStore((s) => s.messages);
  const ensureError = useStewardStore((s) => s.ensureError);
  const live = useStewardStore((s) => s.live);
  const sending = useStewardStore((s) => s.sending);
  const contextUsageVersion = useStewardStore((s) => s.contextUsageVersion);
  const sendText = useStewardStore((s) => s.sendMessage);
  const reloadMessages = useStewardStore((s) => s.reloadMessages);
  const [panelOpen, setPanelOpen] = useState(false);
  // WeChat-style bubble toolbar: at most one message's toolbar is open at a
  // time (same behavior as the RoleAgent transcript).
  const [toolbarId, setToolbarId] = useState<string | null>(null);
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
  // Clicking anywhere outside a message row closes the open toolbar.
  useEffect(() => {
    if (toolbarId === null) return;
    const onDocMouseDown = (e: MouseEvent) => {
      if ((e.target as HTMLElement).closest("[data-entry-id]") === null) {
        setToolbarId(null);
      }
    };
    document.addEventListener("mousedown", onDocMouseDown);
    return () => document.removeEventListener("mousedown", onDocMouseDown);
  }, [toolbarId]);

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
        <div className="flex shrink-0 justify-end px-3 pt-1 pb-0">
          <button
            type="button"
            aria-label="管家设置"
            title="管家设置"
            className="flex size-6 items-center justify-center rounded text-ink-muted hover:bg-surface-overlay hover:text-ink-accent focus-visible:ring-2 focus-visible:ring-ink-accent"
            onClick={() => setPanelOpen(true)}
          >
            <Icon name="more" size={14} />
          </button>
        </div>
        <div ref={scrollRef} className="min-h-0 flex-1 overflow-y-auto pb-2 pt-1">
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
            <>
              {messages.map((msg, i) => {
                const entryId = msg.seq !== undefined ? `m${msg.seq}` : `steward-${i}`;
                return (
                  <MessageBubble
                    key={entryId}
                    entryId={entryId}
                    msg={msg}
                    stewardName={stewardName}
                    sessionId={currentSessionId}
                    onResend={handleResend}
                    busy={sending}
                    roleGap={i > 0 && messages[i - 1]?.role !== msg.role}
                    onBtw={
                      msg.seq !== undefined
                        ? () => setBtw({ contextSeq: msg.seq, contextText: msg.text })
                        : undefined
                    }
                    toolbarOpen={toolbarId === entryId}
                    onToolbarToggle={() =>
                      setToolbarId((prev) => (prev === entryId ? null : entryId))
                    }
                    onToolbarClose={() => setToolbarId(null)}
                  />
                );
              })}
              {live !== null && (
                <>
                  <MessageBubble
                    entryId="live-user"
                    msg={{ role: "user", text: live.userText }}
                    stewardName={stewardName}
                    roleGap={
                      messages.length > 0 && messages[messages.length - 1]?.role !== "user"
                    }
                    toolbarOpen={toolbarId === "live-user"}
                    onToolbarToggle={() =>
                      setToolbarId((prev) => (prev === "live-user" ? null : "live-user"))
                    }
                    onToolbarClose={() => setToolbarId(null)}
                  />
                  <LiveStewardBubble
                    entryId="live-steward"
                    live={live}
                    pending={sending}
                    stewardName={stewardName}
                  />
                </>
              )}
            </>
          )}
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

function StewardRow({
  entryId,
  name,
  isUser = false,
  roleGap = false,
  children,
}: {
  entryId: string;
  name: string;
  isUser?: boolean;
  roleGap?: boolean;
  children: ReactNode;
}): ReactNode {
  return (
    <div
      data-entry-id={entryId}
      className={`flex gap-2 px-3 py-1 ${roleGap ? "mt-2" : ""} ${
        isUser ? "flex-row-reverse" : ""
      }`}
    >
      <SpeakerAside name={name} seed="steward" isUser={isUser} />
      {children}
    </div>
  );
}

function MessageBubble({
  entryId,
  msg,
  stewardName,
  sessionId,
  onResend,
  busy,
  onBtw,
  roleGap = false,
  toolbarOpen = false,
  onToolbarToggle,
  onToolbarClose,
}: {
  entryId: string;
  msg: StewardChatMessage;
  stewardName: string;
  sessionId?: string;
  onResend?: (text: string) => void;
  busy?: boolean;
  /** Opens the side-question panel anchored at this message (ADR-0047). */
  onBtw?: () => void;
  roleGap?: boolean;
  toolbarOpen?: boolean;
  onToolbarToggle?: () => void;
  onToolbarClose?: () => void;
}): ReactNode {
  const { t } = useTranslation();
  const closeToolbar = onToolbarClose ?? (() => {});
  const actions: BubbleToolbarAction[] = [];
  if (onBtw !== undefined) {
    actions.push({
      key: "btw",
      label: t("chat.btw"),
      icon: BTW_ICON,
      onClick: () => {
        closeToolbar();
        onBtw();
      },
    });
  }
  const copyAction = makeCopyAction(msg.text, t, closeToolbar);
  if (copyAction !== null) actions.push(copyAction);
  const toolbarAvailable = actions.length > 0 && onToolbarToggle !== undefined;

  const handleBubbleClick = (e: ReactMouseEvent<HTMLDivElement>): void => {
    if (!toolbarAvailable) return;
    if ((e.target as HTMLElement).closest("a, button") !== null) return;
    if ((window.getSelection()?.toString() ?? "") !== "") return;
    onToolbarToggle!();
  };

  if (msg.role === "user") {
    return (
      <StewardRow entryId={entryId} name={t("chat.you")} isUser roleGap={roleGap}>
        <div
          onClick={handleBubbleClick}
          className={`relative max-w-[80%] rounded-lg bg-ink-accent/20 px-3 py-2 text-sm text-ink ${
            toolbarAvailable ? "cursor-pointer" : ""
          }`}
        >
          {toolbarOpen && <BubbleToolbar actions={actions} align="right" />}
          <MarkdownView text={msg.text} />
        </div>
      </StewardRow>
    );
  }
  const reply = msg.reply;
  if (reply && reply.type === "config_proposal" && sessionId !== undefined) {
    return (
      <StewardRow entryId={entryId} name={stewardName} roleGap={roleGap}>
        <ConfigProposalBubble reply={reply} sessionId={sessionId} />
      </StewardRow>
    );
  }
  if (reply && reply.type === "task_dispatch_pending") {
    return (
      <StewardRow entryId={entryId} name={stewardName} roleGap={roleGap}>
        <TaskDispatchBubble reply={reply} />
      </StewardRow>
    );
  }
  if (reply && reply.type === "conversation_message_pending") {
    return (
      <StewardRow entryId={entryId} name={stewardName} roleGap={roleGap}>
        <ConversationMessagePendingBubble reply={reply} />
      </StewardRow>
    );
  }
  return (
    <StewardRow entryId={entryId} name={stewardName} roleGap={roleGap}>
      <div
        onClick={handleBubbleClick}
        className={`relative max-w-[80%] rounded-lg px-3 py-2 text-sm text-ink ${
          toolbarAvailable ? "cursor-pointer" : ""
        } ${
          msg.failed === true
            ? "border border-dashed border-state-danger bg-state-danger/10"
            : "border border-ink-muted/40 bg-surface-raised"
        }`}
      >
        {toolbarOpen && <BubbleToolbar actions={actions} align="left" />}
        <MarkdownView text={msg.text} />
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
    </StewardRow>
  );
}

/** Live (in-flight) steward bubble: streaming → tool call → authoritative takeover. */
function LiveStewardBubble({
  entryId,
  live,
  pending,
  stewardName,
}: {
  entryId: string;
  live: StewardLiveTurn;
  pending: boolean;
  stewardName: string;
}): ReactNode {
  const text = live.authoritativeText ?? live.streamText;
  return (
    <StewardRow entryId={entryId} name={stewardName} roleGap>
      <div className="relative max-w-[80%] rounded-lg border border-ink-muted/40 bg-surface-raised px-3 py-2 text-sm text-ink">
        {text.length > 0 ? (
          <MarkdownView text={text} streaming={live.authoritativeText === null} />
        ) : live.activeTool !== null ? (
          <span className="text-ink-muted">正在调用工具 {live.activeTool}...</span>
        ) : pending ? (
          <span className="text-ink-muted">思考中...</span>
        ) : null}
      </div>
    </StewardRow>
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
    <div className="max-w-[80%] rounded-lg border border-ink-muted/40 bg-surface-raised p-3">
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
    <div className="max-w-[80%] rounded-lg border border-ink-muted/40 bg-surface-raised p-3">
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
  );
}
