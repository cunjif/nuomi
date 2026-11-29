import type { ReactNode } from "react";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { useQuery, useMutation, useQueryClient } from "@tanstack/react-query";
import { describeError } from "../../i18n";
import { ipc } from "../../lib/ipc/client";
import { useUiStore } from "../../lib/store/uiStore";
import { toast } from "../../lib/store/toastStore";
import { JsonSchemaForm } from "./JsonSchemaForm";
import type { JsonSchema, JsonValue } from "./JsonSchemaForm";
import { LanguageConfigPage } from "./LanguageConfigPage";

export function PluginConfigView(): ReactNode {
  const { t } = useTranslation();
  const pluginId = useUiStore((s) => s.pluginConfigId);
  const setView = useUiStore((s) => s.setView);
  const setPluginConfigId = useUiStore((s) => s.setPluginConfigId);

  const qc = useQueryClient();
  const [formValues, setFormValues] = useState<Record<string, JsonValue>>({});

  // Builtin language/build plugins (ADR-0037) resolve a human label from the
  // SdkRegistry listings; side-loaded plugins keep their id as the title.
  const sdkEntriesQuery = useQuery({
    queryKey: ["sdk-entries"],
    queryFn: () => ipc.sdkListConfigs(),
    enabled: pluginId !== null && pluginId.startsWith("sdk.lang."),
  });
  const lang =
    pluginId !== null && pluginId.startsWith("sdk.lang.")
      ? pluginId.slice("sdk.lang.".length)
      : null;
  const entry =
    sdkEntriesQuery.data?.find((e) => e.language === lang) ?? null;
  let displayName = pluginId ?? "";
  if (lang !== null) {
    displayName = entry?.label ?? pluginId ?? "";
  }

  const schemaQuery = useQuery({
    queryKey: ["plugin-config-schema", pluginId],
    queryFn: async () => {
      const result = await ipc.pluginConfigCall(pluginId!, "config/schema", {});
      // ADR-0036 response envelope: { "schema": <JSON Schema> }. Accept a raw
      // schema too so plugins written before the envelope settled still work.
      const envelope = result as { schema?: JsonSchema };
      return envelope.schema ?? (result as JsonSchema);
    },
    // Builtin language pages render LanguageConfigPage instead of the
    // generic JSON-Schema form.
    enabled: pluginId !== null && lang === null,
  });

  const configQuery = useQuery({
    queryKey: ["plugin-config-values", pluginId],
    queryFn: async () => {
      const result = await ipc.pluginConfigCall(pluginId!, "config/get", {});
      // ADR-0036 response envelope: { "config": <values> }.
      const envelope = result as { config?: Record<string, JsonValue> };
      return envelope.config ?? (result as Record<string, JsonValue>);
    },
    enabled: pluginId !== null && lang === null,
  });

  const saveMut = useMutation({
    mutationFn: async (values: Record<string, JsonValue>) => {
      await ipc.pluginConfigCall(pluginId!, "config/set", { config: values });
    },
    onSuccess: () => {
      toast.success(t("plugins.configSaved"));
      // The saved values become the new baseline, so drop the inline edit and
      // refetch what the plugin actually stored.
      setFormValues({});
      void qc.invalidateQueries({ queryKey: ["plugin-config-values", pluginId] });
    },
    onError: (e) => toast.error(t("plugins.configSaveFailed", { message: describeError(e) })),
  });

  const handleBack = () => {
    setPluginConfigId(null);
    setView("plugins");
  };

  if (pluginId === null) {
    return (
      <div className="flex h-full flex-col items-center justify-center gap-3">
        <p className="text-sm text-ink-muted">{t("plugins.noPluginSelected")}</p>
        <button
          type="button"
          onClick={handleBack}
          className="rounded-[12px_255px_15px_225px/225px_15px_255px_12px] border border-ink-muted/30 px-3 py-1 text-sm text-ink hover:bg-surface-overlay"
        >
          {t("plugins.backToPlugins")}
        </button>
      </div>
    );
  }

  const schema = schemaQuery.data;
  const currentValues = configQuery.data ?? {};

  const mergedValues = formValues && Object.keys(formValues).length > 0 ? formValues : currentValues;

  return (
    <div className="flex h-full min-h-0 flex-col">
      <header className="shrink-0 border-b border-ink-muted/30 px-4 py-3">
        <div className="flex items-center gap-3">
          <button
            type="button"
            onClick={handleBack}
            className="flex items-center gap-1 rounded-[12px_255px_15px_225px/225px_15px_255px_12px] border border-ink-muted/30 px-2 py-1 text-sm text-ink-muted hover:bg-surface-overlay"
          >
            ← {t("plugins.back")}
          </button>
          <h1 className="font-note-hand text-xl text-ink-accent">
            {t("plugins.configTitle", { name: displayName })}
          </h1>
        </div>
      </header>

      <div className="min-h-0 flex-1 overflow-y-auto px-4 py-4">
        {lang !== null ? (
          <LanguageConfigPage language={lang} />
        ) : schemaQuery.isLoading || configQuery.isLoading ? (
          <p className="text-sm text-ink-muted">…</p>
        ) : schemaQuery.isError ? (
          <div className="flex flex-col gap-2">
            <p className="text-sm text-state-danger">
              {t("plugins.configLoadFailed", { message: describeError(schemaQuery.error) })}
            </p>
            <button
              type="button"
              onClick={handleBack}
              className="rounded-[12px_255px_15px_225px/225px_15px_255px_12px] border border-ink-muted/30 px-3 py-1 text-sm text-ink hover:bg-surface-overlay"
            >
              {t("plugins.backToPlugins")}
            </button>
          </div>
        ) : !schema ? (
          <p className="text-sm text-ink-muted">{t("plugins.noConfigSchema")}</p>
        ) : (
          <div className="mx-auto max-w-lg">
            <JsonSchemaForm
              schema={schema}
              values={mergedValues}
              onChange={setFormValues}
              onSubmit={(values) => saveMut.mutate(values)}
              submitting={saveMut.isPending}
            />
          </div>
        )}
      </div>
    </div>
  );
}
