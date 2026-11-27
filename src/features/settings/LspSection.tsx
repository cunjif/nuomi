/**
 * LSP (Language Server Protocol) configuration section for the Settings page.
 * Lets users configure the Language Server command and arguments for each
 * supported language, toggle LSP on/off per language, and view/start/stop
 * server status. Configurations are persisted via the lsp_set_config IPC
 * command. Auto-detection (ADR-0028) probes PATH and SDK locations on first
 * use; the source label shows whether the effective config is user-edited,
 * auto-detected, or the hardcoded default.
 */
import { useState, useEffect, useCallback, useMemo, type ReactNode } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { ipc } from "../../lib/ipc/client";
import { lspFileUri } from "../../lib/editor-ext/builtin/lsp-uri";
import { describeError } from "../../i18n";
import { toast } from "../../lib/store/toastStore";
import type { LspServerConfigDto, LspServerStatusDto } from "../../lib/ipc/client";
import {
  installProgressText,
  LSP_INSTALL_EVENT,
  type LspInstallEventMsg,
} from "../../lib/lsp-install-progress";
import { Spinner } from "../../components/ui/Spinner";

const LANGUAGE_LABELS: Record<string, string> = {
  typescript: "TypeScript",
  javascript: "JavaScript",
  python: "Python",
  java: "Java",
  go: "Go",
  rust: "Rust",
  c: "C",
  cpp: "C++",
  html: "HTML",
  css: "CSS",
  json: "JSON",
};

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

export function LspSection(): ReactNode {
  const { t } = useTranslation();
  const queryClient = useQueryClient();
  // ADR-0035: language labels come from the SdkRegistry when available, so
  // plugin-contributed languages show their declared label instead of the raw
  // id. The constant below stays as the pre-IPC fallback.
  const sdkEntriesQuery = useQuery({
    queryKey: ["sdk-entries"],
    queryFn: () => ipc.sdkListConfigs(),
  });
  const languageLabels = useMemo(() => {
    const labels: Record<string, string> = { ...LANGUAGE_LABELS };
    for (const entry of sdkEntriesQuery.data ?? []) {
      labels[entry.language] = entry.label;
    }
    return labels;
  }, [sdkEntriesQuery.data]);
  const [configs, setConfigs] = useState<LspServerConfigDto[]>([]);
  const [statuses, setStatuses] = useState<LspServerStatusDto[]>([]);
  const [sources, setSources] = useState<Record<string, SourceKind>>({});
  const [loading, setLoading] = useState(true);
  const [saving, setSaving] = useState<string | null>(null);
  const [detecting, setDetecting] = useState<string | null>(null);

  const loadConfigs = useCallback(async () => {
    try {
      const result = await ipc.lspGetConfigs();
      setConfigs(result);
      const sourceMap: Record<string, SourceKind> = {};
      await Promise.all(
        result.map(async (cfg) => {
          try {
            const src = await ipc.lspConfigSource(cfg.language);
            sourceMap[cfg.language] = (src.source as SourceKind) ?? "default";
          } catch {
            sourceMap[cfg.language] = "default";
          }
        }),
      );
      setSources(sourceMap);
    } catch {
      setConfigs([]);
    } finally {
      setLoading(false);
    }
  }, []);

  const loadStatuses = useCallback(async () => {
    try {
      const result = await ipc.lspGetStatuses();
      setStatuses(result);
    } catch {
      // ignore — status polling is best-effort
    }
  }, []);

  useEffect(() => {
    void loadConfigs();
  }, [loadConfigs]);

  useEffect(() => {
    void loadStatuses();
    const timer = setInterval(() => void loadStatuses(), STATUS_POLL_MS);
    return () => clearInterval(timer);
  }, [loadStatuses]);

  const updateConfig = useCallback(
    async (language: string, patch: Partial<LspServerConfigDto>): Promise<void> => {
      const existing = configs.find((c) => c.language === language);
      if (existing === undefined) return;
      const updated = { ...existing, ...patch };
      setSaving(language);
      setConfigs((prev) => prev.map((c) => (c.language === language ? updated : c)));
      try {
        await ipc.lspSetConfig(updated);
      } catch {
        void loadConfigs();
      } finally {
        setSaving(null);
      }
    },
    [configs, loadConfigs],
  );

  const startServer = useCallback(async (language: string): Promise<void> => {
    try {
      await ipc.lspStart(language, "");
      void loadStatuses();
    } catch {
      // ignore — user will see status remain not_started/failed
    }
  }, [loadStatuses]);

  const stopServer = useCallback(async (language: string): Promise<void> => {
    try {
      await ipc.lspStop(language);
      void loadStatuses();
    } catch {
      // ignore
    }
  }, [loadStatuses]);

  // Offline SCIP index generation (ADR-0032 R4-4): registry-declared indexer
  // runs in the workspace root, then the index mounts for cold-start nav.
  const [indexing, setIndexing] = useState<string | null>(null);
  const runIndexer = useCallback(
    async (language: string): Promise<void> => {
      const ws = await ipc.getWorkspace();
      const root = ws.root ?? "";
      if (root === "") {
        toast.error(t("settings.lsp.indexNoWorkspace"));
        return;
      }
      setIndexing(language);
      try {
        const report = await ipc.lspIndex(language, lspFileUri(root));
        toast.success(t("settings.lsp.indexDone", { documents: report.documents }));
      } catch (e) {
        toast.error(describeError(e));
      } finally {
        setIndexing(null);
      }
    },
    [t],
  );

  // Registry-driven install (ADR-0032 R4-c): npm/pypi/go-install land on
  // PATH; github-release downloads into the app-data lsp/ dir. The install
  // runs backend-side: progress/outcome toasts are owned by the app-level
  // lsp://install listener, and this row additionally shows the inline
  // progress line. In-flight installs survive page switches — re-entering
  // Settings re-hydrates them from the backend registry (lspInstallStatus).
  const [clickedInstall, setClickedInstall] = useState<string | null>(null);
  const [installProgress, setInstallProgress] = useState<string | null>(null);
  const inflightQuery = useQuery({
    queryKey: ["lsp-install-inflight"],
    queryFn: () => ipc.lspInstallStatus(),
    // Poll only while an install is actually running (page-switch resume
    // path); the done event drives the primary UI updates.
    refetchInterval: (query) => {
      const data = query.state.data;
      return data !== undefined && data.length > 0 ? 3000 : false;
    },
  });
  const installing = clickedInstall ?? inflightQuery.data?.[0] ?? null;

  // Inline progress line: listen to the same global install events (a no-op
  // without a Tauri runtime — tests drive the in-flight query instead).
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
            setClickedInstall(null);
            // Drop the in-flight snapshot immediately (without this the
            // stale query data keeps the row on "installing" until the
            // next 3s poll sees an empty backend registry).
            void queryClient.invalidateQueries({ queryKey: ["lsp-install-inflight"] });
            // The backend post-install wiring (user-config registration +
            // redetect) changes the config source — reload configs/sources
            // so the row flips to its installed form without waiting for a
            // manual refresh.
            void loadStatuses();
            void loadConfigs();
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
  }, [loadConfigs, loadStatuses, queryClient, t]);

  const installServer = useCallback(
    async (language: string): Promise<void> => {
      setClickedInstall(language);
      setInstallProgress(null);
      try {
        await ipc.lspInstall(language);
        // Outcome arrives via the global lsp://install done event (toast +
        // inline-state reset); the invoke result is intentionally not used.
        // The invoke promise rejects on failure too — no toast here: the done
        // event is the single outcome channel, otherwise every failed install
        // surfaces two identical error toasts (event + invoke fallback).
      } catch {
        setClickedInstall(null);
        setInstallProgress(null);
      }
    },
    [],
  );

  const redetect = useCallback(
    async (language: string): Promise<void> => {
      setDetecting(language);
      try {
        const detected = await ipc.lspRedetect(language);
        if (detected !== null) {
          setConfigs((prev) =>
            prev.map((c) => (c.language === language ? detected : c)),
          );
          setSources((prev) => ({ ...prev, [language]: "autodetected" }));
        } else {
          setSources((prev) => ({ ...prev, [language]: "default" }));
        }
      } catch {
        // ignore — user can retry
      } finally {
        setDetecting(null);
      }
    },
    [],
  );

  // Loaded editor plugins (ADR-0032 R4-6): read-only visibility.
  const pluginsQuery = useQuery({
    queryKey: ["lsp-plugins"],
    queryFn: () => ipc.lspPluginsList(),
    staleTime: 30_000,
  });

  // Server stderr log tail (ADR-0032 R3): 3s polling while expanded.
  const [logsOpen, setLogsOpen] = useState(false);
  const [logs, setLogs] = useState<string[]>([]);
  const refreshLogs = useCallback(async () => {
    try {
      setLogs(await ipc.lspLogTail(200));
    } catch {
      // best-effort
    }
  }, []);
  useEffect(() => {
    if (!logsOpen) return undefined;
    void refreshLogs();
    const timer = setInterval(() => void refreshLogs(), 3000);
    return () => clearInterval(timer);
  }, [logsOpen, refreshLogs]);

  if (loading) {
    return (
      <div className="p-4">
        <Spinner label={t("settings.lsp.loading")} />
      </div>
    );
  }

  return (
    <div className="flex h-full flex-col overflow-y-auto p-4">
      <h2 className="mb-1 text-lg font-semibold text-ink">{t("settings.lsp.heading")}</h2>
      <p className="mb-4 text-sm text-ink-muted">{t("settings.lsp.hint")}</p>

      <div className="space-y-3">
        {configs.map((cfg) => {
          const label = languageLabels[cfg.language] ?? cfg.language;
          const isSaving = saving === cfg.language;
          const isDetecting = detecting === cfg.language;
          const status = statuses.find((s) => s.language === cfg.language)?.status ?? "not_started";
          const kind = classifyStatus(status);
          const source: SourceKind = sources[cfg.language] ?? "default";
          // Server already in place: a probe-confirmed autodetect, or a
          // registered user config (github-release installs register the
          // extracted binary as user config — outside PATH, so redetect
          // never sees it). Re-installing the registry default would not
          // take effect under a user config anyway (user > autodetected >
          // default precedence).
          const installed = source === "autodetected" || source === "user";
          return (
            <div
              key={cfg.language}
              className="rounded border border-ink-muted/30 bg-surface p-3"
            >
              <div className="mb-2 flex items-center justify-between">
                <div className="flex items-center gap-2">
                  <span className="font-medium text-ink">{label}</span>
                  <span
                    className={`rounded px-1.5 py-0.5 text-[10px] font-medium ${SOURCE_LABEL_CLASS[source]}`}
                    title={t(SOURCE_I18N_KEY[source])}
                  >
                    {t(SOURCE_I18N_KEY[source])}
                  </span>
                  <span
                    className={`inline-block h-2 w-2 rounded-full ${STATUS_DOT_CLASS[kind]}`}
                    title={t(STATUS_I18N_KEY[kind])}
                  />
                  <span className="text-xs text-ink-muted">{t(STATUS_I18N_KEY[kind])}</span>
                  {isSaving && (
                    <span className="text-xs text-ink-muted">{t("settings.lsp.saving")}</span>
                  )}
                  {isDetecting && (
                    <span className="text-xs text-ink-muted">{t("settings.lsp.detecting")}</span>
                  )}
                </div>
                <div className="flex items-center gap-3">
                  <button
                    type="button"
                    onClick={() => void runIndexer(cfg.language)}
                    disabled={indexing !== null}
                    className="rounded border border-ink-muted/40 px-2 py-0.5 text-xs text-ink-muted hover:bg-ink-muted/10 disabled:cursor-not-allowed disabled:opacity-40"
                    title={t("settings.lsp.indexHint")}
                  >
                    {indexing === cfg.language ? t("settings.lsp.indexing") : t("settings.lsp.index")}
                  </button>
                  <button
                    type="button"
                    onClick={() => void installServer(cfg.language)}
                    disabled={installing !== null || installed}
                    className="rounded border border-ink-muted/40 px-2 py-0.5 text-xs text-ink-muted hover:bg-ink-muted/10 disabled:cursor-not-allowed disabled:opacity-40"
                    title={t("settings.lsp.installHint")}
                  >
                    {installing === cfg.language
                      ? t("settings.lsp.installing")
                      : installed
                        ? t("settings.lsp.installed")
                        : t("settings.lsp.install")}
                  </button>
                  {installing === cfg.language && installProgress !== null && (
                    <span className="text-xs text-ink-muted" aria-live="polite">
                      {installProgress}
                    </span>
                  )}
                  <button
                    type="button"
                    onClick={() => void redetect(cfg.language)}
                    disabled={isDetecting}
                    className="rounded border border-ink-muted/40 px-2 py-0.5 text-xs text-ink-muted hover:bg-ink-muted/10 disabled:cursor-not-allowed disabled:opacity-40"
                  >
                    {t("settings.lsp.redetect")}
                  </button>
                  {kind === "ready" || kind === "initializing" ? (
                    <button
                      type="button"
                      onClick={() => void stopServer(cfg.language)}
                      className="rounded border border-ink-muted/40 px-2 py-0.5 text-xs text-ink-muted hover:bg-ink-muted/10"
                    >
                      {t("settings.lsp.stop")}
                    </button>
                  ) : (
                    <button
                      type="button"
                      onClick={() => void startServer(cfg.language)}
                      disabled={kind === "disabled"}
                      className="rounded border border-ink-muted/40 px-2 py-0.5 text-xs text-ink-muted hover:bg-ink-muted/10 disabled:cursor-not-allowed disabled:opacity-40"
                    >
                      {t("settings.lsp.start")}
                    </button>
                  )}
                  <label className="flex cursor-pointer items-center gap-1.5 text-sm text-ink-muted">
                    <input
                      type="checkbox"
                      checked={cfg.enabled ?? false}
                      onChange={(e) => void updateConfig(cfg.language, { enabled: e.target.checked })}
                      className="h-4 w-4"
                    />
                    {(cfg.enabled ?? false) ? t("settings.lsp.enabled") : t("settings.lsp.disabled")}
                  </label>
                </div>
              </div>
              <div className="grid grid-cols-[1fr_1fr] gap-2">
                <input
                  type="text"
                  value={cfg.command}
                  onChange={(e) => void updateConfig(cfg.language, { command: e.target.value })}
                  placeholder="command"
                  className="rounded border border-ink-muted/40 bg-surface px-2 py-1 text-sm text-ink focus:border-ink-accent focus:outline-none"
                />
                <input
                  type="text"
                  value={(cfg.args ?? []).join(" ")}
                  onChange={(e) =>
                    void updateConfig(cfg.language, {
                      args: e.target.value.split(/\s+/).filter((s) => s.length > 0),
                    })
                  }
                  placeholder={t("settings.lsp.argsPlaceholder")}
                  className="rounded border border-ink-muted/40 bg-surface px-2 py-1 text-sm text-ink focus:border-ink-accent focus:outline-none"
                />
              </div>
            </div>
          );
        })}
      </div>

      {pluginsQuery.data !== undefined && pluginsQuery.data.length > 0 && (
        <div className="mt-4">
          <h4 className="text-xs font-semibold text-ink">{t("settings.lsp.pluginsTitle")}</h4>
          <ul className="mt-1 space-y-1">
            {pluginsQuery.data.map((p) => (
              <li key={p.id} className="flex flex-wrap items-baseline gap-1.5 text-xs">
                <span className="font-mono text-ink">{p.id}</span>
                <span className="text-ink-muted">v{p.version}</span>
                {p.permissions.map((perm) => (
                  <span key={perm} className="rounded bg-ink-muted/15 px-1 py-px text-[10px] text-ink-muted">
                    {perm}
                  </span>
                ))}
              </li>
            ))}
          </ul>
        </div>
      )}

      <div className="mt-4">
        <button
          type="button"
          onClick={() => setLogsOpen((v) => !v)}
          aria-expanded={logsOpen}
          className="rounded border border-ink-muted/40 px-2 py-1 text-xs text-ink-muted hover:bg-ink-muted/10"
        >
          {logsOpen ? t("settings.lsp.logsHide") : t("settings.lsp.logsShow")}
        </button>
        {logsOpen && (
          <pre
            data-testid="lsp-log-tail"
            className="mt-2 max-h-60 overflow-auto whitespace-pre-wrap rounded border border-ink-muted/30 bg-surface p-2 font-mono text-[11px] leading-relaxed text-ink-muted"
          >
            {logs.length === 0 ? t("settings.lsp.logsEmpty") : logs.join("\n")}
          </pre>
        )}
      </div>
    </div>
  );
}
