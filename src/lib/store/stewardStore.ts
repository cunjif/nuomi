/**
 * App-level steward chat state (session, messages, live turn, sending).
 *
 * Zustand keeps the in-flight turn alive across view switches: Shell hosts a
 * single StewardEventBridge (`StewardRuntime`) that subscribes to the steward
 * session channel for the whole app lifetime, so leaving the steward page only
 * unmounts the view — never the stream subscriber, live buffer, or send flow.
 */
import { create } from "zustand";
import { ipc } from "../ipc/client";
import type { StewardMessageDto, StewardReplyDto } from "../ipc/bindings.gen";
import { asRecord, asString } from "../events/payload";
import type { DomainEvent } from "../events/types";

export interface StewardChatMessage {
  role: "user" | "steward";
  /** Persisted event seq (BTW anchor); absent on optimistic/live rows. */
  seq?: number;
  text: string;
  reply?: StewardReplyDto;
  /** Degrade (steward.llm_failed) or IPC error — offers one-click resend. */
  failed?: boolean;
  /** Original user text for the resend affordance. */
  resendText?: string;
}

export interface StewardLiveTurn {
  /** The user message of the in-flight turn (optimistic bubble + resend source). */
  userText: string;
  /** Accumulated `steward.delta` increments. */
  streamText: string;
  /** Authoritative text from `steward.message` — replaces the stream buffer. */
  authoritativeText: string | null;
  /** Tool currently executing (`steward.tool_call` → `steward.tool_result`). */
  activeTool: string | null;
  /** `steward.llm_failed` seen — the turn degrades (spec 5.1.3). */
  failed: boolean;
  failedReason: string | null;
}

/** Failure snapshot returned when a turn is closed. */
export interface StewardTurnResult {
  failed: boolean;
  failedReason: string | null;
}

interface StewardState {
  sessionId: string | null;
  messages: StewardChatMessage[];
  ensureError: boolean;
  live: StewardLiveTurn | null;
  sending: boolean;
  /** Bumped after each completed turn; StewardChat invalidates contextUsage. */
  contextUsageVersion: number;
  initialized: boolean;
  /** Idempotent singleton-session bootstrap (first steward mount). */
  init: () => Promise<void>;
  /** Reloads persisted messages (gives fresh turns their event seqs). */
  reloadMessages: (sessionId: string) => Promise<void>;
  /** Applies one batch of domain events (from the persistent bridge). */
  applyStreamEvents: (batch: DomainEvent[]) => void;
  /** Sends a turn through the IPC and commits the authoritative conclusion. */
  sendMessage: (text: string, attachmentIds: string[]) => Promise<boolean>;
  /** Test-only: reset all state and bootstrap memoization. */
  reset: () => void;
}

const INITIAL = {
  sessionId: null as string | null,
  messages: [] as StewardChatMessage[],
  ensureError: false,
  live: null as StewardLiveTurn | null,
  sending: false,
  contextUsageVersion: 0,
  initialized: false,
};

let initPromise: Promise<void> | null = null;

function normalizeRows(rows: StewardMessageDto[]): StewardChatMessage[] {
  return rows.map((row) => ({
    role: row.role,
    seq: row.seq,
    text: row.text,
    reply: row.reply ?? undefined,
  }));
}

function yieldFrame(): Promise<void> {
  return new Promise((resolve) => {
    if (typeof requestAnimationFrame === "function") {
      requestAnimationFrame(() => resolve());
    } else {
      setTimeout(resolve, 0);
    }
  });
}

async function refreshPersistedMessages(sessionId: string): Promise<void> {
  try {
    const rows = await ipc.stewardListSessionMessages(sessionId, 200);
    if (rows.length > 0) {
      useStewardStore.setState({ messages: normalizeRows(rows) });
    }
  } catch {
    // Best-effort: the optimistic pair stays rendered if reload fails.
  }
}

export function stewardReplyText(reply: StewardReplyDto): string {
  switch (reply.type) {
    case "text":
      return reply.content;
    case "config_proposal":
      return `配置变更建议（${reply.proposal_id}）：\n${reply.diff}`;
    case "task_dispatch_pending":
      return `任务派发待确认：任务 ${reply.task_id} → 团队 ${reply.team_id}`;
    case "conversation_message_pending":
      return `待确认向「${reply.target_title}」发送消息：${reply.text}`;
    case "team_proposal_pending":
      return `组队提案已进入审批收件箱（${reply.proposal_id}）`;
    case "evolution_accepted":
      return `进化周期已受理，周期 ID: ${reply.cycle_id}`;
    case "clarify":
      return `请明确您的意图：${reply.candidates.map((c) => c.kind).join(", ")}`;
    case "refused":
      return `拒绝: ${reply.reason}`;
  }
}

export const useStewardStore = create<StewardState>((set, get) => ({
  ...INITIAL,

  init: () => {
    if (get().initialized) return Promise.resolve();
    if (initPromise !== null) return initPromise;
    initPromise = (async () => {
      try {
        const session = await ipc.stewardEnsureSingletonSession();
        const history = await ipc.stewardListSessionMessages(session.id, 200);
        set({
          sessionId: session.id,
          ensureError: false,
          initialized: true,
          messages: normalizeRows(history),
        });
      } catch {
        set({ ensureError: true });
      } finally {
        initPromise = null;
      }
    })();
    return initPromise;
  },

  reloadMessages: async (sessionId) => {
    const rows = await ipc.stewardListSessionMessages(sessionId, 200);
    set({ messages: normalizeRows(rows) });
  },

  applyStreamEvents: (batch) => {
    for (const ev of batch) {
      const p = asRecord(ev.payload);
      if (p === null) continue;
      switch (ev.type) {
        case "steward.delta": {
          const live = get().live;
          if (live === null || live.authoritativeText !== null) break;
          set({ live: { ...live, streamText: live.streamText + asString(p.text) } });
          break;
        }
        case "steward.message": {
          const live = get().live;
          if (live === null) break;
          set({ live: { ...live, authoritativeText: asString(p.text) } });
          break;
        }
        case "steward.tool_call": {
          const live = get().live;
          if (live === null) break;
          set({ live: { ...live, activeTool: asString(p.name) } });
          break;
        }
        case "steward.tool_result": {
          const live = get().live;
          if (live === null) break;
          set({ live: { ...live, activeTool: null } });
          break;
        }
        case "steward.llm_failed": {
          const live = get().live;
          if (live === null) break;
          set({
            live: {
              ...live,
              failed: true,
              failedReason: asString(p.reason) || "unknown",
            },
          });
          break;
        }
        case "steward.reply_completed": {
          const state = get();
          // A turn started outside sendMessage (or after a webview reload)
          // still has an authoritative persisted pair to pull in.
          if (state.sessionId !== null && !state.sending && state.live === null) {
            void refreshPersistedMessages(state.sessionId);
          }
          break;
        }
        default:
          break;
      }
    }
  },

  sendMessage: async (text, attachmentIds) => {
    if (!text.trim() || get().sending) return false;
    let sessionId = get().sessionId;
    if (sessionId === null) {
      try {
        const session = await ipc.stewardEnsureSingletonSession();
        sessionId = session.id;
        set({ sessionId: session.id, ensureError: false });
      } catch {
        set({ ensureError: true });
        return false;
      }
    }

    // Opens the live turn and locks sends until the IPC conclusion returns.
    set({
      sending: true,
      live: {
        userText: text,
        streamText: "",
        authoritativeText: null,
        activeTool: null,
        failed: false,
        failedReason: null,
      },
    });

    try {
      const reply = await ipc.stewardSendMessage(
        sessionId,
        text,
        attachmentIds.length > 0 ? attachmentIds : undefined,
      );
      // Yield one frame before committing: bus events published before the
      // IPC return may still sit in the rAF batch pipeline — flush them first
      // so the commit sees the degrade flag.
      await yieldFrame();
      const snapshot = get().live;
      const failed = snapshot?.failed ?? false;
      set((prev) => ({
        live: null,
        sending: false,
        messages: [
          ...prev.messages,
          { role: "user", text },
          {
            role: "steward",
            text: stewardReplyText(reply),
            reply,
            failed,
            resendText: failed ? text : undefined,
          },
        ],
        contextUsageVersion: prev.contextUsageVersion + 1,
      }));
      // Reload persisted messages so the fresh turn gets its event seqs —
      // without them the new bubble has no BTW anchor until the next visit.
      if (!failed) {
        void refreshPersistedMessages(sessionId);
      }
      return true;
    } catch (e) {
      await yieldFrame();
      set((prev) => ({
        live: null,
        sending: false,
        messages: [
          ...prev.messages,
          { role: "user", text },
          {
            role: "steward",
            text: `发送失败: ${e}`,
            failed: true,
            resendText: text,
          },
        ],
      }));
      // Draft and attachments live in the composer and are kept on failure
      // (spec 5.1.3 / 5.3.3-1c) — the user can remove the named attachment
      // and retry.
      return false;
    }
  },

  reset: () => {
    initPromise = null;
    set({ ...INITIAL });
  },
}));
