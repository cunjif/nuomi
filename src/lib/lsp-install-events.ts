/**
 * App-level listener for the backend `lsp://install` event channel. Owns the
 * per-language install progress toasts so an install started anywhere stays
 * visible from anywhere: tab/page switches and WebView reloads do not orphan
 * it (the install runs backend-side; a reload simply re-attaches this
 * listener, and Settings re-hydrates in-flight state via lspInstallStatus).
 *
 * On `done` the progress toast is replaced by the success/error toast and the
 * status fast-fail cache is refreshed (the backend already ran the
 * post-install redetect before emitting).
 */
import { useEffect } from "react";
import { useToastStore } from "./store/toastStore";
import { toast } from "./store/toastStore";
import { ipc } from "./ipc/client";
import { updateLspStatusCache } from "./lsp-status-cache";
import { describeError, i18n } from "../i18n";
import {
  installProgressText,
  LSP_INSTALL_EVENT,
  type LspInstallEventMsg,
} from "./lsp-install-progress";

/** Long-lived duration for the in-flight progress toast (replaced by the
 * done toast long before this fires; the cap only guards stuck installs). */
const PROGRESS_TOAST_MS = 600_000;

export function useLspInstallEvents(): void {
  useEffect(() => {
    if (typeof window === "undefined" || !("__TAURI_INTERNALS__" in window)) {
      return undefined;
    }
    const progressToasts = new Map<string, number>();
    let unlisten: (() => void) | undefined;
    let cancelled = false;

    const refreshStatusCache = async (): Promise<void> => {
      try {
        const statuses = await ipc.lspGetStatuses();
        const map: Record<string, string> = {};
        for (const s of statuses) {
          map[s.language] = s.status;
        }
        updateLspStatusCache(map);
      } catch {
        // Cache refresh is best-effort; the status poll re-feeds it anyway.
      }
    };

    const handle = (msg: LspInstallEventMsg): void => {
      const { t } = i18n;
      const store = useToastStore.getState();
      if (msg.kind === "done") {
        const progressId = progressToasts.get(msg.language);
        progressToasts.delete(msg.language);
        if (progressId !== undefined) store.dismiss(progressId);
        if (msg.success) {
          toast.success(
            t("settings.lsp.installDone", {
              server: msg.serverId ?? msg.language,
              version: msg.version ?? "",
            }),
          );
        } else {
          toast.error(
            t("settings.lsp.installFailed", {
              message: msg.message ?? describeError(new Error("install failed")),
            }),
          );
        }
        void refreshStatusCache();
        return;
      }
      // stage/download: one long-lived toast per language, updated in place.
      const text = installProgressText(msg, t);
      const existing = progressToasts.get(msg.language);
      if (existing !== undefined) {
        useToastStore.getState().update(existing, text);
      } else {
        const id = store.push("info", text, { durationMs: PROGRESS_TOAST_MS });
        progressToasts.set(msg.language, id);
      }
    };

    void import("@tauri-apps/api/event")
      .then(({ listen }) => listen<LspInstallEventMsg>(LSP_INSTALL_EVENT, (e) => {
        if (e.payload) handle(e.payload);
      }))
      .then((fn) => {
        if (cancelled) fn();
        else unlisten = fn;
      });
    return () => {
      cancelled = true;
      unlisten?.();
    };
  }, []);
}
