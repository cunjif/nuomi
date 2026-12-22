import { fireEvent, screen } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { ModelEntryDto } from "../../lib/ipc/bindings.gen";
import { i18n } from "../../i18n";
import { renderWithProviders } from "../../test/helpers";
import { ALL_REASONING_EFFORTS, STANDARD_REASONING_EFFORTS } from "./reasoningEfforts";
import { ModelHyperParamsRow } from "./ModelHyperParamsRow";

function model(overrides: Partial<ModelEntryDto> = {}): ModelEntryDto {
  return {
    id: "o3",
    capabilities: ["reasoning"],
    temperature: null,
    topP: null,
    maxTokens: null,
    reasoningEffort: null,
    ...overrides,
  };
}

describe("ModelHyperParamsRow", () => {
  beforeEach(async () => {
    await i18n.changeLanguage("en");
  });

  it("edits the reasoning level from the expanded hyperparams", () => {
    const onChange = vi.fn();
    renderWithProviders(
      <ModelHyperParamsRow
        model={model()}
        efforts={ALL_REASONING_EFFORTS}
        onChange={onChange}
        onRemove={() => {}}
      />,
    );

    fireEvent.click(screen.getByRole("button", { name: "Expand" }));
    const select = screen.getByLabelText(/reasoning level/i) as HTMLSelectElement;
    expect(select.value).toBe("");
    expect(Array.from(select.options).map((o) => o.text)).toEqual([
      "Default (omit)",
      "low",
      "medium",
      "high",
      "xhigh",
      "max",
      "ultra",
    ]);

    fireEvent.change(select, { target: { value: "ultra" } });
    expect(onChange).toHaveBeenLastCalledWith(
      expect.objectContaining({ reasoningEffort: "ultra" }),
    );

    fireEvent.change(select, { target: { value: "" } });
    expect(onChange).toHaveBeenLastCalledWith(
      expect.objectContaining({ reasoningEffort: null }),
    );
  });

  it("shows only protocol-supported levels and keeps raw labels in zh-CN", async () => {
    await i18n.changeLanguage("zh-CN");
    const onChange = vi.fn();
    renderWithProviders(
      <ModelHyperParamsRow
        model={model()}
        efforts={STANDARD_REASONING_EFFORTS}
        onChange={onChange}
        onRemove={() => {}}
      />,
    );

    fireEvent.click(screen.getByRole("button", { name: "展开超参" }));
    const select = screen.getByLabelText("推理等级") as HTMLSelectElement;
    expect(Array.from(select.options).map((o) => o.text)).toEqual([
      "默认（不发送）",
      "low",
      "medium",
      "high",
    ]);
  });
});
