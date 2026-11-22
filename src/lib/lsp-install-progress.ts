/**
 * Shared presentation for LSP install progress (ADR-0032 R4-c): maps the
 * `lsp://install` event messages (tagged union: stage transitions + throttled
 * download bytes + final done) onto localized copy, and formats byte counts
 * for the progress line. Consumed by the app-level event listener
 * (lsp-install-events.ts) and the Settings install row (LspSection).
 */
import type { TFunction } from "i18next";

/** Structural mirror of the shell's `LspInstallEventDto` (bindings only
 * export command-signature types; event payloads are declared here — same
 * pattern as NavStreamMessage for lsp://$/progress). */
export type LspInstallEventMsg =
  | { kind: "stage"; language: string; stage: string; detail: string }
  | {
      kind: "download";
      language: string;
      bytesDone: number;
      bytesTotal: number | null;
    }
  | {
      kind: "done";
      language: string;
      success: boolean;
      serverId: string | null;
      version: string | null;
      message: string | null;
    };

/** Global Tauri event name the shell broadcasts install events on. */
export const LSP_INSTALL_EVENT = "lsp://install";

/** Human-readable size for download progress (MB with one decimal). */
export function fmtMB(bytes: number): string {
  return `${(bytes / 1048576).toFixed(1)}MB`;
}

/** Localized copy for one install-progress event (stage/download only; the
 * done branch is rendered by the listener). Stage keys are the installer's
 * stable machine keys (`resolve` / `package-manager` / `download` / `verify`
 * / `extract`); unknown keys degrade to "installing". */
export function installProgressText(
  msg: Extract<LspInstallEventMsg, { kind: "stage" | "download" }>,
  t: TFunction,
): string {
  if (msg.kind === "stage") {
    switch (msg.stage) {
      case "resolve":
        return t("settings.lsp.installStage.resolve", { detail: msg.detail });
      case "package-manager":
        return t("settings.lsp.installStage.packageManager", { detail: msg.detail });
      case "download":
        return t("settings.lsp.installStage.download", { detail: msg.detail });
      case "verify":
        return t("settings.lsp.installStage.verify", { detail: msg.detail });
      case "extract":
        return t("settings.lsp.installStage.extract", { detail: msg.detail });
      default:
        return t("settings.lsp.installing");
    }
  }
  const total = msg.bytesTotal === null ? "?" : fmtMB(msg.bytesTotal);
  return t("settings.lsp.installDownloadProgress", {
    done: fmtMB(msg.bytesDone),
    total,
  });
}
