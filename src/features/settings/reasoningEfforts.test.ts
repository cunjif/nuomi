import { describe, expect, it } from "vitest";
import {
  ALL_REASONING_EFFORTS,
  OLLAMA_REASONING_EFFORTS,
  STANDARD_REASONING_EFFORTS,
  normalizeModelReasoningEffort,
  reasoningEffortsForPreset,
  resolveStoredReasoningEfforts,
} from "./reasoningEfforts";

describe("reasoningEfforts", () => {
  it("maps presets to provider-specific level sets", () => {
    expect(reasoningEffortsForPreset("openai")).toEqual(ALL_REASONING_EFFORTS);
    expect(reasoningEffortsForPreset("deepseek")).toEqual(STANDARD_REASONING_EFFORTS);
    expect(reasoningEffortsForPreset("ollama")).toEqual(OLLAMA_REASONING_EFFORTS);
    expect(reasoningEffortsForPreset("ollama")).toEqual(["low", "high", "xhigh"]);
    expect(reasoningEffortsForPreset("custom")).toEqual(STANDARD_REASONING_EFFORTS);
    expect(reasoningEffortsForPreset("anthropic")).toEqual(STANDARD_REASONING_EFFORTS);
    expect(reasoningEffortsForPreset("sensenova")).toEqual(STANDARD_REASONING_EFFORTS);
  });

  it("refreshes a stale saved Ollama preset snapshot but keeps custom lists", () => {
    expect(
      resolveStoredReasoningEfforts("ollama", STANDARD_REASONING_EFFORTS),
    ).toEqual(OLLAMA_REASONING_EFFORTS);
    expect(
      resolveStoredReasoningEfforts("ollama", ["low", "high", "xhigh"]),
    ).toEqual(OLLAMA_REASONING_EFFORTS);
    expect(resolveStoredReasoningEfforts("ollama", ["high"])).toEqual(["high"]);
    expect(
      resolveStoredReasoningEfforts("deepseek", ["low", "medium", "high"]),
    ).toEqual(["low", "medium", "high"]);
    expect(resolveStoredReasoningEfforts("openai", null)).toEqual(ALL_REASONING_EFFORTS);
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
