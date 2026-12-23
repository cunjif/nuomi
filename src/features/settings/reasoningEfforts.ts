import type { ReasoningEffortDto } from "../../lib/ipc/bindings.gen";

/** Standard three levels supported by Anthropic/SenseNova and conservative presets. */
export const STANDARD_REASONING_EFFORTS: readonly ReasoningEffortDto[] = [
  "low",
  "medium",
  "high",
];

/** Canonical wire values; displayed verbatim in every locale. */
export const ALL_REASONING_EFFORTS: readonly ReasoningEffortDto[] = [
  ...STANDARD_REASONING_EFFORTS,
  "xhigh",
  "max",
  "ultra",
];

/** Ollama chat templates only accept low / high / xhigh (plus off = omit). */
export const OLLAMA_REASONING_EFFORTS: readonly ReasoningEffortDto[] = [
  "low",
  "high",
  "xhigh",
];

/** Provider preset keys from the settings form. */
export type ProviderPreset = "openai" | "anthropic" | "sensenova" | "deepseek" | "ollama" | "custom";

/**
 * Default reasoning levels per provider preset. Only the OpenAI preset is
 * assumed to accept the extended levels; providers can override the saved
 * list independently through ProviderSettings.
 */
const EFFORTS_BY_PRESET: Record<ProviderPreset, readonly ReasoningEffortDto[]> = {
  openai: ALL_REASONING_EFFORTS,
  anthropic: STANDARD_REASONING_EFFORTS,
  sensenova: STANDARD_REASONING_EFFORTS,
  deepseek: STANDARD_REASONING_EFFORTS,
  ollama: OLLAMA_REASONING_EFFORTS,
  custom: STANDARD_REASONING_EFFORTS,
};

export function reasoningEffortsForPreset(
  preset: ProviderPreset,
): readonly ReasoningEffortDto[] {
  return EFFORTS_BY_PRESET[preset];
}

function sameEffortSet(
  a: readonly ReasoningEffortDto[],
  b: readonly ReasoningEffortDto[],
): boolean {
  return a.length === b.length && a.every((effort) => b.includes(effort));
}

/**
 * Resolves the effective level list when opening a saved provider. Saved
 * lists win except when they are a stale snapshot of an older Ollama preset
 * (STANDARD = low/medium/high), which must be refreshed to Ollama's official
 * low/high/xhigh because medium is rejected by the model chat template.
 */
export function resolveStoredReasoningEfforts(
  preset: ProviderPreset,
  stored: readonly ReasoningEffortDto[] | null | undefined,
): readonly ReasoningEffortDto[] {
  const presetEfforts = reasoningEffortsForPreset(preset);
  if (stored === null || stored === undefined || stored.length === 0) {
    return presetEfforts;
  }
  if (preset === "ollama" && sameEffortSet(stored, STANDARD_REASONING_EFFORTS)) {
    return presetEfforts;
  }
  return stored;
}

/** Clears a model's reasoning effort when the provider list does not support it. */
export function normalizeModelReasoningEffort<T extends { reasoningEffort?: ReasoningEffortDto | null }>(
  models: readonly T[],
  efforts: readonly ReasoningEffortDto[],
): T[] {
  return models.map((model) =>
    model.reasoningEffort && !efforts.includes(model.reasoningEffort)
      ? { ...model, reasoningEffort: null }
      : model,
  );
}
