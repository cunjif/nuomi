import { describe, expect, it } from "vitest";
import {
  ALL_REASONING_EFFORTS,
  STANDARD_REASONING_EFFORTS,
  normalizeModelReasoningEffort,
  reasoningEffortsForPreset,
} from "./reasoningEfforts";

describe("reasoningEfforts", () => {
  it("maps presets to provider-specific level sets", () => {
    expect(reasoningEffortsForPreset("openai")).toEqual(ALL_REASONING_EFFORTS);
    expect(reasoningEffortsForPreset("deepseek")).toEqual(STANDARD_REASONING_EFFORTS);
    expect(reasoningEffortsForPreset("ollama")).toEqual(STANDARD_REASONING_EFFORTS);
    expect(reasoningEffortsForPreset("custom")).toEqual(STANDARD_REASONING_EFFORTS);
    expect(reasoningEffortsForPreset("anthropic")).toEqual(STANDARD_REASONING_EFFORTS);
    expect(reasoningEffortsForPreset("sensenova")).toEqual(STANDARD_REASONING_EFFORTS);
  });

  it("normalizes stored model efforts against the provider set", () => {
    const models = [
      { id: "a", reasoningEffort: "ultra" as const },
      { id: "b", reasoningEffort: "high" as const },
      { id: "c", reasoningEffort: null },
    ];
    expect(normalizeModelReasoningEffort(models, STANDARD_REASONING_EFFORTS)).toEqual([
      { id: "a", reasoningEffort: null },
      { id: "b", reasoningEffort: "high" },
      { id: "c", reasoningEffort: null },
    ]);
  });
});
