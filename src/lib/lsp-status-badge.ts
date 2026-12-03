/**
 * LSP status badge state for the editor status bar (per-tab): polls the
 * backend status for one language and mirrors `$`/progress percentages onto
 * it. Extracted from the lsp-bridge overlay (now retired — the editor status
 * bar is the single home) so shell chrome can consume it without pulling the
 * monaco-editor dependency into the main bundle.
 */
import { useEffect, useState } from "react";
import { ipc } from "./ipc/client";
import { updateLspStatusCache } from "./lsp-status-cache";
import { useLspLanguages } from "./lsp-languages";

export type LspStatusKind = "not_started" | "initializing" | "ready" | "failed" | "disabled";

export function classifyEditorStatus(status: string): LspStatusKind {
  if (status.startsWith("failed")) return "failed";
  if (status === "ready") return "ready";
  if (status === "initializing") return "initializing";
  if (status === "disabled") return "disabled";
  return "not_started";
}

/** Status dot colors keyed by classified status (parity with the old overlay). */
export const LSP_STATUS_DOT_BG: Record<LspStatusKind, string> = {
  not_started: "bg-ink-muted/50",
  initializing: "bg-yellow-500",
  ready: "bg-green-500",
  failed: "bg-red-500",
  disabled: "bg-ink-muted/20",
};

function hasTauriRuntime(): boolean {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
}

const STATUS_POLL_MS = 2000;

export interface LspStatusBadge {
  /** Classified status (not_started when the poll has not covered it yet). */
  kind: LspStatusKind;
  /** Raw backend status string (for the hover tooltip). */
  raw: string;
  /** Latest `$`/progress percentage for this language (null when idle). */
  progressPct: number | null;
}

/** Mirrors one language's LSP status + work-done progress. Polls only while
 * the language is LSP-wired; the `$`/progress filter keys on the event's
 * language field so a tab shows its own server's indexing progress. */
export function useLspStatusBadge(language: string | null): LspStatusBadge {
  // Re-render when the SDK registry snapshot changes the LSP language set.
  const lspLanguages = useLspLanguages();
  const wired = language !== null && lspLanguages.includes(language);
  const [raw, setRaw] = useState<string>("not_started");
  const [progressPct, setProgressPct] = useState<number | null>(null);

  useEffect(() => {
    if (!wired || !hasTauriRuntime()) return undefined;
    let cancelled = false;

    const poll = async (): Promise<void> => {
      try {
        const statuses = await ipc.lspGetStatuses();
        if (cancelled) return;
        const mine = statuses.find((s) => s.language === language);
        const status = mine?.status ?? "not_started";
        setRaw(status);
        updateLspStatusCache({ [language]: status });
      } catch {
        // best-effort — the next poll retries
      }
    };

    let unlisten: (() => void) | undefined;
    void import("@tauri-apps/api/event")
      .then(({ listen }) =>
        listen<{
          language: string;
          method: string;
          params: { token?: string; value?: { kind?: string; percentage?: number } };
        // Backend strips chars Tauri rejects in event names ($/progress →
        // progress); the original method still rides in the payload.
        }>("lsp://progress", (e) => {
          if (e.payload.language !== language) return;
          const value = e.payload.params?.value;
          if (value === undefined || value === null) return;
          if (value.kind === "end") {
            setProgressPct(null);
          } else if (typeof value.percentage === "number") {
            setProgressPct(Math.max(0, Math.min(100, Math.round(value.percentage))));
          }
        }),
      )
      .then((fn) => {
        if (cancelled) fn();
        else unlisten = fn;
      });

    void poll();
    const timer = setInterval(() => void poll(), STATUS_POLL_MS);
    return () => {
      cancelled = true;
      clearInterval(timer);
      unlisten?.();
    };
  }, [language, wired]);

  return { kind: classifyEditorStatus(raw), raw, progressPct };
}
