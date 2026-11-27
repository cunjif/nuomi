/**
 * Hook: read and write SDK configs from the app_settings KV store.
 * Returns the parsed SdkConfigs (merged with defaults) and a setter
 * that persists the full blob back to the backend.
 *
 * ADR-0035: Default language configs are now sourced from the SdkRegistry
 * via the `sdk_list_configs` IPC command. The hardcoded constants in
 * `sdkConfigs.ts` serve as fallback when IPC data is not yet loaded.
 */
import { useCallback, useMemo } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { ipc } from "../../../lib/ipc/client";
import {
  DEFAULT_BUILD_CONFIGS,
  DEFAULT_LANGUAGE_CONFIGS,
  SDK_CONFIGS_KEY,
  parseSdkConfigs,
  serializeSdkConfigs,
  sdkBuildTypesToBuildConfigs,
  sdkEntriesToLanguageConfigs,
  type SdkConfigs,
} from "./sdkConfigs";

export function useSdkConfigs(): {
  configs: SdkConfigs;
  isLoading: boolean;
  updateLanguage: (language: string, patch: Partial<SdkConfigs["languages"][string]>) => void;
  updateBuild: (buildKey: string, patch: Partial<SdkConfigs["builds"][string]>) => void;
  resetToDefaults: () => void;
  /** Build-type labels from the registry, for UI display. */
  buildLabels: Record<string, string>;
} {
  const qc = useQueryClient();

  const entriesQuery = useQuery({
    queryKey: ["sdk-entries"],
    queryFn: () => ipc.sdkListConfigs(),
  });

  const registryDefaults = useMemo(() => {
    // An empty list means the registry is unavailable (test double, headless
    // CLI, or a kernel without the SDK plugin) — fall back to the bundled
    // defaults rather than rendering an empty language list.
    if (entriesQuery.data === undefined || entriesQuery.data.length === 0) return undefined;
    return sdkEntriesToLanguageConfigs(entriesQuery.data);
  }, [entriesQuery.data]);

  const buildsQuery = useQuery({
    queryKey: ["sdk-build-types"],
    queryFn: () => ipc.sdkListBuilds(),
  });

  const registryBuilds = useMemo(() => {
    if (buildsQuery.data === undefined || buildsQuery.data.length === 0) return undefined;
    return sdkBuildTypesToBuildConfigs(buildsQuery.data);
  }, [buildsQuery.data]);

  const buildLabels = useMemo(() => {
    const labels: Record<string, string> = {};
    for (const entry of buildsQuery.data ?? []) {
      labels[entry.id] = entry.label;
    }
    return labels;
  }, [buildsQuery.data]);

  const query = useQuery({
    queryKey: ["app-setting", SDK_CONFIGS_KEY],
    queryFn: () => ipc.appSettingGet(SDK_CONFIGS_KEY),
  });

  const configs = useMemo(
    () => parseSdkConfigs(query.data ?? null, registryDefaults, registryBuilds),
    [query.data, registryDefaults, registryBuilds],
  );

  const persist = useCallback(
    (next: SdkConfigs): void => {
      const serialized = serializeSdkConfigs(next);
      qc.setQueryData(["app-setting", SDK_CONFIGS_KEY], serialized);
      void ipc.appSettingSet(SDK_CONFIGS_KEY, serialized);
    },
    [qc],
  );

  const updateLanguage = useCallback(
    (language: string, patch: Partial<SdkConfigs["languages"][string]>): void => {
      const current = configs.languages[language];
      if (current === undefined) return;
      const next: SdkConfigs = {
        ...configs,
        languages: { ...configs.languages, [language]: { ...current, ...patch } },
      };
      persist(next);
    },
    [configs, persist],
  );

  const updateBuild = useCallback(
    (buildKey: string, patch: Partial<SdkConfigs["builds"][string]>): void => {
      const current = configs.builds[buildKey];
      if (current === undefined) return;
      const next: SdkConfigs = {
        ...configs,
        builds: { ...configs.builds, [buildKey]: { ...current, ...patch } },
      };
      persist(next);
    },
    [configs, persist],
  );

  const resetToDefaults = useCallback((): void => {
    const baseLanguages = registryDefaults ?? DEFAULT_LANGUAGE_CONFIGS;
    const baseBuilds = registryBuilds ?? DEFAULT_BUILD_CONFIGS;
    persist({ languages: baseLanguages, builds: baseBuilds });
  }, [persist, registryDefaults, registryBuilds]);

  return {
    configs,
    isLoading: query.isLoading,
    updateLanguage,
    updateBuild,
    resetToDefaults,
    buildLabels,
  };
}
