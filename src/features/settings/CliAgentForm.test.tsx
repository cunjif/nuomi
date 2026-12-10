import { fireEvent, screen, waitFor } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { ipc } from "../../lib/ipc/client";
import { renderWithProviders } from "../../test/helpers";
import type { AgentProfileDto } from "../../lib/ipc/bindings.gen";
import { CliAgentForm } from "./CliAgentForm";

const dto: AgentProfileDto = {
  id: "a1",
  name: "codex-main",
  adapter: "cli",
  flavor: "codex",
  command: "codex",
  args: ["exec", "{prompt}"],
  env: {},
  workingDir: null,
  enabled: true,
  modelId: null,
  resumeArgs: null,
  resumePrefixArgs: null,
  btwArgs: null,
  btwEnv: null,
  createdAt: 1,
  updatedAt: 1,
};

describe("CliAgentForm — resume & BTW config", () => {
  it("saves resume prefix, BTW args and BTW env as JSON", async () => {
    const spy = vi.spyOn(ipc, "upsertAgentProfile").mockResolvedValue(dto);
    renderWithProviders(<CliAgentForm initial={dto} />);

    fireEvent.change(screen.getByLabelText(/续传前缀参数/), {
      target: { value: "resume {session_id}" },
    });
    fireEvent.change(screen.getByLabelText(/BTW 旁问参数/), {
      target: { value: "--agent plan" },
    });
    fireEvent.change(screen.getByLabelText(/BTW 旁问环境变量/), {
      target: { value: "OPENCODE_PERMISSION=deny" },
    });
    fireEvent.click(screen.getByRole("button", { name: "保存" }));

    await waitFor(() =>
      expect(spy).toHaveBeenCalledWith(
        expect.objectContaining({
          resumePrefixArgs: "resume {session_id}",
          btwArgs: "--agent plan",
          btwEnv: JSON.stringify({ OPENCODE_PERMISSION: "deny" }),
        }),
      ),
    );
  });

  it("prefills the BTW env editor from stored JSON", () => {
    renderWithProviders(
      <CliAgentForm
        initial={{ ...dto, btwEnv: JSON.stringify({ OPENCODE_PERMISSION: "deny" }) }}
      />,
    );
    expect(
      (screen.getByLabelText(/BTW 旁问环境变量/) as HTMLTextAreaElement).value,
    ).toBe("OPENCODE_PERMISSION=deny");
  });
});
