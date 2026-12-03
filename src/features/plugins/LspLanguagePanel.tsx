/**
 * Per-language LSP server panel (ADR-0037 follow-up): the Settings LSP tab
 * retired — each language plugin's config page hosts its own server panel
 * (server command/args editing, enable toggle, install/redetect/index/
 * start/stop, and the server log tail). All state flows through the existing
 * lsp_* IPC commands, so the LspManager stays the single source of truth.
 */
import { useCallback, useEffect, useState, type ReactNode } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { ipc } from "../../lib/ipc/client";
import { Field } from "../../components/ui/Field";
import { lspFileUri } from "../../lib/editor-ext/builtin/lsp-uri";
import { describeError } from "../../i18n";
import { toast } from "../../lib/store/toastStore";
import type { LspServerConfigDto } from "../../lib/ipc/client";
import {
  installProgressText,
  LSP_INSTALL_EVENT,
  type LspInstallEventMsg,
} from "../../lib/lsp-install-progress";

const STATUS_POLL_MS = 2000;

type StatusKind = "not_started" | "initializing" | "ready" | "failed" | "disabled";

function classifyStatus(status: string): StatusKind {
  if (status.startsWith("failed")) return "failed";
  if (status === "ready") return "ready";
  if (status === "initializing") return "initializing";
  if (status === "disabled") return "disabled";
  return "not_started";
}

const STATUS_DOT_CLASS: Record<StatusKind, string> = {
  not_started: "bg-ink-muted/40",
  initializing: "bg-yellow-500",
  ready: "bg-green-500",
  failed: "bg-red-500",
  disabled: "bg-ink-muted/20",
};

const STATUS_I18N_KEY: Record<StatusKind, string> = {
  not_started: "settings.lsp.statusNotStarted",
  initializing: "settings.lsp.statusInitializing",
  ready: "settings.lsp.statusReady",
  failed: "settings.lsp.statusFailed",
  disabled: "settings.lsp.statusDisabled",
};

type SourceKind = "user" | "autodetected" | "default" | "none";

const SOURCE_LABEL_CLASS: Record<SourceKind, string> = {
  user: "bg-blue-500/15 text-blue-600 dark:text-blue-400",
  autodetected: "bg-green-500/15 text-green-600 dark:text-green-400",
  default: "bg-ink-muted/15 text-ink-muted",
  none: "bg-ink-muted/10 text-ink-muted/50",
};

const SOURCE_I18N_KEY: Record<SourceKind, string> = {
  user: "settings.lsp.sourceUser",
  autodetected: "settings.lsp.sourceAutoDetected",
  default: "settings.lsp.sourceDefault",
  none: "settings.lsp.sourceNone",
};

export function LspLanguagePanel({ language }: { language: string }): ReactNode {
  const { t } = useTranslation();
  const queryClient = useQueryClient();
  const [config, setConfig] = useState<LspServerConfigDto | null>(null);
  const [status, setStatus] = useState("not_started");
  const [source, setSource] = useState<SourceKind>("default");
  const [loading, setLoading] = useState(true);
  const [saving, setSaving] = useState(false);
  const [detecting, setDetecting] = useState(false);
  const [indexing, setIndexing] = useState(false);
  const [clickedInstall, setClickedInstall] = useState(false);
  const [installProgress, setInstallProgress] = useState<string | null>(null);
  const [logsOpen, setLogsOpen] = useState(false);
  const [logs, setLogs] = useState<string[]>([]);

  const loadConfig = useCallback(async (): Promise<void> => {
    try {
      const configs = await ipc.lspGetConfigs();
      const found = configs.find((c) => c.language === language) ?? null;
      setConfig(found);
      if (found !== null) {
        try {
          const src = await ipc.lspConfigSource(language);
          setSource((src.source as SourceKind) ?? "default");
        } catch {
          setSource("default");
        }
      }
    } catch {
      setConfig(null);
    } finally {
      setLoading(false);
    }
  }, [language]);

  const loadStatus = useCallback(async (): Promise<void> => {
    try {
      const statuses = await ipc.lspGetStatuses();
      setStatus(
        statuses.find((s) => s.language === language)?.status ?? "not_started",
      );
    } catch {
      // ignore — status polling is best-effort
    }
  }, [language]);

  useEffect(() => {
    void loadConfig();
  }, [loadConfig]);

  useEffect(() => {
    void loadStatus();
    const timer = setInterval(() => void loadStatus(), STATUS_POLL_MS);
    return () => clearInterval(timer);
  }, [loadStatus]);

  // In-flight install for this language (survives page switches; the done
  // event is the primary UI update, polling is the resume path).
  const inflightQuery = useQuery({
    queryKey: ["lsp-install-inflight"],
    queryFn: () => ipc.lspInstallStatus(),
    refetchInterval: (query) => {
      const data = query.state.data;
      return data !== undefined && data.length > 0 ? 3000 : false;
    },
  });
  const installing =
    clickedInstall || (inflightQuery.data?.includes(language) ?? false);

  useEffect(() => {
    if (typeof window === "undefined" || !("__TAURI_INTERNALS__" in window)) {
      return undefined;
    }
    let unlisten: (() => void) | undefined;
    let cancelled = false;
    void import("@tauri-apps/api/event")
      .then(({ listen }) =>
        listen<LspInstallEventMsg>(LSP_INSTALL_EVENT, (e) => {
          const msg = e.payload;
          if (!msg) return;
          if (msg.kind === "done") {
            setInstallProgress(null);
            setClickedInstall(false);
            void queryClient.invalidateQueries({ queryKey: ["lsp-install-inflight"] });
            void loadStatus();
            void loadConfig();
          } else {
            setInstallProgress(installProgressText(msg, t));
          }
        }),
      )
      .then((fn) => {
        if (cancelled) fn();
        else unlisten = fn;
      });
    return () => {
      cancelled = true;
      unlisten?.();
    };
  }, [loadConfig, loadStatus, queryClient, t]);

  useEffect(() => {
    if (!logsOpen) return undefined;
    const refresh = async (): Promise<void> => {
      try {
        setLogs(await ipc.lspLogTail(200));
      } catch {
        // best-effort
      }
    };
    void refresh();
    const timer = setInterval(() => void refresh(), 3000);
    return () => clearInterval(timer);
  }, [logsOpen]);

  const updateConfig = useCallback(
    async (patch: Partial<LspServerConfigDto>): Promise<void> => {
      if (config === null) return;
      const updated = { ...config, ...patch };
      setSaving(true);
      setConfig(updated);
      try {
        await ipc.lspSetConfig(updated);
        // Disabling also stops the server backend-side; refresh the status so
        // the dot/start-stop button reflect the stopped process immediately.
        if (patch.enabled !== undefined) void loadStatus();
      } catch {
        void loadConfig();
      } finally {
        setSaving(false);
      }
    },
    [config, loadConfig, loadStatus],
  );

  const startServer = useCallback(async (): Promise<void> => {
    try {
      await ipc.lspStart(language, "");
      void loadStatus();
    } catch {
      // ignore — status remains not_started/failed
    }
  }, [language, loadStatus]);

  const stopServer = useCallback(async (): Promise<void> => {
    try {
      await ipc.lspStop(language);
      void loadStatus();
    } catch {
      // ignore
    }
  }, [language, loadStatus]);

  const runIndexer = useCallback(async (): Promise<void> => {
    const ws = await ipc.getWorkspace();
    const root = ws.root ?? "";
    if (root === "") {
      toast.error(t("settings.lsp.indexNoWorkspace"));
      return;
    }
    setIndexing(true);
    try {
      const report = await ipc.lspIndex(language, lspFileUri(root));
      toast.success(t("settings.lsp.indexDone", { documents: report.documents }));
    } catch (e) {
      toast.error(describeError(e));
    } finally {
      setIndexing(false);
    }
  }, [language, t]);

  const installServer = useCallback(async (): Promise<void> => {
    setClickedInstall(true);
    setInstallProgress(null);
    try {
      await ipc.lspInstall(language);
      // Outcome arrives via the global install done event (single channel).
    } catch {
      setClickedInstall(false);
      setInstallProgress(null);
    }
  }, [language]);

  const redetect = useCallback(async (): Promise<void> => {
    setDetecting(true);
    try {
      const detected = await ipc.lspRedetect(language);
      if (detected !== null) {
        setConfig(detected);
        setSource("autodetected");
      } else {
        setSource("default");
      }
    } catch {
      // ignore — user can retry
    } finally {
      setDetecting(false);
    }
  }, [language]);

  if (loading) {
    return <p className="text-sm text-ink-muted">…</p>;
  }
  if (config === null) {
    return null;
  }

  // Derived server facts from the backend, not the config source: a user
  // config can point at a missing command (the classic "failed" state), and a
  // github-release install registers an absolute path as user config. Only a
  // real command-resolution probe can tell "installed" from "configured".
  const installed = config.server_available === true;
  const installable = config.server_installable === true;
  const enabled = config.enabled ?? false;
  // Disabled config means "do not run": the backend stops the server, so show
  // the disabled state immediately instead of a stale ready/failed poll. The
  // start/stop control then collapses to a grayed-out Start button.
  const kind: StatusKind = enabled ? classifyStatus(status) : "disabled";
  const enabledFailed = enabled && kind === "failed";
  const failureReason = status.startsWith("failed:")
    ? status.slice("failed:".length).trim()
    : "";

  return (
    <section className="rounded-[12px_255px_15px_225px/225px_15px_255px_12px] border border-ink-muted/25 bg-surface-overlay p-4">
      <div className="mb-3 flex flex-wrap items-center gap-2">
        <h3 className="font-note-hand text-base text-ink-accent">
          {t("settings.lsp.heading")}
        </h3>
        <span
          className={`inline-block h-2 w-2 rounded-full ${STATUS_DOT_CLASS[kind]}`}
          title={t(STATUS_I18N_KEY[kind])}
        />
        <span className="text-xs text-ink-muted">{t(STATUS_I18N_KEY[kind])}</span>
        <span
          className={`rounded px-1.5 py-0.5 text-[10px] font-medium ${SOURCE_LABEL_CLASS[source]}`}
          title={t(SOURCE_I18N_KEY[source])}
        >
          {t(SOURCE_I18N_KEY[source])}
        </span>
        {saving && <span className="text-xs text-ink-muted">{t("settings.lsp.saving")}</span>}
        {detecting && <span className="text-xs text-ink-muted">{t("settings.lsp.detecting")}</span>}
        <button
          type="button"
          onClick={() => void updateConfig({ enabled: !enabled })}
          aria-pressed={enabled}
          aria-label={t("settings.lsp.heading")}
          title={t("settings.lsp.enabledHint")}
          className={`ml-auto shrink-0 rounded-full border px-2.5 py-0.5 text-xs focus-visible:ring-2 focus-visible:ring-ink-accent ${
            enabledFailed
              ? "border-state-danger/50 text-state-danger"
              : enabled
                ? "border-state-ok/50 text-state-ok"
                : "border-ink-muted/40 text-ink-muted"
          }`}
          data-testid="lsp-enabled-toggle"
        >
          {enabledFailed
            ? t("settings.lsp.enabledFailed")
            : enabled
              ? t("common.enabled")
              : t("common.disabled")}
        </button>
      </div>
      {failureReason !== "" && (
        <p
          className="mb-2 line-clamp-2 text-xs text-state-danger"
          title={failureReason}
          data-testid="lsp-failure-reason"
        >
          {failureReason}
        </p>
      )}

      <div className="grid grid-cols-[1fr_1fr] gap-x-3 gap-y-2">
        <label className="flex min-w-0 flex-col gap-1">
          <span className="text-xs font-medium text-ink-muted">
            {t("plugins.languageConfig.commandLabel")}
          </span>
          <Field
            value={config.command}
            onChange={(e) => void updateConfig({ command: e.target.value })}
            // Re-probe availability once the user finishes editing; doing it
            // per keystroke would spam lspGetConfigs.
            onBlur={() => void loadConfig()}
            placeholder="command"
            aria-label={`${t("settings.lsp.heading")}-${t("plugins.languageConfig.commandLabel")}`}
          />
        </label>
        <label className="flex min-w-0 flex-col gap-1">
          <span className="text-xs font-medium text-ink-muted">
            {t("plugins.languageConfig.argsLabel")}
          </span>
          <Field
            value={(config.args ?? []).join(" ")}
            onChange={(e) =>
              void updateConfig({
                args: e.target.value.split(/\s+/).filter((s) => s.length > 0),
              })
            }
            placeholder={t("settings.lsp.argsPlaceholder")}
            aria-label={`${t("settings.lsp.heading")}-${t("plugins.languageConfig.argsLabel")}`}
          />
        </label>
      </div>

      <div className="mt-3 flex flex-wrap items-center gap-2">
        {kind === "ready" || kind === "initializing" ? (
          <button
            type="button"
            onClick={() => void stopServer()}
            className="rounded-full border border-ink-muted/40 px-2.5 py-0.5 text-xs text-ink-muted hover:bg-ink-muted/10"
          >
            {t("settings.lsp.stop")}
          </button>
        ) : (
          <button
            type="button"
            onClick={() => void startServer()}
            disabled={kind === "disabled" || !enabled}
            className="rounded-full border border-ink-muted/40 px-2.5 py-0.5 text-xs text-ink-muted hover:bg-ink-muted/10 disabled:cursor-not-allowed disabled:opacity-40"
          >
            {t("settings.lsp.start")}
          </button>
        )}
        <button
          type="button"
          onClick={() => void installServer()}
          disabled={installing || installed || !installable}
          className="rounded-full border border-ink-muted/40 px-2.5 py-0.5 text-xs text-ink-muted hover:bg-ink-muted/10 disabled:cursor-not-allowed disabled:opacity-40"
          title={
            installed
              ? t("settings.lsp.installedHint")
              : installable
                ? t("settings.lsp.installHint")
                : t("settings.lsp.cannotInstallHint")
          }
        >
          {installing
            ? t("settings.lsp.installing")
            : installed
              ? t("settings.lsp.installed")
              : installable
                ? t("settings.lsp.install")
                : t("settings.lsp.cannotInstall")}
        </button>
        <button
          type="button"
          onClick={() => void redetect()}
          disabled={detecting}
          className="rounded-full border border-ink-muted/40 px-2.5 py-0.5 text-xs text-ink-muted hover:bg-ink-muted/10 disabled:cursor-not-allowed disabled:opacity-40"
        >
          {t("settings.lsp.redetect")}
        </button>
        <button
          type="button"
          onClick={() => void runIndexer()}
          disabled={indexing}
          className="rounded-full border border-ink-muted/40 px-2.5 py-0.5 text-xs text-ink-muted hover:bg-ink-muted/10 disabled:cursor-not-allowed disabled:opacity-40"
          title={t("settings.lsp.indexHint")}
        >
          {indexing ? t("settings.lsp.indexing") : t("settings.lsp.index")}
        </button>
        {installing && installProgress !== null && (
          <span className="text-xs text-ink-muted" aria-live="polite">
            {installProgress}
          </span>
        )}
        <button
          type="button"
          onClick={() => setLogsOpen((v) => !v)}
          aria-expanded={logsOpen}
          className="ml-auto rounded-full border border-ink-muted/30 px-2.5 py-0.5 text-xs text-ink-muted hover:bg-ink-muted/10"
        >
          {logsOpen ? t("settings.lsp.logsHide") : t("settings.lsp.logsShow")}
        </button>
      </div>
      {logsOpen && (
        <pre
          data-testid="lsp-log-tail"
          className="mt-2 max-h-60 overflow-auto whitespace-pre-wrap rounded border border-ink-muted/30 bg-surface p-2 font-mono text-[11px] leading-relaxed text-ink-muted"
        >
          {logs.length === 0 ? t("settings.lsp.logsEmpty") : logs.join("\n")}
        </pre>
      )}
    </section>
  );
}
