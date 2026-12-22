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
  ollama: STANDARD_REASONING_EFFORTS,
  custom: STANDARD_REASONING_EFFORTS,
};

export function reasoningEffortsForPreset(
  preset: ProviderPreset,
): readonly ReasoningEffortDto[] {
  return EFFORTS_BY_PRESET[preset];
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
