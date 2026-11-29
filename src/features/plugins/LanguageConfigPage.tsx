/**
 * Language plugin config page (sdk.lang.*): a purpose-built layout that fuses
 * the language's runtime, its project build types, and the LSP server into one
 * visual language — sections as cards, essentials visible, advanced fields
 * collapsed. Third-party plugins keep the generic JSON-Schema page.
 *
 * Data flows through the same config/schema|get|set contract as every plugin
 * config page; the LSP card is the existing LspLanguagePanel (lsp_* IPC →
 * LspManager). No backend contract changes.
 */
import { useCallback, useEffect, useMemo, useState, type ReactNode } from "react";
import { useQuery } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { ipc } from "../../lib/ipc/client";
import { Field } from "../../components/ui/Field";
import type { JsonValue } from "./JsonSchemaForm";
import { toast } from "../../lib/store/toastStore";
import { describeError } from "../../i18n";
import { LspLanguagePanel } from "./LspLanguagePanel";

const CARD =
  "rounded-[12px_255px_15px_225px/225px_15px_255px_12px] border border-ink-muted/25 bg-surface-overlay p-4";
const LABEL = "text-xs font-medium text-ink-muted";

interface EnvVar {
  key: string;
  value: string;
}

interface RuntimeForm {
  enabled: boolean;
  command: string;
  args: string;
  preRunCommand: string;
  workingDir: string;
  envVars: EnvVar[];
}

interface BuildForm {
  id: string;
  manifestFile: string;
  command: string;
  enabled: boolean;
  outputDir: string;
}

/** ["K=V", …] → editable rows. */
function parseEnvVars(raw: unknown): EnvVar[] {
  if (!Array.isArray(raw)) return [];
  return raw
    .filter((item): item is string => typeof item === "string")
    .map((pair) => {
      const eq = pair.indexOf("=");
      return eq < 0
        ? { key: pair, value: "" }
        : { key: pair.slice(0, eq), value: pair.slice(eq + 1) };
    });
}

/** Editable rows → ["K=V", …] (empty keys dropped). */
function serializeEnvVars(vars: EnvVar[]): string[] {
  return vars
    .map((v) => ({ key: v.key.trim(), value: v.value }))
    .filter((v) => v.key !== "")
    .map((v) => (v.value === "" ? v.key : `${v.key}=${v.value}`));
}

/** Small pill switch used for section-level enable state. */
function EnableSwitch({
  enabled,
  label,
  onToggle,
}: {
  enabled: boolean;
  label: string;
  onToggle: (next: boolean) => void;
}): ReactNode {
  const { t } = useTranslation();
  return (
    <button
      type="button"
      onClick={() => onToggle(!enabled)}
      aria-pressed={enabled}
      aria-label={label}
      className={`ml-auto shrink-0 rounded-full border px-2.5 py-0.5 text-xs focus-visible:ring-2 focus-visible:ring-ink-accent ${
        enabled
          ? "border-state-ok/50 text-state-ok"
          : "border-ink-muted/40 text-ink-muted"
      }`}
    >
      {enabled ? t("common.enabled") : t("common.disabled")}
    </button>
  );
}

/** One labelled input cell (label above control). */
function FieldCell({
  label,
  children,
  className = "",
}: {
  label: string;
  children: ReactNode;
  className?: string;
}): ReactNode {
  return (
    <label className={`flex min-w-0 flex-col gap-1 ${className}`}>
      <span className={LABEL}>{label}</span>
      {children}
    </label>
  );
}

export function LanguageConfigPage({ language }: { language: string }): ReactNode {
  const { t } = useTranslation();
  const pluginId = `sdk.lang.${language}`;
  const [loading, setLoading] = useState(true);
  const [runtime, setRuntime] = useState<RuntimeForm | null>(null);
  const [builds, setBuilds] = useState<BuildForm[]>([]);
  const [dirty, setDirty] = useState(false);
  const [saving, setSaving] = useState(false);
  const [advancedOpen, setAdvancedOpen] = useState(false);

  // Build-type labels (e.g. "Java (Maven)") come from the registry listing;
  // the config payload only carries ids.
  const buildsQuery = useQuery({
    queryKey: ["sdk-build-types"],
    queryFn: () => ipc.sdkListBuilds(),
  });
  const buildMeta = useMemo(() => {
    const map: Record<string, { label: string; manifestFile: string }> = {};
    for (const b of buildsQuery.data ?? []) {
      map[b.id] = { label: b.label, manifestFile: b.manifestFile };
    }
    return map;
  }, [buildsQuery.data]);

  const load = useCallback(async (): Promise<void> => {
    try {
      const result = await ipc.pluginConfigCall(pluginId, "config/get", {});
      const envelope = result as { config?: Record<string, unknown> };
      const cfg = (envelope.config ?? result) as Record<string, unknown>;
      setRuntime(
        typeof cfg.command === "string"
          ? {
              enabled: cfg.enabled !== false,
              command: String(cfg.command),
              args: String(cfg.args ?? ""),
              preRunCommand: String(cfg.preRunCommand ?? ""),
              workingDir: String(cfg.workingDir ?? ""),
              envVars: parseEnvVars(cfg.envVars),
            }
          : null,
      );
      const rawBuilds = (cfg.builds ?? {}) as Record<
        string,
        Record<string, unknown>
      >;
      setBuilds(
        Object.entries(rawBuilds).map(([id, b]) => ({
          id,
          manifestFile: String(b.manifestFile ?? ""),
          command: String(b.command ?? ""),
          enabled: b.enabled !== false,
          outputDir: String(b.outputDir ?? ""),
        })),
      );
      setDirty(false);
    } catch (e) {
      toast.error(describeError(e));
    } finally {
      setLoading(false);
    }
  }, [pluginId]);

  useEffect(() => {
    void load();
  }, [load]);

  const patchRuntime = (patch: Partial<RuntimeForm>): void => {
    setRuntime((r) => (r === null ? r : { ...r, ...patch }));
    setDirty(true);
  };

  const patchBuild = (id: string, patch: Partial<BuildForm>): void => {
    setBuilds((bs) => bs.map((b) => (b.id === id ? { ...b, ...patch } : b)));
    setDirty(true);
  };

  const save = useCallback(async (): Promise<void> => {
    setSaving(true);
    try {
      const config: Record<string, JsonValue> = {};
      if (runtime !== null) {
        config.enabled = runtime.enabled;
        config.command = runtime.command;
        config.args = runtime.args;
        config.preRunCommand = runtime.preRunCommand;
        config.workingDir = runtime.workingDir;
        config.envVars = serializeEnvVars(runtime.envVars);
      }
      if (builds.length > 0) {
        const buildsPayload: Record<string, JsonValue> = {};
        for (const b of builds) {
          buildsPayload[b.id] = {
            manifestFile: b.manifestFile,
            command: b.command,
            enabled: b.enabled,
            outputDir: b.outputDir,
          };
        }
        config.builds = buildsPayload;
      }
      await ipc.pluginConfigCall(pluginId, "config/set", { config });
      setDirty(false);
      toast.success(t("plugins.configSaved"));
    } catch (e) {
      toast.error(t("plugins.configSaveFailed", { message: describeError(e) }));
    } finally {
      setSaving(false);
    }
  }, [builds, pluginId, runtime, t]);

  if (loading) {
    return <p className="text-sm text-ink-muted">…</p>;
  }

  return (
    <div className="mx-auto flex max-w-2xl flex-col gap-4 pb-14">
      {runtime !== null && (
        <section className={CARD}>
          <div className="mb-3 flex flex-wrap items-center gap-2">
            <h3 className="font-note-hand text-base text-ink-accent">
              {t("plugins.languageConfig.runtimeTitle")}
            </h3>
            <p className="text-xs text-ink-muted">
              {t("plugins.languageConfig.runtimeHint")}
            </p>
            <EnableSwitch
              enabled={runtime.enabled}
              label={t("plugins.languageConfig.runtimeTitle")}
              onToggle={(next) => patchRuntime({ enabled: next })}
            />
          </div>

          <div className="grid grid-cols-[1fr_1fr] gap-x-3 gap-y-2">
            <FieldCell label={t("plugins.languageConfig.commandLabel")}>
              <Field
                value={runtime.command}
                onChange={(e) => patchRuntime({ command: e.target.value })}
                placeholder="python"
                aria-label={t("plugins.languageConfig.commandLabel")}
              />
            </FieldCell>
            <FieldCell label={t("plugins.languageConfig.argsLabel")}>
              <Field
                value={runtime.args}
                onChange={(e) => patchRuntime({ args: e.target.value })}
                placeholder="-u"
                aria-label={t("plugins.languageConfig.argsLabel")}
              />
            </FieldCell>
          </div>

          <button
            type="button"
            onClick={() => setAdvancedOpen((v) => !v)}
            aria-expanded={advancedOpen}
            className="mt-3 text-xs text-ink-muted underline-offset-2 hover:text-ink hover:underline"
          >
            {advancedOpen ? "▾" : "▸"} {t("plugins.languageConfig.advanced")}
          </button>

          {advancedOpen && (
            <div className="mt-3 flex flex-col gap-3 border-t border-ink-muted/15 pt-3">
              <div className="grid grid-cols-[1fr_1fr] gap-x-3 gap-y-2">
                <FieldCell label={t("plugins.languageConfig.preRunLabel")}>
                  <Field
                    value={runtime.preRunCommand}
                    onChange={(e) => patchRuntime({ preRunCommand: e.target.value })}
                    aria-label={t("plugins.languageConfig.preRunLabel")}
                  />
                </FieldCell>
                <FieldCell label={t("plugins.languageConfig.workingDirLabel")}>
                  <Field
                    value={runtime.workingDir}
                    onChange={(e) => patchRuntime({ workingDir: e.target.value })}
                    aria-label={t("plugins.languageConfig.workingDirLabel")}
                  />
                </FieldCell>
              </div>

              <div className="flex flex-col gap-2">
                <span className={LABEL}>{t("plugins.languageConfig.envVarsLabel")}</span>
                {runtime.envVars.map((env, i) => (
                  <div key={i} className="flex items-center gap-2">
                    <Field
                      value={env.key}
                      onChange={(e) =>
                        patchRuntime({
                          envVars: runtime.envVars.map((v, j) =>
                            j === i ? { ...v, key: e.target.value } : v,
                          ),
                        })
                      }
                      placeholder="KEY"
                      className="w-40 shrink-0 font-mono text-xs"
                      aria-label={`${t("plugins.languageConfig.envVarsLabel")}-key-${i + 1}`}
                    />
                    <Field
                      value={env.value}
                      onChange={(e) =>
                        patchRuntime({
                          envVars: runtime.envVars.map((v, j) =>
                            j === i ? { ...v, value: e.target.value } : v,
                          ),
                        })
                      }
                      placeholder="VALUE"
                      className="font-mono text-xs"
                      aria-label={`${t("plugins.languageConfig.envVarsLabel")}-value-${i + 1}`}
                    />
                    <button
                      type="button"
                      onClick={() =>
                        patchRuntime({
                          envVars: runtime.envVars.filter((_, j) => j !== i),
                        })
                      }
                      aria-label={t("plugins.languageConfig.removeEnvVar")}
                      className="shrink-0 rounded-full border border-ink-muted/30 px-2 text-xs text-ink-muted hover:border-state-danger/50 hover:text-state-danger"
                    >
                      −
                    </button>
                  </div>
                ))}
                <button
                  type="button"
                  onClick={() =>
                    patchRuntime({ envVars: [...runtime.envVars, { key: "", value: "" }] })
                  }
                  className="self-start rounded-full border border-ink-muted/30 px-2.5 py-0.5 text-xs text-ink-muted hover:bg-ink-muted/10"
                >
                  + {t("plugins.languageConfig.addEnvVar")}
                </button>
              </div>
            </div>
          )}
        </section>
      )}

      {builds.length > 0 && (
        <section className={CARD}>
          <div className="mb-3 flex flex-wrap items-center gap-2">
            <h3 className="font-note-hand text-base text-ink-accent">
              {t("plugins.languageConfig.buildsTitle")}
            </h3>
            <p className="text-xs text-ink-muted">
              {t("plugins.languageConfig.buildsHint")}
            </p>
          </div>
          <div className="flex flex-col gap-3">
            {builds.map((b) => (
              <div key={b.id} className="flex items-center gap-3">
                <EnableSwitch
                  enabled={b.enabled}
                  label={buildMeta[b.id]?.label ?? b.id}
                  onToggle={(next) => patchBuild(b.id, { enabled: next })}
                />
                <div className="w-36 shrink-0">
                  <p className="truncate text-sm text-ink">
                    {buildMeta[b.id]?.label ?? b.id}
                  </p>
                  <p className="truncate font-mono text-[10px] text-ink-muted">
                    {b.manifestFile || buildMeta[b.id]?.manifestFile || ""}
                  </p>
                </div>
                <Field
                  value={b.command}
                  onChange={(e) => patchBuild(b.id, { command: e.target.value })}
                  className="font-mono text-xs"
                  aria-label={`${buildMeta[b.id]?.label ?? b.id}-${t("plugins.languageConfig.commandLabel")}`}
                />
              </div>
            ))}
          </div>
        </section>
      )}

      <LspLanguagePanel language={language} />

      {dirty && (
        <div className="sticky bottom-0 flex items-center justify-end gap-3 border-t border-ink-muted/20 bg-surface/95 py-2 backdrop-blur">
          <span className="text-xs text-ink-muted">
            {t("plugins.languageConfig.unsaved")}
          </span>
          <button
            type="button"
            onClick={() => void save()}
            disabled={saving}
            className="rounded-[12px_255px_15px_225px/225px_15px_255px_12px] border border-ink-accent/40 bg-ink-accent/10 px-3 py-1 text-sm text-ink-accent hover:bg-ink-accent/20 focus-visible:ring-2 focus-visible:ring-ink-accent disabled:opacity-50"
          >
            {saving
              ? t("plugins.languageConfig.saving")
              : t("plugins.languageConfig.save")}
          </button>
        </div>
      )}
    </div>
  );
}
